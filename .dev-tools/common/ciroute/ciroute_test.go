package ciroute

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"io"
	"strings"
	"testing"
	"time"
)

type fakeCall struct {
	name string
	args []string
}

type fakeRunner struct {
	lookPathErr error
	onCapture   func(name string, args []string) (CommandResult, error)
	onStream    func(name string, args []string, stdout, stderr io.Writer) (int, error)
	calls       []fakeCall
}

func (f *fakeRunner) Capture(_ context.Context, _ string, name string, args ...string) (CommandResult, error) {
	f.calls = append(f.calls, fakeCall{name: name, args: append([]string(nil), args...)})
	if f.onCapture != nil {
		return f.onCapture(name, args)
	}
	return CommandResult{}, nil
}

func (f *fakeRunner) Stream(_ context.Context, _ string, stdout, stderr io.Writer, name string, args ...string) (int, error) {
	f.calls = append(f.calls, fakeCall{name: name, args: append([]string(nil), args...)})
	if f.onStream != nil {
		return f.onStream(name, args, stdout, stderr)
	}
	return 0, nil
}

func (f *fakeRunner) LookPath(_ string) (string, error) {
	if f.lookPathErr != nil {
		return "", f.lookPathErr
	}
	return "/usr/bin/gh", nil
}

func TestRecursionGuardBlocksInsideCI(t *testing.T) {
	var out, errBuf bytes.Buffer
	r := &Router{
		Root:   ".",
		Stdout: &out,
		Stderr: &errBuf,
		Runner: &fakeRunner{},
		Getenv: func(k string) string {
			if k == "GITHUB_ACTIONS" {
				return "true"
			}
			return ""
		},
		Wait: func(context.Context, time.Duration) error { return nil },
		Now:  time.Now,
	}
	code := r.Run(context.Background(), Options{Action: "verify-all", LocalAction: "verify-all-local"})
	if code != ExitBlocked {
		t.Fatalf("expected exit %d inside GITHUB_ACTIONS, got %d", ExitBlocked, code)
	}
	if !strings.Contains(errBuf.String(), "verify-all-local") {
		t.Fatalf("expected local fallback hint in stderr, got %q", errBuf.String())
	}
}

