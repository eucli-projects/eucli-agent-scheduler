package testdatagen

import (
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"testing"

	"eucli-test-base-devtools/common/toolutil"
)

func newReferenceRegistry() *Registry {
	return NewReferenceRegistry()
}

func TestGenerateDeterminismAndAppendAndClean(t *testing.T) {
	reg := newReferenceRegistry()
	repo := t.TempDir()
	left := filepath.Join(t.TempDir(), "left-out")
	right := filepath.Join(t.TempDir(), "right-out")

	opts := GenerateOptions{
		OutDir:   left,
		RepoRoot: repo,
		Preset:   "showcase",
		Seed:     20261225,
		Scale:    3,
	}
	res1, err := reg.Generate(opts)
	if err != nil {
		t.Fatalf("left generate failed: %v", err)
	}
	opts.OutDir = right
	res2, err := reg.Generate(opts)
	if err != nil {
		t.Fatalf("right generate failed: %v", err)
	}
	if res1.BatchPrefix != "b001" || res2.BatchPrefix != "b001" {
		t.Fatalf("unexpected batch prefixes: %q vs %q", res1.BatchPrefix, res2.BatchPrefix)
	}

	fpLeft, err := toolutil.DirFingerprint(left)
	if err != nil {
		t.Fatal(err)
	}
	fpRight, err := toolutil.DirFingerprint(right)
	if err != nil {
		t.Fatal(err)
	}
	if diffs := toolutil.DiffFingerprints(fpLeft, fpRight); len(diffs) > 0 {
		t.Fatalf("expected deterministic byte equality, diffs: %v", diffs)
	}

	// Append must preserve all prior files and write under b002.
	appendRes, err := reg.Generate(GenerateOptions{
		OutDir:   left,
		RepoRoot: repo,
		Topics:   []string{"stress"},
		Seed:     20261225,
		Scale:    2,
		Append:   true,
	})
	if err != nil {
		t.Fatalf("append generate failed: %v", err)
	}
	if appendRes.BatchPrefix != "b002" {
		t.Fatalf("expected second batch prefix b002, got %q", appendRes.BatchPrefix)
	}
	fpAfter, err := toolutil.DirFingerprint(left)
	if err != nil {
		t.Fatal(err)
	}
	for rel, oldHash := range fpLeft {
		if rel == ManifestFileName {
			continue
		}
		if fpAfter[rel] != oldHash {
			t.Fatalf("append mutated existing file %q", rel)
		}
	}

	// Clean removes marked directory completely.
	if err := Clean(CleanOptions{OutDir: left, RepoRoot: repo}); err != nil {
		t.Fatalf("Clean failed: %v", err)
	}
	if _, err := os.Stat(left); !os.IsNotExist(err) {
		t.Fatalf("expected cleaned directory to be removed, stat err=%v", err)
	}
}

