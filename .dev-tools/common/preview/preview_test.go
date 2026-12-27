package preview

import (
	"bytes"
	"context"
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

func TestEmitReadyLineAndAtomicReadyFile(t *testing.T) {
	tmp := t.TempDir()
	readyPath := filepath.Join(tmp, "ready.json")
	var stdout bytes.Buffer

	status := ReadyStatus{
		Ready:    true,
		Instance: "demo-01",
		URL:      "http://127.0.0.1:18080/app?a=1&b=2",
		DataDir:  filepath.Join(tmp, "data"),
		PID:      12345,
	}
	if err := EmitReady(&stdout, readyPath, status); err != nil {
		t.Fatalf("EmitReady failed: %v", err)
	}
	line := stdout.String()
	if strings.Count(line, "\n") != 1 {
		t.Fatalf("expected exactly one stdout line, got %q", line)
	}
	if strings.Contains(line, `\u0026`) {
		t.Fatalf("HTML escaping must be disabled in JSON output: %q", line)
	}

	raw, err := os.ReadFile(readyPath)
	if err != nil {
		t.Fatalf("ready file not written: %v", err)
	}
	var parsed ReadyStatus
	if err := json.Unmarshal(raw, &parsed); err != nil {
		t.Fatalf("ready file invalid JSON: %v", err)
	}
	if parsed.URL != status.URL || parsed.Instance != status.Instance {
		t.Fatalf("round-trip mismatch: %+v", parsed)
	}
}

func TestValidateInstanceName(t *testing.T) {
	if err := ValidateInstanceName("demo-01_a"); err != nil {
		t.Fatalf("valid instance name rejected: %v", err)
	}
	for _, bad := range []string{"", "../escape", "bad/name", "has space"} {
		if err := ValidateInstanceName(bad); err == nil {
			t.Fatalf("expected invalid instance name %q to be rejected", bad)
		}
	}
}

func TestWatchStopSignalOnStopLineAndEOF(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
	defer cancel()

	reason := WaitStopSignal(ctx, strings.NewReader("hello\nstop\n"), true)
	if reason != "stdin-stop" {
		t.Fatalf("expected stdin-stop, got %q", reason)
	}

	reason = WaitStopSignal(ctx, strings.NewReader(""), true)
	if reason != "stdin-eof" {
		t.Fatalf("expected stdin-eof, got %q", reason)
	}
}
