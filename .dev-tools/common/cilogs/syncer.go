package cilogs

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"sort"
	"strconv"
	"strings"
	"time"

	"eucli-test-base-devtools/common/toolutil"
)

const (
	ghListFields = "databaseId,workflowName,displayTitle,event,headBranch,headSha,status,conclusion,createdAt,updatedAt,url"
	ghViewFields = ghListFields + ",jobs"
)

// Syncer incrementally pulls and maintains a rolling local archive of cloud CI & release runs.
type Syncer struct {
	Root   string
	Runner CommandRunner
	Now    func() time.Time
}

// NewSyncer constructs a production Syncer using OS processes and UTC wall clock.
func NewSyncer(root string) *Syncer {
	return &Syncer{
		Root:   root,
		Runner: execRunner{},
		Now:    time.Now,
	}
}

// Sync incrementally archives the newest completed workflow runs up to opts.MaxRuns
// and prunes archived runs older than the rolling window.
func (s *Syncer) Sync(ctx context.Context, opts SyncOptions) (SyncResult, error) {
	maxRuns, err := validateMaxRuns(opts.MaxRuns)
	if err != nil {
		return SyncResult{}, err
	}
	if err := s.requireGH(); err != nil {
		return SyncResult{}, err
	}
	archiveDir, err := ResolveArchiveDir(ctx, s.Runner, s.Root, opts.OutDir)
	if err != nil {
		return SyncResult{}, err
	}
	if err := ensureArchiveScaffold(ctx, archiveDir, s.nowUTC); err != nil {
		return SyncResult{}, err
	}

	existing := loadExistingEntriesWithFallback(archiveDir)
	remoteRuns, err := s.listRemoteRuns(ctx, maxRuns, opts.Workflow)
	if err != nil {
		return SyncResult{}, err
	}

	updates := make(map[int64]IndexEntry)
	fetched := 0
	skipped := 0
	for _, item := range selectNewestCompleted(remoteRuns, maxRuns) {
		if _, ok := existing[item.DatabaseID]; ok && !opts.Force {
			skipped++
			continue
		}
		if !opts.Force && !fitsInGlobalWindow(existing, item, maxRuns) {
			skipped++
			continue
		}
		entry, ferr := s.fetchAndWriteRun(ctx, archiveDir, item.DatabaseID)
		if ferr != nil {
			if len(updates) > 0 {
				_, _, _ = s.commitAndPrune(ctx, archiveDir, updates, maxRuns)
			}
			return SyncResult{}, ferr
		}
		updates[item.DatabaseID] = entry
		existing[item.DatabaseID] = entry
		fetched++
	}

	retained, pruned, err := s.commitAndPrune(ctx, archiveDir, updates, maxRuns)
	if err != nil {
		return SyncResult{}, err
	}
	return SyncResult{
		ArchiveDir:    archiveDir,
		MaxRuns:       maxRuns,
		FetchedCount:  fetched,
		SkippedCount:  skipped,
		PrunedCount:   pruned,
		TotalRetained: len(retained.Runs),
		Stats:         retained.Stats,
	}, nil
}

// ArchiveRun fetches and persists a single completed workflow run into the rolling archive.
func (s *Syncer) ArchiveRun(ctx context.Context, runID int64, maxRuns int, outDir string) (SyncResult, error) {
	if runID <= 0 {
		return SyncResult{}, fmt.Errorf("无效运行编号: %d", runID)
	}
	limit, err := validateMaxRuns(maxRuns)
	if err != nil {
		return SyncResult{}, err
	}
	if err := s.requireGH(); err != nil {
		return SyncResult{}, err
	}
	archiveDir, err := ResolveArchiveDir(ctx, s.Runner, s.Root, outDir)
	if err != nil {
		return SyncResult{}, err
	}
	if err := ensureArchiveScaffold(ctx, archiveDir, s.nowUTC); err != nil {
		return SyncResult{}, err
	}

	entry, err := s.fetchAndWriteRun(ctx, archiveDir, runID)
	if err != nil {
		return SyncResult{}, err
	}

	retained, pruned, err := s.commitAndPrune(ctx, archiveDir, map[int64]IndexEntry{runID: entry}, limit)
	if err != nil {
		return SyncResult{}, err
	}
	return SyncResult{
		ArchiveDir:    archiveDir,
		MaxRuns:       limit,
		FetchedCount:  1,
		SkippedCount:  0,
		PrunedCount:   pruned,
		TotalRetained: len(retained.Runs),
		Stats:         retained.Stats,
	}, nil
}

