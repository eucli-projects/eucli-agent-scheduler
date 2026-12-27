package main

import (
	"bytes"
	"context"
	"errors"
	"flag"
	"fmt"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"runtime"
	"strings"
	"time"

	"eucli-test-base-devtools/common/actionrunner"
	"eucli-test-base-devtools/common/localinst"
	"eucli-test-base-devtools/common/toolutil"
)

const (
	reproBuildTimeout      = 120 * time.Second
	reproProbeTimeout      = 15 * time.Second
	defaultOutDirEnvVar    = "EUCLI_REPRO_OUT_DIR"
	reproCacheDirEnvVar    = "EUCLI_REPRO_CACHE_DIR"
	maxArchiveDiffLinesOut = 20
)

var validEnvVarNameRe = regexp.MustCompile(`^[A-Za-z_][A-Za-z0-9_]*$`)

type reproOptions struct {
	root          string
	modRel        string
	pkgPath       string
	probeFlag     string
	probeExplicit bool
	buildCmd      string
	outputRel     string
	outDirEnv     string
	workDirRel    string
}

func main() {
	os.Exit(run(os.Args[1:], os.Stdout, os.Stderr))
}

func run(args []string, stdout, stderr io.Writer) int {
	opts, exitCode, done := parseReproFlags(args, stdout, stderr)
	if done {
		return exitCode
	}

	absRoot, err := toolutil.CanonicalPath(opts.root)
	if err != nil {
		_, _ = fmt.Fprintf(stderr, "[verify-repro-build] %v\n", err)
		return 2
	}

	if strings.TrimSpace(opts.buildCmd) != "" || strings.TrimSpace(opts.outputRel) != "" {
		return runGenericMode(absRoot, opts, stdout, stderr)
	}
	return runGoDefaultMode(absRoot, opts, stdout, stderr)
}

func parseReproFlags(args []string, stdout, stderr io.Writer) (reproOptions, int, bool) {
	fs := flag.NewFlagSet("verify-repro-build", flag.ContinueOnError)
	fs.SetOutput(stderr)
	var opts reproOptions
	fs.StringVar(&opts.root, "root", ".", "目标仓库根目录")
	fs.StringVar(&opts.modRel, "module-dir", ".dev-tools", "Go 默认模式：模块相对路径（默认 .dev-tools，下游业务仓可改为 .）")
	fs.StringVar(&opts.pkgPath, "pkg", "./cmd/run-actions", "Go 默认模式：目标 main 包路径")
	fs.StringVar(&opts.probeFlag, "probe-arg", "--help", "产物健康探针参数（Go 模式默认 --help，留空跳过；通用模式须显式传入才执行）")
	fs.StringVar(&opts.buildCmd, "build-cmd", "", "通用模式：可复现构建命令（配合 --output 使用，在两处隔离输出目录各执行一次）")
	fs.StringVar(&opts.outputRel, "output", "", "通用模式：相对隔离输出目录的产物路径（支持常规文件及 .zip/.tar.gz/.tgz 归档）")
	fs.StringVar(&opts.outDirEnv, "out-dir-env", defaultOutDirEnvVar, "通用模式：注入隔离输出目录路径的环境变量名")
	fs.StringVar(&opts.workDirRel, "work-dir", ".", "通用模式：相对 --root 的构建工作目录")
	fs.Usage = func() {
		_, _ = fmt.Fprintf(stdout, "用法: verify-repro-build [选项]\n\n在两处独立临时输出目录与独立编译缓存下双次构建并核验 SHA-256 逐字节一致（支持默认 Go 模式与 --build-cmd 通用文件/归档模式）。\n")
		fs.SetOutput(stdout)
		fs.PrintDefaults()
	}
	if err := fs.Parse(args); err != nil {
		if errors.Is(err, flag.ErrHelp) {
			return reproOptions{}, 0, true
		}
		return reproOptions{}, 2, true
	}
	fs.Visit(func(f *flag.Flag) {
		if f.Name == "probe-arg" {
			opts.probeExplicit = true
		}
	})
	return opts, 0, false
}

