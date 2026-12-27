//go:build !windows

package toolutil

import "os"

// IsReparseOrSymlink detects symbolic links on non-Windows platforms.
func IsReparseOrSymlink(path string) (bool, error) {
	info, err := os.Lstat(path)
	if err != nil {
		return false, err
	}
	return info.Mode()&os.ModeSymlink != 0, nil
}