func validateMaxRuns(v int) (int, error) {
	if v == 0 {
		return DefaultMaxRuns, nil
	}
	if v < 0 {
		return 0, fmt.Errorf("保留上限 --limit 必须大于 0（当前: %d）", v)
	}
	return v, nil
}

func (s *Syncer) requireGH() error {
	if s.Runner == nil {
		return errors.New("未配置命令执行器")
	}
	if _, err := s.Runner.LookPath("gh"); err != nil {
		return fmt.Errorf("未找到 gh CLI，无法拉取云端日志: %w", err)
	}
	return nil
}

func (s *Syncer) listRemoteRuns(ctx context.Context, maxRuns int, workflow string) ([]ghRunItem, error) {
	// Fetch a small buffer above maxRuns to compensate for in-progress runs filtered out.
	fetchLimit := maxRuns + 10
	if fetchLimit < 20 {
		fetchLimit = 20
	}
	args := []string{"run", "list", "--limit", strconv.Itoa(fetchLimit), "--json", ghListFields}
	if wf := strings.TrimSpace(workflow); wf != "" {
		args = append(args, "--workflow", wf)
	}
	res, err := s.Runner.Capture(ctx, s.Root, "gh", args...)
	if err != nil {
		return nil, fmt.Errorf("执行 gh run list 失败: %w", err)
	}
	if res.ExitCode != 0 {
		return nil, fmt.Errorf("gh run list 返回退出码 %d: %s", res.ExitCode, strings.TrimSpace(res.Stderr))
	}
	if strings.TrimSpace(res.Stdout) == "" {
		return nil, nil
	}
	var items []ghRunItem
	if err := json.Unmarshal([]byte(res.Stdout), &items); err != nil {
		return nil, fmt.Errorf("解析 gh run list 输出失败: %w", err)
	}
	return items, nil
}

func selectNewestCompleted(items []ghRunItem, maxRuns int) []ghRunItem {
	completed := make([]ghRunItem, 0, len(items))
	for _, item := range items {
		if strings.EqualFold(item.Status, "completed") {
			completed = append(completed, item)
		}
	}
	sort.Slice(completed, func(i, j int) bool {
		if completed[i].CreatedAt != completed[j].CreatedAt {
			return completed[i].CreatedAt > completed[j].CreatedAt
		}
		return completed[i].DatabaseID > completed[j].DatabaseID
	})
	if len(completed) > maxRuns {
		completed = completed[:maxRuns]
	}
	return completed
}

func (s *Syncer) fetchAndWriteRun(ctx context.Context, archiveDir string, runID int64) (IndexEntry, error) {
	idStr := strconv.FormatInt(runID, 10)
	metaRes, err := s.Runner.Capture(ctx, s.Root, "gh", "run", "view", idStr, "--json", ghViewFields)
	if err != nil {
		return IndexEntry{}, fmt.Errorf("获取运行 #%d 元数据失败: %w", runID, err)
	}
	if metaRes.ExitCode != 0 {
		return IndexEntry{}, fmt.Errorf("gh run view %d 退出码 %d: %s", runID, metaRes.ExitCode, strings.TrimSpace(metaRes.Stderr))
	}
	var raw ghRunItem
	if err := json.Unmarshal([]byte(metaRes.Stdout), &raw); err != nil {
		return IndexEntry{}, fmt.Errorf("解析运行 #%d 元数据失败: %w", runID, err)
	}
	if raw.DatabaseID == 0 {
		raw.DatabaseID = runID
	}
	if !strings.EqualFold(raw.Status, "completed") {
		return IndexEntry{}, fmt.Errorf("运行 #%d 尚未完成 (status=%s)，拒绝归档残缺日志", runID, raw.Status)
	}

	logText, logStatus, logErrText, err := s.fetchRunLog(ctx, runID)
	if err != nil {
		return IndexEntry{}, err
	}

	dirName := formatRunDirName(raw.CreatedAt, raw.WorkflowName, raw.DatabaseID, raw.Conclusion)
	runDir, err := safeRunDirPath(archiveDir, dirName)
	if err != nil {
		return IndexEntry{}, err
	}
	if err := os.MkdirAll(runDir, 0o755); err != nil {
		return IndexEntry{}, fmt.Errorf("创建运行目录失败: %w", err)
	}

	logBytes := []byte(logText)
	if err := toolutil.AtomicWriteFile(filepath.Join(runDir, LogFileName), logBytes, 0o644); err != nil {
		return IndexEntry{}, fmt.Errorf("写入运行 #%d 日志失败: %w", runID, err)
	}

	rec := buildRunRecord(raw, dirName, logStatus, logErrText, int64(len(logBytes)), s.nowUTC())
	metaBytes, err := json.MarshalIndent(rec, "", "  ")
	if err != nil {
		return IndexEntry{}, err
	}
	metaBytes = append(metaBytes, '\n')
	if err := toolutil.AtomicWriteFile(filepath.Join(runDir, MetaFileName), metaBytes, 0o644); err != nil {
		return IndexEntry{}, fmt.Errorf("写入运行 #%d 元数据失败: %w", runID, err)
	}

	return entryFromRecord(rec), nil
}

