package main

import (
	"context"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"
	"time"

	"eucli-test-base-devtools/common/localinst"
	"eucli-test-base-devtools/common/testdatagen"
	"eucli-test-base-devtools/common/toolutil"
)

const (
	testdataBuildTimeout = 60 * time.Second
	testdataRunTimeout   = 30 * time.Second
)

var testdataBaselineNotice = toolutil.BaselineNoticeSpec{
	Name:          "verify-testdata",
	Title:         "测试数据即代码生成器（强烈推荐日常开发与排障使用）",
	BaselineScope: "已校验内置 eucli-testdata 造数引擎目录与通用确定性/增量/路径守卫/安全回收契约；当前注册表仍为模板参考样例（minimal/showcase/stress），尚未接入本仓真实业务主题",
	Checklist: []string{
		"日常开发与排障强烈推荐：执行 go -C .dev-tools run ./cmd/eucli-testdata list 查看预设，并通过 generate --out <外部目录> 一键造出干净隔离数据，用于新功能开发、UI 联调、性能压测与 Bug 复现（告别手搓临时脏数据）",
		"注册本仓真实业务主题：在 .dev-tools/common/testdatagen 或本仓业务语言侧按「必备基底 + 业务域主题原子 + 场景预设」接入真实业务造数，优先复用仓内权威写盘契约而非手拼格式",
		"沉淀冻结历史与故障样本：将旧版迁移样本、坏数据与历史高频回归场景固化为独立冻结原子，严禁随新版结构改写，也不得将大体积成品数据库提交进源码树",
		"联动单测与实机验收：在单元测试、属性测试与端到端实机验证中直接复用固定种子造数入口，确保失败精确可复现且目标目录强制外部注入",
	},
	HowToFinalize: "按本仓真实业务补齐造数主题与验证断言并定型后，移除本模板基线提示（保留 verify-testdata 持续门禁）。",
	HowToDrop:     "若本仓为纯无状态库/纯脚本且完全不涉及状态数据造数，可删除 .dev-tools/cmd/eucli-testdata、.dev-tools/cmd/verify-testdata 与 .dev-tools/common/testdatagen，并移出 eucli-run.json 与 README 索引。",
}

type testdataReport struct {
	Name          string   `json:"name"`
	Title         string   `json:"title"`
	Mode          string   `json:"mode"`
	Status        string   `json:"status"`
	Passed        bool     `json:"passed"`
	PresetCount   int      `json:"presetCount"`
	TopicCount    int      `json:"topicCount"`
	Error         string   `json:"error,omitempty"`
	BaselineScope string   `json:"baselineScope,omitempty"`
	Checklist     []string `json:"checklist,omitempty"`
	HowToFinalize string   `json:"howToFinalize,omitempty"`
	HowToDrop     string   `json:"howToDrop,omitempty"`
}

func main() {
	os.Exit(run(os.Args[1:], os.Stdout, os.Stderr))
}

func run(args []string, stdout, stderr io.Writer) int {
	if stdout == nil {
		stdout = io.Discard
	}
	if stderr == nil {
		stderr = io.Discard
	}

	fs := flag.NewFlagSet("verify-testdata", flag.ContinueOnError)
	fs.SetOutput(stderr)
	root := fs.String("root", ".", "目标仓库根目录")
	staticOnly := fs.Bool("static", false, "仅执行只读造数目录核验并输出模板基线提示（供 verify-static 并行快检）")
	asJSON := fs.Bool("json", false, "以结构化 JSON 输出检查结果")
	fs.Usage = func() {}

	if err := fs.Parse(args); err != nil {
		if errors.Is(err, flag.ErrHelp) {
			if _, werr := fmt.Fprintf(stdout, "用法: verify-testdata [--root <DIR>] [--static] [--json] [--help]\n\n核验 eucli-testdata 造数目录与黑盒确定性/增量/守卫/回收/零污染契约，并在通过后打印造数工具推荐使用与按仓定制提示。\n"); werr != nil {
				_, _ = fmt.Fprintf(stderr, "[verify-testdata] 写入帮助信息失败: %v\n", werr)
				return 1
			}
			fs.SetOutput(stdout)
			fs.PrintDefaults()
			return 0
		}
		return 2
	}
	if fs.NArg() > 0 {
		_, _ = fmt.Fprintf(stderr, "[verify-testdata] 不支持额外位置参数: %s\n", strings.Join(fs.Args(), " "))
		return 2
	}

	absRoot, err := toolutil.ResolveExistingDir(*root)
	if err != nil {
		_, _ = fmt.Fprintf(stderr, "[verify-testdata] %v\n", err)
		return 2
	}

	cat := testdatagen.NewReferenceRegistry().Catalog()
	if *staticOnly {
		return runStatic(cat, *asJSON, stdout, stderr)
	}
	return runFull(absRoot, cat, *asJSON, stdout, stderr)
}

