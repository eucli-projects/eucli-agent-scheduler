package toolutil

import (
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"
)

// BinarySource identifies how an external tool binary was located.
type BinarySource string

const (
	BinarySourceCLI  BinarySource = "cli-flag"
	BinarySourceEnv  BinarySource = "env-var"
	BinarySourcePath BinarySource = "path-lookup"
)

// ResolveBinary locates an external executable using strict precedence:
// CLI flag > Environment variable > PATH lookup.
// An explicit missing CLI flag or env path fails fast without silent fallback.
func ResolveBinary(cliFlag, envVar, defaultName string) (string, BinarySource, error) {
	if trimmed := strings.TrimSpace(cliFlag); trimmed != "" {
		resolved, err := verifyExplicitBinary(trimmed, "CLI 参数")
		if err != nil {
			return "", "", err
		}
		return resolved, BinarySourceCLI, nil
	}
	if envVar != "" {
		if envVal := strings.TrimSpace(os.Getenv(envVar)); envVal != "" {
			resolved, err := verifyExplicitBinary(envVal, "环境变量 "+envVar)
			if err != nil {
				return "", "", err
			}
			return resolved, BinarySourceEnv, nil
		}
	}
	found, err := exec.LookPath(defaultName)
	if err != nil {
		return "", "", fmt.Errorf("未在 PATH 中找到 %q（也可通过 CLI 参数或环境变量 %s 显式指定）: %w", defaultName, envVar, err)
	}
	return found, BinarySourcePath, nil
}

func verifyExplicitBinary(candidate, sourceLabel string) (string, error) {
	if filepath.Base(candidate) == candidate {
		found, err := exec.LookPath(candidate)
		if err != nil {
			return "", fmt.Errorf("%s 指定的工具 %q 不可执行或不存在: %w", sourceLabel, candidate, err)
		}
		return found, nil
	}
	info, err := os.Stat(candidate)
	if err != nil {
		return "", fmt.Errorf("%s 指定的工具路径 %q 不存在: %w", sourceLabel, candidate, err)
	}
	if info.IsDir() {
		return "", fmt.Errorf("%s 指定的工具路径 %q 是目录而非可执行文件", sourceLabel, candidate)
	}
	if runtime.GOOS != "windows" && info.Mode()&0o111 == 0 {
		return "", fmt.Errorf("%s 指定的工具路径 %q 缺少可执行权限", sourceLabel, candidate)
	}
	return candidate, nil
}
