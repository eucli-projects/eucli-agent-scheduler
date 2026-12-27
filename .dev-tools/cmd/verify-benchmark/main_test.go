package main

import (
	"bytes"
	"encoding/json"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"
	"testing"
	"time"

	"eucli-test-base-devtools/common/localinst"
)

type benchReport struct {
	Passed     bool                          `json:"passed"`
	Result     localinst.BenchmarkResult     `json:"result"`
	Comparison *localinst.BaselineComparison `json:"comparison,omitempty"`
	Failure    string                        `json:"failure,omitempty"`
}

func runBenchJSON(t *testing.T, args []string) (int, benchReport, string) {
	t.Helper()
	var out, errBuf bytes.Buffer
	code := run(append(args, "--json"), &out, &errBuf)
	var rep benchReport
	if err := json.Unmarshal(out.Bytes(), &rep); err != nil {
		t.Fatalf("expected valid JSON output (code=%d), err=%v\nstdout:\n%s\nstderr:\n%s", code, err, out.String(), errBuf.String())
	}
	return code, rep, errBuf.String()
}

func TestHelpAndInvalidFlagsFailFast(t *testing.T) {
	var out, errBuf bytes.Buffer
	if code := run([]string{"--help"}, &out, &errBuf); code != 0 {
		t.Fatalf("expected --help exit 0, got %d (stderr=%s)", code, errBuf.String())
	}
	if !strings.Contains(out.String(), "max-regression") || !strings.Contains(out.String(), "write-baseline") {
		t.Fatalf("expected help output to document max-regression and write-baseline, got:\n%s", out.String())
	}

	badBaselineNegP95 := filepath.Join(t.TempDir(), "neg-p95.json")
	if err := os.WriteFile(badBaselineNegP95, []byte(`{"name":"bad","median":10000,"p95":-1}`), 0o644); err != nil {
		t.Fatal(err)
	}
	badBaselineInverted := filepath.Join(t.TempDir(), "inverted.json")
	if err := os.WriteFile(badBaselineInverted, []byte(`{"name":"bad","median":50000,"p95":10000}`), 0o644); err != nil {
		t.Fatal(err)
	}

	badFlagCases := [][]string{
		{"--samples", "0"},
		{"--warmup", "-1"},
		{"--max-regression", "-0.2"},
		{"--max-regression", "NaN"},
		{"--max-regression", "+Inf"},
		{"--max-regression", "-Inf"},
		{"--cmd-timeout", "0s"},
		{"--max-median", "-1s"},
		{"--max-p95", "-1s"},
		{"--baseline", filepath.Join(t.TempDir(), "missing.json")},
		{"--baseline", badBaselineNegP95},
		{"--baseline", badBaselineInverted},
	}
	for _, args := range badFlagCases {
		out.Reset()
		errBuf.Reset()
		if code := run(args, &out, &errBuf); code != 2 {
			t.Fatalf("expected exit 2 for invalid args %v, got %d (stderr=%s)", args, code, errBuf.String())
		}
	}
}

func TestSelfBenchmarkAbsoluteThresholdAndBaselineLifecycle(t *testing.T) {
	tmp := t.TempDir()
	baseFile := filepath.Join(tmp, "bench-baseline.json")

	// 1. Default built-in self-benchmark + write baseline + generous absolute bounds -> PASS.
	code, rep, _ := runBenchJSON(t, []string{
		"--root", tmp,
		"--name", "core-self",
		"--warmup", "1",
		"--samples", "5",
		"--max-median", "10s",
		"--max-p95", "10s",
		"--write-baseline", baseFile,
	})
	if code != 0 || !rep.Passed {
		t.Fatalf("expected self-benchmark to pass, got code=%d rep=%+v", code, rep)
	}
	if len(rep.Result.Samples) != 5 || rep.Result.Median <= 0 || rep.Result.P95 < rep.Result.Median {
		t.Fatalf("unexpected timing stats: %+v", rep.Result)
	}
	if _, err := os.Stat(baseFile); err != nil {
		t.Fatalf("expected --write-baseline file to exist: %v", err)
	}

	// 2. Compare against a deterministic generous reference baseline -> PASS (non-flaky on noisy CI runners).
	refBaseFile := filepath.Join(tmp, "generous-ref-baseline.json")
	if err := localinst.SaveBaseline(refBaseFile, localinst.BaselineSpec{
		Name:   "core-self",
		Median: 10 * time.Second,
		P95:    10 * time.Second,
	}); err != nil {
		t.Fatal(err)
	}
	code, rep, _ = runBenchJSON(t, []string{
		"--root", tmp,
		"--warmup", "1",
		"--samples", "3",
		"--baseline", refBaseFile,
		"--max-regression", "0.25",
	})
	if code != 0 || !rep.Passed || rep.Comparison == nil || !rep.Comparison.Passed {
		t.Fatalf("expected baseline comparison pass, got code=%d rep=%+v", code, rep)
	}

	// 3. Impossible absolute threshold (1ns) -> FAIL (exit 1).
	code, rep, _ = runBenchJSON(t, []string{
		"--root", tmp,
		"--warmup", "1",
		"--samples", "3",
		"--max-median", "1ns",
	})
	if code != 1 || rep.Passed {
		t.Fatalf("expected impossible --max-median 1ns to fail with exit 1, got code=%d rep=%+v", code, rep)
	}

	// 4. Tight baseline (1ns) -> baseline regression FAIL (exit 1).
	tightBase := filepath.Join(tmp, "tight-baseline.json")
	if err := localinst.SaveBaseline(tightBase, localinst.BaselineSpec{
		Name:   "tight",
		Median: 1 * time.Nanosecond,
		P95:    1 * time.Nanosecond,
	}); err != nil {
		t.Fatal(err)
	}
	code, rep, _ = runBenchJSON(t, []string{
		"--root", tmp,
		"--warmup", "1",
		"--samples", "3",
		"--baseline", tightBase,
		"--max-regression", "0.25",
	})
	if code != 1 || rep.Passed || rep.Comparison == nil || rep.Comparison.Passed {
		t.Fatalf("expected baseline regression to fail with exit 1, got code=%d rep=%+v", code, rep)
	}
}

