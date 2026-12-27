//go:build windows

package toolutil

import (
	"os"
	"path/filepath"
	"strings"
	"syscall"
)

const fileAttributeReparsePoint = 0x0400

// IsReparseOrSymlink detects symlinks and Windows NTFS junctions/reparse points.
func IsReparseOrSymlink(path string) (bool, error) {
	info, err := os.Lstat(path)
	if err != nil {
		return false, err
	}
	if info.Mode()&os.ModeSymlink != 0 {
		return true, nil
	}
	extended := toExtendedWinPath(path)
	ptr, err := syscall.UTF16PtrFromString(extended)
	if err != nil {
		return false, err
	}
	attrs, err := syscall.GetFileAttributes(ptr)
	if err != nil {
		return false, err
	}
	return attrs&fileAttributeReparsePoint != 0, nil
}

func toExtendedWinPath(p string) string {
	clean := filepath.Clean(p)
	if strings.HasPrefix(clean, `\\?\`) {
		return clean
	}
	if strings.HasPrefix(clean, `\\`) {
		return `\\?\UNC\` + strings.TrimPrefix(clean, `\\`)
	}
	if abs, err := filepath.Abs(clean); err == nil {
		return `\\?\` + abs
	}
	return clean
}
