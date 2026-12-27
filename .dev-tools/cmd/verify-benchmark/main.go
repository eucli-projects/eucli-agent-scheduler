package main

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"io"
	"math"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"time"

	"eucli-test-base-devtools/common/actionrunner"
	"eucli-test-base-devtools/common/localinst"
	"eucli-test-base-devtools/common/toolutil"
)

const (
	benchAtomLabel           = "verify-benchmark"
	defaultWarmupRounds      = 2
	defaultSampleRounds      = 7
	defaultMaxRegression     = 0.25
	defaultBenchCmdTimeout   = 60 * time.Second
	benchCmdOutputLimitBytes = 256 * 1024
	selfBenchFileCount       = 12
	selfBenchPayloadBytes    = 4096
	selfBenchBoundedCapBytes = 1024
)

type benchOptions struct {
	root          string
	name          string
	shellCmd      string
	warmup        int
	samples       int
	maxMedian     time.Duration
	maxP95        time.Duration
	baselinePath  string
	maxRegression float64
	writeBaseline string
	cmdTimeout    time.Duration
	asJSON        bool
}

type benchOutput struct {
	Passed     bool                          `json:"passed"`
	Result     localinst.BenchmarkResult     `json:"result"`
	Comparison *localinst.BaselineComparison `json:"comparison,omitempty"`
	Failure    string                        `json:"failure,omitempty"`
}

func main() {
	os.Exit(run(os.Args[1:], os.Stdout, os.Stderr))
}

func run(args []string, stdout, stderr io.Writer) int {
	opts, exitCode, done := parseBenchFlags(args, stdout, stderr)
	if done {
		return exitCode
	}

	absRoot, err := toolutil.CanonicalPath(opts.root)
	if err != nil {
		_, _ = fmt.Fprintf(stderr, "[%s] %v\n", benchAtomLabel, err)
		return 2
	}

	var baseline *localinst.BaselineSpec
	if strings.TrimSpace(opts.baselinePath) != "" {
		spec, lerr := localinst.LoadBaseline(opts.baselinePath)
		if lerr != nil {
			_, _ = fmt.Fprintf(stderr, "[%s] %v\n", benchAtomLabel, lerr)
			return 2
		}
		baseline = &spec
	}

	_, hasGit := os.Stat(filepath.Join(absRoot, ".git"))
	sess, err := localinst.NewSession(localinst.SessionOptions{
		Prefix:   benchAtomLabel,
		RepoRoot: absRoot,
		SkipGit:  hasGit != nil,
	})
	if err != nil {
		return emitBenchError(fmt.Errorf("创建隔离会话失败: %w", err), opts.asJSON, stdout, stderr)
	}
	defer func() { _ = sess.Close() }()

	benchFn := buildWorkload(absRoot, sess, opts)
	res, err := localinst.RunBenchmark(localinst.BenchmarkOptions{
		Name:         opts.name,
		WarmupRounds: opts.warmup,
		SampleRounds: opts.samples,
		MaxMedian:    opts.maxMedian,
		MaxP95:       opts.maxP95,
	}, benchFn)
	if err != nil {
		sess.MarkFailed()
		return emitBenchError(err, opts.asJSON, stdout, stderr)
	}

	out, evalErr := evaluateResult(res, opts, baseline)
	if evalErr != nil {
		sess.MarkFailed()
		return emitBenchError(evalErr, opts.asJSON, stdout, stderr)
	}

	if err := sess.VerifyZeroPollution(); err != nil {
		sess.MarkFailed()
		out.Passed = false
		if out.Failure != "" {
			out.Failure += "; " + err.Error()
		} else {
			out.Failure = err.Error()
		}
	}

	if out.Passed && strings.TrimSpace(opts.writeBaseline) != "" {
		if werr := localinst.SaveBaseline(opts.writeBaseline, localinst.BaselineSpec{
			Name:   res.Name,
			Median: res.Median,
			P95:    res.P95,
		}); werr != nil {
			sess.MarkFailed()
			return emitBenchError(werr, opts.asJSON, stdout, stderr)
		}
	}

	emitBenchOutput(out, opts.asJSON, stdout, stderr)
	if !out.Passed {
		sess.MarkFailed()
		return 1
	}
	return 0
}