func TestExternalCommandModePassAndFailFast(t *testing.T) {
	tmp := t.TempDir()

	// Passing external shell command.
	code, rep, _ := runBenchJSON(t, []string{
		"--root", tmp,
		"--name", "echo-bench",
		"--cmd", "echo bench-ok",
		"--warmup", "1",
		"--samples", "3",
		"--max-median", "10s",
	})
	if code != 0 || !rep.Passed || len(rep.Result.Samples) != 3 {
		t.Fatalf("expected external --cmd pass, got code=%d rep=%+v", code, rep)
	}

	// Failing external shell command must fail fast on warmup/sample.
	var out, errBuf bytes.Buffer
	code = run([]string{
		"--root", tmp,
		"--cmd", "exit 7",
		"--warmup", "1",
		"--samples", "3",
	}, &out, &errBuf)
	if code != 1 {
		t.Fatalf("expected failing --cmd to exit 1, got %d (out=%s err=%s)", code, out.String(), errBuf.String())
	}

	// Concurrent stdout + stderr burst must not data-race under -race on Unix or Windows.
	concurrentCmd := "(for i in 1 2 3 4 5 6 7 8 9 10; do echo out-$i; done) & (for i in 1 2 3 4 5 6 7 8 9 10; do echo err-$i >&2; done) & wait"
	if runtime.GOOS == "windows" {
		concurrentCmd = "echo out-1 & echo err-1 1>&2 & echo out-2 & echo err-2 1>&2"
	}
	code, rep, _ = runBenchJSON(t, []string{
		"--root", tmp,
		"--name", "concurrent-io",
		"--cmd", concurrentCmd,
		"--warmup", "0",
		"--samples", "3",
	})
	if code != 0 || !rep.Passed {
		t.Fatalf("expected concurrent stdout/stderr --cmd to pass race-free, got code=%d rep=%+v", code, rep)
	}
}

func TestExternalCommandTimeoutAndZeroPollutionGuards(t *testing.T) {
	// 1. --cmd-timeout must cancel stalled commands and report explicit timeout failure.
	tmp := t.TempDir()
	slowCmd := "sleep 5"
	if runtime.GOOS == "windows" {
		slowCmd = "ping -n 6 127.0.0.1 >nul"
	}
	code, rep, _ := runBenchJSON(t, []string{
		"--root", tmp,
		"--cmd", slowCmd,
		"--warmup", "0",
		"--samples", "1",
		"--cmd-timeout", "150ms",
	})
	if code != 1 || rep.Passed || !strings.Contains(rep.Failure, "超时") {
		t.Fatalf("expected explicit timeout failure, got code=%d rep=%+v", code, rep)
	}

	// 2. Zero-pollution guard: a --cmd that dirties a git repo MUST fail AND NOT persist --write-baseline.
	gitRepo := t.TempDir()
	runGit := func(args ...string) {
		t.Helper()
		cmd := exec.Command("git", append([]string{"-C", gitRepo}, args...)...)
		if out, err := cmd.CombinedOutput(); err != nil {
			t.Fatalf("git %v failed: %v (%s)", args, err, string(out))
		}
	}
	runGit("init")
	runGit("config", "user.email", "bench-test@example.com")
	runGit("config", "user.name", "Bench Test")
	if err := os.WriteFile(filepath.Join(gitRepo, "README.md"), []byte("# clean\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	runGit("add", "README.md")
	runGit("commit", "-m", "init")

	outBaseline := filepath.Join(t.TempDir(), "must-not-be-written.json")
	code, rep, _ = runBenchJSON(t, []string{
		"--root", gitRepo,
		"--cmd", "echo dirty > leaked-by-bench.txt",
		"--warmup", "0",
		"--samples", "1",
		"--max-median", "1ns",
		"--write-baseline", outBaseline,
	})
	if code != 1 || rep.Passed {
		t.Fatalf("expected dirtying --cmd to fail, got code=%d rep=%+v", code, rep)
	}
	if !strings.Contains(rep.Failure, "零污染") || !strings.Contains(rep.Failure, "median") {
		t.Fatalf("expected combined failure to preserve BOTH threshold and zero-pollution reasons, got: %q", rep.Failure)
	}
	if _, err := os.Stat(outBaseline); !os.IsNotExist(err) {
		t.Fatalf("baseline file %q MUST NOT be written when zero-pollution fails", outBaseline)
	}
}
