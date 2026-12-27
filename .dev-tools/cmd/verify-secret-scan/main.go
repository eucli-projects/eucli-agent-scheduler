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
	"strings"
	"time"

	"eucli-test-base-devtools/common/toolutil"
)

const (
	gitleaksEnvVar  = "GITLEAKS_BIN"
	gitleaksTimeout = 120 * time.Second
	gitleaksCfgFile = ".gitleaks.toml"
)

func main() {
	os.Exit(run(os.Args[1:], os.Stdout, os.Stderr))
}

func run(args []string, stdout, stderr io.Writer) int {
	fs := flag.NewFlagSet("verify-secret-scan", flag.ContinueOnError)
	fs.SetOutput(stderr)
	root := fs.String("root", ".", "目标仓库根目录")
	cfgOverride := fs.String("config", "", "自定义 .gitleaks.toml 路径（默认 <root>/.gitleaks.toml）")
	gitleaksBin := fs.String("gitleaks-bin", "", "gitleaks 可执行文件路径（优先级：CLI > GITLEAKS_BIN > PATH）")
	mode := fs.String("mode", "all", "扫描模式：all | dir | staged | git")
	logOpts := fs.String("log-opts", "--all", "git 历史扫描范围参数（如 main..HEAD）")
	fs.Usage = func() {
		_, _ = fmt.Fprintf(stdout, "用法: verify-secret-scan [选项]\n\n基于 .gitleaks.toml 执行工作区/暂存区/Git 历史脱敏密钥扫描。\n")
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
		_, _ = fmt.Fprintf(stderr, "[verify-secret-scan] %v\n", err)
		return 2
	}
	cfgPath := strings.TrimSpace(*cfgOverride)
	if cfgPath == "" {
		cfgPath = filepath.Join(absRoot, gitleaksCfgFile)
	}
	if err := verifyGitleaksConfigUsesDefault(cfgPath); err != nil {
		_, _ = fmt.Fprintf(stderr, "[verify-secret-scan] 配置校验失败: %v\n", err)
		return 1
	}

	modes, skippedGit, err := expandModes(*mode, absRoot)
	if err != nil {
		_, _ = fmt.Fprintf(stderr, "[verify-secret-scan] %v\n", err)
		return 2
	}
	if skippedGit {
		_, _ = fmt.Fprintf(stdout, "[verify-secret-scan] NOTICE: 非 Git 仓库目录（无 .git），--mode=all 本次仅执行工作区 dir 扫描\n")
	}
	bin, source, err := toolutil.ResolveBinary(*gitleaksBin, gitleaksEnvVar, "gitleaks")
	if err != nil {
		_, _ = fmt.Fprintf(stderr, "[verify-secret-scan] %v\n", err)
		return 1
	}

	for _, m := range modes {
		if err := executeScanMode(bin, absRoot, cfgPath, m, *logOpts, stdout, stderr); err != nil {
			_, _ = fmt.Fprintf(stderr, "[verify-secret-scan] FAIL (source=%s, mode=%s): %v\n", source, m, err)
			return 1
		}
		_, _ = fmt.Fprintf(stdout, "[verify-secret-scan] OK (source=%s, mode=%s)\n", source, m)
	}
	return 0
}

// verifyGitleaksConfigUsesDefault ensures .gitleaks.toml exists and explicitly declares
// `useDefault = true` inside an active `[extend]` section (ignoring comments and other tables).
func verifyGitleaksConfigUsesDefault(cfgPath string) error {
	raw, err := os.ReadFile(cfgPath)
	if err != nil {
		return fmt.Errorf("缺少密钥扫描配置 %q: %w", cfgPath, err)
	}
	inExtend := false
	for _, line := range strings.Split(strings.ReplaceAll(string(raw), "\r\n", "\n"), "\n") {
		trimmed := stripTOMLComment(line)
		if trimmed == "" {
			continue
		}
		if strings.HasPrefix(trimmed, "[") && strings.HasSuffix(trimmed, "]") {
			inExtend = strings.TrimSpace(trimmed) == "[extend]"
			continue
		}
		if !inExtend {
			continue
		}
		key, val, ok := strings.Cut(trimmed, "=")
		if ok && strings.TrimSpace(key) == "useDefault" && strings.TrimSpace(val) == "true" {
			return nil
		}
	}
	return fmt.Errorf("%q 必须在 [extend] 下显式声明 useDefault = true", cfgPath)
}

func stripTOMLComment(line string) string {
	inSingle := false
	inDouble := false
	for i := 0; i < len(line); i++ {
		switch line[i] {
		case '\'':
			if !inDouble {
				inSingle = !inSingle
			}
		case '"':
			if !inSingle {
				inDouble = !inDouble
			}
		case '#':
			if !inSingle && !inDouble {
				return strings.TrimSpace(line[:i])
			}
		}
	}
	return strings.TrimSpace(line)
}

func expandModes(raw, absRoot string) ([]string, bool, error) {
	switch strings.ToLower(strings.TrimSpace(raw)) {
	case "all":
		if _, err := os.Stat(filepath.Join(absRoot, ".git")); err == nil {
			return []string{"dir", "staged", "git"}, false, nil
		}
		return []string{"dir"}, true, nil
	case "dir", "staged", "git":
		return []string{strings.ToLower(strings.TrimSpace(raw))}, false, nil
	default:
		return nil, false, fmt.Errorf("不支持的 --mode %q（可选: all | dir | staged | git）", raw)
	}
}

func buildScanArgs(mode, targetDir, cfgPath, logOpts string) []string {
	common := []string{"--config", cfgPath, "--no-banner", "--redact", "--verbose"}
	switch mode {
	case "dir":
		return append(append([]string{"dir"}, common...), targetDir)
	case "staged":
		args := append([]string{"git", "--staged"}, common...)
		return append(args, targetDir)
	case "git":
		args := []string{"git"}
		if strings.TrimSpace(logOpts) != "" {
			args = append(args, "--log-opts="+logOpts)
		}
		args = append(args, common...)
		return append(args, targetDir)
	default:
		return nil
	}
}

func executeScanMode(bin, root, cfgPath, mode, logOpts string, stdout, stderr io.Writer) error {
	ctx, cancel := context.WithTimeout(context.Background(), gitleaksTimeout)
	defer cancel()
	cmdArgs := buildScanArgs(mode, root, cfgPath, logOpts)
	cmd := exec.CommandContext(ctx, bin, cmdArgs...)
	cmd.Dir = root
	cmd.Stdout = stdout
	cmd.Stderr = stderr
	if err := cmd.Run(); err != nil {
		return fmt.Errorf("gitleaks 命中疑似密钥或执行异常: %w", err)
	}
	return nil
}
