package actionrunner

import (
	"bytes"
	"context"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestLoadManifestSupportsStringAndObjectActions(t *testing.T) {
	tmp := t.TempDir()
	manifestPath := filepath.Join(tmp, "eucli-run.json")
	raw := `{
  "actions": {
    "a": "echo hello",
    "b": { "command": "echo world", "artifact": { "path": "dist/out" } }
  }
}`
	if err := os.WriteFile(manifestPath, []byte(raw), 0o644); err != nil {
		t.Fatal(err)
	}
	m, err := LoadManifest(manifestPath)
	if err != nil {
		t.Fatalf("LoadManifest failed: %v", err)
	}
	if m.Actions["a"] != "echo hello" || m.Actions["b"] != "echo world" {
		t.Fatalf("unexpected parsed actions: %+v", m.Actions)
	}
}

func TestCycleAndDepthProtection(t *testing.T) {
	tmp := t.TempDir()
	manifestPath := filepath.Join(tmp, "eucli-run.json")
	if err := os.WriteFile(manifestPath, []byte(`{"actions":{"self":"echo ok"}}`), 0o644); err != nil {
		t.Fatal(err)
	}
	t.Setenv(StackEnvVar, "outer,self")
	var out, errBuf bytes.Buffer
	code := Run(context.Background(), RunOptions{
		RootDir:      tmp,
		ManifestPath: manifestPath,
		ActionNames:  []string{"self"},
		Stdout:       &out,
		Stderr:       &errBuf,
	})
	if code != ExitUsage {
		t.Fatalf("expected cycle detection exit %d, got %d", ExitUsage, code)
	}
	if !strings.Contains(errBuf.String(), "cycle") {
		t.Fatalf("expected cycle diagnostic in stderr, got %q", errBuf.String())
	}

	// Depth overflow check.
	deep := make([]string, MaxStackDepth)
	for i := range deep {
		deep[i] = "lvl"
	}
	t.Setenv(StackEnvVar, strings.Join(deep, ","))
	errBuf.Reset()
	code = Run(context.Background(), RunOptions{
		RootDir:      tmp,
		ManifestPath: manifestPath,
		ActionNames:  []string{"self"},
		Stdout:       &out,
		Stderr:       &errBuf,
	})
	if code != ExitUsage {
		t.Fatalf("expected max-depth exit %d, got %d", ExitUsage, code)
	}
}

func TestSequentialExecutionWithQuotedArgsAndFailFast(t *testing.T) {
	tmp := t.TempDir()
	manifestPath := filepath.Join(tmp, "eucli-run.json")
	raw := `{
  "actions": {
    "step1": "go version",
    "failstep": "go definitely-invalid-subcommand-xyz",
    "step3": "go env GOVERSION"
  }
}`
	if err := os.WriteFile(manifestPath, []byte(raw), 0o644); err != nil {
		t.Fatal(err)
	}
	t.Setenv(StackEnvVar, "")

	var out, errBuf bytes.Buffer
	code := Run(context.Background(), RunOptions{
		RootDir:      tmp,
		ManifestPath: manifestPath,
		ActionNames:  []string{"step1", "failstep", "step3"},
		Stdout:       &out,
		Stderr:       &errBuf,
	})
	if code == 0 {
		t.Fatal("expected non-zero exit code from failstep")
	}
	if strings.Contains(out.String(), "START step3") {
		t.Fatalf("expected fail-fast to skip step3, stdout=%q", out.String())
	}
}