func (s *Syncer) fetchRunLog(ctx context.Context, runID int64) (text, status, errMsg string, err error) {
	idStr := strconv.FormatInt(runID, 10)
	res, runErr := s.Runner.Capture(ctx, s.Root, "gh", "run", "view", idStr, "--log")
	if runErr != nil {
		return "", "", "", fmt.Errorf("拉取运行 #%d 日志失败: %w", runID, runErr)
	}
	if res.ExitCode == 0 {
		normalized := strings.ReplaceAll(res.Stdout, "\r\n", "\n")
		return normalized, "ok", "", nil
	}
	stderrTrim := strings.TrimSpace(res.Stderr)
	if isLogUnavailableError(stderrTrim) {
		note := fmt.Sprintf("[ci-logs] run #%d raw log unavailable from GitHub: %s\n", runID, stderrTrim)
		return note, "unavailable", stderrTrim, nil
	}
	return "", "", "", fmt.Errorf("gh run view %d --log 退出码 %d: %s", runID, res.ExitCode, stderrTrim)
}

func isLogUnavailableError(stderr string) bool {
	lower := strings.ToLower(stderr)
	for _, hardErr := range []string{
		"401", "403", "500", "502", "503", "504",
		"token", "auth", "credential", "certificate", "x509", "sso", "saml", "tls", "timeout", "connection",
	} {
		if strings.Contains(lower, hardErr) {
			return false
		}
	}
	return strings.Contains(lower, "410") ||
		strings.Contains(lower, "404") ||
		strings.Contains(lower, "log expired") ||
		strings.Contains(lower, "logs expired") ||
		strings.Contains(lower, "logs have expired") ||
		strings.Contains(lower, "no logs") ||
		strings.Contains(lower, "not found")
}

func (s *Syncer) nowUTC() time.Time {
	if s.Now != nil {
		return s.Now().UTC()
	}
	return time.Now().UTC()
}