func TestPreflightBlocksDirtyTreeAndUnpushedBranch(t *testing.T) {
	fr := &fakeRunner{
		onCapture: func(name string, args []string) (CommandResult, error) {
			if name == "git" && len(args) > 0 && args[1] == "status" {
				return CommandResult{Stdout: " M README.md\n"}, nil
			}
			return CommandResult{}, nil
		},
	}
	var out, errBuf bytes.Buffer
	r := &Router{Root: ".", Stdout: &out, Stderr: &errBuf, Runner: fr, Getenv: func(string) string { return "" }, Wait: func(context.Context, time.Duration) error { return nil }, Now: time.Now}
	if code := r.Run(context.Background(), Options{Action: "verify-all", LocalAction: "verify-all-local"}); code != ExitBlocked {
		t.Fatalf("expected dirty tree to return ExitBlocked (%d), got %d", ExitBlocked, code)
	}

	// Clean tree but unpushed branch -> ExitBlocked with git push -u hint.
	fr2 := &fakeRunner{
		onCapture: func(name string, args []string) (CommandResult, error) {
			joined := strings.Join(args, " ")
			switch {
			case strings.Contains(joined, "status"):
				return CommandResult{Stdout: ""}, nil
			case strings.Contains(joined, "symbolic-ref"):
				return CommandResult{Stdout: "feat/demo\n"}, nil
			case strings.Contains(joined, "rev-parse HEAD"):
				return CommandResult{Stdout: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n"}, nil
			case strings.Contains(joined, "ls-remote"):
				return CommandResult{Stdout: ""}, nil
			}
			return CommandResult{}, nil
		},
	}
	errBuf.Reset()
	r.Runner = fr2
	if code := r.Run(context.Background(), Options{Action: "verify-all", LocalAction: "verify-all-local"}); code != ExitBlocked {
		t.Fatalf("expected unpushed branch to return ExitBlocked, got %d", code)
	}
	if !strings.Contains(errBuf.String(), "git push -u origin feat/demo") {
		t.Fatalf("expected push hint, got %q", errBuf.String())
	}
}

func TestRerunExcludesAllPreviousRunIDsAndWatchesNewRun(t *testing.T) {
	const sha = "1111111111111111111111111111111111111111"
	listCalls := 0
	var watchedArgs []string
	fr := &fakeRunner{
		onCapture: func(name string, args []string) (CommandResult, error) {
			joined := strings.Join(args, " ")
			if name == "git" {
				switch {
				case strings.Contains(joined, "status"):
					return CommandResult{}, nil
				case strings.Contains(joined, "symbolic-ref"):
					return CommandResult{Stdout: "feat/test\n"}, nil
				case strings.Contains(joined, "rev-parse HEAD"):
					return CommandResult{Stdout: sha + "\n"}, nil
				case strings.Contains(joined, "ls-remote"):
					return CommandResult{Stdout: sha + "\trefs/heads/feat/test\n"}, nil
				}
			}
			if name == "gh" && strings.HasPrefix(joined, "run list") {
				listCalls++
				runs := []WorkflowRun{
					{DatabaseID: 101, HeadSHA: sha, Status: "completed", Conclusion: "failure"},
					{DatabaseID: 102, HeadSHA: sha, Status: "completed", Conclusion: "success"},
				}
				if listCalls >= 2 {
					runs = append([]WorkflowRun{{DatabaseID: 103, HeadSHA: sha, Status: "in_progress"}}, runs...)
				}
				raw, _ := json.Marshal(runs)
				return CommandResult{Stdout: string(raw)}, nil
			}
			if name == "gh" && strings.HasPrefix(joined, "workflow run") {
				return CommandResult{}, nil
			}
			return CommandResult{}, errors.New("unexpected command: " + name + " " + joined)
		},
		onStream: func(name string, args []string, _ io.Writer, _ io.Writer) (int, error) {
			if name == "gh" && len(args) > 1 && args[0] == "run" && args[1] == "watch" {
				watchedArgs = args
				return 0, nil
			}
			return 0, nil
		},
	}

	var out, errBuf bytes.Buffer
	nowVal := time.Date(2026, 12, 25, 0, 0, 0, 0, time.UTC)
	r := &Router{
		Root:   ".",
		Stdout: &out,
		Stderr: &errBuf,
		Runner: fr,
		Getenv: func(string) string { return "" },
		Wait: func(_ context.Context, d time.Duration) error {
			nowVal = nowVal.Add(d)
			return nil
		},
		Now: func() time.Time { return nowVal },
	}
	code := r.Run(context.Background(), Options{
		Action:      "verify-all",
		LocalAction: "verify-all-local",
		Workflow:    "ci.yml",
		IntervalSec: 3, // must clamp to 10
		ForceRerun:  true,
	})
	if code != ExitOK {
		t.Fatalf("expected ExitOK, got %d; stderr=%q", code, errBuf.String())
	}
	joinedWatch := strings.Join(watchedArgs, " ")
	if !strings.Contains(joinedWatch, "103") || !strings.Contains(joinedWatch, "--interval 10") {
		t.Fatalf("expected watch of run 103 with clamped interval 10, got %q", joinedWatch)
	}
}

func TestOnRunCompleteCalledForCompletedAndFailedRuns(t *testing.T) {
	const sha = "2222222222222222222222222222222222222222"
	var captured []int64
	fr := &fakeRunner{
		onCapture: func(name string, args []string) (CommandResult, error) {
			joined := strings.Join(args, " ")
			switch {
			case name == "git" && strings.Contains(joined, "status"):
				return CommandResult{}, nil
			case name == "git" && strings.Contains(joined, "symbolic-ref"):
				return CommandResult{Stdout: "main\n"}, nil
			case name == "git" && strings.Contains(joined, "rev-parse HEAD"):
				return CommandResult{Stdout: sha + "\n"}, nil
			case name == "git" && strings.Contains(joined, "ls-remote"):
				return CommandResult{Stdout: sha + "\trefs/heads/main\n"}, nil
			case name == "gh" && strings.Contains(joined, "run list"):
				raw, _ := json.Marshal([]WorkflowRun{{DatabaseID: 555, HeadSHA: sha, Status: "completed", Conclusion: "failure"}})
				return CommandResult{Stdout: string(raw)}, nil
			case name == "gh" && strings.Contains(joined, "--log-failed"):
				return CommandResult{Stdout: "boom\n"}, nil
			}
			return CommandResult{}, nil
		},
		onStream: func(string, []string, io.Writer, io.Writer) (int, error) { return 0, nil },
	}
	var out, errBuf bytes.Buffer
	r := &Router{
		Root:   ".",
		Stdout: &out,
		Stderr: &errBuf,
		Runner: fr,
		Getenv: func(string) string { return "" },
		Wait:   func(context.Context, time.Duration) error { return nil },
		Now:    time.Now,
		OnRunComplete: func(_ context.Context, runID int64) {
			captured = append(captured, runID)
		},
	}
	code := r.Run(context.Background(), Options{Action: "verify-all"})
	if code != ExitFailed {
		t.Fatalf("expected ExitFailed to be preserved, got %d", code)
	}
	if len(captured) != 1 || captured[0] != 555 {
		t.Fatalf("expected OnRunComplete(555), got %v", captured)
	}
}

func TestOnRunCompleteNotCalledWhenWatchCanceledOrSpawnFails(t *testing.T) {
	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	called := false
	r := &Router{
		Root:   ".",
		Stdout: &bytes.Buffer{},
		Stderr: &bytes.Buffer{},
		Runner: &fakeRunner{
			onStream: func(string, []string, io.Writer, io.Writer) (int, error) {
				return 1, context.Canceled
			},
		},
		OnRunComplete: func(context.Context, int64) { called = true },
	}
	if code := r.watchRun(ctx, 777, 10); code != ExitFailed {
		t.Fatalf("expected ExitFailed, got %d", code)
	}
	if called {
		t.Fatal("OnRunComplete must NOT be invoked when watch was canceled or failed to spawn")
	}
}
