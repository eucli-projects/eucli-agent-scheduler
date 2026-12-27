package toolutil

import (
	"go/parser"
	"go/token"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestResolveExistingDirAndPathFileExists(t *testing.T) {
	dir := t.TempDir()
	file := filepath.Join(dir, "sample.txt")
	if err := os.WriteFile(file, []byte("ok"), 0o644); err != nil {
		t.Fatal(err)
	}

	if !PathFileExists(file) {
		t.Fatalf("expected PathFileExists true for %s", file)
	}
	if PathFileExists(dir) {
		t.Fatalf("expected PathFileExists false for directory %s", dir)
	}
	if PathFileExists(filepath.Join(dir, "missing")) {
		t.Fatal("expected PathFileExists false for missing path")
	}

	got, err := ResolveExistingDir(dir)
	if err != nil || got == "" {
		t.Fatalf("ResolveExistingDir valid dir failed: got=%q err=%v", got, err)
	}
	if _, err := ResolveExistingDir(file); err == nil {
		t.Fatal("expected ResolveExistingDir to fail on regular file")
	}
	if _, err := ResolveExistingDir(filepath.Join(dir, "missing")); err == nil {
		t.Fatal("expected ResolveExistingDir to fail on nonexistent dir")
	}
}

func TestSortFindingsAndSourceScanHelpers(t *testing.T) {
	findings := []Finding{
		{RuleID: "B-01", File: "b.go", Line: 2, Message: "m2"},
		{RuleID: "A-01", File: "z.go", Line: 10, Message: "m1"},
		{RuleID: "A-01", File: "a.go", Line: 5, Message: "b"},
		{RuleID: "A-01", File: "a.go", Line: 5, Message: "a"},
	}
	SortFindings(findings)
	if findings[0].RuleID != "A-01" || findings[0].File != "a.go" || findings[0].Message != "a" || findings[3].RuleID != "B-01" {
		t.Fatalf("unexpected finding order: %+v", findings)
	}

	if !IsIgnoredWalkDir("node_modules") || !IsIgnoredWalkDir("target") || IsIgnoredWalkDir("src") {
		t.Fatal("unexpected IsIgnoredWalkDir result")
	}
	if !IsJSTSExt(".mjs") || !IsJSTSExt(".tsx") || IsJSTSExt(".go") {
		t.Fatal("unexpected IsJSTSExt result")
	}

	if got := StripYAMLComment(`url: "https://a#b" # trailing`); got != `url: "https://a#b"` {
		t.Fatalf("StripYAMLComment failed: %q", got)
	}

	src := "const u = 'https://a//b'; // comment\n/* multi\nline */ const x = 1;"
	clean := StripJSCommentsPreserveNewlines(src)
	if strings.Contains(clean, "comment") || strings.Contains(clean, "multi") {
		t.Fatalf("comments were not stripped: %q", clean)
	}
	if !strings.Contains(clean, "https://a//b") || strings.Count(clean, "\n") != 2 {
		t.Fatalf("strings or line count corrupted: %q", clean)
	}

	fset := token.NewFileSet()
	file, err := parser.ParseFile(fset, "sample.go", `package p
import (
	"net/http"
	t "time"
	"math/rand/v2"
)
`, 0)
	if err != nil {
		t.Fatal(err)
	}
	aliases := BuildGoImportAliasMap(file)
	if aliases["http"] != "net/http" || aliases["t"] != "time" || aliases["rand"] != "math/rand/v2" {
		t.Fatalf("unexpected import alias map: %+v", aliases)
	}
}
