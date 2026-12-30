package main

import (
	"bytes"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"eucli-test-base-devtools/common/actionrunner"
)

func TestRunActionsHelpAndList(t *testing.T) {
	var out, errBuf bytes.Buffer
	if code := run([]string{"--help"}, &out, &errBuf); code != 0 {
		t.Fatalf("expected --help exit 0, got %d", code)
	}
	if !strings.Contains(out.String(), "--parallel") || !strings.Contains(out.String(), "--max-jobs") {
		t.Fatalf("expected --parallel and --max-jobs in --help output: %q", out.String())
	}
	out.Reset()
	errBuf.Reset()
	if code := run([]string{"--root", "../../..", "--list"}, &out, &errBuf); code != 0 {
		t.Fatalf("expected --list exit 0, got %d stderr=%q", code, errBuf.String())
	}
	if !strings.Contains(out.String(), "verify-fast") || !strings.Contains(out.String(), "verify-all") {
		t.Fatalf("expected core verify actions in list output: %q", out.String())
	}
}

func TestRunActionsParallelFlags(t *testing.T) {
	tmp := t.TempDir()
	manifest := filepath.Join(tmp, "eucli-run.json")
	if err := os.WriteFile(manifest, []byte(`{"actions":{"a":"go version","b":"go env GOVERSION"}}`), 0o644); err != nil {
		t.Fatal(err)
	}
	t.Setenv(actionrunner.StackEnvVar, "")

	// --max-jobs without --parallel must fail fast.
	var out, errBuf bytes.Buffer
	if code := run([]string{"--root", tmp, "--max-jobs", "2", "a"}, &out, &errBuf); code != actionrunner.ExitUsage {
		t.Fatalf("expected ExitUsage when --max-jobs used without --parallel, got %d", code)
	}

	// --parallel --max-jobs 2 runs cleanly and emits both PASS lines.
	out.Reset()
	errBuf.Reset()
	if code := run([]string{"--root", tmp, "--parallel", "--max-jobs", "2", "a", "b"}, &out, &errBuf); code != 0 {
		t.Fatalf("expected parallel run exit 0, got %d; stdout=%q stderr=%q", code, out.String(), errBuf.String())
	}
	if !strings.Contains(out.String(), "PASS a") || !strings.Contains(out.String(), "PASS b") {
		t.Fatalf("expected PASS lines for a and b, got %q", out.String())
	}
}
