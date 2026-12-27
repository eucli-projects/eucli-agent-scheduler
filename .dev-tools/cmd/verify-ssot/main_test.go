package main

import (
	"bytes"
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"eucli-test-base-devtools/common/toolutil"
)

func writeTestFile(t *testing.T, root, rel, content string) {
	t.Helper()
	full := filepath.Join(root, filepath.FromSlash(rel))
	if err := os.MkdirAll(filepath.Dir(full), 0o755); err != nil {
		t.Fatalf("mkdir %s: %v", rel, err)
	}
	if err := os.WriteFile(full, []byte(content), 0o644); err != nil {
		t.Fatalf("write %s: %v", rel, err)
	}
}

func TestVerifySSOTZeroManifestsPassesWithBaselineNotice(t *testing.T) {
	dir := t.TempDir()
	var stdout, stderr bytes.Buffer
	code := run([]string{"--root", dir}, &stdout, &stderr)
	if code != 0 {
		t.Fatalf("expected exit 0, got %d (stderr=%q)", code, stderr.String())
	}
	if stderr.Len() != 0 {
		t.Fatalf("expected empty stderr, got %q", stderr.String())
	}
	out := stdout.String()
	if !strings.Contains(out, "[verify-ssot] PASS") {
		t.Fatalf("expected PASS banner, got:\n%s", out)
	}
	if !strings.Contains(out, "[verify-ssot] 模板基线提示（通用基线已通过，仍须按本仓定制）：") {
		t.Fatalf("expected baseline notice banner, got:\n%s", out)
	}
	if !strings.Contains(out, "    5. 派生索引与缓存：") {
		t.Fatalf("expected 5 numbered checklist items, got:\n%s", out)
	}
}

func TestVerifySSOTSingleManifestPasses(t *testing.T) {
	dir := t.TempDir()
	writeTestFile(t, dir, "eucli-templates.json", `{
  "schemaVersion": 1,
  "self": { "name": "demo-template", "version": "0.7.0" },
  "templates": { "eucli-repo-base": "0.1.0" }
}`)
	var stdout, stderr bytes.Buffer
	code := run([]string{"--root", dir, "--json"}, &stdout, &stderr)
	if code != 0 {
		t.Fatalf("expected exit 0, got %d (stderr=%q)", code, stderr.String())
	}
	var rep ssotReport
	if err := json.Unmarshal(stdout.Bytes(), &rep); err != nil {
		t.Fatalf("invalid JSON: %v\n%s", err, stdout.String())
	}
	if !rep.Passed || rep.Status != "template_baseline" || rep.Version != "0.7.0" {
		t.Fatalf("unexpected report: %+v", rep)
	}
	if len(rep.Checked) != 1 || rep.Checked[0].File != "eucli-templates.json" || rep.Checked[0].Field != "self.version" {
		t.Fatalf("unexpected checked sources: %+v", rep.Checked)
	}
	if len(rep.Checklist) != 5 {
		t.Fatalf("expected 5 checklist items, got %d", len(rep.Checklist))
	}
	// Also verify compatibility with toolutil.BaselineNoticeReport.
	var notice toolutil.BaselineNoticeReport
	if err := json.Unmarshal(stdout.Bytes(), &notice); err != nil {
		t.Fatalf("should also unmarshal into BaselineNoticeReport: %v", err)
	}
	if notice.Name != "verify-ssot" || notice.Status != "template_baseline" || len(notice.Checklist) != 5 {
		t.Fatalf("unexpected BaselineNoticeReport projection: %+v", notice)
	}
}

func TestVerifySSOTMultiManifestAllMatchPasses(t *testing.T) {
	dir := t.TempDir()
	writeTestFile(t, dir, "eucli-templates.json", `{"schemaVersion":1,"self":{"name":"multi","version":"1.2.3"},"templates":{}}`)
	writeTestFile(t, dir, "version.json", `{"version":"1.2.3"}`)
	writeTestFile(t, dir, "release.json", `{"version":"1.2.3"}`)
	writeTestFile(t, dir, "package.json", `{"name":"multi","version":"1.2.3"}`)
	writeTestFile(t, dir, "src-tauri/tauri.conf.json", `{"version":"1.2.3"}`)
	writeTestFile(t, dir, "src-tauri/tauri.conf.dev.json", `{"version":"1.2.3"}`)
	writeTestFile(t, dir, "src-tauri/Cargo.toml", "[package]\nname = \"app\"\nversion = \"1.2.3\"\n\n[dependencies]\nserde = { version = \"1.0\" }\n")
	writeTestFile(t, dir, "Cargo.toml", "[package]\nname = \"root\"\nversion = '1.2.3'\n\n[workspace.dependencies]\ntokio = { version = \"1.40\" }\n")
	writeTestFile(t, dir, "pyproject.toml", "[project]\nname = \"pyapp\"\nversion = \"1.2.3\"\n\n[tool.poetry]\nversion = \"9.9.9\"\n")

	var stdout, stderr bytes.Buffer
	code := run([]string{"--root", dir, "--json"}, &stdout, &stderr)
	if code != 0 {
		t.Fatalf("expected exit 0, got %d (stderr=%q stdout=%q)", code, stderr.String(), stdout.String())
	}
	var rep ssotReport
	if err := json.Unmarshal(stdout.Bytes(), &rep); err != nil {
		t.Fatalf("invalid JSON: %v\n%s", err, stdout.String())
	}
	if !rep.Passed || rep.Version != "1.2.3" || len(rep.Checked) != 9 {
		t.Fatalf("expected 9 matching manifests at 1.2.3, got %+v", rep)
	}
}

