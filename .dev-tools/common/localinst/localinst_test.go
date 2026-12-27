package localinst

import (
	"context"
	"math"
	"net"
	"os"
	"os/exec"
	"os/signal"
	"path/filepath"
	"strconv"
	"strings"
	"testing"
	"time"
)

func TestSessionIsolationAndSentinelChecks(t *testing.T) {
	fakeRepo := t.TempDir()
	if err := os.WriteFile(filepath.Join(fakeRepo, "README.md"), []byte("# demo\n"), 0o644); err != nil {
		t.Fatal(err)
	}

	sess, err := NewSession(SessionOptions{
		Prefix:    "test-sess",
		RepoRoot:  fakeRepo,
		SkipGit:   true,
		WatchDirs: []string{"forbidden-out"},
		ExtraEnv:  map[string]string{"DEMO_OVERRIDE": "1"},
	})
	if err != nil {
		t.Fatalf("NewSession failed: %v", err)
	}
	defer func() {
		if cerr := sess.Close(); cerr != nil {
			t.Errorf("Close failed: %v", cerr)
		}
	}()

	for _, dir := range []string{sess.DataDir, sess.TempDir, sess.LogsDir, sess.EvidenceDir, sess.EmptyCWD} {
		info, statErr := os.Stat(dir)
		if statErr != nil || !info.IsDir() {
			t.Fatalf("expected session dir %q to exist", dir)
		}
	}

	// Clean state must pass zero-pollution check.
	if err := sess.VerifyZeroPollution(); err != nil {
		t.Fatalf("clean session should pass VerifyZeroPollution, got %v", err)
	}

	// Simulate CWD pollution -> must fail.
	cwdPollute := filepath.Join(sess.EmptyCWD, "leaked.tmp")
	if err := os.WriteFile(cwdPollute, []byte("bad"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := sess.VerifyZeroPollution(); err == nil || !strings.Contains(err.Error(), "CWD") {
		t.Fatalf("expected CWD pollution error, got %v", err)
	}
	_ = os.Remove(cwdPollute)

	// Simulate sentinel HOME leak -> must pinpoint exact sentinel key.
	homeLeak := filepath.Join(sess.Sentinels["HOME"], "leaked-cfg")
	if err := os.WriteFile(homeLeak, []byte("bad"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := sess.VerifyZeroPollution(); err == nil || !strings.Contains(err.Error(), "HOME") {
		t.Fatalf("expected sentinel HOME leak error, got %v", err)
	}
	_ = os.Remove(homeLeak)

	// Simulate forbidden dir pollution inside repo -> must fail.
	forbDir := filepath.Join(fakeRepo, "forbidden-out")
	if err := os.MkdirAll(forbDir, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(forbDir, "dirty.dat"), []byte("bad"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := sess.VerifyZeroPollution(); err == nil {
		t.Fatal("expected forbidden-dir pollution error")
	}
}

func TestSimultaneousPortReservationAndOccupy(t *testing.T) {
	ports, err := ReserveLoopbackPorts(4)
	if err != nil {
		t.Fatalf("ReserveLoopbackPorts failed: %v", err)
	}
	seen := make(map[int]bool, len(ports))
	for _, p := range ports {
		if p <= 0 || seen[p] {
			t.Fatalf("expected distinct valid ports, got %v", ports)
		}
		seen[p] = true
	}

	occ, err := OccupyLoopbackPort()
	if err != nil {
		t.Fatalf("OccupyLoopbackPort failed: %v", err)
	}
	if !IsPortListening(occ.Port) {
		t.Fatalf("expected occupied port %d to be listening", occ.Port)
	}
	if err := occ.Close(); err != nil {
		t.Fatalf("close occupied port failed: %v", err)
	}
	if err := WaitPortClosed(occ.Port, 2*time.Second); err != nil {
		t.Fatalf("expected occupied port to close: %v", err)
	}
}

func TestBoundedBufferAndLineRateLimiter(t *testing.T) {
	buf := NewBoundedBuffer(32)
	_, _ = buf.Write([]byte(strings.Repeat("A", 100)))
	out := buf.String()
	if !buf.Truncated() {
		t.Fatal("expected BoundedBuffer to report Truncated=true")
	}
	if !strings.HasPrefix(out, strings.Repeat("A", 32)+"\n") || strings.Contains(out, strings.Repeat("A", 33)) || !strings.Contains(out, "truncated") {
		t.Fatalf("expected bounded 32-byte payload with truncation marker, got %q", out)
	}

	rl := NewLineRateLimiter(3, 10)
	allowed := 0
	for i := 0; i < 20; i++ {
		if rl.AllowLine() {
			allowed++
		}
	}
	if allowed != 3 || rl.Dropped() != 17 {
		t.Fatalf("expected maxPerSec=3 enforced (allowed=3 dropped=17), got allowed=%d dropped=%d", allowed, rl.Dropped())
	}

	rlTotal := NewLineRateLimiter(100, 5)
	allowedTotal := 0
	for i := 0; i < 12; i++ {
		if rlTotal.AllowLine() {
			allowedTotal++
		}
	}
	if allowedTotal != 5 || rlTotal.Dropped() != 7 {
		t.Fatalf("expected maxTotal=5 enforced (allowed=5 dropped=7), got allowed=%d dropped=%d", allowedTotal, rlTotal.Dropped())
	}
}

// TestHelperGrandchildProcess is invoked as a subprocess by TestProcessTreeTerminatesGrandchild.
func TestHelperGrandchildProcess(t *testing.T) {
	role := os.Getenv("EUCLI_TREE_HELPER_ROLE")
	if role == "" {
		return
	}
	switch role {
	case "parent":
		portFile := os.Getenv("EUCLI_TREE_PORT_FILE")
		cmd := exec.Command(os.Args[0], "-test.run=^TestHelperGrandchildProcess$")
		cmd.Env = append(os.Environ(), "EUCLI_TREE_HELPER_ROLE=grandchild", "EUCLI_TREE_PORT_FILE="+portFile)
		if err := cmd.Start(); err != nil {
			os.Exit(3)
		}
		// Block on OS signal until killed by parent process-tree termination.
		sigCh := make(chan os.Signal, 1)
		signal.Notify(sigCh, os.Interrupt)
		<-sigCh
	case "grandchild":
		ln, err := net.Listen("tcp", "127.0.0.1:0")
		if err != nil {
			os.Exit(4)
		}
		defer func() { _ = ln.Close() }()
		port := ln.Addr().(*net.TCPAddr).Port
		_ = os.WriteFile(os.Getenv("EUCLI_TREE_PORT_FILE"), []byte(strconv.Itoa(port)), 0o644)
		sigCh := make(chan os.Signal, 1)
		signal.Notify(sigCh, os.Interrupt)
		<-sigCh
	}
}

func TestProcessTreeTerminatesGrandchild(t *testing.T) {
	tmp := t.TempDir()
	portFile := filepath.Join(tmp, "grandchild.port")

	ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
	defer cancel()

	mp, err := StartManagedProcess(ctx, ManagedProcessOptions{
		Command: os.Args[0],
		Args:    []string{"-test.run=^TestHelperGrandchildProcess$"},
		WorkDir: tmp,
		Env: append(os.Environ(),
			"EUCLI_TREE_HELPER_ROLE=parent",
			"EUCLI_TREE_PORT_FILE="+portFile,
		),
		MaxOutputBytes: 4096,
	})
	if err != nil {
		t.Fatalf("StartManagedProcess failed: %v", err)
	}

	// Wait until grandchild writes its bound port.
	var grandchildPort int
	deadline := time.Now().Add(8 * time.Second)
	for time.Now().Before(deadline) {
		raw, rerr := os.ReadFile(portFile)
		if rerr == nil && len(strings.TrimSpace(string(raw))) > 0 {
			p, perr := strconv.Atoi(strings.TrimSpace(string(raw)))
			if perr == nil && p > 0 {
				grandchildPort = p
				break
			}
		}
		timer := time.NewTimer(50 * time.Millisecond)
		<-timer.C
	}
	if grandchildPort == 0 {
		_ = mp.TerminateTree(2 * time.Second)
		t.Fatal("grandchild did not publish its listening port in time")
	}
	if !IsPortListening(grandchildPort) {
		_ = mp.TerminateTree(2 * time.Second)
		t.Fatalf("expected grandchild port %d to be listening", grandchildPort)
	}

	// Terminate process tree and verify grandchild's port is released!
	if err := mp.TerminateTree(2 * time.Second); err != nil {
		t.Fatalf("TerminateTree failed: %v", err)
	}
	// Second TerminateTree must be idempotent and instant (no stall / double-close).
	t0 := time.Now()
	if err := mp.TerminateTree(2 * time.Second); err != nil {
		t.Fatalf("second TerminateTree failed: %v", err)
	}
	if time.Since(t0) > 500*time.Millisecond {
		t.Fatalf("second TerminateTree stalled (%s); expected idempotent no-op", time.Since(t0))
	}
	if err := WaitPortClosed(grandchildPort, 4*time.Second); err != nil {
		t.Fatalf("grandchild survived TerminateTree! port %d still listening: %v", grandchildPort, err)
	}
}

func TestActivityWatchdogPingAndIdleTimeout(t *testing.T) {
	ctx, wd, getErr := StartActivityWatchdog(context.Background(), "demo-phase", 120*time.Millisecond)
	defer wd.Stop()

	// Ping before idle deadline -> context must stay alive.
	t1 := time.NewTimer(50 * time.Millisecond)
	<-t1.C
	wd.Ping()
	if ctx.Err() != nil {
		t.Fatalf("watchdog fired prematurely despite ping: %v", ctx.Err())
	}

	// Stop pinging -> idle timeout MUST fire with structured TimeoutError.
	select {
	case <-ctx.Done():
	case <-time.After(1 * time.Second):
		t.Fatal("watchdog did not trigger on idle stall")
	}
	werr := getErr()
	if werr == nil || !strings.Contains(werr.Error(), "demo-phase") {
		t.Fatalf("expected structured TimeoutError for demo-phase, got %v", werr)
	}
}

func TestSessionKeepOnFailurePreservesDir(t *testing.T) {
	sess, err := NewSession(SessionOptions{Prefix: "keep-fail", SkipGit: true, KeepOnFailure: true})
	if err != nil {
		t.Fatal(err)
	}
	root := sess.RootDir
	defer func() { _ = os.RemoveAll(root) }()
	sess.MarkFailed()
	if err := sess.Close(); err != nil {
		t.Fatal(err)
	}
	if _, err := os.Stat(root); err != nil {
		t.Fatalf("KeepOnFailure session dir should survive Close: %v", err)
	}
}

func TestBenchmarkHelperWarmupMedianAndThreshold(t *testing.T) {
	calls := 0
	res, err := RunBenchmark(BenchmarkOptions{
		Name:         "noop-bench",
		WarmupRounds: 2,
		SampleRounds: 5,
		MaxMedian:    500 * time.Millisecond,
	}, func() error {
		calls++
		return nil
	})
	if err != nil {
		t.Fatalf("RunBenchmark failed: %v", err)
	}
	if calls != 7 {
		t.Fatalf("expected 2 warmup + 5 sample calls = 7, got %d", calls)
	}
	if !res.Passed || len(res.Samples) != 5 {
		t.Fatalf("unexpected benchmark result: %+v", res)
	}
}

func TestBenchmarkBaselineComparisonAndPersistence(t *testing.T) {
	base := BaselineSpec{
		Name:   "core-op",
		Median: 100 * time.Millisecond,
		P95:    120 * time.Millisecond,
	}

	// Within tolerance (+20% <= 25%) -> PASS.
	okRes := BenchmarkResult{
		Name:   "core-op",
		Median: 120 * time.Millisecond,
		P95:    144 * time.Millisecond,
		Passed: true,
	}
	cmp, err := CompareBaseline(okRes, base, 0.25)
	if err != nil {
		t.Fatalf("CompareBaseline failed: %v", err)
	}
	if !cmp.Passed || cmp.MedianRegressed || cmp.P95Regressed {
		t.Fatalf("expected within-tolerance result to pass, got %+v", cmp)
	}

	// Median regression (+30% > 25%) -> FAIL.
	medSlow := BenchmarkResult{
		Name:   "core-op",
		Median: 130 * time.Millisecond,
		P95:    135 * time.Millisecond,
		Passed: true,
	}
	cmp, err = CompareBaseline(medSlow, base, 0.25)
	if err != nil {
		t.Fatalf("CompareBaseline failed: %v", err)
	}
	if cmp.Passed || !cmp.MedianRegressed {
		t.Fatalf("expected median regression failure, got %+v", cmp)
	}

	// P95 regression (+40% > 25%) while median stays flat -> FAIL.
	p95Slow := BenchmarkResult{
		Name:   "core-op",
		Median: 100 * time.Millisecond,
		P95:    168 * time.Millisecond,
		Passed: true,
	}
	cmp, err = CompareBaseline(p95Slow, base, 0.25)
	if err != nil {
		t.Fatalf("CompareBaseline failed: %v", err)
	}
	if cmp.Passed || cmp.MedianRegressed || !cmp.P95Regressed {
		t.Fatalf("expected p95 regression failure, got %+v", cmp)
	}

	// Invalid baseline / negative / NaN / Inf ratio -> explicit error.
	if _, err := CompareBaseline(okRes, BaselineSpec{Name: "bad", Median: 0}, 0.25); err == nil {
		t.Fatal("expected error for zero baseline median")
	}
	if _, err := CompareBaseline(okRes, BaselineSpec{Name: "bad", Median: 10 * time.Millisecond, P95: -1}, 0.25); err == nil {
		t.Fatal("expected error for negative baseline p95")
	}
	if _, err := CompareBaseline(okRes, BaselineSpec{Name: "bad", Median: 20 * time.Millisecond, P95: 10 * time.Millisecond}, 0.25); err == nil {
		t.Fatal("expected error for baseline p95 < median")
	}
	for _, badRatio := range []float64{-0.1, math.NaN(), math.Inf(1), math.Inf(-1)} {
		if _, err := CompareBaseline(okRes, base, badRatio); err == nil {
			t.Fatalf("expected error for invalid maxRegressionRatio=%v", badRatio)
		}
	}

	// SaveBaseline must reject invalid BaselineSpec (never persist unreadable file).
	badSavePath := filepath.Join(t.TempDir(), "should-not-exist.json")
	for _, badSpec := range []BaselineSpec{
		{Name: "zero-med", Median: 0, P95: 10 * time.Millisecond},
		{Name: "neg-p95", Median: 10 * time.Millisecond, P95: -5 * time.Millisecond},
		{Name: "inverted", Median: 20 * time.Millisecond, P95: 10 * time.Millisecond},
	} {
		if err := SaveBaseline(badSavePath, badSpec); err == nil {
			t.Fatalf("expected SaveBaseline to reject invalid spec %+v", badSpec)
		}
	}
	if _, err := os.Stat(badSavePath); !os.IsNotExist(err) {
		t.Fatal("invalid SaveBaseline must not create output file")
	}

	// LoadBaseline must reject negative p95 and p95 < median.
	for name, rawJSON := range map[string]string{
		"neg-p95":  `{"name":"x","median":10000,"p95":-5}`,
		"inverted": `{"name":"x","median":20000,"p95":10000}`,
	} {
		p := filepath.Join(t.TempDir(), name+".json")
		if err := os.WriteFile(p, []byte(rawJSON), 0o644); err != nil {
			t.Fatal(err)
		}
		if _, err := LoadBaseline(p); err == nil {
			t.Fatalf("expected LoadBaseline to reject %s (%s)", name, rawJSON)
		}
	}

	// SaveBaseline & LoadBaseline round-trip.
	path := filepath.Join(t.TempDir(), "baseline.json")
	if err := SaveBaseline(path, base); err != nil {
		t.Fatalf("SaveBaseline failed: %v", err)
	}
	loaded, err := LoadBaseline(path)
	if err != nil {
		t.Fatalf("LoadBaseline failed: %v", err)
	}
	if loaded != base {
		t.Fatalf("baseline round-trip mismatch: got=%+v want=%+v", loaded, base)
	}
}

func TestRunBenchmarkP95AlwaysAtLeastMedian(t *testing.T) {
	for _, rounds := range []int{1, 2, 5, 20} {
		step := 0
		res, err := RunBenchmark(BenchmarkOptions{
			Name:         "p95-monotonic",
			WarmupRounds: 0,
			SampleRounds: rounds,
		}, func() error {
			step++
			// Introduce deliberate duration variance on the second call so sorted[0] < sorted[1] at rounds==2.
			if step == 2 {
				timer := time.NewTimer(15 * time.Millisecond)
				<-timer.C
			}
			return nil
		})
		if err != nil {
			t.Fatalf("RunBenchmark(rounds=%d) failed: %v", rounds, err)
		}
		if res.P95 < res.Median {
			t.Fatalf("rounds=%d violated P95 >= Median invariant: median=%s p95=%s samples=%v", rounds, res.Median, res.P95, res.Samples)
		}
	}
}
