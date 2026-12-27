package testdatagen

import (
	"fmt"
	"os"
	"runtime"
	"strings"

	"eucli-test-base-devtools/common/toolutil"
)

// ValidateSafeTargetDir enforces the full union of safety guards before any write or clean:
// rejects empty, volume/FS root, OS system dirs, user home, CWD, repo root/subpath/ancestor,
// protected env-var targets, and regular files.
func ValidateSafeTargetDir(rawOut, repoRoot string, protectedEnvVars []string) (string, error) {
	if strings.TrimSpace(rawOut) == "" {
		return "", &toolutil.GuardError{
			Category:  toolutil.GuardSecurity,
			GuardName: "testdata-out-guard",
			Reason:    "--out 目标目录不能为空",
			Recovery:  "显式传入仓外独立临时目录，例如 --out <temp-dir>",
		}
	}
	canonOut, err := toolutil.CanonicalPath(rawOut)
	if err != nil {
		return "", err
	}
	if info, statErr := os.Stat(canonOut); statErr == nil && !info.IsDir() {
		return "", &toolutil.GuardError{
			Category:  toolutil.GuardSecurity,
			GuardName: "testdata-out-guard",
			Reason:    fmt.Sprintf("目标路径 %q 已存在且不是目录", canonOut),
			Recovery:  "请指定一个目录路径",
		}
	}
	if toolutil.IsVolumeOrFSRoot(canonOut) {
		return "", pathGuardErr("禁止指向文件系统根目录或盘符根目录", canonOut)
	}
	if err := checkSystemDirs(canonOut); err != nil {
		return "", err
	}
	if err := checkHomeAndCWD(canonOut); err != nil {
		return "", err
	}
	if err := checkDefaultAppDataDirs(canonOut); err != nil {
		return "", err
	}
	if err := checkRepoBoundary(canonOut, repoRoot); err != nil {
		return "", err
	}
	if err := checkProtectedEnvs(canonOut, protectedEnvVars); err != nil {
		return "", err
	}
	return canonOut, nil
}

func pathGuardErr(reason, target string) error {
	return &toolutil.GuardError{
		Category:  toolutil.GuardSecurity,
		GuardName: "testdata-out-guard",
		Reason:    fmt.Sprintf("%s: %q", reason, target),
		Recovery:  "请显式指定仓外独立目录（例如系统临时目录下的专属子目录）",
	}
}

func checkSystemDirs(canonOut string) error {
	var sysDirs []string
	if runtime.GOOS == "windows" {
		for _, env := range []string{"SystemRoot", "WINDIR", "ProgramFiles", "ProgramFiles(x86)", "ProgramData"} {
			if val := strings.TrimSpace(os.Getenv(env)); val != "" {
				sysDirs = append(sysDirs, val)
			}
		}
	} else {
		sysDirs = []string{"/etc", "/usr", "/bin", "/sbin", "/boot", "/dev", "/proc", "/sys", "/lib", "/lib64"}
	}
	for _, raw := range sysDirs {
		sysCanon, err := toolutil.CanonicalPath(raw)
		if err != nil || toolutil.IsVolumeOrFSRoot(sysCanon) {
			continue
		}
		if toolutil.IsWithin(canonOut, sysCanon) {
			return pathGuardErr("禁止写入系统目录或其子目录", canonOut)
		}
	}
	return nil
}

func checkHomeAndCWD(canonOut string) error {
	if home, err := os.UserHomeDir(); err == nil && strings.TrimSpace(home) != "" {
		if homeCanon, cerr := toolutil.CanonicalPath(home); cerr == nil && toolutil.SamePath(canonOut, homeCanon) {
			return pathGuardErr("禁止直接指向用户主目录", canonOut)
		}
	}
	if cwd, err := os.Getwd(); err == nil && strings.TrimSpace(cwd) != "" {
		if cwdCanon, cerr := toolutil.CanonicalPath(cwd); cerr == nil && toolutil.SamePath(canonOut, cwdCanon) {
			return pathGuardErr("禁止直接写入当前工作目录 (CWD)", canonOut)
		}
	}
	return nil
}

func checkDefaultAppDataDirs(canonOut string) error {
	// Never block os.TempDir() (which lives inside %LOCALAPPDATA%\Temp on Windows).
	if tmpCanon, err := toolutil.CanonicalPath(os.TempDir()); err == nil && toolutil.IsWithin(canonOut, tmpCanon) {
		return nil
	}
	for _, key := range []string{"APPDATA", "XDG_CONFIG_HOME", "XDG_DATA_HOME"} {
		if val := strings.TrimSpace(os.Getenv(key)); val != "" {
			if pCanon, err := toolutil.CanonicalPath(val); err == nil && toolutil.IsWithin(canonOut, pCanon) {
				return pathGuardErr("禁止写入真实系统应用数据目录 ("+key+")", canonOut)
			}
		}
	}
	if localApp := strings.TrimSpace(os.Getenv("LOCALAPPDATA")); localApp != "" {
		if pCanon, err := toolutil.CanonicalPath(localApp); err == nil && toolutil.SamePath(canonOut, pCanon) {
			return pathGuardErr("禁止直接写入系统 LOCALAPPDATA 目录", canonOut)
		}
	}
	if cfgDir, err := os.UserConfigDir(); err == nil && strings.TrimSpace(cfgDir) != "" {
		if cCanon, cerr := toolutil.CanonicalPath(cfgDir); cerr == nil && toolutil.IsWithin(canonOut, cCanon) {
			return pathGuardErr("禁止写入系统用户配置目录", canonOut)
		}
	}
	return nil
}

func checkRepoBoundary(canonOut, repoRoot string) error {
	if strings.TrimSpace(repoRoot) == "" {
		return nil
	}
	repoCanon, err := toolutil.CanonicalPath(repoRoot)
	if err != nil {
		return err
	}
	if toolutil.IsWithin(canonOut, repoCanon) {
		return pathGuardErr("禁止写入源码仓库内部", canonOut)
	}
	if toolutil.IsWithin(repoCanon, canonOut) {
		return pathGuardErr("禁止指向源码仓库的祖先目录", canonOut)
	}
	return nil
}

func checkProtectedEnvs(canonOut string, protectedEnvVars []string) error {
	for _, key := range protectedEnvVars {
		val := strings.TrimSpace(os.Getenv(key))
		if val == "" {
			continue
		}
		pCanon, err := toolutil.CanonicalPath(val)
		if err != nil {
			continue
		}
		if toolutil.IsWithin(canonOut, pCanon) || toolutil.IsWithin(pCanon, canonOut) {
			return pathGuardErr("禁止与受保护环境变量 "+key+" 指向目录重叠", canonOut)
		}
	}
	return nil
}

func isDirEmpty(dir string) (bool, error) {
	entries, err := os.ReadDir(dir)
	if err != nil {
		if os.IsNotExist(err) {
			return true, nil
		}
		return false, err
	}
	return len(entries) == 0, nil
}