func TestPathSafetyGuardsAndNegativeProofs(t *testing.T) {
	reg := newReferenceRegistry()
	repo := t.TempDir()
	foreign := t.TempDir()
	sentinelFile := filepath.Join(foreign, "precious.txt")
	if err := os.WriteFile(sentinelFile, []byte("do-not-touch"), 0o644); err != nil {
		t.Fatal(err)
	}
	regularFile := filepath.Join(t.TempDir(), "not-a-dir.txt")
	if err := os.WriteFile(regularFile, []byte("file"), 0o644); err != nil {
		t.Fatal(err)
	}
	cwd, err := os.Getwd()
	if err != nil {
		t.Fatal(err)
	}
	home, _ := os.UserHomeDir()
	volRoot := filepath.VolumeName(repo) + string(filepath.Separator)

	protectedCases := []struct {
		name string
		dir  string
	}{
		{"empty", ""},
		{"volume-root", volRoot},
		{"cwd", cwd},
		{"inside-repo", filepath.Join(repo, "sub-data")},
		{"repo-root", repo},
		{"ancestor-of-repo", filepath.Dir(repo)},
		{"regular-file", regularFile},
	}
	if home != "" {
		protectedCases = append(protectedCases, struct {
			name string
			dir  string
		}{"user-home", home})
	}
	if runtime.GOOS == "windows" {
		if sysRoot := os.Getenv("SystemRoot"); sysRoot != "" {
			protectedCases = append(protectedCases, struct {
				name string
				dir  string
			}{"win-system-root", sysRoot})
		}
	} else {
		protectedCases = append(protectedCases, struct {
			name string
			dir  string
		}{"unix-etc", "/etc"})
	}

	for _, tc := range protectedCases {
		t.Run("reject-"+tc.name, func(t *testing.T) {
			if _, gerr := reg.Generate(GenerateOptions{OutDir: tc.dir, RepoRoot: repo, Preset: "minimal"}); gerr == nil {
				t.Fatalf("expected protected dir %q (%s) to be rejected", tc.dir, tc.name)
			}
		})
	}

	// Non-empty unmarked dir must be rejected by fresh, reset, append, and clean without touching foreign file!
	for _, tc := range []struct {
		name string
		opts GenerateOptions
	}{
		{"fresh-non-empty", GenerateOptions{OutDir: foreign, RepoRoot: repo, Preset: "minimal"}},
		{"reset-unmarked", GenerateOptions{OutDir: foreign, RepoRoot: repo, Preset: "minimal", Reset: true}},
		{"append-unmarked", GenerateOptions{OutDir: foreign, RepoRoot: repo, Preset: "minimal", Append: true}},
		{"append-and-reset", GenerateOptions{OutDir: foreign, RepoRoot: repo, Preset: "minimal", Append: true, Reset: true}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			if _, gerr := reg.Generate(tc.opts); gerr == nil {
				t.Fatalf("expected %s to fail", tc.name)
			}
		})
	}
	if err := Clean(CleanOptions{OutDir: foreign, RepoRoot: repo}); err == nil {
		t.Fatal("expected Clean to reject unmarked foreign directory")
	}
	raw, err := os.ReadFile(sentinelFile)
	if err != nil || string(raw) != "do-not-touch" {
		t.Fatalf("foreign file was damaged: err=%v content=%q", err, string(raw))
	}

	// Anti-false-positive: valid path with spaces & Chinese characters must succeed.
	validUnicode := filepath.Join(t.TempDir(), "测试 数据 目录 (v1)")
	if _, err := reg.Generate(GenerateOptions{OutDir: validUnicode, RepoRoot: repo, Preset: "minimal"}); err != nil {
		t.Fatalf("expected valid unicode path with spaces to succeed, got %v", err)
	}

	// POL-01 symlink & dangling-symlink anti-bypass check.
	linkPath := filepath.Join(t.TempDir(), "dangling-escape")
	if err := os.Symlink(filepath.Join(repo, "not-yet-created-escape"), linkPath); err == nil {
		if _, gerr := reg.Generate(GenerateOptions{OutDir: linkPath, RepoRoot: repo, Preset: "minimal"}); gerr == nil {
			t.Fatalf("SECURITY BYPASS: dangling symlink pointing into repo was not rejected!")
		}
	}
}

func TestStandaloneFrozenCorruptCannotMixOrAppend(t *testing.T) {
	reg := newReferenceRegistry()
	repo := t.TempDir()
	out := filepath.Join(t.TempDir(), "corrupt-out")

	if _, err := reg.Generate(GenerateOptions{
		OutDir:   out,
		RepoRoot: repo,
		Topics:   []string{"minimal", "frozen-corrupt-v1"},
	}); err == nil {
		t.Fatal("expected mixing regular topic with standalone frozen topic to fail")
	}

	if _, err := reg.Generate(GenerateOptions{
		OutDir:   out,
		RepoRoot: repo,
		Topics:   []string{"frozen-corrupt-v1"},
	}); err != nil {
		t.Fatalf("standalone frozen topic should generate cleanly: %v", err)
	}

	if _, err := reg.Generate(GenerateOptions{
		OutDir:   out,
		RepoRoot: repo,
		Topics:   []string{"frozen-corrupt-v1"},
		Append:   true,
	}); err == nil || !strings.Contains(err.Error(), "append") {
		t.Fatalf("expected append of standalone frozen topic to be rejected, got %v", err)
	}
}
