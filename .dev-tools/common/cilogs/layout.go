package cilogs

import (
	"context"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"time"

	"eucli-test-base-devtools/common/toolutil"
)

const selfGitignoreContent = "# Local rolling cloud CI & release run archive (never commit)\n*\n"

// ResolveArchiveDir picks the canonical local archive directory:
//   - explicit overrideOut when non-empty;
//   - <dev-space>/runtime/ci-logs when the main repo resides inside a *-dev-space container;
//   - <mainRepoRoot>/.ci-logs for regular repositories (even when invoked from a manual worktree).
func ResolveArchiveDir(ctx context.Context, runner CommandRunner, repoRoot, overrideOut string) (string, error) {
	if strings.TrimSpace(overrideOut) != "" {
		return toolutil.CanonicalPath(overrideOut)
	}
	absRoot, err := toolutil.CanonicalPath(repoRoot)
	if err != nil {
		return "", err
	}

	mainRoot := resolveMainRepoRoot(ctx, runner, absRoot)
	parentDir := filepath.Dir(mainRoot)
	if strings.HasSuffix(strings.ToLower(filepath.Base(parentDir)), DevSpaceSuffix) {
		return filepath.Join(parentDir, DevSpaceRuntimeDir, DevSpaceArchiveSubdir), nil
	}
	return filepath.Join(mainRoot, LocalArchiveDirName), nil
}

func resolveMainRepoRoot(ctx context.Context, runner CommandRunner, absRoot string) string {
	if runner == nil {
		return absRoot
	}
	res, err := runner.Capture(ctx, absRoot, "git", "rev-parse", "--path-format=absolute", "--git-common-dir")
	if err != nil || res.ExitCode != 0 {
		return absRoot
	}
	commonDir := strings.TrimSpace(res.Stdout)
	if commonDir == "" {
		return absRoot
	}
	if !filepath.IsAbs(commonDir) {
		commonDir = filepath.Join(absRoot, commonDir)
	}
	commonDir = filepath.Clean(commonDir)
	if !strings.EqualFold(filepath.Base(commonDir), ".git") {
		return absRoot
	}
	if canonical, cerr := toolutil.CanonicalPath(filepath.Dir(commonDir)); cerr == nil {
		return canonical
	}
	return filepath.Dir(commonDir)
}

func ensureArchiveScaffold(ctx context.Context, archiveDir string, nowFn func() time.Time) error {
	runsDir := filepath.Join(archiveDir, RunsDirName)
	if err := os.MkdirAll(runsDir, 0o755); err != nil {
		return fmt.Errorf("创建归档目录失败: %w", err)
	}
	gitignorePath := filepath.Join(archiveDir, ".gitignore")
	if _, err := os.Stat(gitignorePath); err == nil {
		return nil
	}
	return withArchiveLock(ctx, archiveDir, nowFn, func() error {
		if _, err := os.Stat(gitignorePath); err == nil {
			return nil
		}
		if err := toolutil.AtomicWriteFile(gitignorePath, []byte(selfGitignoreContent), 0o644); err != nil {
			return fmt.Errorf("写入自忽略 .gitignore 失败: %w", err)
		}
		return nil
	})
}

func safeRunDirPath(archiveDir, dirName string) (string, error) {
	if dirName == "" || dirName != strings.TrimSpace(dirName) {
		return "", fmt.Errorf("非法运行目录名: %q", dirName)
	}
	if strings.TrimRight(dirName, ". ") != dirName {
		return "", fmt.Errorf("运行目录名禁止尾随点或空格: %q", dirName)
	}
	if strings.ContainsAny(dirName, `/\:`) || dirName == "." || dirName == ".." || filepath.Base(dirName) != dirName {
		return "", fmt.Errorf("非法运行目录名: %q", dirName)
	}
	runsDir := filepath.Join(archiveDir, RunsDirName)
	target := filepath.Join(runsDir, dirName)
	rel, err := filepath.Rel(runsDir, target)
	if err != nil || rel == "." || rel == ".." || strings.HasPrefix(rel, ".."+string(filepath.Separator)) {
		return "", fmt.Errorf("运行目录路径越界: %q", dirName)
	}
	return target, nil
}

func formatRunDirName(createdAt, workflowName string, runID int64, conclusion string) string {
	stamp := "00000000-000000"
	if t, err := time.Parse(time.RFC3339, createdAt); err == nil {
		stamp = t.UTC().Format("20060102-150405")
	}
	wfSlug := sanitizeSlug(workflowName, "workflow", 28)
	conclSlug := sanitizeSlug(conclusion, "unknown", 16)
	return fmt.Sprintf("%s-%s-%d-%s", stamp, wfSlug, runID, conclSlug)
}

func sanitizeSlug(raw, fallback string, maxLen int) string {
	var b strings.Builder
	prevDash := false
	for _, r := range strings.ToLower(strings.TrimSpace(raw)) {
		isAlnum := (r >= 'a' && r <= 'z') || (r >= '0' && r <= '9')
		if isAlnum {
			b.WriteRune(r)
			prevDash = false
		} else if !prevDash && b.Len() > 0 {
			b.WriteByte('-')
			prevDash = true
		}
		if b.Len() >= maxLen {
			break
		}
	}
	s := strings.Trim(b.String(), "-")
	if s == "" {
		return fallback
	}
	return s
}
