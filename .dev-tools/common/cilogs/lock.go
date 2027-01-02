package cilogs

import (
	"context"
	"errors"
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
	lockStaleAge        = 2 * time.Minute
)

// withArchiveLock serializes archive index reload/merge/prune operations across
// concurrent processes (e.g. parallel dev-space worktrees sharing runtime/ci-logs).
func withArchiveLock(ctx context.Context, archiveDir string, nowFn func() time.Time, fn func() error) error {
	lockPath := filepath.Join(archiveDir, archiveLockFileName)
	deadline := nowFn().Add(lockAcquireBudget)

	for {
		f, err := os.OpenFile(lockPath, os.O_CREATE|os.O_EXCL|os.O_WRONLY, 0o600)
		if err == nil {
			_, _ = fmt.Fprintf(f, "pid=%d time=%s\n", os.Getpid(), nowFn().UTC().Format(time.RFC3339))
			_ = f.Close()
			defer func() { _ = os.Remove(lockPath) }()
			return fn()
		}
		if !errors.Is(err, os.ErrExist) {
			return fmt.Errorf("创建归档锁文件失败: %w", err)
		}

		tryReclaimStaleLock(lockPath, nowFn())
		if !nowFn().Before(deadline) {
			return fmt.Errorf("等待归档锁超时 (%s): %s", lockAcquireBudget, lockPath)
		}
		if werr := toolutil.WaitContext(ctx, lockPollStep); werr != nil {
			return fmt.Errorf("等待归档锁被取消: %w", werr)
		}
	}
}

func tryReclaimStaleLock(lockPath string, now time.Time) {
	info, err := os.Stat(lockPath)
	if err != nil {
		return
	}
	if now.Sub(info.ModTime()) > lockStaleAge {
		_ = os.Remove(lockPath)
	}
}
