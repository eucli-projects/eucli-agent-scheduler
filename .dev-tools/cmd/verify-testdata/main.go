package main

import (
	"context"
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

func main() {
	os.Exit(run(os.Args[1:], os.Stdout, os.Stderr))
}

func run(args []string, stdout, stderr io.Writer) int {
	fs := flag.NewFlagSet("verify-testdata", flag.ContinueOnError)
	fs.SetOutput(stderr)
	root := fs.String("root", ".", "目标仓库根目录")
	fs.Usage = func() {
		_, _ = fmt.Fprintf(stdout, "用法: verify-testdata [--root <DIR>]\n\n黑盒驱动 eucli-testdata 验证确定性指纹、增量追加保旧、安全路径守卫、安全清理与零污染。\n")
		fs.SetOutput(stdout)
		fs.PrintDefaults()
	}
	if err := fs.Parse(args); err != nil {
		if errors.Is(err, flag.ErrHelp) {
			return 0
		}
		return 2
	}

	absRoot, err := toolutil.CanonicalPath(*root)
	if err != nil {
		_, _ = fmt.Fprintf(stderr, "[verify-testdata] %v\n", err)
		return 2
	}
	_, hasGit := os.Stat(filepath.Join(absRoot, ".git"))
	sess, err := localinst.NewSession(localinst.SessionOptions{
		Prefix:   "verify-testdata",
		RepoRoot: absRoot,
		SkipGit:  hasGit != nil,
	})
	if err != nil {
		_, _ = fmt.Fprintf(stderr, "[verify-testdata] 创建隔离会话失败: %v\n", err)
		return 1
	}
	defer func() { _ = sess.Close() }()

	binPath, err := buildTestdataCLI(absRoot, sess.TempDir)
	if err != nil {
		sess.MarkFailed()
		_, _ = fmt.Fprintf(stderr, "[verify-testdata] 编译 eucli-testdata 失败: %v\n", err)
		return 1
	}

	if err := verifyDeterminismAndAppend(binPath, absRoot, sess); err != nil {
		sess.MarkFailed()
		_, _ = fmt.Fprintf(stderr, "[verify-testdata] FAIL (determinism/append): %v\n", err)
		return 1
	}
	if err := verifyNegativeGuards(binPath, absRoot, sess); err != nil {
		sess.MarkFailed()
		_, _ = fmt.Fprintf(stderr, "[verify-testdata] FAIL (negative-guards): %v\n", err)
		return 1
	}
	if err := sess.VerifyZeroPollution(); err != nil {
		sess.MarkFailed()
		_, _ = fmt.Fprintf(stderr, "[verify-testdata] FAIL (zero-pollution): %v\n", err)
		return 1
	}
	_, _ = fmt.Fprintf(stdout, "[verify-testdata] PASS (determinism, append, guards, clean, zero-pollution)\n")
	return 0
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
