package toolutil

import (
	"fmt"
	"os"
	"path/filepath"
	"runtime"
	"strings"
)

// CanonicalPath resolves symlinks (including dangling symlink targets) and Windows 8.3
// short paths by walking up to the nearest existing ancestor and rejoining any suffix.
func CanonicalPath(raw string) (string, error) {
	return canonicalPathDepth(raw, 0)
}

const maxSymlinkResolveDepth = 16

func canonicalPathDepth(raw string, depth int) (string, error) {
	if depth > maxSymlinkResolveDepth {
		return "", fmt.Errorf("符号链接解析深度超过上限 (%d): %q", maxSymlinkResolveDepth, raw)
	}
	trimmed := strings.TrimSpace(raw)
	if trimmed == "" {
		return "", fmt.Errorf("路径不能为空")
	}
	abs, err := filepath.Abs(trimmed)
	if err != nil {
		return "", fmt.Errorf("无法解析绝对路径 %q: %w", trimmed, err)
	}
	clean := filepath.Clean(abs)
	if resolved, rerr := filepath.EvalSymlinks(clean); rerr == nil {
		return filepath.Clean(resolved), nil
	}

	var tail []string
	cur := clean
	for {
		if linkTarget, isLink := readDanglingLink(cur); isLink {
			target := linkTarget
			if !filepath.IsAbs(target) {
				target = filepath.Join(filepath.Dir(cur), target)
			}
			parts := make([]string, 0, len(tail)+1)
			parts = append(parts, target)
			for i := len(tail) - 1; i >= 0; i-- {
				parts = append(parts, tail[i])
			}
			return canonicalPathDepth(filepath.Join(parts...), depth+1)
		}
		if resolved, rerr := filepath.EvalSymlinks(cur); rerr == nil {
			parts := make([]string, 0, len(tail)+1)
			parts = append(parts, resolved)
			for i := len(tail) - 1; i >= 0; i-- {
				parts = append(parts, tail[i])
			}
			return filepath.Clean(filepath.Join(parts...)), nil
		}
		parent := filepath.Dir(cur)
		if parent == cur {
			return clean, nil
		}
		tail = append(tail, filepath.Base(cur))
		cur = parent
	}
}

func readDanglingLink(p string) (string, bool) {
	info, err := os.Lstat(p)
	if err != nil {
		return "", false
	}
	if info.Mode()&os.ModeSymlink == 0 {
		return "", false
	}
	target, rerr := os.Readlink(p)
	if rerr != nil {
		return "", false
	}
	return target, true
}

func normalizeComparePath(p string) string {
	clean := filepath.Clean(p)
	if runtime.GOOS == "windows" {
		return strings.ToLower(clean)
	}
	return clean
}

// SamePath reports whether two paths refer to the same location (case-insensitive on Windows).
func SamePath(a, b string) bool {
	return normalizeComparePath(a) == normalizeComparePath(b)
}

// IsWithin reports whether target is equal to or nested inside base.
func IsWithin(target, base string) bool {
	nt := normalizeComparePath(target)
	nb := normalizeComparePath(base)
	if nt == nb {
		return true
	}
	sep := string(filepath.Separator)
	if !strings.HasSuffix(nb, sep) {
		nb += sep
	}
	return strings.HasPrefix(nt, nb)
}

// IsVolumeOrFSRoot reports whether path is a filesystem or drive root (e.g. "/" or "C:\").
func IsVolumeOrFSRoot(p string) bool {
	clean := filepath.Clean(p)
	return filepath.Dir(clean) == clean
}

// ResolveExistingDir canonicalizes rawRoot and verifies that it exists and is a directory.
func ResolveExistingDir(rawRoot string) (string, error) {
	absRoot, err := CanonicalPath(rawRoot)
	if err != nil {
		return "", err
	}
	info, err := os.Stat(absRoot)
	if err != nil {
		return "", fmt.Errorf("目标根目录不可访问: %w", err)
	}
	if !info.IsDir() {
		return "", fmt.Errorf("目标路径不是目录: %s", absRoot)
	}
	return absRoot, nil
}

// ValidateRepoRoot ensures the target directory looks like a valid repository root
// in a language-agnostic way (requires README.md and eucli-run.json).
func ValidateRepoRoot(root string) (string, error) {
	canon, err := CanonicalPath(root)
	if err != nil {
		return "", err
	}
	for _, marker := range []string{"README.md", "eucli-run.json"} {
		info, statErr := os.Stat(filepath.Join(canon, marker))
		if statErr != nil || info.IsDir() {
			return "", fmt.Errorf("目标目录 %q 不是合法仓库根（缺少 %s）", canon, marker)
		}
	}
	return canon, nil
}