func runGoDefaultMode(absRoot string, opts reproOptions, stdout, stderr io.Writer) int {
	modDir := filepath.Join(absRoot, filepath.FromSlash(opts.modRel))
	if _, err := os.Stat(filepath.Join(modDir, "go.mod")); err != nil {
		_, _ = fmt.Fprintf(stderr, "[verify-repro-build] 模块目录 %q 缺少 go.mod\n", modDir)
		return 1
	}

	sess, err := newReproSession(absRoot)
	if err != nil {
		_, _ = fmt.Fprintf(stderr, "[verify-repro-build] 创建隔离会话失败: %v\n", err)
		return 1
	}
	defer func() { _ = sess.Close() }()

	ext := ""
	if runtime.GOOS == "windows" {
		ext = ".exe"
	}
	binA := filepath.Join(sess.TempDir, "build-a", "artifact"+ext)
	binB := filepath.Join(sess.TempDir, "build-b", "artifact"+ext)
	cacheA := filepath.Join(sess.TempDir, "gocache-a")
	cacheB := filepath.Join(sess.TempDir, "gocache-b")

	if err := buildReproducible(modDir, opts.pkgPath, binA, cacheA); err != nil {
		sess.MarkFailed()
		_, _ = fmt.Fprintf(stderr, "[verify-repro-build] 首次构建失败: %v\n", err)
		return 1
	}
	if err := buildReproducible(modDir, opts.pkgPath, binB, cacheB); err != nil {
		sess.MarkFailed()
		_, _ = fmt.Fprintf(stderr, "[verify-repro-build] 二次构建失败: %v\n", err)
		return 1
	}

	cmp, err := compareArtifacts(binA, binB)
	if err != nil {
		sess.MarkFailed()
		_, _ = fmt.Fprintf(stderr, "[verify-repro-build] %v\n", err)
		return 1
	}
	if !cmp.Matches() {
		sess.MarkFailed()
		_, _ = fmt.Fprintf(stderr, "[verify-repro-build] FAIL: 构建不可复现！shaA=%s != shaB=%s\n", cmp.SHA256A, cmp.SHA256B)
		return 1
	}

	if arg := strings.TrimSpace(opts.probeFlag); arg != "" {
		if err := probeBinary(binA, sess, arg); err != nil {
			sess.MarkFailed()
			_, _ = fmt.Fprintf(stderr, "[verify-repro-build] FAIL (probe): %v\n", err)
			return 1
		}
	}
	if err := sess.VerifyZeroPollution(); err != nil {
		sess.MarkFailed()
		_, _ = fmt.Fprintf(stderr, "[verify-repro-build] FAIL (zero-pollution): %v\n", err)
		return 1
	}
	_, _ = fmt.Fprintf(stdout, "[verify-repro-build] PASS pkg=%s sha256=%s\n", opts.pkgPath, cmp.SHA256A)
	return 0
}

