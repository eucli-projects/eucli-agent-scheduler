package main

import (
	"context"
	"errors"
	"flag"
	"fmt"
	"io"
	"os"
	"os/exec"
	"strconv"
	"strings"
	"time"

	"eucli-test-base-devtools/common/toolutil"
)

const (
	edmEnvVar       = "EDM_BIN"
	edmCheckTimeout = 60 * time.Second
)

func main() {
	os.Exit(run(os.Args[1:], os.Stdout, os.Stderr))
}

func run(args []string, stdout, stderr io.Writer) int {
	fs := flag.NewFlagSet("verify-doc-check", flag.ContinueOnError)
	fs.SetOutput(stderr)
	root := fs.String("root", ".", "目标仓库根目录")
	edmBin := fs.String("edm-bin", "", "edm 可执行文件路径（优先级：CLI > EDM_BIN > PATH）")
	mode := fs.String("mode", "source", "扫描模式：source | auto | management")
	maxDepth := fs.Int("max-depth", -1, "根 README.md 最大链接跳数覆盖（<0 表示沿用 edm 默认一跳硬门禁）")
	strict := fs.Bool("strict", true, "开启严格模式（将告警视为失败）")
	var ignoreGlobs multiFlag
	fs.Var(&ignoreGlobs, "ignore", "透传给 edm 的忽略 glob（可重复指定）")
	fs.Usage = func() {
		_, _ = fmt.Fprintf(stdout, "用法: verify-doc-check [选项]\n\n基于 edm 执行静态文档健康与一跳直达硬门禁检查。\n")
		fs.SetOutput(stdout)
		fs.PrintDefaults()
	}

	if err := fs.Parse(args); err != nil {
		if errors.Is(err, flag.ErrHelp) {
			return 0
		}
		return 2
	}

	switch strings.TrimSpace(*mode) {
	case "source", "auto", "management":
	default:
		_, _ = fmt.Fprintf(stderr, "[verify-doc-check] 非法 --mode %q（可选: source | auto | management）\n", *mode)
		return 2
	}

	if *maxDepth < -1 {
		_, _ = fmt.Fprintf(stderr, "[verify-doc-check] 非法 --max-depth %d（须 >= -1）\n", *maxDepth)
		return 2
	}
	absRoot, err := toolutil.CanonicalPath(*root)
	if err != nil {
		_, _ = fmt.Fprintf(stderr, "[verify-doc-check] %v\n", err)
		return 2
	}
	bin, source, err := toolutil.ResolveBinary(*edmBin, edmEnvVar, "edm")
	if err != nil {
		_, _ = fmt.Fprintf(stderr, "[verify-doc-check] %v\n", err)
		return 1
	}

	cmdArgs := buildEDMArgs(*mode, *maxDepth, *strict, ignoreGlobs, absRoot)
	ctx, cancel := context.WithTimeout(context.Background(), edmCheckTimeout)
	defer cancel()

	cmd := exec.CommandContext(ctx, bin, cmdArgs...)
	cmd.Dir = absRoot
	cmd.Stdout = stdout
	cmd.Stderr = stderr
	if err := cmd.Run(); err != nil {
		var exitErr *exec.ExitError
		if errors.As(err, &exitErr) {
			_, _ = fmt.Fprintf(stderr, "[verify-doc-check] FAIL (source=%s, exit=%d)\n", source, exitErr.ExitCode())
			return exitErr.ExitCode()
		}
		_, _ = fmt.Fprintf(stderr, "[verify-doc-check] 执行 edm 失败: %v\n", err)
		return 1
	}
	_, _ = fmt.Fprintf(stdout, "[verify-doc-check] PASS (source=%s, mode=%s, strict=%v)\n", source, *mode, *strict)
	return 0
}

type multiFlag []string

func (m *multiFlag) String() string { return strings.Join(*m, ",") }
func (m *multiFlag) Set(v string) error {
	if t := strings.TrimSpace(v); t != "" {
		*m = append(*m, t)
	}
	return nil
}

func buildEDMArgs(mode string, maxDepth int, strict bool, ignores []string, targetRoot string) []string {
	cmdArgs := []string{"check", "--mode", mode}
	if maxDepth >= 0 {
		cmdArgs = append(cmdArgs, "--max-depth", strconv.Itoa(maxDepth))
	}
	if strict {
		cmdArgs = append(cmdArgs, "--strict")
	}
	for _, g := range ignores {
		cmdArgs = append(cmdArgs, "--ignore", g)
	}
	cmdArgs = append(cmdArgs, targetRoot)
	return cmdArgs
}
