package actionrunner

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"testing"
	"time"
)

const (
	helperEnvKey        = "EUCLI_ACTIONRUNNER_HELPER_MODE"
	helperBarrierDirEnv = "EUCLI_ACTIONRUNNER_BARRIER_DIR"
	helperBarrierNEnv   = "EUCLI_ACTIONRUNNER_BARRIER_N"
	helperNameEnv       = "EUCLI_ACTIONRUNNER_NAME"
	helperLinesEnv      = "EUCLI_ACTIONRUNNER_LINES"
	helperExitCodeEnv   = "EUCLI_ACTIONRUNNER_EXIT_CODE"
	helperMarkerEnv     = "EUCLI_ACTIONRUNNER_MARKER"
	helperActiveDirEnv  = "EUCLI_ACTIONRUNNER_ACTIVE_DIR"
	helperMaxFileEnv    = "EUCLI_ACTIONRUNNER_MAX_FILE"
)

// TestParallelHelperProcess is invoked as a cross-platform subprocess by parallel tests.
func TestParallelHelperProcess(t *testing.T) {
	mode := os.Getenv(helperEnvKey)
	if mode == "" {
		return
	}
	switch mode {
	case "barrier":
		runHelperBarrier()
	case "lines":
		runHelperLines()
	case "fail":
		code, _ := strconv.Atoi(os.Getenv(helperExitCodeEnv))
		if code == 0 {
			code = 1
		}
		_, _ = fmt.Fprintf(os.Stderr, "intentional-failure-%d\n", code)
		os.Exit(code)
	case "fail-delayed":
		timer := time.NewTimer(80 * time.Millisecond)
		defer timer.Stop()
		<-timer.C
		code, _ := strconv.Atoi(os.Getenv(helperExitCodeEnv))
		if code == 0 {
			code = 1
		}
		_, _ = fmt.Fprintf(os.Stderr, "delayed-failure-%d\n", code)
		os.Exit(code)
	case "hang":
		timer := time.NewTimer(30 * time.Second)
		defer timer.Stop()
		<-timer.C
		os.Exit(0)
	case "marker":
		if p := os.Getenv(helperMarkerEnv); p != "" {
			_ = os.WriteFile(p, []byte("ran"), 0o644)
		}
		os.Exit(0)
	case "concurrency-probe":
		runHelperConcurrencyProbe()
	default:
		os.Exit(2)
	}
}

func runHelperBarrier() {
	dir := os.Getenv(helperBarrierDirEnv)
	name := os.Getenv(helperNameEnv)
	need, _ := strconv.Atoi(os.Getenv(helperBarrierNEnv))
	if err := os.WriteFile(filepath.Join(dir, name+".ready"), []byte("1"), 0o644); err != nil {
		os.Exit(1)
	}
	deadline := time.NewTimer(8 * time.Second)
	defer deadline.Stop()
	ticker := time.NewTicker(15 * time.Millisecond)
	defer ticker.Stop()
	for {
		entries, _ := os.ReadDir(dir)
		ready := 0
		for _, e := range entries {
			if strings.HasSuffix(e.Name(), ".ready") {
				ready++
			}
		}
		if ready >= need {
			_, _ = fmt.Fprintf(os.Stdout, "barrier-passed:%s\n", name)
			os.Exit(0)
		}
		select {
		case <-deadline.C:
			_, _ = fmt.Fprintf(os.Stderr, "barrier-timeout:%s ready=%d need=%d\n", name, ready, need)
			os.Exit(1)
		case <-ticker.C:
		}
	}
}

func runHelperLines() {
	name := os.Getenv(helperNameEnv)
	count, _ := strconv.Atoi(os.Getenv(helperLinesEnv))
	if count <= 0 {
		count = 20
	}
	for i := 0; i < count; i++ {
		_, _ = fmt.Fprintf(os.Stdout, "ACTION[%s] LINE %02d\n", name, i)
	}
	os.Exit(0)
}