func parseBenchFlags(args []string, stdout, stderr io.Writer) (benchOptions, int, bool) {
	fs := flag.NewFlagSet(benchAtomLabel, flag.ContinueOnError)
	fs.SetOutput(stderr)

	var opts benchOptions
	fs.StringVar(&opts.root, "root", ".", "目标仓库根目录")
	fs.StringVar(&opts.name, "name", "", "基准任务名称（留空按模式自动命名）")
	fs.StringVar(&opts.shellCmd, "cmd", "", "可选外部基准命令（留空运行底座内置确定性自基准）")
	fs.IntVar(&opts.warmup, "warmup", defaultWarmupRounds, "预热轮次（不计入采样统计）")
	fs.IntVar(&opts.samples, "samples", defaultSampleRounds, "正式采样轮次（须为正整数）")
	fs.DurationVar(&opts.maxMedian, "max-median", 0, "绝对中位数耗时上限（如 500ms，0 表示不设上限）")
	fs.DurationVar(&opts.maxP95, "max-p95", 0, "绝对 P95 耗时上限（如 1s，0 表示不设上限）")
	fs.StringVar(&opts.baselinePath, "baseline", "", "可选基线 JSON 文件路径，用于回归退化比对")
	fs.Float64Var(&opts.maxRegression, "max-regression", defaultMaxRegression, "相对基线的最大允许退化比例（如 0.25 表示 +25%）")
	fs.StringVar(&opts.writeBaseline, "write-baseline", "", "可选输出路径：验收通过后原子写入基线 JSON")
	fs.DurationVar(&opts.cmdTimeout, "cmd-timeout", defaultBenchCmdTimeout, "单轮外部命令超时预算")
	fs.BoolVar(&opts.asJSON, "json", false, "以结构化 JSON 输出采样结果与判定结论")
	fs.Usage = func() {
		_, _ = fmt.Fprintf(stdout, "用法: %s [选项]\n\n预热 + 多轮采样中位数/P95 性能基准验证原子，支持绝对阈值与基线回归双重门禁。\n", benchAtomLabel)
		fs.SetOutput(stdout)
		fs.PrintDefaults()
	}

	if err := fs.Parse(args); err != nil {
		if errors.Is(err, flag.ErrHelp) {
			return benchOptions{}, 0, true
		}
		return benchOptions{}, 2, true
	}
	if err := validateBenchOptions(&opts); err != nil {
		_, _ = fmt.Fprintf(stderr, "[%s] %v\n", benchAtomLabel, err)
		return benchOptions{}, 2, true
	}
	return opts, 0, false
}

func validateBenchOptions(opts *benchOptions) error {
	if opts.samples <= 0 {
		return fmt.Errorf("--samples 必须为正整数，收到 %d", opts.samples)
	}
	if opts.warmup < 0 {
		return fmt.Errorf("--warmup 不能为负，收到 %d", opts.warmup)
	}
	if opts.maxMedian < 0 || opts.maxP95 < 0 {
		return errors.New("--max-median 与 --max-p95 不能为负")
	}
	if math.IsNaN(opts.maxRegression) || math.IsInf(opts.maxRegression, 0) || opts.maxRegression < 0 {
		return fmt.Errorf("--max-regression 必须为非负有限数，收到 %v", opts.maxRegression)
	}
	if opts.cmdTimeout <= 0 {
		return fmt.Errorf("--cmd-timeout 必须大于 0，收到 %s", opts.cmdTimeout)
	}
	if strings.TrimSpace(opts.name) == "" {
		if strings.TrimSpace(opts.shellCmd) == "" {
			opts.name = "self-benchmark"
		} else {
			opts.name = "shell-benchmark"
		}
	}
	return nil
}

func buildWorkload(absRoot string, sess *localinst.Session, opts benchOptions) func() error {
	if strings.TrimSpace(opts.shellCmd) != "" {
		return func() error {
			ctx, cancel := context.WithTimeout(context.Background(), opts.cmdTimeout)
			defer cancel()
			out := localinst.NewBoundedBuffer(benchCmdOutputLimitBytes)
			code := actionrunner.RunShell(ctx, actionrunner.ShellOptions{
				WorkDir: absRoot,
				Command: opts.shellCmd,
				Env:     os.Environ(),
				Stdout:  out,
				Stderr:  out,
			})
			if errors.Is(ctx.Err(), context.DeadlineExceeded) {
				return fmt.Errorf("基准命令超时 (%s): %s", opts.cmdTimeout, strings.TrimSpace(out.String()))
			}
			if code != 0 {
				return fmt.Errorf("基准命令失败 (exit=%d): %s", code, strings.TrimSpace(out.String()))
			}
			return nil
		}
	}

	roundIdx := 0
	payload := bytes.Repeat([]byte("eucli-benchmark-payload-0123456789\n"), selfBenchPayloadBytes/35+1)[:selfBenchPayloadBytes]
	return func() error {
		roundIdx++
		roundDir := filepath.Join(sess.TempDir, "round-"+strconv.Itoa(roundIdx))
		if err := os.MkdirAll(roundDir, 0o755); err != nil {
			return err
		}
		defer func() { _ = os.RemoveAll(roundDir) }()

		for i := 0; i < selfBenchFileCount; i++ {
			target := filepath.Join(roundDir, "item-"+strconv.Itoa(i)+".dat")
			if err := os.WriteFile(target, payload, 0o644); err != nil {
				return err
			}
		}
		fp, err := toolutil.DirFingerprint(roundDir)
		if err != nil {
			return err
		}
		if len(fp) != selfBenchFileCount {
			return fmt.Errorf("自基准目录指纹数量异常: got=%d want=%d", len(fp), selfBenchFileCount)
		}
		buf := localinst.NewBoundedBuffer(selfBenchBoundedCapBytes)
		_, _ = buf.Write(payload)
		if !buf.Truncated() {
			return errors.New("自基准截断缓冲校验异常")
		}
		return nil
	}
}

