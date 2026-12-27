package main

import (
	"bytes"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"eucli-test-base-devtools/common/toolutil"
)

func TestVerifyDocCheckHelpAndArgs(t *testing.T) {
	var out, errBuf bytes.Buffer
	if code := run([]string{"--help"}, &out, &errBuf); code != 0 {
		t.Fatalf("expected --help exit 0, got %d", code)
	}
	if code := run([]string{"--mode", "invalid"}, &out, &errBuf); code != 2 {
		t.Fatalf("expected invalid mode exit 2, got %d", code)
	}
	if code := run([]string{"--max-depth", "-2"}, &out, &errBuf); code != 2 {
		t.Fatalf("expected invalid max-depth exit 2, got %d", code)
	}
}

// TestNegativeProofTwoHopAndDeadLink drives real edm against an isolated temp directory
// containing both a 2-hop buried doc AND a dead link, asserting non-zero exit and both findings.
func TestNegativeProofTwoHopAndDeadLink(t *testing.T) {
	if _, _, err := toolutil.ResolveBinary("", edmEnvVar, "edm"); err != nil {
		if strings.EqualFold(os.Getenv("CI"), "true") {
			t.Fatalf("edm MUST be installed in CI: %v", err)
		}
		t.Skip("edm not found via EDM_BIN or PATH")
	}
	tmp := t.TempDir()
	if err := os.MkdirAll(filepath.Join(tmp, "docs"), 0o755); err != nil {
		t.Fatal(err)
	}
	rootMD := "# Demo\n\n- [Docs](docs/README.md)\n- [Broken](docs/missing.md)\n"
	docsIndex := "# Docs\n\n- [Deep](deep.md)\n"
	deepMD := "# Deep\n\nBuried at hop 2.\n"

	if err := os.WriteFile(filepath.Join(tmp, "README.md"), []byte(rootMD), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(tmp, "docs", "README.md"), []byte(docsIndex), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(tmp, "docs", "deep.md"), []byte(deepMD), 0o644); err != nil {
		t.Fatal(err)
	}

	var out, errBuf bytes.Buffer
	code := run([]string{"--root", tmp, "--mode", "source", "--strict"}, &out, &errBuf)
	if code == 0 {
		t.Fatalf("expected negative-proof doc check to fail, got exit 0; stdout=%q", out.String())
	}
	combined := strings.ToLower(out.String() + "\n" + errBuf.String())
	if !strings.Contains(combined, "depth") && !strings.Contains(combined, "hop") {
		t.Fatalf("expected 2-hop depth violation in edm output, got:\n%s", combined)
	}
	if !strings.Contains(combined, "dead") && !strings.Contains(combined, "missing.md") {
		t.Fatalf("expected dead-link violation in edm output, got:\n%s", combined)
	}
}
