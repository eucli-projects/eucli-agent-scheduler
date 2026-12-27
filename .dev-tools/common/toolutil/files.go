package toolutil

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"fmt"
	"io"
	"io/fs"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"time"
)

const (
	defaultRemoveRetries   = 15
	defaultRemoveRetryStep = 100 * time.Millisecond
)

// WaitContext waits for duration d or returns early if ctx is canceled.
func WaitContext(ctx context.Context, d time.Duration) error {
	if d <= 0 {
		return ctx.Err()
	}
	timer := time.NewTimer(d)
	defer timer.Stop()
	select {
	case <-ctx.Done():
		return ctx.Err()
	case <-timer.C:
		return nil
	}
}

// AtomicWriteFile writes data via a sibling temp file, fsyncs, and renames into place.
func AtomicWriteFile(path string, data []byte, perm os.FileMode) error {
	dir := filepath.Dir(path)
	if err := os.MkdirAll(dir, 0o755); err != nil {
		return fmt.Errorf("创建父目录 %q 失败: %w", dir, err)
	}
	tmp, err := os.CreateTemp(dir, ".atomic-*")
	if err != nil {
		return fmt.Errorf("创建临时文件失败: %w", err)
	}
	tmpName := tmp.Name()
	success := false
	defer func() {
		if !success {
			_ = os.Remove(tmpName)
		}
	}()

	if _, err := tmp.Write(data); err != nil {
		_ = tmp.Close()
		return fmt.Errorf("写入临时文件失败: %w", err)
	}
	if err := tmp.Sync(); err != nil {
		_ = tmp.Close()
		return fmt.Errorf("落盘同步失败: %w", err)
	}
	if err := tmp.Close(); err != nil {
		return fmt.Errorf("关闭临时文件失败: %w", err)
	}
	if err := os.Chmod(tmpName, perm); err != nil {
		return fmt.Errorf("设置文件权限失败: %w", err)
	}
	if err := os.Rename(tmpName, path); err != nil {
		return fmt.Errorf("原子替换 %q 失败: %w", path, err)
	}
	success = true
	return nil
}

// FileSHA256 computes a streaming hex SHA-256 digest of a regular file.
func FileSHA256(path string) (string, error) {
	f, err := os.Open(path)
	if err != nil {
		return "", err
	}
	defer func() { _ = f.Close() }()
	h := sha256.New()
	if _, err := io.Copy(h, f); err != nil {
		return "", err
	}
	return hex.EncodeToString(h.Sum(nil)), nil
}

// DirFingerprint computes relative-path -> SHA-256 for every file under root,
// rejecting symlinks and Windows NTFS reparse points.
func DirFingerprint(root string) (map[string]string, error) {
	result := make(map[string]string)
	if _, err := os.Stat(root); os.IsNotExist(err) {
		return result, nil
	}
	err := filepath.WalkDir(root, func(p string, d fs.DirEntry, walkErr error) error {
		if walkErr != nil {
			return walkErr
		}
		if p == root {
			return nil
		}
		isLink, lerr := IsReparseOrSymlink(p)
		if lerr != nil {
			return lerr
		}
		if isLink {
			return fmt.Errorf("目录指纹拒绝符号链接或重解析点: %q", p)
		}
		rel, rerr := filepath.Rel(root, p)
		if rerr != nil {
			return rerr
		}
		if d.IsDir() {
			result["dir:"+filepath.ToSlash(rel)] = "<dir>"
			return nil
		}
		sum, serr := FileSHA256(p)
		if serr != nil {
			return serr
		}
		result[filepath.ToSlash(rel)] = sum
		return nil
	})
	return result, err
}

// DiffFingerprints returns sorted human-readable differences between before and after snapshots.
func DiffFingerprints(before, after map[string]string) []string {
	var diffs []string
	for k, v := range before {
		av, ok := after[k]
		if !ok {
			diffs = append(diffs, "deleted: "+k)
		} else if av != v {
			diffs = append(diffs, "modified: "+k)
		}
	}
	for k := range after {
		if _, ok := before[k]; !ok {
			diffs = append(diffs, "added: "+k)
		}
	}
	sort.Strings(diffs)
	return diffs
}

// MergeEnv merges base environment with case-insensitively deduplicated overrides
// while removing any keys in blocklist.
func MergeEnv(base []string, overrides map[string]string, blocklist []string) []string {
	skip := make(map[string]bool, len(overrides)+len(blocklist))
	for _, k := range blocklist {
		skip[strings.ToUpper(strings.TrimSpace(k))] = true
	}
	for k := range overrides {
		skip[strings.ToUpper(strings.TrimSpace(k))] = true
	}

	out := make([]string, 0, len(base)+len(overrides))
	for _, kv := range base {
		k, _, ok := strings.Cut(kv, "=")
		if !ok {
			continue
		}
		if skip[strings.ToUpper(k)] {
			continue
		}
		out = append(out, kv)
	}
	keys := make([]string, 0, len(overrides))
	for k := range overrides {
		keys = append(keys, k)
	}
	sort.Strings(keys)
	for _, k := range keys {
		out = append(out, k+"="+overrides[k])
	}
	return out
}

// PathFileExists reports whether p exists and is a non-directory file.
func PathFileExists(p string) bool {
	info, err := os.Stat(p)
	return err == nil && !info.IsDir()
}

// RemoveAllWithRetry deletes path with short retries to tolerate delayed Windows handle release.
func RemoveAllWithRetry(path string) error {
	var lastErr error
	for attempt := 0; attempt < defaultRemoveRetries; attempt++ {
		lastErr = os.RemoveAll(path)
		if lastErr == nil {
			return nil
		}
		if _, statErr := os.Stat(path); os.IsNotExist(statErr) {
			return nil
		}
		_ = WaitContext(context.Background(), defaultRemoveRetryStep)
	}
	return lastErr
}