func evaluateResult(res localinst.BenchmarkResult, opts benchOptions, baseline *localinst.BaselineSpec) (benchOutput, error) {
	out := benchOutput{
		Passed: res.Passed,
		Result: res,
	}
	reasons := collectAbsoluteThresholdReasons(res, opts)

	if baseline != nil {
		cmp, cmpReasons, err := evaluateBaseline(res, *baseline, opts.maxRegression)
		if err != nil {
			return benchOutput{}, err
		}
		out.Comparison = &cmp
		if !cmp.Passed {
			out.Passed = false
			reasons = append(reasons, cmpReasons...)
		}
	}

	if len(reasons) > 0 {
		out.Failure = strings.Join(reasons, "; ")
	}
	return out, nil
}

func collectAbsoluteThresholdReasons(res localinst.BenchmarkResult, opts benchOptions) []string {
	if res.Passed {
		return nil
	}
	var reasons []string
	if opts.maxMedian > 0 && res.Median > opts.maxMedian {
		reasons = append(reasons, fmt.Sprintf("median %s 超过阈值 %s", res.Median, opts.maxMedian))
	}
	if opts.maxP95 > 0 && res.P95 > opts.maxP95 {
		reasons = append(reasons, fmt.Sprintf("p95 %s 超过阈值 %s", res.P95, opts.maxP95))
	}
	return reasons
}

func evaluateBaseline(res localinst.BenchmarkResult, baseline localinst.BaselineSpec, maxRegression float64) (localinst.BaselineComparison, []string, error) {
	cmp, err := localinst.CompareBaseline(res, baseline, maxRegression)
	if err != nil {
		return localinst.BaselineComparison{}, nil, err
	}
	var reasons []string
	if cmp.MedianRegressed {
		reasons = append(reasons, fmt.Sprintf("median 相对基线退化 %.1f%% (上限 %.1f%%)", cmp.MedianRatio*100, cmp.MaxRegressionRatio*100))
	}
	if cmp.P95Regressed {
		reasons = append(reasons, fmt.Sprintf("p95 相对基线退化 %.1f%% (上限 %.1f%%)", cmp.P95Ratio*100, cmp.MaxRegressionRatio*100))
	}
	return cmp, reasons, nil
}

func emitBenchError(err error, asJSON bool, stdout, stderr io.Writer) int {
	if asJSON {
		enc := json.NewEncoder(stdout)
		enc.SetIndent("", "  ")
		_ = enc.Encode(benchOutput{
			Passed:  false,
			Failure: err.Error(),
		})
	} else {
		_, _ = fmt.Fprintf(stderr, "[%s] FAIL: %v\n", benchAtomLabel, err)
	}
	return 1
}

func emitBenchOutput(out benchOutput, asJSON bool, stdout, stderr io.Writer) {
	if asJSON {
		enc := json.NewEncoder(stdout)
		enc.SetIndent("", "  ")
		_ = enc.Encode(out)
		return
	}
	if out.Passed {
		_, _ = fmt.Fprintf(stdout, "[%s] PASS name=%s samples=%d median=%s p95=%s\n",
			benchAtomLabel, out.Result.Name, len(out.Result.Samples), out.Result.Median, out.Result.P95)
		return
	}
	_, _ = fmt.Fprintf(stderr, "[%s] FAIL name=%s median=%s p95=%s: %s\n",
		benchAtomLabel, out.Result.Name, out.Result.Median, out.Result.P95, out.Failure)
}