func runGenericMode(absRoot string, opts reproOptions, stdout, stderr io.Writer) int {
	cleanOutput, workDir, err := validateGenericOptions(absRoot, opts)
	if err != nil {
		_, _ = fmt.Fprintf(stderr, "[verify-repro-build] %v\n", err)
		return 2
	}

	sess, err := newReproSession(absRoot)
	if err != nil {
		_, _ = fmt.Fprintf(stderr, "[verify-repro-build] 创建隔离会话失败: %v\n", err)
		return 1
	}
	defer func() { _ = sess.Close() }()

	outDirA := filepath.Join(sess.TempDir, "build-a")
	outDirB := filepath.Join(sess.TempDir, "build-b")
	cacheA := filepath.Join(sess.TempDir, "cache-a")
	cacheB := filepath.Join(sess.TempDir, "cache-b")
	tmpA := filepath.Join(sess.TempDir, "tmp-a")
	tmpB := filepath.Join(sess.TempDir, "tmp-b")

	if err := runGenericBuildOnce(workDir, opts.buildCmd, opts.outDirEnv, outDirA, cacheA, tmpA); err != nil {
		sess.MarkFailed()
		_, _ = fmt.Fprintf(stderr, "[verify-repro-build] 首次构建失败: %v\n", err)
		return 1
	}
	if err := runGenericBuildOnce(workDir, opts.buildCmd, opts.outDirEnv, outDirB, cacheB, tmpB); err != nil {
		sess.MarkFailed()
		_, _ = fmt.Fprintf(stderr, "[verify-repro-build] 二次构建失败: %v\n", err)
		return 1
	}

	artA := filepath.Join(outDirA, filepath.FromSlash(cleanOutput))
	artB := filepath.Join(outDirB, filepath.FromSlash(cleanOutput))
	cmp, err := compareArtifacts(artA, artB)
	if err != nil {
		sess.MarkFailed()
		_, _ = fmt.Fprintf(stderr, "[verify-repro-build] FAIL output=%s: %v\n", cleanOutput, err)
		return 1
	}
	if !cmp.Matches() {
		sess.MarkFailed()
		reportArtifactDrift(stderr, cleanOutput, cmp)
		return 1
	}

	if opts.probeExplicit {
		if arg := strings.TrimSpace(opts.probeFlag); arg != "" {
			if err := probeBinary(artA, sess, arg); err != nil {
				sess.MarkFailed()
				_, _ = fmt.Fprintf(stderr, "[verify-repro-build] FAIL (probe): %v\n", err)
				return 1
			}
		}
	}
	if err := sess.VerifyZeroPollution(); err != nil {
		sess.MarkFailed()
		_, _ = fmt.Fprintf(stderr, "[verify-repro-build] FAIL (zero-pollution): %v\n", err)
		return 1
	}

	if cmp.ArchiveFormat != "" {
		_, _ = fmt.Fprintf(stdout, "[verify-repro-build] PASS output=%s format=%s entries=%d sha256=%s\n", cleanOutput, cmp.ArchiveFormat, cmp.EntryCount, cmp.SHA256A)
	} else {
		_, _ = fmt.Fprintf(stdout, "[verify-repro-build] PASS output=%s sha256=%s\n", cleanOutput, cmp.SHA256A)
	}
	return 0
}

