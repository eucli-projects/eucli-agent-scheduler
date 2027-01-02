package cilogs

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"eucli-test-base-devtools/common/toolutil"
)

type fakeCall struct {
	name string
	args []string
}

type fakeRunner struct {
	mu          sync.Mutex
	lookPathErr error
	onCapture   func(dir, name string, args []string) (CommandResult, error)
	calls       []fakeCall
}

func (f *fakeRunner) Capture(_ context.Context, dir, name string, args ...string) (CommandResult, error) {
	f.mu.Lock()
	f.calls = append(f.calls, fakeCall{name: name, args: append([]string(nil), args...)})
	f.mu.Unlock()
	if f.onCapture != nil {
		return f.onCapture(dir, name, args)
	}
	return CommandResult{}, nil
}

func (f *fakeRunner) LookPath(_ string) (string, error) {
	if f.lookPathErr != nil {
		return "", f.lookPathErr
	}
	return "/usr/bin/gh", nil
}

func TestResolveArchiveDirLayouts(t *testing.T) {
	t.Run("regular-single-repo", func(t *testing.T) {
		tmp := t.TempDir()
		repo := filepath.Join(tmp, "my-app")
		gitDir := filepath.Join(repo, ".git")
		if err := os.MkdirAll(gitDir, 0o755); err != nil {
			t.Fatal(err)
		}
		fr := &fakeRunner{
			onCapture: func(_, name string, args []string) (CommandResult, error) {
				if name == "git" && strings.Contains(strings.Join(args, " "), "--git-common-dir") {
					return CommandResult{Stdout: gitDir + "\n"}, nil
				}
				return CommandResult{}, nil
			},
		}
		got, err := ResolveArchiveDir(context.Background(), fr, repo, "")
		if err != nil {
			t.Fatalf("ResolveArchiveDir error: %v", err)
		}
		want := filepath.Join(repo, LocalArchiveDirName)
		if !sameCleanPath(got, want) {
			t.Fatalf("got %q, want %q", got, want)
		}
	})

	t.Run("regular-repo-manual-worktree-resolves-to-main", func(t *testing.T) {
		tmp := t.TempDir()
		mainRepo := filepath.Join(tmp, "my-app")
		mainGit := filepath.Join(mainRepo, ".git")
		wt := filepath.Join(tmp, "my-app-wt")
		if err := os.MkdirAll(mainGit, 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.MkdirAll(wt, 0o755); err != nil {
			t.Fatal(err)
		}
		fr := &fakeRunner{
			onCapture: func(_, name string, args []string) (CommandResult, error) {
				if name == "git" && strings.Contains(strings.Join(args, " "), "--git-common-dir") {
					return CommandResult{Stdout: mainGit + "\n"}, nil
				}
				return CommandResult{}, nil
			},
		}
		got, err := ResolveArchiveDir(context.Background(), fr, wt, "")
		if err != nil {
			t.Fatalf("ResolveArchiveDir error: %v", err)
		}
		want := filepath.Join(mainRepo, LocalArchiveDirName)
		if !sameCleanPath(got, want) {
			t.Fatalf("expected worktree to resolve to main repo archive %q, got %q", want, got)
		}
	})

	t.Run("dev-space-main-and-worktree-share-outer-runtime", func(t *testing.T) {
		tmp := t.TempDir()
		ds := filepath.Join(tmp, "demo-dev-space")
		mainRepo := filepath.Join(ds, "demo")
		mainGit := filepath.Join(mainRepo, ".git")
		wt := filepath.Join(ds, "worktrees", "feat-x")
		if err := os.MkdirAll(mainGit, 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.MkdirAll(wt, 0o755); err != nil {
			t.Fatal(err)
		}
		fr := &fakeRunner{
			onCapture: func(_, name string, args []string) (CommandResult, error) {
				if name == "git" && strings.Contains(strings.Join(args, " "), "--git-common-dir") {
					return CommandResult{Stdout: mainGit + "\n"}, nil
				}
				return CommandResult{}, nil
			},
		}
		want := filepath.Join(ds, "runtime", "ci-logs")
		for _, target := range []string{mainRepo, wt} {
			got, err := ResolveArchiveDir(context.Background(), fr, target, "")
			if err != nil {
				t.Fatalf("ResolveArchiveDir(%q) error: %v", target, err)
			}
			if !sameCleanPath(got, want) {
				t.Fatalf("ResolveArchiveDir(%q) = %q, want %q", target, got, want)
			}
		}
	})

	t.Run("explicit-override", func(t *testing.T) {
		tmp := t.TempDir()
		custom := filepath.Join(tmp, "custom-logs")
		got, err := ResolveArchiveDir(context.Background(), &fakeRunner{}, tmp, custom)
		if err != nil {
			t.Fatalf("ResolveArchiveDir error: %v", err)
		}
		if !sameCleanPath(got, custom) {
			t.Fatalf("got %q, want %q", got, custom)
		}
	})
}

func TestSyncIncrementalSkipsInProgressAndWritesSelfGitignore(t *testing.T) {
	tmp := t.TempDir()
	repo := filepath.Join(tmp, "repo")
	if err := os.MkdirAll(filepath.Join(repo, ".git"), 0o755); err != nil {
		t.Fatal(err)
	}

	logCalls := 0
	fr := &fakeRunner{
		onCapture: func(_, name string, args []string) (CommandResult, error) {
			joined := strings.Join(args, " ")
			if name == "git" && strings.Contains(joined, "--git-common-dir") {
				return CommandResult{Stdout: filepath.Join(repo, ".git") + "\n"}, nil
			}
			if name == "gh" && len(args) >= 2 && args[0] == "run" && args[1] == "list" {
				payload, _ := json.Marshal([]ghRunItem{
					{DatabaseID: 103, WorkflowName: "CI", Status: "in_progress", CreatedAt: "2027-01-02T10:00:00Z"},
					{DatabaseID: 102, WorkflowName: "Release", Event: "push", HeadBranch: "main", HeadSHA: "bbb", Status: "completed", Conclusion: "failure", CreatedAt: "2027-01-02T09:00:00Z", UpdatedAt: "2027-01-02T09:01:30Z", URL: "https://example.invalid/102"},
					{DatabaseID: 101, WorkflowName: "CI", Event: "pull_request", HeadBranch: "feat/a", HeadSHA: "aaa", Status: "completed", Conclusion: "success", CreatedAt: "2027-01-02T08:00:00Z", UpdatedAt: "2027-01-02T08:00:45Z", URL: "https://example.invalid/101"},
				})
				return CommandResult{Stdout: string(payload)}, nil
			}
			if name == "gh" && len(args) >= 3 && args[0] == "run" && args[1] == "view" {
				id := args[2]
				if strings.Contains(joined, "--log") {
					logCalls++
					return CommandResult{Stdout: fmt.Sprintf("full raw log for run %s\nline 2\n", id)}, nil
				}
				return CommandResult{Stdout: sampleRunViewJSON(id)}, nil
			}
			return CommandResult{}, nil
		},
	}

	syncer := &Syncer{
		Root:   repo,
		Runner: fr,
		Now:    func() time.Time { return time.Date(2027, 1, 2, 12, 0, 0, 0, time.UTC) },
	}
	res1, err := syncer.Sync(context.Background(), SyncOptions{MaxRuns: 100})
	if err != nil {
		t.Fatalf("first sync failed: %v", err)
	}
	if res1.FetchedCount != 2 || res1.SkippedCount != 0 || res1.TotalRetained != 2 {
		t.Fatalf("unexpected first sync result: %+v", res1)
	}
	if logCalls != 2 {
		t.Fatalf("expected 2 log fetches, got %d", logCalls)
	}

	// Self-contained .gitignore must exist inside archive dir.
	giRaw, err := os.ReadFile(filepath.Join(res1.ArchiveDir, ".gitignore"))
	if err != nil || !strings.Contains(string(giRaw), "*") {
		t.Fatalf("expected self-contained .gitignore with '*', err=%v content=%q", err, string(giRaw))
	}

	// Verify index.json contents and aggregate stats.
	idxRaw, err := os.ReadFile(filepath.Join(res1.ArchiveDir, IndexFileName))
	if err != nil {
		t.Fatalf("read index.json: %v", err)
	}
	var idx ArchiveIndex
	if err := json.Unmarshal(idxRaw, &idx); err != nil {
		t.Fatalf("parse index.json: %v", err)
	}
	if idx.Stats.TotalRuns != 2 || idx.Stats.SuccessCount != 1 || idx.Stats.FailureCount != 1 {
		t.Fatalf("unexpected index stats: %+v", idx.Stats)
	}
	if len(idx.Runs) != 2 || idx.Runs[0].DatabaseID != 102 || idx.Runs[1].DatabaseID != 101 {
		t.Fatalf("expected newest-first order [102, 101], got %+v", idx.Runs)
	}
	// Verify meta.json + full.log exist on disk for newest run.
	runDir := filepath.Join(res1.ArchiveDir, RunsDirName, idx.Runs[0].DirName)
	logBytes, err := os.ReadFile(filepath.Join(runDir, LogFileName))
	if err != nil || !strings.Contains(string(logBytes), "full raw log for run 102") {
		t.Fatalf("expected full.log for run 102, err=%v got=%q", err, string(logBytes))
	}

	// Second sync must skip both already archived runs (0 extra log fetches).
	res2, err := syncer.Sync(context.Background(), SyncOptions{MaxRuns: 100})
	if err != nil {
		t.Fatalf("second sync failed: %v", err)
	}
	if res2.FetchedCount != 0 || res2.SkippedCount != 2 || res2.TotalRetained != 2 {
		t.Fatalf("expected incremental skip on second sync, got %+v", res2)
	}
	if logCalls != 2 {
		t.Fatalf("expected zero additional log fetches on second sync, got total %d", logCalls)
	}
}

func TestSyncRollingWindowPrunesOldestRuns(t *testing.T) {
	tmp := t.TempDir()
	archiveOut := filepath.Join(tmp, "out")
	currentList := []ghRunItem{
		{DatabaseID: 203, WorkflowName: "CI", Status: "completed", Conclusion: "success", CreatedAt: "2027-01-01T03:00:00Z", UpdatedAt: "2027-01-01T03:01:00Z"},
		{DatabaseID: 202, WorkflowName: "CI", Status: "completed", Conclusion: "success", CreatedAt: "2027-01-01T02:00:00Z", UpdatedAt: "2027-01-01T02:01:00Z"},
		{DatabaseID: 201, WorkflowName: "CI", Status: "completed", Conclusion: "success", CreatedAt: "2027-01-01T01:00:00Z", UpdatedAt: "2027-01-01T01:01:00Z"},
	}
	fr := &fakeRunner{
		onCapture: func(_, name string, args []string) (CommandResult, error) {
			joined := strings.Join(args, " ")
			if name == "gh" && len(args) >= 2 && args[1] == "list" {
				b, _ := json.Marshal(currentList)
				return CommandResult{Stdout: string(b)}, nil
			}
			if name == "gh" && len(args) >= 3 && args[1] == "view" {
				if strings.Contains(joined, "--log") {
					return CommandResult{Stdout: "log-" + args[2] + "\n"}, nil
				}
				return CommandResult{Stdout: sampleRunViewJSON(args[2])}, nil
			}
			return CommandResult{}, nil
		},
	}

	s := &Syncer{Root: tmp, Runner: fr, Now: time.Now}
	if _, err := s.Sync(context.Background(), SyncOptions{MaxRuns: 3, OutDir: archiveOut}); err != nil {
		t.Fatalf("wave 1 sync failed: %v", err)
	}

	// Wave 2 introduces runs 205 and 204 -> window of 3 must retain [205, 204, 203] and prune [202, 201].
	currentList = []ghRunItem{
		{DatabaseID: 205, WorkflowName: "Release", Status: "completed", Conclusion: "success", CreatedAt: "2027-01-01T05:00:00Z", UpdatedAt: "2027-01-01T05:01:00Z"},
		{DatabaseID: 204, WorkflowName: "CI", Status: "completed", Conclusion: "failure", CreatedAt: "2027-01-01T04:00:00Z", UpdatedAt: "2027-01-01T04:01:00Z"},
		{DatabaseID: 203, WorkflowName: "CI", Status: "completed", Conclusion: "success", CreatedAt: "2027-01-01T03:00:00Z", UpdatedAt: "2027-01-01T03:01:00Z"},
	}
	res, err := s.Sync(context.Background(), SyncOptions{MaxRuns: 3, OutDir: archiveOut})
	if err != nil {
		t.Fatalf("wave 2 sync failed: %v", err)
	}
	if res.FetchedCount != 2 || res.PrunedCount != 2 || res.TotalRetained != 3 {
		t.Fatalf("unexpected pruning result: %+v", res)
	}

	entries, err := os.ReadDir(filepath.Join(archiveOut, RunsDirName))
	if err != nil {
		t.Fatal(err)
	}
	if len(entries) != 3 {
		t.Fatalf("expected strictly 3 run directories on disk after prune, got %d", len(entries))
	}
	for _, e := range entries {
		if strings.Contains(e.Name(), "-201-") || strings.Contains(e.Name(), "-202-") {
			t.Fatalf("oldest run %q should have been pruned", e.Name())
		}
	}
}

func TestArchiveSingleRunMergesAndPrunes(t *testing.T) {
	tmp := t.TempDir()
	archiveOut := filepath.Join(tmp, "out")
	fr := &fakeRunner{
		onCapture: func(_, name string, args []string) (CommandResult, error) {
			if name == "gh" && len(args) >= 3 && args[1] == "view" {
				if strings.Contains(strings.Join(args, " "), "--log") {
					return CommandResult{Stdout: "single-run-log-" + args[2] + "\n"}, nil
				}
				return CommandResult{Stdout: sampleRunViewJSON(args[2])}, nil
			}
			return CommandResult{}, nil
		},
	}
	s := &Syncer{Root: tmp, Runner: fr, Now: time.Now}
	for _, id := range []int64{301, 302, 303} {
		if _, err := s.ArchiveRun(context.Background(), id, 2, archiveOut); err != nil {
			t.Fatalf("ArchiveRun(%d) failed: %v", id, err)
		}
	}
	entries, err := os.ReadDir(filepath.Join(archiveOut, RunsDirName))
	if err != nil {
		t.Fatal(err)
	}
	if len(entries) != 2 {
		t.Fatalf("expected 2 retained runs after maxRuns=2, got %d", len(entries))
	}
}

func TestValidationAndExpiredLogGracefulHandling(t *testing.T) {
	tmp := t.TempDir()
	s := &Syncer{Root: tmp, Runner: &fakeRunner{}, Now: time.Now}
	if _, err := s.Sync(context.Background(), SyncOptions{MaxRuns: -5, OutDir: filepath.Join(tmp, "o")}); err == nil {
		t.Fatal("expected error for negative MaxRuns")
	}

	// Missing gh CLI must fail fast.
	sNoGH := &Syncer{Root: tmp, Runner: &fakeRunner{lookPathErr: errors.New("not found")}, Now: time.Now}
	if _, err := sNoGH.Sync(context.Background(), SyncOptions{MaxRuns: 5, OutDir: filepath.Join(tmp, "o")}); err == nil {
		t.Fatal("expected error when gh is missing")
	}

	// HTTP 410 expired log records logStatus="unavailable" instead of aborting entire sync.
	outDir := filepath.Join(tmp, "expired-out")
	frExpired := &fakeRunner{
		onCapture: func(_, name string, args []string) (CommandResult, error) {
			joined := strings.Join(args, " ")
			if name == "gh" && len(args) >= 2 && args[1] == "list" {
				b, _ := json.Marshal([]ghRunItem{
					{DatabaseID: 401, WorkflowName: "CI", Status: "completed", Conclusion: "success", CreatedAt: "2026-01-01T00:00:00Z", UpdatedAt: "2026-01-01T00:01:00Z"},
				})
				return CommandResult{Stdout: string(b)}, nil
			}
			if name == "gh" && len(args) >= 3 && args[1] == "view" {
				if strings.Contains(joined, "--log") {
					return CommandResult{ExitCode: 1, Stderr: "HTTP 410: log expired"}, nil
				}
				return CommandResult{Stdout: sampleRunViewJSON("401")}, nil
			}
			return CommandResult{}, nil
		},
	}
	sExp := &Syncer{Root: tmp, Runner: frExpired, Now: time.Now}
	res, err := sExp.Sync(context.Background(), SyncOptions{MaxRuns: 10, OutDir: outDir})
	if err != nil {
		t.Fatalf("expected expired log to archive metadata cleanly, got err: %v", err)
	}
	if res.FetchedCount != 1 {
		t.Fatalf("expected 1 archived run, got %+v", res)
	}
	idxRaw, _ := os.ReadFile(filepath.Join(outDir, IndexFileName))
	if !strings.Contains(string(idxRaw), `"unavailable"`) {
		t.Fatalf("expected unavailable logStatus in index.json, got:\n%s", string(idxRaw))
	}
}

func TestSyncCapsFetchAtMaxRunsDespiteBuffer(t *testing.T) {
	tmp := t.TempDir()
	outDir := filepath.Join(tmp, "capped")
	logCalls := 0
	fr := &fakeRunner{
		onCapture: func(_, name string, args []string) (CommandResult, error) {
			joined := strings.Join(args, " ")
			if name == "gh" && len(args) >= 2 && args[1] == "list" {
				// Return 6 completed + 1 in-progress while MaxRuns=3 (simulating +10 buffer).
				b, _ := json.Marshal([]ghRunItem{
					{DatabaseID: 507, WorkflowName: "CI", Status: "in_progress", CreatedAt: "2027-01-01T07:00:00Z"},
					{DatabaseID: 506, WorkflowName: "CI", Status: "completed", Conclusion: "success", CreatedAt: "2027-01-01T06:00:00Z"},
					{DatabaseID: 505, WorkflowName: "CI", Status: "completed", Conclusion: "success", CreatedAt: "2027-01-01T05:00:00Z"},
					{DatabaseID: 504, WorkflowName: "CI", Status: "completed", Conclusion: "success", CreatedAt: "2027-01-01T04:00:00Z"},
					{DatabaseID: 503, WorkflowName: "CI", Status: "completed", Conclusion: "success", CreatedAt: "2027-01-01T03:00:00Z"},
					{DatabaseID: 502, WorkflowName: "CI", Status: "completed", Conclusion: "success", CreatedAt: "2027-01-01T02:00:00Z"},
					{DatabaseID: 501, WorkflowName: "CI", Status: "completed", Conclusion: "success", CreatedAt: "2027-01-01T01:00:00Z"},
				})
				return CommandResult{Stdout: string(b)}, nil
			}
			if name == "gh" && len(args) >= 3 && args[1] == "view" {
				if strings.Contains(joined, "--log") {
					logCalls++
					return CommandResult{Stdout: "log-" + args[2] + "\n"}, nil
				}
				return CommandResult{Stdout: sampleRunViewJSON(args[2])}, nil
			}
			return CommandResult{}, nil
		},
	}

	s := &Syncer{Root: tmp, Runner: fr, Now: time.Now}
	res1, err := s.Sync(context.Background(), SyncOptions{MaxRuns: 3, OutDir: outDir})
	if err != nil {
		t.Fatalf("pass 1 failed: %v", err)
	}
	if res1.FetchedCount != 3 || res1.PrunedCount != 0 || logCalls != 3 {
		t.Fatalf("expected strictly 3 fetches on pass 1, got res=%+v logCalls=%d", res1, logCalls)
	}

	// Pass 2 must fetch 0 runs (must NOT re-fetch 503/502/501 only to re-prune them).
	res2, err := s.Sync(context.Background(), SyncOptions{MaxRuns: 3, OutDir: outDir})
	if err != nil {
		t.Fatalf("pass 2 failed: %v", err)
	}
	if res2.FetchedCount != 0 || res2.SkippedCount != 3 || res2.PrunedCount != 0 || logCalls != 3 {
		t.Fatalf("expected 0 fetches on pass 2, got res=%+v logCalls=%d", res2, logCalls)
	}
}

func TestSafeRunDirPathRejectsWindowsTrailingSpaceAndTraversal(t *testing.T) {
	base := t.TempDir()
	badNames := []string{
		"",
		" ",
		".",
		"..",
		".. ",
		". ",
		"...",
		"run-1 ",
		"run-1.",
		"a/b",
		`a\b`,
		"C:",
		"foo:ads",
		" leading",
	}
	for _, bad := range badNames {
		if p, err := safeRunDirPath(base, bad); err == nil {
			t.Fatalf("expected safeRunDirPath(%q) to fail, got %q", bad, p)
		}
	}
	if _, err := safeRunDirPath(base, "20270102-120000-ci-101-success"); err != nil {
		t.Fatalf("expected valid run dir name to pass, got %v", err)
	}
}

func TestCorruptIndexRecoversIntactRunsAndPreservesUnknownSiblingDir(t *testing.T) {
	tmp := t.TempDir()
	outDir := filepath.Join(tmp, "recover")
	fr := &fakeRunner{
		onCapture: func(_, name string, args []string) (CommandResult, error) {
			if name == "gh" && len(args) >= 3 && args[1] == "view" {
				if strings.Contains(strings.Join(args, " "), "--log") {
					return CommandResult{Stdout: "log-" + args[2] + "\n"}, nil
				}
				return CommandResult{Stdout: sampleRunViewJSON(args[2])}, nil
			}
			return CommandResult{}, nil
		},
	}
	s := &Syncer{Root: tmp, Runner: fr, Now: time.Now}
	if _, err := s.ArchiveRun(context.Background(), 301, 10, outDir); err != nil {
		t.Fatal(err)
	}
	if _, err := s.ArchiveRun(context.Background(), 302, 10, outDir); err != nil {
		t.Fatal(err)
	}

	// Simulate an in-flight sibling directory written concurrently by another worktree,
	// AND corrupt index.json completely.
	inflightDir := filepath.Join(outDir, RunsDirName, "20270102-999999-inflight-999-pending")
	if err := os.MkdirAll(inflightDir, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(inflightDir, LogFileName), []byte("in-flight"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(outDir, IndexFileName), []byte("{corrupt json"), 0o644); err != nil {
		t.Fatal(err)
	}

	// Archiving run 303 must recover runs 301 & 302 from meta.json AND NOT delete inflightDir.
	res, err := s.ArchiveRun(context.Background(), 303, 10, outDir)
	if err != nil {
		t.Fatalf("ArchiveRun after corrupt index failed: %v", err)
	}
	if res.TotalRetained != 3 {
		t.Fatalf("expected all 3 runs retained via meta.json recovery, got %+v", res)
	}
	if _, err := os.Stat(inflightDir); err != nil {
		t.Fatalf("in-flight sibling directory should NOT be deleted: %v", err)
	}
}

func TestWorkflowFilterSkipsRunsOlderThanGlobalWindow(t *testing.T) {
	tmp := t.TempDir()
	outDir := filepath.Join(tmp, "wf-filter")
	viewCalls := 0
	fr := &fakeRunner{
		onCapture: func(_, name string, args []string) (CommandResult, error) {
			joined := strings.Join(args, " ")
			if name == "gh" && len(args) >= 2 && args[1] == "list" {
				if strings.Contains(joined, "--workflow release.yml") {
					// Release run 201 is older than global top-2 [205, 204].
					b, _ := json.Marshal([]ghRunItem{
						{DatabaseID: 201, WorkflowName: "Release", Status: "completed", Conclusion: "success", CreatedAt: "2027-01-01T01:00:00Z"},
					})
					return CommandResult{Stdout: string(b)}, nil
				}
				b, _ := json.Marshal([]ghRunItem{
					{DatabaseID: 205, WorkflowName: "CI", Status: "completed", Conclusion: "success", CreatedAt: "2027-01-01T05:00:00Z"},
					{DatabaseID: 204, WorkflowName: "CI", Status: "completed", Conclusion: "success", CreatedAt: "2027-01-01T04:00:00Z"},
				})
				return CommandResult{Stdout: string(b)}, nil
			}
			if name == "gh" && len(args) >= 3 && args[1] == "view" {
				viewCalls++
				if strings.Contains(joined, "--log") {
					return CommandResult{Stdout: "log-" + args[2] + "\n"}, nil
				}
				return CommandResult{Stdout: sampleRunViewJSON(args[2])}, nil
			}
			return CommandResult{}, nil
		},
	}

	s := &Syncer{Root: tmp, Runner: fr, Now: time.Now}
	if _, err := s.Sync(context.Background(), SyncOptions{MaxRuns: 2, OutDir: outDir}); err != nil {
		t.Fatal(err)
	}
	beforeCalls := viewCalls
	res, err := s.Sync(context.Background(), SyncOptions{MaxRuns: 2, Workflow: "release.yml", OutDir: outDir})
	if err != nil {
		t.Fatalf("filtered sync failed: %v", err)
	}
	if res.FetchedCount != 0 || res.PrunedCount != 0 || viewCalls != beforeCalls {
		t.Fatalf("expected stale workflow run outside global window to be skipped without fetch/prune thrash, got res=%+v deltaCalls=%d", res, viewCalls-beforeCalls)
	}
}

func TestAuthErrorsNotMaskedAndIncompleteRunRejected(t *testing.T) {
	authErrors := []string{
		"HTTP 401: token expired",
		"SAML SSO session expired",
		"x509: certificate has expired or is not yet valid",
		"HTTP 403: forbidden",
		"HTTP 502: bad gateway",
	}
	for _, msg := range authErrors {
		if isLogUnavailableError(msg) {
			t.Fatalf("isLogUnavailableError must NOT mask auth/TLS/server error: %q", msg)
		}
	}
	if !isLogUnavailableError("HTTP 410: log expired") {
		t.Fatal("expected HTTP 410 log expired to be recognized as unavailable")
	}

	// ArchiveRun must reject an in_progress run instead of caching an incomplete stub.
	tmp := t.TempDir()
	fr := &fakeRunner{
		onCapture: func(_, name string, args []string) (CommandResult, error) {
			if name == "gh" && len(args) >= 3 && args[1] == "view" {
				return CommandResult{Stdout: `{"databaseId":888,"workflowName":"CI","status":"in_progress","conclusion":"","createdAt":"2027-01-02T10:00:00Z"}`}, nil
			}
			return CommandResult{}, nil
		},
	}
	s := &Syncer{Root: tmp, Runner: fr, Now: time.Now}
	if _, err := s.ArchiveRun(context.Background(), 888, 10, filepath.Join(tmp, "out")); err == nil {
		t.Fatal("expected ArchiveRun to reject non-completed run")
	}
}

func TestSyncCheckpointsFetchedRunsOnMidBatchFailure(t *testing.T) {
	tmp := t.TempDir()
	outDir := filepath.Join(tmp, "partial")
	fr := &fakeRunner{
		onCapture: func(_, name string, args []string) (CommandResult, error) {
			joined := strings.Join(args, " ")
			if name == "gh" && len(args) >= 2 && args[1] == "list" {
				b, _ := json.Marshal([]ghRunItem{
					{DatabaseID: 202, WorkflowName: "CI", Status: "completed", Conclusion: "success", CreatedAt: "2027-01-01T02:00:00Z"},
					{DatabaseID: 201, WorkflowName: "CI", Status: "completed", Conclusion: "success", CreatedAt: "2027-01-01T01:00:00Z"},
				})
				return CommandResult{Stdout: string(b)}, nil
			}
			if name == "gh" && len(args) >= 3 && args[1] == "view" {
				if args[2] == "201" {
					return CommandResult{ExitCode: 1, Stderr: "HTTP 502: bad gateway"}, nil
				}
				if strings.Contains(joined, "--log") {
					return CommandResult{Stdout: "log-202\n"}, nil
				}
				return CommandResult{Stdout: sampleRunViewJSON("202")}, nil
			}
			return CommandResult{}, nil
		},
	}

	s := &Syncer{Root: tmp, Runner: fr, Now: time.Now}
	if _, err := s.Sync(context.Background(), SyncOptions{MaxRuns: 10, OutDir: outDir}); err == nil {
		t.Fatal("expected mid-batch error on run 201")
	}
	idxRaw, err := os.ReadFile(filepath.Join(outDir, IndexFileName))
	if err != nil {
		t.Fatalf("expected index.json checkpointed after run 202 succeeded, got err: %v", err)
	}
	if !strings.Contains(string(idxRaw), `"databaseId": 202`) {
		t.Fatalf("expected run 202 recorded in checkpointed index.json, got:\n%s", string(idxRaw))
	}
}

func TestConcurrentArchiveRunSerializesWithoutDataLoss(t *testing.T) {
	tmp := t.TempDir()
	outDir := filepath.Join(tmp, "concurrent")
	fr := &fakeRunner{
		onCapture: func(_, name string, args []string) (CommandResult, error) {
			if name == "gh" && len(args) >= 3 && args[1] == "view" {
				if strings.Contains(strings.Join(args, " "), "--log") {
					return CommandResult{Stdout: "concurrent-log-" + args[2] + "\n"}, nil
				}
				return CommandResult{Stdout: sampleRunViewJSON(args[2])}, nil
			}
			return CommandResult{}, nil
		},
	}

	var wg sync.WaitGroup
	errCh := make(chan error, 4)
	for _, id := range []int64{201, 202, 203, 204} {
		wg.Add(1)
		go func(runID int64) {
			defer wg.Done()
			s := &Syncer{Root: tmp, Runner: fr, Now: time.Now}
			if _, err := s.ArchiveRun(context.Background(), runID, 10, outDir); err != nil {
				errCh <- err
			}
		}(id)
	}
	wg.Wait()
	close(errCh)
	for err := range errCh {
		t.Fatalf("concurrent ArchiveRun failed: %v", err)
	}

	idxRaw, err := os.ReadFile(filepath.Join(outDir, IndexFileName))
	if err != nil {
		t.Fatal(err)
	}
	var idx ArchiveIndex
	if err := json.Unmarshal(idxRaw, &idx); err != nil {
		t.Fatal(err)
	}
	if len(idx.Runs) != 4 {
		t.Fatalf("expected all 4 concurrent runs preserved, got %d (%+v)", len(idx.Runs), idx.Runs)
	}
}

func TestWithArchiveLockHighContentionCancelAndTimeout(t *testing.T) {
	dir := t.TempDir()

	// High-contention rapid lock/unlock cycles must never fail with Windows
	// delete-pending Access Denied errors and must enforce strict mutual exclusion.
	const workers = 6
	const rounds = 8
	var active atomic.Int32
	var total atomic.Int32
	errCh := make(chan error, workers*rounds)
	var wg sync.WaitGroup
	for w := 0; w < workers; w++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			for r := 0; r < rounds; r++ {
				err := withArchiveLock(context.Background(), dir, time.Now, func() error {
					if n := active.Add(1); n != 1 {
						return fmt.Errorf("lock mutual exclusion violated: %d concurrent holders", n)
					}
					total.Add(1)
					active.Add(-1)
					return nil
				})
				if err != nil {
					errCh <- err
					return
				}
			}
		}()
	}
	wg.Wait()
	close(errCh)
	for err := range errCh {
		t.Fatalf("high-contention withArchiveLock failed: %v", err)
	}
	if got := total.Load(); got != workers*rounds {
		t.Fatalf("expected %d serialized executions, got %d", workers*rounds, got)
	}

	// Verify context cancellation and deterministic acquire timeout while lock is held.
	held := make(chan struct{})
	release := make(chan struct{})
	done := make(chan error, 1)
	go func() {
		done <- withArchiveLock(context.Background(), dir, time.Now, func() error {
			close(held)
			<-release
			return nil
		})
	}()
	<-held

	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	if err := withArchiveLock(ctx, dir, time.Now, func() error { return nil }); !errors.Is(err, context.Canceled) {
		close(release)
		t.Fatalf("expected context.Canceled while lock is held, got: %v", err)
	}

	base := time.Date(2027, 1, 2, 12, 0, 0, 0, time.UTC)
	var ticks atomic.Int32
	stepClock := func() time.Time {
		if ticks.Add(1) == 1 {
			return base
		}
		return base.Add(lockAcquireBudget + time.Second)
	}
	if err := withArchiveLock(context.Background(), dir, stepClock, func() error { return nil }); err == nil || !strings.Contains(err.Error(), "超时") {
		close(release)
		t.Fatalf("expected timeout error while lock is held, got: %v", err)
	}

	close(release)
	if err := <-done; err != nil {
		t.Fatalf("lock holder failed: %v", err)
	}
}

func sampleRunViewJSON(id string) string {
	created := "2027-01-02T08:00:00Z"
	updated := "2027-01-02T08:01:00Z"
	wf := "CI"
	concl := "success"
	switch id {
	case "102":
		wf = "Release"
		concl = "failure"
		created = "2027-01-02T09:00:00Z"
		updated = "2027-01-02T09:01:30Z"
	case "201":
		created = "2027-01-01T01:00:00Z"
		updated = "2027-01-01T01:01:00Z"
	case "202":
		created = "2027-01-01T02:00:00Z"
		updated = "2027-01-01T02:01:00Z"
	case "203":
		created = "2027-01-01T03:00:00Z"
		updated = "2027-01-01T03:01:00Z"
	case "204":
		concl = "failure"
		created = "2027-01-01T04:00:00Z"
		updated = "2027-01-01T04:01:00Z"
	case "205":
		wf = "Release"
		created = "2027-01-01T05:00:00Z"
		updated = "2027-01-01T05:01:00Z"
	case "301":
		created = "2027-01-02T01:00:00Z"
		updated = "2027-01-02T01:01:00Z"
	case "302":
		created = "2027-01-02T02:00:00Z"
		updated = "2027-01-02T02:01:00Z"
	case "303":
		created = "2027-01-02T03:00:00Z"
		updated = "2027-01-02T03:01:00Z"
	}
	return fmt.Sprintf(`{
  "databaseId": %s,
  "workflowName": %q,
  "displayTitle": "Run %s",
  "event": "push",
  "headBranch": "main",
  "headSha": "sha-%s",
  "status": "completed",
  "conclusion": %q,
  "createdAt": %q,
  "updatedAt": %q,
  "url": "https://example.invalid/runs/%s",
  "jobs": [
    {
      "databaseId": 9001,
      "name": "verify",
      "status": "completed",
      "conclusion": %q,
      "startedAt": %q,
      "completedAt": %q,
      "url": "https://example.invalid/runs/%s/job/9001",
      "steps": [
        {"number": 1, "name": "Checkout", "conclusion": "success", "startedAt": %q, "completedAt": %q}
      ]
    }
  ]
}`, id, wf, id, id, concl, created, updated, id, concl, created, updated, id, created, updated)
}

func sameCleanPath(a, b string) bool {
	ca, err := toolutil.CanonicalPath(a)
	if err != nil {
		ca = filepath.Clean(a)
	}
	cb, err := toolutil.CanonicalPath(b)
	if err != nil {
		cb = filepath.Clean(b)
	}
	return strings.EqualFold(ca, cb)
}
