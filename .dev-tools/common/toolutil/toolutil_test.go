package toolutil

import (
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"testing"
	"time"
)

func TestResolveBinaryPrecedence(t *testing.T) {
	tmp := t.TempDir()
	cliBin := filepath.Join(tmp, "cli-tool.exe")
	envBin := filepath.Join(tmp, "env-tool.exe")
	if err := os.WriteFile(cliBin, []byte("cli"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(envBin, []byte("env"), 0o755); err != nil {
		t.Fatal(err)
	}

	envKey := "EUCLI_TEST_RESOLVE_BIN"
	t.Setenv(envKey, envBin)

	got, src, err := ResolveBinary(cliBin, envKey, "nonexistent-tool-xyz")
	if err != nil {
		t.Fatalf("expected CLI resolution to succeed, got %v", err)
	}
	if got != cliBin || src != BinarySourceCLI {
		t.Fatalf("expected (%q, %q), got (%q, %q)", cliBin, BinarySourceCLI, got, src)
	}

	got, src, err = ResolveBinary("", envKey, "nonexistent-tool-xyz")
	if err != nil {
		t.Fatalf("expected ENV resolution to succeed, got %v", err)
	}
	if got != envBin || src != BinarySourceEnv {
		t.Fatalf("expected (%q, %q), got (%q, %q)", envBin, BinarySourceEnv, got, src)
	}

	t.Setenv(envKey, "")
	_, _, err = ResolveBinary("", envKey, "definitely-missing-bin-99999")
	if err == nil {
		t.Fatal("expected error when binary cannot be resolved")
	}

	_, _, err = ResolveBinary(filepath.Join(tmp, "missing.exe"), envKey, "go")
	if err == nil {
		t.Fatal("expected explicit missing CLI binary to fail fast without falling back")
	}
}

func TestCanonicalPathAndContainment(t *testing.T) {
	tmp := t.TempDir()
	existing := filepath.Join(tmp, "中文 目录", "sub dir")
	if err := os.MkdirAll(existing, 0o755); err != nil {
		t.Fatal(err)
	}
	futureChild := filepath.Join(existing, "not-yet-created", "leaf")

	canonParent, err := CanonicalPath(existing)
	if err != nil {
		t.Fatalf("CanonicalPath parent failed: %v", err)
	}
	canonChild, err := CanonicalPath(futureChild)
	if err != nil {
		t.Fatalf("CanonicalPath future child failed: %v", err)
	}
	if !IsWithin(canonChild, canonParent) {
		t.Fatalf("expected %q to be within %q", canonChild, canonParent)
	}
	if IsWithin(canonParent, canonChild) {
		t.Fatalf("parent %q must not be within child %q", canonParent, canonChild)
	}
	if !SamePath(canonParent, canonParent) {
		t.Fatalf("expected SamePath true for %q", canonParent)
	}
	if runtime.GOOS == "windows" {
		upper := strings.ToUpper(canonParent)
		if !SamePath(canonParent, upper) {
			t.Fatalf("Windows SamePath must be case-insensitive: %q vs %q", canonParent, upper)
		}
		if !IsWithin(strings.ToUpper(canonChild), strings.ToLower(canonParent)) {
			t.Fatalf("Windows IsWithin must be case-insensitive")
		}
	}
}

func TestAtomicWriteAndDirFingerprint(t *testing.T) {
	tmp := t.TempDir()
	target := filepath.Join(tmp, "nested", "data.json")
	if err := AtomicWriteFile(target, []byte(`{"ok":true}`), 0o644); err != nil {
		t.Fatalf("AtomicWriteFile failed: %v", err)
	}
	fp1, err := DirFingerprint(tmp)
	if err != nil {
		t.Fatalf("DirFingerprint failed: %v", err)
	}
	if len(fp1) != 2 {
		t.Fatalf("expected 1 dir + 1 file = 2 entries in fingerprint, got %d (%v)", len(fp1), fp1)
	}

	if err := AtomicWriteFile(target, []byte(`{"ok":false}`), 0o644); err != nil {
		t.Fatalf("second AtomicWriteFile failed: %v", err)
	}
	fp2, err := DirFingerprint(tmp)
	if err != nil {
		t.Fatalf("second DirFingerprint failed: %v", err)
	}
	diffs := DiffFingerprints(fp1, fp2)
	if len(diffs) == 0 {
		t.Fatal("expected diff after content modification")
	}
}

func TestMergeEnvDeduplicatesCaseInsensitively(t *testing.T) {
	base := []string{"PATH=/usr/bin", "NO_PROXY=old", "AppData=C:\\old"}
	extra := map[string]string{
		"no_proxy": "127.0.0.1,localhost",
		"APPDATA":  "C:\\new",
		"CUSTOM":   "val",
	}
	merged := MergeEnv(base, extra, []string{"PATH"})
	seenNoProxy := 0
	seenAppData := 0
	for _, kv := range merged {
		k, v, _ := strings.Cut(kv, "=")
		switch strings.ToUpper(k) {
		case "PATH":
			t.Fatalf("blocked key PATH should have been stripped: %q", kv)
		case "NO_PROXY":
			seenNoProxy++
			if v != "127.0.0.1,localhost" {
				t.Fatalf("unexpected NO_PROXY value: %q", v)
			}
		case "APPDATA":
			seenAppData++
			if v != "C:\\new" {
				t.Fatalf("unexpected APPDATA value: %q", v)
			}
		}
	}
	if seenNoProxy != 1 || seenAppData != 1 {
		t.Fatalf("expected deduplicated keys, got no_proxy=%d appdata=%d", seenNoProxy, seenAppData)
	}
}

func TestStructuredErrorsFormatting(t *testing.T) {
	te := &TimeoutError{Phase: "startup-probe", Threshold: 5 * time.Second, Elapsed: 5100 * time.Millisecond}
	if !strings.Contains(te.Error(), "startup-probe") || !strings.Contains(te.Error(), "5s") {
		t.Fatalf("TimeoutError must report phase and threshold, got %q", te.Error())
	}
	ge := &GuardError{Category: GuardSecurity, GuardName: "path-guard", Reason: "inside repo", Recovery: "use --out"}
	if !strings.Contains(ge.Error(), string(GuardSecurity)) || !strings.Contains(ge.Error(), "use --out") {
		t.Fatalf("GuardError must report category, reason, and recovery, got %q", ge.Error())
	}
	f := Finding{RuleID: "ISO-01", File: "a.go", Line: 12, Message: "forbidden import", FixHint: "move to common"}
	if !strings.Contains(f.String(), "ISO-01") || !strings.Contains(f.String(), "a.go:12") || !strings.Contains(f.String(), "move to common") {
		t.Fatalf("Finding.String missing required fields: %q", f.String())
	}
}