func validateGenericOptions(absRoot string, opts reproOptions) (string, string, error) {
	if strings.TrimSpace(opts.buildCmd) == "" {
		return "", "", errors.New("指定 --output 时必须同时指定 --build-cmd")
	}
	rawOut := strings.TrimSpace(opts.outputRel)
	if rawOut == "" {
		return "", "", errors.New("指定 --build-cmd 时必须同时指定 --output 相对产物路径")
	}
	if filepath.IsAbs(rawOut) || strings.HasPrefix(rawOut, "/") || strings.HasPrefix(rawOut, `\`) {
		return "", "", fmt.Errorf("--output 须为相对隔离输出目录的相对路径: %q", rawOut)
	}
	cleanOut := filepath.ToSlash(filepath.Clean(filepath.FromSlash(rawOut)))
	if cleanOut == "." || cleanOut == ".." || strings.HasPrefix(cleanOut, "../") {
		return "", "", fmt.Errorf("--output 不得越界逃逸输出目录: %q", rawOut)
	}
	if !validEnvVarNameRe.MatchString(strings.TrimSpace(opts.outDirEnv)) {
		return "", "", fmt.Errorf("--out-dir-env 环境变量名非法: %q", opts.outDirEnv)
	}

	workDir := filepath.Clean(filepath.Join(absRoot, filepath.FromSlash(opts.workDirRel)))
	info, err := os.Stat(workDir)
	if err != nil || !info.IsDir() {
		return "", "", fmt.Errorf("--work-dir 目录不存在或非目录: %q", workDir)
	}
	return cleanOut, workDir, nil
}

func newReproSession(absRoot string) (*localinst.Session, error) {
	_, hasGit := os.Stat(filepath.Join(absRoot, ".git"))
	return localinst.NewSession(localinst.SessionOptions{
		Prefix:   "verify-repro",
		RepoRoot: absRoot,
		SkipGit:  hasGit != nil,
	})
}

func runGenericBuildOnce(workDir, buildCmd, outDirEnv, outDir, cacheDir, tmpDir string) error {
	for _, dir := range []string{outDir, cacheDir, tmpDir} {
		if err := os.MkdirAll(dir, 0o755); err != nil {
			return err
		}
	}
	ctx, cancel := context.WithTimeout(context.Background(), reproBuildTimeout)
	defer cancel()

	var combined bytes.Buffer
	env := toolutil.MergeEnv(os.Environ(), map[string]string{
		outDirEnv:           outDir,
		reproCacheDirEnvVar: cacheDir,
		"GOCACHE":           cacheDir,
		"TMP":               tmpDir,
		"TEMP":              tmpDir,
		"TMPDIR":            tmpDir,
		"GOTMPDIR":          tmpDir,
	}, nil)

	code := actionrunner.RunShell(ctx, actionrunner.ShellOptions{
		WorkDir: workDir,
		Command: buildCmd,
		Env:     env,
		Stdout:  &combined,
		Stderr:  &combined,
	})
	if code != 0 {
		return fmt.Errorf("exit=%d: %s", code, strings.TrimSpace(combined.String()))
	}
	return nil
}

func reportArtifactDrift(stderr io.Writer, outputRel string, cmp artifactComparison) {
	_, _ = fmt.Fprintf(
		stderr,
		"[verify-repro-build] FAIL: 构建不可复现！output=%s shaA=%s (size=%d) != shaB=%s (size=%d)\n",
		outputRel, cmp.SHA256A, cmp.SizeA, cmp.SHA256B, cmp.SizeB,
	)
	if len(cmp.ArchiveDiffs) == 0 {
		return
	}
	_, _ = fmt.Fprintf(stderr, "[verify-repro-build] %s 归档逐项差异（共 %d 处）:\n", cmp.ArchiveFormat, len(cmp.ArchiveDiffs))
	limit := len(cmp.ArchiveDiffs)
	if limit > maxArchiveDiffLinesOut {
		limit = maxArchiveDiffLinesOut
	}
	for i := 0; i < limit; i++ {
		_, _ = fmt.Fprintf(stderr, "  - %s\n", cmp.ArchiveDiffs[i])
	}
	if len(cmp.ArchiveDiffs) > limit {
		_, _ = fmt.Fprintf(stderr, "  ... 其余 %d 处差异已省略\n", len(cmp.ArchiveDiffs)-limit)
	}
}

func buildReproducible(modDir, pkgPath, outBin, goCacheDir string) error {
	if err := os.MkdirAll(filepath.Dir(outBin), 0o755); err != nil {
		return err
	}
	if err := os.MkdirAll(goCacheDir, 0o755); err != nil {
		return err
	}
	ctx, cancel := context.WithTimeout(context.Background(), reproBuildTimeout)
	defer cancel()
	cmd := exec.CommandContext(ctx, "go", "build", "-trimpath", "-buildvcs=false", "-ldflags=-s -w -buildid=", "-o", outBin, pkgPath)
	cmd.Dir = modDir
	cmd.Env = toolutil.MergeEnv(os.Environ(), map[string]string{
		"CGO_ENABLED": "0",
		"GOWORK":      "off",
		"GOCACHE":     goCacheDir,
		"GOTMPDIR":    filepath.Dir(goCacheDir),
	}, nil)
	if out, err := cmd.CombinedOutput(); err != nil {
		return fmt.Errorf("%w: %s", err, strings.TrimSpace(string(out)))
	}
	return nil
}

func probeBinary(binPath string, sess *localinst.Session, arg string) error {
	ctx, cancel := context.WithTimeout(context.Background(), reproProbeTimeout)
	defer cancel()
	cmd := exec.CommandContext(ctx, binPath, arg)
	cmd.Dir = sess.EmptyCWD
	cmd.Env = sess.IsolatedEnv(nil)
	if out, err := cmd.CombinedOutput(); err != nil {
		return fmt.Errorf("产物探针执行失败: %w (%s)", err, strings.TrimSpace(string(out)))
	}
	return nil
}