func TestVerifySSOTMismatchFailsExit1(t *testing.T) {
	dir := t.TempDir()
	writeTestFile(t, dir, "package.json", `{"name":"demo","version":"1.0.0"}`)
	writeTestFile(t, dir, "src-tauri/Cargo.toml", "[package]\nname = \"demo\"\nversion = \"1.0.1\"\n")
	writeTestFile(t, dir, "src-tauri/tauri.conf.json", `{"version":"1.0.0"}`)

	var stdout, stderr bytes.Buffer
	code := run([]string{"--root", dir}, &stdout, &stderr)
	if code != 1 {
		t.Fatalf("expected exit 1 on mismatch, got %d (stdout=%q stderr=%q)", code, stdout.String(), stderr.String())
	}
	if stdout.Len() != 0 {
		t.Fatalf("expected no baseline notice on failure, got stdout=%q", stdout.String())
	}
	errOut := stderr.String()
	for _, want := range []string{"SSOT-02", "package.json", "1.0.0", "src-tauri/Cargo.toml", "1.0.1"} {
		if !strings.Contains(errOut, want) {
			t.Fatalf("expected mismatch report to contain %q, got:\n%s", want, errOut)
		}
	}

	stdout.Reset()
	stderr.Reset()
	code = run([]string{"--root", dir, "--json"}, &stdout, &stderr)
	if code != 1 {
		t.Fatalf("expected exit 1 for --json mismatch, got %d (stderr=%q)", code, stderr.String())
	}
	var rep ssotReport
	if err := json.Unmarshal(stdout.Bytes(), &rep); err != nil {
		t.Fatalf("invalid JSON: %v\n%s", err, stdout.String())
	}
	if rep.Passed || rep.Status != "failed" || len(rep.Findings) == 0 || len(rep.Checked) != 3 {
		t.Fatalf("unexpected JSON mismatch report: %+v", rep)
	}
}

func TestVerifySSOTNonTemplateEucliTemplatesSkipped(t *testing.T) {
	dir := t.TempDir()
	// Downstream non-template repo has no `self` field at all.
	writeTestFile(t, dir, "eucli-templates.json", `{
  "schemaVersion": 1,
  "templates": { "eucli-repo-base": "0.1.0", "eucli-test-base": "0.7.0" }
}`)
	writeTestFile(t, dir, "package.json", `{"name":"app","version":"2.5.0"}`)
	writeTestFile(t, dir, "version.json", `{"version":"2.5.0"}`)

	var stdout, stderr bytes.Buffer
	code := run([]string{"--root", dir, "--json"}, &stdout, &stderr)
	if code != 0 {
		t.Fatalf("expected exit 0, got %d (stderr=%q stdout=%q)", code, stderr.String(), stdout.String())
	}
	var rep ssotReport
	if err := json.Unmarshal(stdout.Bytes(), &rep); err != nil {
		t.Fatalf("invalid JSON: %v", err)
	}
	if !rep.Passed || rep.Version != "2.5.0" || len(rep.Checked) != 2 {
		t.Fatalf("expected eucli-templates.json without self to be skipped, got %+v", rep)
	}

	// Empty self.version should also be skipped cleanly.
	writeTestFile(t, dir, "eucli-templates.json", `{"schemaVersion":1,"self":{"name":"x","version":""},"templates":{}}`)
	stdout.Reset()
	stderr.Reset()
	if code := run([]string{"--root", dir, "--json"}, &stdout, &stderr); code != 0 {
		t.Fatalf("expected exit 0 when self.version is empty, got %d", code)
	}
}