func runHelperConcurrencyProbe() {
	activeDir := os.Getenv(helperActiveDirEnv)
	name := os.Getenv(helperNameEnv)
	marker := filepath.Join(activeDir, name+".active")
	if err := os.WriteFile(marker, []byte("1"), 0o644); err != nil {
		os.Exit(1)
	}

	// Observe active count across a short window without bare time.Sleep.
	maxSeen := 0
	ticker := time.NewTicker(15 * time.Millisecond)
	defer ticker.Stop()
	done := time.NewTimer(180 * time.Millisecond)
	defer done.Stop()
loop:
	for {
		entries, _ := os.ReadDir(activeDir)
		active := 0
		for _, e := range entries {
			if strings.HasSuffix(e.Name(), ".active") {
				active++
			}
		}
		if active > maxSeen {
			maxSeen = active
		}
		select {
		case <-done.C:
			break loop
		case <-ticker.C:
		}
	}
	_ = os.Remove(marker)
	if maxFile := os.Getenv(helperMaxFileEnv); maxFile != "" {
		_ = os.WriteFile(filepath.Join(maxFile, name+".max"), []byte(strconv.Itoa(maxSeen)), 0o644)
	}
	os.Exit(0)
}

func writeHelperConfigs(t *testing.T, root string, cfgs map[string]map[string]string) {
	t.Helper()
	cfgDir := filepath.Join(root, ".helper-cfgs")
	if err := os.MkdirAll(cfgDir, 0o755); err != nil {
		t.Fatal(err)
	}
	for action, envMap := range cfgs {
		raw, err := json.Marshal(envMap)
		if err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(cfgDir, action+".json"), raw, 0o644); err != nil {
			t.Fatal(err)
		}
	}
}

func TestParallelTrueConcurrentBarrier(t *testing.T) {
	tmp := t.TempDir()
	barrierDir := filepath.Join(tmp, "barrier")
	if err := os.MkdirAll(barrierDir, 0o755); err != nil {
		t.Fatal(err)
	}

	cmd := helperCommandFromStack(t)
	writeManifest(t, tmp, map[string]string{
		"a1": cmd,
		"a2": cmd,
		"a3": cmd,
	})
	writeHelperConfigs(t, tmp, map[string]map[string]string{
		"a1": {helperEnvKey: "barrier", helperBarrierDirEnv: barrierDir, helperBarrierNEnv: "3", helperNameEnv: "a1"},
		"a2": {helperEnvKey: "barrier", helperBarrierDirEnv: barrierDir, helperBarrierNEnv: "3", helperNameEnv: "a2"},
		"a3": {helperEnvKey: "barrier", helperBarrierDirEnv: barrierDir, helperBarrierNEnv: "3", helperNameEnv: "a3"},
	})
	t.Setenv(StackEnvVar, "")
	t.Setenv("EUCLI_ACTIONRUNNER_HELPER_DISPATCH", "1")

	var out, errBuf bytes.Buffer
	code := Run(context.Background(), RunOptions{
		RootDir:     tmp,
		ActionNames: []string{"a1", "a2", "a3"},
		Parallel:    true,
		MaxJobs:     3,
		Stdout:      &out,
		Stderr:      &errBuf,
	})
	if code != 0 {
		t.Fatalf("expected parallel barrier exit 0, got %d; stdout=%q stderr=%q", code, out.String(), errBuf.String())
	}
	for _, name := range []string{"a1", "a2", "a3"} {
		if !strings.Contains(out.String(), "barrier-passed:"+name) {
			t.Fatalf("missing barrier output for %s in stdout=%q", name, out.String())
		}
	}
}