func buildRunRecord(raw ghRunItem, dirName, logStatus, logErr string, logBytes int64, now time.Time) RunRecord {
	jobs := make([]JobRecord, 0, len(raw.Jobs))
	for _, j := range raw.Jobs {
		steps := make([]StepRecord, 0, len(j.Steps))
		for _, st := range j.Steps {
			steps = append(steps, StepRecord{
				Number:      st.Number,
				Name:        st.Name,
				Conclusion:  st.Conclusion,
				StartedAt:   st.StartedAt,
				CompletedAt: st.CompletedAt,
				DurationSec: calcDurationSec(st.StartedAt, st.CompletedAt),
			})
		}
		jobs = append(jobs, JobRecord{
			DatabaseID:  j.DatabaseID,
			Name:        j.Name,
			Status:      j.Status,
			Conclusion:  j.Conclusion,
			StartedAt:   j.StartedAt,
			CompletedAt: j.CompletedAt,
			DurationSec: calcDurationSec(j.StartedAt, j.CompletedAt),
			URL:         j.URL,
			Steps:       steps,
		})
	}
	return RunRecord{
		SchemaVersion: ArchiveSchemaVersion,
		DatabaseID:    raw.DatabaseID,
		DirName:       dirName,
		WorkflowName:  raw.WorkflowName,
		DisplayTitle:  raw.DisplayTitle,
		Event:         raw.Event,
		HeadBranch:    raw.HeadBranch,
		HeadSHA:       raw.HeadSHA,
		Status:        raw.Status,
		Conclusion:    raw.Conclusion,
		CreatedAt:     raw.CreatedAt,
		UpdatedAt:     raw.UpdatedAt,
		DurationSec:   calcDurationSec(raw.CreatedAt, raw.UpdatedAt),
		URL:           raw.URL,
		LogStatus:     logStatus,
		LogError:      logErr,
		LogBytes:      logBytes,
		ArchivedAt:    now.Format(time.RFC3339),
		Jobs:          jobs,
	}
}

func entryFromRecord(rec RunRecord) IndexEntry {
	return IndexEntry{
		DatabaseID:   rec.DatabaseID,
		DirName:      rec.DirName,
		WorkflowName: rec.WorkflowName,
		DisplayTitle: rec.DisplayTitle,
		Event:        rec.Event,
		HeadBranch:   rec.HeadBranch,
		HeadSHA:      rec.HeadSHA,
		Conclusion:   rec.Conclusion,
		CreatedAt:    rec.CreatedAt,
		DurationSec:  rec.DurationSec,
		LogStatus:    rec.LogStatus,
		LogBytes:     rec.LogBytes,
		URL:          rec.URL,
	}
}

func calcDurationSec(startStr, endStr string) int64 {
	start, err1 := time.Parse(time.RFC3339, startStr)
	end, err2 := time.Parse(time.RFC3339, endStr)
	if err1 != nil || err2 != nil || end.Before(start) {
		return 0
	}
	return int64(end.Sub(start).Seconds())
}

func fitsInGlobalWindow(existing map[int64]IndexEntry, cand ghRunItem, maxRuns int) bool {
	if len(existing) < maxRuns {
		return true
	}
	sorted := sortEntriesNewestFirst(existing)
	cutoff := sorted[maxRuns-1]
	if cand.CreatedAt != cutoff.CreatedAt {
		return cand.CreatedAt > cutoff.CreatedAt
	}
	return cand.DatabaseID > cutoff.DatabaseID
}

func sortEntriesNewestFirst(entries map[int64]IndexEntry) []IndexEntry {
	sorted := make([]IndexEntry, 0, len(entries))
	for _, e := range entries {
		sorted = append(sorted, e)
	}
	sort.Slice(sorted, func(i, j int) bool {
		if sorted[i].CreatedAt != sorted[j].CreatedAt {
			return sorted[i].CreatedAt > sorted[j].CreatedAt
		}
		return sorted[i].DatabaseID > sorted[j].DatabaseID
	})
	return sorted
}

func loadExistingEntriesWithFallback(archiveDir string) map[int64]IndexEntry {
	out := make(map[int64]IndexEntry)
	raw, err := os.ReadFile(filepath.Join(archiveDir, IndexFileName))
	if err == nil {
		var idx ArchiveIndex
		if uerr := json.Unmarshal(raw, &idx); uerr == nil {
			for _, entry := range idx.Runs {
				runDir, rerr := safeRunDirPath(archiveDir, entry.DirName)
				if rerr != nil {
					continue
				}
				if info, serr := os.Stat(runDir); serr == nil && info.IsDir() {
					out[entry.DatabaseID] = entry
				}
			}
			return out
		}
	}
	return recoverEntriesFromDisk(archiveDir)
}

