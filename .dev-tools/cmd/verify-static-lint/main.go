package main

import (
	"bytes"
	"context"
	"errors"
	"flag"
	"fmt"
	"io"
	"io/fs"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"time"

	"eucli-test-base-devtools/common/toolutil"
)

const (
	lintBinEnvVar = "GOLANGCI_LINT_BIN"
	lintTimeout   = 180 * time.Second
)

var skipLintDirs = map[string]bool{
	".git": true, "node_modules": true, "dist": true, "dist-app": true,
	"target": true, "vendor": true, ".tmp": true, ".cache": true,
	".venv": true, ".pnpm": true, "management": true,
}

func main() {
	os.Exit(run(os.Args[1:], os.Stdout, os.Stderr))
}

func run(args []string, stdout, stderr io.Writer) int {
	fs := flag.NewFlagSet("verify-static-lint", flag.ContinueOnError)
	fs.SetOutput(stderr)
	root := fs.String("root", ".", "目标仓库根目录")
	lintBin := fs.String("golangci-lint-bin", "", "golangci-lint 可执行文件路径（优先级：CLI > GOLANGCI_LINT_BIN > PATH）")
	fs.Usage = func() {
		_, _ = fmt.Fprintf(stdout, "用法: verify-static-lint [选项]\n\n对 .dev-tools 及仓内 Go 模块执行 gofmt、go build、go vet 与 golangci-lint 静态门禁。\n")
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
		_, _ = fmt.Fprintf(stderr, "[verify-static-lint] %v\n", err)
		return 2
	}
	bin, source, err := toolutil.ResolveBinary(*lintBin, lintBinEnvVar, "golangci-lint")
	if err != nil {
		_, _ = fmt.Fprintf(stderr, "[verify-static-lint] %v\n", err)
		return 1
	}

	modules := discoverGoModules(absRoot)
	if len(modules) == 0 {
		_, _ = fmt.Fprintf(stderr, "[verify-static-lint] 未在 %q 下发现任何 Go 模块\n", absRoot)
		return 1
	}

	for _, mod := range modules {
		if err := lintModule(bin, mod.dir, mod.cfgPath, stdout, stderr); err != nil {
			_, _ = fmt.Fprintf(stderr, "[verify-static-lint] FAIL (%s, source=%s): %v\n", mod.dir, source, err)
			return 1
		}
		_, _ = fmt.Fprintf(stdout, "[verify-static-lint] OK (%s, source=%s)\n", mod.dir, source)
	}
	return 0
}

type goModuleTarget struct {
	dir     string
	cfgPath string
}

func discoverGoModules(absRoot string) []goModuleTarget {
	var targets []goModuleTarget
	_ = filepath.WalkDir(absRoot, func(p string, d fs.DirEntry, walkErr error) error {
		if walkErr != nil {
			return walkErr
		}
		if d.IsDir() {
			if p != absRoot && skipLintDirs[d.Name()] {
				return filepath.SkipDir
			}
			return nil
		}
		if d.Name() != "go.mod" {
			return nil
		}
		modDir := filepath.Dir(p)
		targets = append(targets, goModuleTarget{
			dir:     modDir,
			cfgPath: filepath.Join(modDir, ".golangci.yml"),
		})
		return nil
	})
	return targets
}

func fileExists(p string) bool {
	info, err := os.Stat(p)
	return err == nil && !info.IsDir()
}

func lintModule(lintBin, modDir, cfgPath string, stdout, stderr io.Writer) error {
	if !fileExists(cfgPath) {
		return fmt.Errorf("模块 %q 缺少版本化配置文件 %q（禁止静默回退）", modDir, cfgPath)
	}
	if err := checkGofmt(modDir); err != nil {
		return err
	}
	if err := runSimpleCmd(modDir, stdout, stderr, "go", "build", "./..."); err != nil {
		return fmt.Errorf("go build 失败: %w", err)
	}
	if err := runSimpleCmd(modDir, stdout, stderr, "go", "vet", "./..."); err != nil {
		return fmt.Errorf("go vet 失败: %w", err)
	}
	if err := runSimpleCmd(modDir, stdout, stderr, lintBin, "config", "verify", "--config", cfgPath); err != nil {
		return fmt.Errorf("golangci-lint config verify 失败: %w", err)
	}
	if err := runSimpleCmd(modDir, stdout, stderr, lintBin, "run", "--allow-serial-runners", "--config", cfgPath, "--max-issues-per-linter=0", "--max-same-issues=0", "./..."); err != nil {
		return fmt.Errorf("golangci-lint run 失败: %w", err)
	}
	return nil
}

func checkGofmt(modDir string) error {
	var goFiles []string
	err := filepath.WalkDir(modDir, func(p string, d fs.DirEntry, walkErr error) error {
		if walkErr != nil {
			return walkErr
		}
		if d.IsDir() && p != modDir {
			if skipLintDirs[d.Name()] || fileExists(filepath.Join(p, "go.mod")) {
				return filepath.SkipDir
			}
			return nil
		}
		if !d.IsDir() && strings.HasSuffix(d.Name(), ".go") {
			rel, rerr := filepath.Rel(modDir, p)
			if rerr != nil {
				return rerr
			}
			goFiles = append(goFiles, rel)
		}
		return nil
	})
	if err != nil {
		return err
	}
	if len(goFiles) == 0 {
		return nil
	}
	ctx, cancel := context.WithTimeout(context.Background(), lintTimeout)
	defer cancel()
	args := append([]string{"-l"}, goFiles...)
	cmd := exec.CommandContext(ctx, "gofmt", args...)
	cmd.Dir = modDir
	var outBuf bytes.Buffer
	cmd.Stdout = &outBuf
	if err := cmd.Run(); err != nil {
		return fmt.Errorf("gofmt 检查执行失败: %w", err)
	}
	unformatted := strings.TrimSpace(outBuf.String())
	if unformatted != "" {
		return fmt.Errorf("发现未按 gofmt 格式化的文件:\n%s", unformatted)
	}
	return nil
}

func runSimpleCmd(workDir string, stdout, stderr io.Writer, name string, args ...string) error {
	ctx, cancel := context.WithTimeout(context.Background(), lintTimeout)
	defer cancel()
	cmd := exec.CommandContext(ctx, name, args...)
	cmd.Dir = workDir
	cmd.Stdout = stdout
	cmd.Stderr = stderr
	return cmd.Run()
}