func TestParallelBoundedMaxJobs(t *testing.T) {
	tmp := t.TempDir()
	activeDir := filepath.Join(tmp, "active")
	maxDir := filepath.Join(tmp, "max")
	if err := os.MkdirAll(activeDir, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(maxDir, 0o755); err != nil {
		t.Fatal(err)
	}

	cmd := helperCommandFromStack(t)
	writeManifest(t, tmp, map[string]string{
		"j1": cmd, "j2": cmd, "j3": cmd, "j4": cmd,
	})
	cfgs := make(map[string]map[string]string)
	for _, name := range []string{"j1", "j2", "j3", "j4"} {
		cfgs[name] = map[string]string{
			helperEnvKey:       "concurrency-probe",
			helperActiveDirEnv: activeDir,
			helperMaxFileEnv:   maxDir,
			helperNameEnv:      name,
		}
	}
	writeHelperConfigs(t, tmp, cfgs)
	t.Setenv(StackEnvVar, "")
	t.Setenv("EUCLI_ACTIONRUNNER_HELPER_DISPATCH", "1")

	var out, errBuf bytes.Buffer
	code := Run(context.Background(), RunOptions{
		RootDir:     tmp,
		ActionNames: []string{"j1", "j2", "j3", "j4"},
		Parallel:    true,
		MaxJobs:     2,
		Stdout:      &out,
		Stderr:      &errBuf,
	})
	if code != 0 {
		t.Fatalf("expected exit 0, got %d; stderr=%q", code, errBuf.String())
	}
	for _, name := range []string{"j1", "j2", "j3", "j4"} {
		raw, err := os.ReadFile(filepath.Join(maxDir, name+".max"))
		if err != nil {
			t.Fatalf("missing probe file for %s: %v", name, err)
		}
		seen, err := strconv.Atoi(strings.TrimSpace(string(raw)))
		if err != nil {
			t.Fatalf("invalid probe value for %s: %q", name, string(raw))
		}
		if seen > 2 {
			t.Fatalf("max-jobs=2 violated: %s observed %d concurrent actions", name, seen)
		}
	}
}

func TestParallelFailFastCancelsSiblingsAndPropagatesExitCode(t *testing.T) {
	tmp := t.TempDir()
	cmd := helperCommandFromStack(t)
	writeManifest(t, tmp, map[string]string{
		"fastfail": cmd,
		"slowhang": cmd,
	})
	writeHelperConfigs(t, tmp, map[string]map[string]string{
		"fastfail": {helperEnvKey: "fail", helperExitCodeEnv: "7"},
		"slowhang": {helperEnvKey: "hang"},
	})
	t.Setenv(StackEnvVar, "")
	t.Setenv("EUCLI_ACTIONRUNNER_HELPER_DISPATCH", "1")

	start := time.Now()
	var out, errBuf bytes.Buffer
	code := Run(context.Background(), RunOptions{
		RootDir:     tmp,
		ActionNames: []string{"fastfail", "slowhang"},
		Parallel:    true,
		MaxJobs:     2,
		Stdout:      &out,
		Stderr:      &errBuf,
	})
	elapsed := time.Since(start)

	if code != 7 {
		t.Fatalf("expected exit code 7 from fastfail, got %d; stdout=%q stderr=%q", code, out.String(), errBuf.String())
	}
	if elapsed > 10*time.Second {
		t.Fatalf("fail-fast did not cancel slow sibling promptly: took %v", elapsed)
	}
	if !strings.Contains(errBuf.String(), "FAIL fastfail (exit=7") {
		t.Fatalf("expected FAIL fastfail diagnostic in stderr, got %q", errBuf.String())
	}
	if !strings.Contains(errBuf.String(), "intentional-failure-7") {
		t.Fatalf("expected buffered failure stderr content, got %q", errBuf.String())
	}
}

func TestParallelFailFastSkipsQueuedActionsWithoutDeadlock(t *testing.T) {
	tmp := t.TempDir()
	marker2 := filepath.Join(tmp, "q2.marker")
	marker3 := filepath.Join(tmp, "q3.marker")
	cmd := helperCommandFromStack(t)
	writeManifest(t, tmp, map[string]string{
		"q1": cmd,
		"q2": cmd,
		"q3": cmd,
	})
	writeHelperConfigs(t, tmp, map[string]map[string]string{
		"q1": {helperEnvKey: "fail-delayed", helperExitCodeEnv: "9"},
		"q2": {helperEnvKey: "marker", helperMarkerEnv: marker2},
		"q3": {helperEnvKey: "marker", helperMarkerEnv: marker3},
	})
	t.Setenv(StackEnvVar, "")
	t.Setenv("EUCLI_ACTIONRUNNER_HELPER_DISPATCH", "1")

	var out, errBuf bytes.Buffer
	code := Run(context.Background(), RunOptions{
		RootDir:     tmp,
		ActionNames: []string{"q1", "q2", "q3"},
		Parallel:    true,
		MaxJobs:     1,
		Stdout:      &out,
		Stderr:      &errBuf,
	})
	if code != 9 {
		t.Fatalf("expected exit code 9, got %d; stdout=%q stderr=%q", code, out.String(), errBuf.String())
	}
	if _, err := os.Stat(marker2); !os.IsNotExist(err) {
		t.Fatalf("queued action q2 should not have run after q1 failed")
	}
	if _, err := os.Stat(marker3); !os.IsNotExist(err) {
		t.Fatalf("queued action q3 should not have run after q1 failed")
	}
}

func TestParallelBuffersOutputWithoutInterleaving(t *testing.T) {
	tmp := t.TempDir()
	cmd := helperCommandFromStack(t)
	writeManifest(t, tmp, map[string]string{
		"l1": cmd, "l2": cmd, "l3": cmd, "l4": cmd,
	})
	cfgs := make(map[string]map[string]string)
	for _, name := range []string{"l1", "l2", "l3", "l4"} {
		cfgs[name] = map[string]string{helperEnvKey: "lines", helperNameEnv: name, helperLinesEnv: "25"}
	}
	writeHelperConfigs(t, tmp, cfgs)
	t.Setenv(StackEnvVar, "")
	t.Setenv("EUCLI_ACTIONRUNNER_HELPER_DISPATCH", "1")

	var out, errBuf bytes.Buffer
	code := Run(context.Background(), RunOptions{
		RootDir:     tmp,
		ActionNames: []string{"l1", "l2", "l3", "l4"},
		Parallel:    true,
		MaxJobs:     4,
		Stdout:      &out,
		Stderr:      &errBuf,
	})
	if code != 0 {
		t.Fatalf("expected exit 0, got %d; stderr=%q", code, errBuf.String())
	}

	// Verify each action's 25-line block appears contiguously without interleaving.
	output := strings.ReplaceAll(out.String(), "\r\n", "\n")
	for _, name := range []string{"l1", "l2", "l3", "l4"} {
		var expectedBlock strings.Builder
		for i := 0; i < 25; i++ {
			_, _ = fmt.Fprintf(&expectedBlock, "ACTION[%s] LINE %02d\n", name, i)
		}
		if !strings.Contains(output, expectedBlock.String()) {
			t.Fatalf("output for %s was interleaved or truncated:\n%s", name, output)
		}
	}
}

func TestParallelPrevalidatesBeforeLaunchingAnyAction(t *testing.T) {
	tmp := t.TempDir()
	marker := filepath.Join(tmp, "should-not-exist.marker")
	cmd := helperCommandFromStack(t)
	writeManifest(t, tmp, map[string]string{
		"good": cmd,
	})
	writeHelperConfigs(t, tmp, map[string]map[string]string{
		"good": {helperEnvKey: "marker", helperMarkerEnv: marker},
	})
	t.Setenv(StackEnvVar, "")
	t.Setenv("EUCLI_ACTIONRUNNER_HELPER_DISPATCH", "1")

	var out, errBuf bytes.Buffer
	code := Run(context.Background(), RunOptions{
		RootDir:     tmp,
		ActionNames: []string{"good", "missing-action"},
		Parallel:    true,
		MaxJobs:     2,
		Stdout:      &out,
		Stderr:      &errBuf,
	})
	if code != ExitUsage {
		t.Fatalf("expected ExitUsage (%d), got %d", ExitUsage, code)
	}
	if _, err := os.Stat(marker); !os.IsNotExist(err) {
		t.Fatalf("expected prevalidation to prevent launching 'good', but marker exists")
	}
}

func TestParallelRejectsInvalidMaxJobsAndCycles(t *testing.T) {
	tmp := t.TempDir()
	writeManifest(t, tmp, map[string]string{"a": "go version", "b": "go version"})
	t.Setenv(StackEnvVar, "")

	var out, errBuf bytes.Buffer
	// MaxJobs without Parallel must fail fast.
	if code := Run(context.Background(), RunOptions{
		RootDir:     tmp,
		ActionNames: []string{"a"},
		Parallel:    false,
		MaxJobs:     2,
		Stdout:      &out,
		Stderr:      &errBuf,
	}); code != ExitUsage {
		t.Fatalf("expected ExitUsage when MaxJobs set without Parallel, got %d", code)
	}

	// Negative MaxJobs with Parallel must fail fast.
	errBuf.Reset()
	if code := Run(context.Background(), RunOptions{
		RootDir:     tmp,
		ActionNames: []string{"a"},
		Parallel:    true,
		MaxJobs:     -1,
		Stdout:      &out,
		Stderr:      &errBuf,
	}); code != ExitUsage {
		t.Fatalf("expected ExitUsage when MaxJobs < 0, got %d", code)
	}

	// Cycle detection in parallel mode must fail fast before launching.
	t.Setenv(StackEnvVar, "outer,b")
	errBuf.Reset()
	if code := Run(context.Background(), RunOptions{
		RootDir:     tmp,
		ActionNames: []string{"a", "b"},
		Parallel:    true,
		MaxJobs:     2,
		Stdout:      &out,
		Stderr:      &errBuf,
	}); code != ExitUsage {
		t.Fatalf("expected ExitUsage on cycle in parallel mode, got %d", code)
	}
	if !strings.Contains(errBuf.String(), "cycle") {
		t.Fatalf("expected cycle diagnostic in stderr, got %q", errBuf.String())
	}
}

func TestParallelHelperDispatchHook(t *testing.T) {
	// Dispatch helper mode automatically from per-action config file using EUCLI_RUN_ACTION_STACK.
	if os.Getenv("EUCLI_ACTIONRUNNER_HELPER_DISPATCH") != "1" || os.Getenv(helperEnvKey) != "" {
		return
	}
	stack := parseStack(os.Getenv(StackEnvVar))
	if len(stack) == 0 {
		return
	}
	action := stack[len(stack)-1]
	raw, err := os.ReadFile(filepath.Join(".helper-cfgs", action+".json"))
	if err != nil {
		return
	}
	var cfg map[string]string
	if err := json.Unmarshal(raw, &cfg); err != nil {
		os.Exit(2)
	}
	for k, v := range cfg {
		_ = os.Setenv(k, v)
	}
	TestParallelHelperProcess(t)
}

func helperCommandFromStack(t *testing.T) string {
	t.Helper()
	exe, err := os.Executable()
	if err != nil {
		t.Fatalf("resolve test executable: %v", err)
	}
	return fmt.Sprintf(`"%s" -test.run=^TestParallelHelperDispatchHook$`, exe)
}

func writeManifest(t *testing.T, root string, actions map[string]string) {
	t.Helper()
	raw, err := json.Marshal(map[string]any{"actions": actions})
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(root, "eucli-run.json"), raw, 0o644); err != nil {
		t.Fatal(err)
	}
}