func recoverEntriesFromDisk(archiveDir string) map[int64]IndexEntry {
	out := make(map[int64]IndexEntry)
	runsDir := filepath.Join(archiveDir, RunsDirName)
	dirEntries, err := os.ReadDir(runsDir)
	if err != nil {
		return out
	}
	for _, d := range dirEntries {
		if !d.IsDir() {
			continue
		}
		runDir, rerr := safeRunDirPath(archiveDir, d.Name())
		if rerr != nil {
			continue
		}
		metaBytes, merr := os.ReadFile(filepath.Join(runDir, MetaFileName))
		if merr != nil {
			continue
		}
		var rec RunRecord
		if uerr := json.Unmarshal(metaBytes, &rec); uerr != nil || rec.DatabaseID <= 0 {
			continue
		}
		rec.DirName = d.Name()
		out[rec.DatabaseID] = entryFromRecord(rec)
	}
	return out
}

func (s *Syncer) commitAndPrune(ctx context.Context, archiveDir string, updates map[int64]IndexEntry, maxRuns int) (ArchiveIndex, int, error) {
	var (
		idx    ArchiveIndex
		pruned int
	)
	err := withArchiveLock(ctx, archiveDir, s.nowUTC, func() error {
		merged := loadExistingEntriesWithFallback(archiveDir)
		var replacedDirs []string
		for id, fresh := range updates {
			if prev, exists := merged[id]; exists && prev.DirName != fresh.DirName {
				replacedDirs = append(replacedDirs, prev.DirName)
			}
			merged[id] = fresh
		}

		sorted := sortEntriesNewestFirst(merged)
		var dropDirs []string
		if len(sorted) > maxRuns {
			for _, drop := range sorted[maxRuns:] {
				dropDirs = append(dropDirs, drop.DirName)
			}
			sorted = sorted[:maxRuns]
		}

		keepDirs := make(map[string]bool, len(sorted))
		for _, k := range sorted {
			keepDirs[k.DirName] = true
		}

		nextIdx := ArchiveIndex{
			SchemaVersion: ArchiveSchemaVersion,
			MaxRuns:       maxRuns,
			ArchiveDir:    archiveDir,
			UpdatedAt:     s.nowUTC().Format(time.RFC3339),
			Stats:         computeStats(sorted),
			Runs:          sorted,
		}
		raw, merr := json.MarshalIndent(nextIdx, "", "  ")
		if merr != nil {
			return merr
		}
		raw = append(raw, '\n')
		if werr := toolutil.AtomicWriteFile(filepath.Join(archiveDir, IndexFileName), raw, 0o644); werr != nil {
			return fmt.Errorf("写入滚动索引失败: %w", werr)
		}

		// Only remove explicitly pruned or replaced directories (never delete unknown/in-flight sibling dirs).
		pruned = removeRunDirs(archiveDir, dropDirs, keepDirs)
		_ = removeRunDirs(archiveDir, replacedDirs, keepDirs)

		idx = nextIdx
		return nil
	})
	return idx, pruned, err
}

func removeRunDirs(archiveDir string, dirNames []string, keepDirs map[string]bool) int {
	removed := 0
	for _, dirName := range dirNames {
		if keepDirs[dirName] {
			continue
		}
		target, err := safeRunDirPath(archiveDir, dirName)
		if err != nil {
			continue
		}
		if rerr := toolutil.RemoveAllWithRetry(target); rerr == nil {
			removed++
		}
	}
	return removed
}

func computeStats(runs []IndexEntry) ArchiveStats {
	stats := ArchiveStats{
		TotalRuns:  len(runs),
		ByWorkflow: make(map[string]WorkflowStats),
	}
	durSum := make(map[string]int64)
	for _, r := range runs {
		wf := strings.TrimSpace(r.WorkflowName)
		if wf == "" {
			wf = "unknown"
		}
		ws := stats.ByWorkflow[wf]
		ws.Total++
		durSum[wf] += r.DurationSec
		switch strings.ToLower(strings.TrimSpace(r.Conclusion)) {
		case "success":
			stats.SuccessCount++
			ws.Success++
		case "failure", "timed_out", "action_required":
			stats.FailureCount++
			ws.Failure++
		case "cancelled", "skipped":
			stats.CancelledCount++
			ws.Cancelled++
		default:
			stats.OtherCount++
			ws.Other++
		}
		stats.ByWorkflow[wf] = ws
	}
	for wf, ws := range stats.ByWorkflow {
		if ws.Total > 0 {
			ws.AvgDuration = durSum[wf] / int64(ws.Total)
		}
		stats.ByWorkflow[wf] = ws
	}
	return stats
}
