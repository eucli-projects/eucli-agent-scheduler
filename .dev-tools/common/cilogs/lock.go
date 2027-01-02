package cilogs

import (
	"context"
	"fmt"
	"os"
	"path/filepath"
	"time"

	"eucli-test-base-devtools/common/toolutil"
)

const (
	archiveLockFileName = ".archive.lock"
	lockPollStep        = 25 * time.Millisecond
	lockAcquireBudget   = 15 * time.Second
)

// withArchiveLock serializes archive index reload/merge/prune operations across
// concurrent goroutines and processes (e.g. parallel dev-space worktrees sharing
// runtime/ci-logs) using OS-level exclusive file locks without removing the lock
// file (avoiding Windows NTFS delete-pending Access Denied races and stale locks).
func withArchiveLock(ctx context.Context, archiveDir string, nowFn func() time.Time, fn func() error) error {
	if err := ctx.Err(); err != nil {
		return fmt.Errorf("等待归档锁被取消: %w", err)
	}
	lockPath := filepath.Join(archiveDir, archiveLockFileName)
	f, err := os.OpenFile(lockPath, os.O_CREATE|os.O_RDWR, 0o600)
	if err != nil {
		return fmt.Errorf("打开归档锁文件失败: %w", err)
	}
	defer func() { _ = f.Close() }()

	deadline := nowFn().Add(lockAcquireBudget)
	for {
		locked, lerr := tryExclusiveLock(f)
		if lerr != nil {
			return fmt.Errorf("获取归档锁失败: %w", lerr)
		}
		if locked {
			defer func() { _ = releaseExclusiveLock(f) }()
			return fn()
		}
		if !nowFn().Before(deadline) {
			return fmt.Errorf("等待归档锁超时 (%s): %s", lockAcquireBudget, lockPath)
		}
		if werr := toolutil.WaitContext(ctx, lockPollStep); werr != nil {
			return fmt.Errorf("等待归档锁被取消: %w", werr)
		}
	}
}