func validateCatalog(cat testdatagen.Catalog) error {
	if len(cat.Topics) == 0 {
		return errors.New("造数注册表缺少主题原子 (topics=0)")
	}
	if len(cat.Presets) == 0 {
		return errors.New("造数注册表缺少场景预设 (presets=0)")
	}
	topicSet := make(map[string]bool, len(cat.Topics))
	for _, t := range cat.Topics {
		topicSet[t.Name] = true
	}
	for _, p := range cat.Presets {
		if len(p.Topics) == 0 {
			return fmt.Errorf("造数预设 %q 未绑定任何主题原子", p.Name)
		}
		for _, tn := range p.Topics {
			if !topicSet[tn] {
				return fmt.Errorf("造数预设 %q 引用了未注册主题 %q", p.Name, tn)
			}
		}
	}
	return nil
}

func runStatic(cat testdatagen.Catalog, asJSON bool, stdout, stderr io.Writer) int {
	if err := validateCatalog(cat); err != nil {
		return emitFailure("static", cat, err, asJSON, stdout, stderr)
	}
	summary := fmt.Sprintf("[verify-testdata] PASS (static catalog: presets=%d, topics=%d)", len(cat.Presets), len(cat.Topics))
	return emitPass("static", cat, summary, asJSON, stdout, stderr)
}

func runFull(absRoot string, cat testdatagen.Catalog, asJSON bool, stdout, stderr io.Writer) int {
	if err := validateCatalog(cat); err != nil {
		return emitFailure("full", cat, err, asJSON, stdout, stderr)
	}
	if err := runSandboxVerification(absRoot); err != nil {
		return emitFailure("full", cat, err, asJSON, stdout, stderr)
	}
	summary := "[verify-testdata] PASS (determinism, append, guards, clean, zero-pollution)"
	return emitPass("full", cat, summary, asJSON, stdout, stderr)
}

func runSandboxVerification(absRoot string) error {
	_, hasGit := os.Stat(filepath.Join(absRoot, ".git"))
	sess, err := localinst.NewSession(localinst.SessionOptions{
		Prefix:   "verify-testdata",
		RepoRoot: absRoot,
		SkipGit:  hasGit != nil,
	})
	if err != nil {
		return fmt.Errorf("创建隔离会话失败: %w", err)
	}
	defer func() { _ = sess.Close() }()

	binPath, err := buildTestdataCLI(absRoot, sess.TempDir)
	if err != nil {
		sess.MarkFailed()
		return fmt.Errorf("编译 eucli-testdata 失败: %w", err)
	}
	if err := verifyDeterminismAndAppend(binPath, absRoot, sess); err != nil {
		sess.MarkFailed()
		return fmt.Errorf("determinism/append: %w", err)
	}
	if err := verifyNegativeGuards(binPath, absRoot, sess); err != nil {
		sess.MarkFailed()
		return fmt.Errorf("negative-guards: %w", err)
	}
	if err := sess.VerifyZeroPollution(); err != nil {
		sess.MarkFailed()
		return fmt.Errorf("zero-pollution: %w", err)
	}
	return nil
}

func emitPass(mode string, cat testdatagen.Catalog, summary string, asJSON bool, stdout, stderr io.Writer) int {
	if asJSON {
		notice, err := toolutil.NewBaselineNoticeReport(testdataBaselineNotice)
		if err != nil {
			_, _ = fmt.Fprintf(stderr, "[verify-testdata] 模板基线说明配置非法: %v\n", err)
			return 2
		}
		return writeJSONReport(testdataReport{
			Name:          testdataBaselineNotice.Name,
			Title:         testdataBaselineNotice.Title,
			Mode:          mode,
			Status:        notice.Status,
			Passed:        true,
			PresetCount:   len(cat.Presets),
			TopicCount:    len(cat.Topics),
			BaselineScope: notice.BaselineScope,
			Checklist:     notice.Checklist,
			HowToFinalize: notice.HowToFinalize,
			HowToDrop:     notice.HowToDrop,
		}, 0, stdout, stderr)
	}
	if _, err := fmt.Fprintf(stdout, "%s\n", summary); err != nil {
		_, _ = fmt.Fprintf(stderr, "[verify-testdata] 写入输出失败: %v\n", err)
		return 1
	}
	if err := toolutil.PrintBaselineNotice(testdataBaselineNotice, stdout); err != nil {
		_, _ = fmt.Fprintf(stderr, "[verify-testdata] 输出模板基线提示失败: %v\n", err)
		return 1
	}
	return 0
}

func emitFailure(mode string, cat testdatagen.Catalog, cause error, asJSON bool, stdout, stderr io.Writer) int {
	if asJSON {
		return writeJSONReport(testdataReport{
			Name:        testdataBaselineNotice.Name,
			Title:       testdataBaselineNotice.Title,
			Mode:        mode,
			Status:      "failed",
			Passed:      false,
			PresetCount: len(cat.Presets),
			TopicCount:  len(cat.Topics),
			Error:       cause.Error(),
		}, 1, stdout, stderr)
	}
	_, _ = fmt.Fprintf(stderr, "[verify-testdata] FAIL (%s): %v\n", mode, cause)
	return 1
}