func TestVerifySSOTTOMLSectionAwarenessAndWorkspaceInheritance(t *testing.T) {
	dir := t.TempDir()
	writeTestFile(t, dir, "package.json", `{"private":true}`)
	writeTestFile(t, dir, "Cargo.toml", `
[workspace]
members = ["crates/a"]

[workspace.dependencies]
serde = { version = "1.0.200" }
version = "9.9.9"

[dependencies]
version = "8.8.8"
`)
	writeTestFile(t, dir, "src-tauri/Cargo.toml", `
[package]
name = "ws-member"
version.workspace = true
description = """
[package]
version = "7.7.7"
"""

[dependencies]
tauri = { version = "2.13" }
`)
	writeTestFile(t, dir, "pyproject.toml", `
[tool.ruff]
line-length = 100

[project]
name = "py-pkg"
version = "3.1.4"
description = '''
[project]
version = "0.0.1"
'''

[project.dependencies]
version = "0.0.2"
`)
	writeTestFile(t, dir, "version.json", `{"version":"3.1.4"}`)

	var stdout, stderr bytes.Buffer
	code := run([]string{"--root", dir, "--json"}, &stdout, &stderr)
	if code != 0 {
		t.Fatalf("expected exit 0, got %d (stderr=%q stdout=%q)", code, stderr.String(), stdout.String())
	}
	var rep ssotReport
	if err := json.Unmarshal(stdout.Bytes(), &rep); err != nil {
		t.Fatalf("invalid JSON: %v", err)
	}
	if !rep.Passed || rep.Version != "3.1.4" || len(rep.Checked) != 2 {
		t.Fatalf("expected only version.json and pyproject.toml [project].version, got %+v", rep)
	}

	// Also verify inline table version = { workspace = true } is cleanly skipped.
	writeTestFile(t, dir, "src-tauri/Cargo.toml", "[package]\nname = \"ws-member\"\nversion = { workspace = true }\n")
	stdout.Reset()
	stderr.Reset()
	if code := run([]string{"--root", dir, "--json"}, &stdout, &stderr); code != 0 {
		t.Fatalf("expected inline table workspace version to skip cleanly, got %d (stdout=%q stderr=%q)", code, stdout.String(), stderr.String())
	}
}

func TestVerifySSOTMalformedManifestFailFast(t *testing.T) {
	cases := []struct {
		name    string
		file    string
		content string
	}{
		{name: "broken json", file: "package.json", content: `{"version": "1.0.0"`},
		{name: "non-object json", file: "version.json", content: `["1.0.0"]`},
		{name: "non-string version", file: "release.json", content: `{"version": 123}`},
		{name: "broken self in templates", file: "eucli-templates.json", content: `{"schemaVersion":1,"self":"oops"}`},
		{name: "broken toml header", file: "Cargo.toml", content: "[package\nversion = \"1.0.0\"\n"},
		{name: "unclosed toml string", file: "src-tauri/Cargo.toml", content: "[package]\nversion = \"1.0.0\n"},
		{name: "non-string toml version", file: "pyproject.toml", content: "[project]\nversion = 123\n"},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			dir := t.TempDir()
			writeTestFile(t, dir, tc.file, tc.content)
			var stdout, stderr bytes.Buffer
			code := run([]string{"--root", dir}, &stdout, &stderr)
			if code != 1 {
				t.Fatalf("expected exit 1 for %s, got %d (stdout=%q stderr=%q)", tc.name, code, stdout.String(), stderr.String())
			}
			if !strings.Contains(stderr.String(), "SSOT-01") || !strings.Contains(stderr.String(), tc.file) {
				t.Fatalf("expected SSOT-01 finding referencing %s, got:\n%s", tc.file, stderr.String())
			}
		})
	}
}

func TestVerifySSOTFlagsAndSelfRepoPass(t *testing.T) {
	var stdout, stderr bytes.Buffer
	if code := run([]string{"--help"}, &stdout, &stderr); code != 0 {
		t.Fatalf("expected exit 0 on --help, got %d (stderr=%q)", code, stderr.String())
	}
	if !strings.Contains(stdout.String(), "verify-ssot") || !strings.Contains(stdout.String(), "-root") {
		t.Fatalf("unexpected help output:\n%s", stdout.String())
	}

	for _, badArgs := range [][]string{
		{"--unknown"},
		{"extra-arg"},
		{"--root", filepath.Join(t.TempDir(), "does-not-exist")},
	} {
		stdout.Reset()
		stderr.Reset()
		if code := run(badArgs, &stdout, &stderr); code != 2 {
			t.Fatalf("expected exit 2 for %v, got %d (stdout=%q stderr=%q)", badArgs, code, stdout.String(), stderr.String())
		}
	}

	stdout.Reset()
	stderr.Reset()
	if code := run([]string{"--root", "../../.."}, &stdout, &stderr); code != 0 {
		t.Fatalf("expected self-repo pass, got %d (stdout=%q stderr=%q)", code, stdout.String(), stderr.String())
	}
	if !strings.Contains(stdout.String(), "eucli-templates.json") {
		t.Fatalf("expected self-repo output to report eucli-templates.json, got:\n%s", stdout.String())
	}
}
