package main

import (
	"bytes"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"eucli-test-base-devtools/common/toolutil"
)

func TestConfigUseDefaultValidation(t *testing.T) {
	tmp := t.TempDir()
	badCfg := filepath.Join(tmp, ".gitleaks.toml")
	if err := os.WriteFile(badCfg, []byte("# [extend]\n# useDefault = true\n[allowlist]\ndescription = \"x\"\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := verifyGitleaksConfigUsesDefault(badCfg); err == nil {
		t.Fatal("expected commented [extend] useDefault to be rejected")
	}

	goodCfg := filepath.Join(tmp, "good.toml")
	if err := os.WriteFile(goodCfg, []byte("[extend]\nuseDefault = true\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := verifyGitleaksConfigUsesDefault(goodCfg); err != nil {
		t.Fatalf("expected valid config to pass, got %v", err)
	}
}

// TestNegativeProofSyntheticSecretRedacted constructs a high-confidence synthetic trap
// credential via runtime string concatenation in an isolated temp dir, scans it using
// the repo's exact .gitleaks.toml, and asserts non-zero exit + rule hit + full redaction.
func TestNegativeProofSyntheticSecretRedacted(t *testing.T) {
	if _, _, err := toolutil.ResolveBinary("", gitleaksEnvVar, "gitleaks"); err != nil {
		if strings.EqualFold(os.Getenv("CI"), "true") {
			t.Fatalf("gitleaks MUST be installed in CI: %v", err)
		}
		t.Skip("gitleaks not found via GITLEAKS_BIN or PATH")
	}
	repoCfg, err := filepath.Abs(filepath.Join("..", "..", "..", ".gitleaks.toml"))
	if err != nil {
		t.Fatal(err)
	}

	tmp := t.TempDir()
	// Runtime concatenation ensures test source never embeds a literal credential.
	trap := "gh" + "p_" + "A1b2C3d4E5f6G7h8I9j0K1l2M3n4O5p6Q7r8"
	if err := os.WriteFile(filepath.Join(tmp, "trap.env"), []byte("TOKEN="+trap+"\n"), 0o644); err != nil {
		t.Fatal(err)
	}

	var out, errBuf bytes.Buffer
	code := run([]string{"--root", tmp, "--config", repoCfg, "--mode", "dir"}, &out, &errBuf)
	if code == 0 {
		t.Fatalf("expected synthetic trap secret to fail scan, got exit 0")
	}
	combined := out.String() + "\n" + errBuf.String()
	if !strings.Contains(strings.ToLower(combined), "github-pat") {
		t.Fatalf("expected github-pat rule hit in output, got:\n%s", combined)
	}
	if strings.Contains(combined, trap) {
		t.Fatalf("SECURITY VIOLATION: raw trap secret leaked unredacted in output!")
	}
}