func writeJSONReport(rep testdataReport, exitCode int, stdout, stderr io.Writer) int {
	enc := json.NewEncoder(stdout)
	enc.SetIndent("", "  ")
	enc.SetEscapeHTML(false)
	if err := enc.Encode(rep); err != nil {
		_, _ = fmt.Fprintf(stderr, "[verify-testdata] 编码 JSON 失败: %v\n", err)
		return 1
	}
	return exitCode
}

func buildTestdataCLI(absRoot, tempDir string) (string, error) {
	binName := "eucli-testdata"
	if runtime.GOOS == "windows" {
		binName += ".exe"
	}
	outBin := filepath.Join(tempDir, binName)
	ctx, cancel := context.WithTimeout(context.Background(), testdataBuildTimeout)
	defer cancel()
	cmd := exec.CommandContext(ctx, "go", "build", "-o", outBin, "./cmd/eucli-testdata")
	cmd.Dir = filepath.Join(absRoot, ".dev-tools")
	if out, err := cmd.CombinedOutput(); err != nil {
		return "", fmt.Errorf("%w: %s", err, strings.TrimSpace(string(out)))
	}
	return outBin, nil
}

func runCLI(binPath string, sess *localinst.Session, args ...string) (string, error) {
	ctx, cancel := context.WithTimeout(context.Background(), testdataRunTimeout)
	defer cancel()
	cmd := exec.CommandContext(ctx, binPath, args...)
	cmd.Dir = sess.EmptyCWD
	cmd.Env = sess.IsolatedEnv(nil)
	out, err := cmd.CombinedOutput()
	return string(out), err
}

func verifyDeterminismAndAppend(binPath, absRoot string, sess *localinst.Session) error {
	left := filepath.Join(sess.DataDir, "left")
	right := filepath.Join(sess.DataDir, "right")

	if out, err := runCLI(binPath, sess, "generate", "--out", left, "--repo-root", absRoot, "--preset", "showcase", "--seed", "20261225"); err != nil {
		return fmt.Errorf("left 生成失败 (%s): %w", out, err)
	}
	if out, err := runCLI(binPath, sess, "generate", "--out", right, "--repo-root", absRoot, "--preset", "showcase", "--seed", "20261225"); err != nil {
		return fmt.Errorf("right 生成失败 (%s): %w", out, err)
	}
	fpLeft, err := toolutil.DirFingerprint(left)
	if err != nil {
		return err
	}
	fpRight, err := toolutil.DirFingerprint(right)
	if err != nil {
		return err
	}
	if diffs := toolutil.DiffFingerprints(fpLeft, fpRight); len(diffs) > 0 {
		return fmt.Errorf("同种子两次生成结果不一致: %v", diffs)
	}

	if out, err := runCLI(binPath, sess, "generate", "--out", left, "--repo-root", absRoot, "--topic", "stress", "--scale", "2", "--append"); err != nil {
		return fmt.Errorf("--append 追加失败 (%s): %w", out, err)
	}
	fpAfter, err := toolutil.DirFingerprint(left)
	if err != nil {
		return err
	}
	for rel, oldHash := range fpLeft {
		if rel == testdatagen.ManifestFileName {
			continue
		}
		if fpAfter[rel] != oldHash {
			return fmt.Errorf("--append 篡改了既有批次文件 %q", rel)
		}
	}

	if out, err := runCLI(binPath, sess, "clean", "--out", left, "--repo-root", absRoot); err != nil {
		return fmt.Errorf("clean left 失败 (%s): %w", out, err)
	}
	if _, statErr := os.Stat(left); !os.IsNotExist(statErr) {
		return fmt.Errorf("clean 后目录 %q 仍然存在", left)
	}
	if out, err := runCLI(binPath, sess, "clean", "--out", right, "--repo-root", absRoot); err != nil {
		return fmt.Errorf("clean right 失败 (%s): %w", out, err)
	}
	return nil
}

func verifyNegativeGuards(binPath, absRoot string, sess *localinst.Session) error {
	foreign := filepath.Join(sess.DataDir, "foreign-dir")
	if err := os.MkdirAll(foreign, 0o755); err != nil {
		return err
	}
	sentinel := filepath.Join(foreign, "keep.txt")
	if err := os.WriteFile(sentinel, []byte("untouched"), 0o644); err != nil {
		return err
	}

	badCalls := [][]string{
		{"generate", "--repo-root", absRoot, "--preset", "minimal"},
		{"generate", "--out", filepath.Join(absRoot, "illegal-inside"), "--repo-root", absRoot, "--preset", "minimal"},
		{"generate", "--out", foreign, "--repo-root", absRoot, "--preset", "minimal", "--reset"},
		{"clean", "--out", foreign, "--repo-root", absRoot},
	}
	for _, call := range badCalls {
		if out, err := runCLI(binPath, sess, call...); err == nil {
			return fmt.Errorf("非法调用 %v 竟返回成功: %s", call, out)
		}
	}
	raw, err := os.ReadFile(sentinel)
	if err != nil || string(raw) != "untouched" {
		return fmt.Errorf("受保护陌生目录文件被破坏")
	}
	return nil
}
