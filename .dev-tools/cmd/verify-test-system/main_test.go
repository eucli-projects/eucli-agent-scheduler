package main

import (
	"bytes"
	"encoding/json"
	"os"
	"path/filepath"
	"testing"

	"eucli-test-base-devtools/common/toolutil"
)

func TestSelfRepoPassesMetaAuditCleanly(t *testing.T) {
	var out, errBuf bytes.Buffer
	if code := run([]string{"--help"}, &out, &errBuf); code != 0 {
		t.Fatalf("expected --help exit 0, got %d", code)
	}
	out.Reset()
	errBuf.Reset()
	code := run([]string{"--root", "../../..", "--json"}, &out, &errBuf)
	if code != 0 {
		t.Fatalf("eucli-test-base itself MUST pass verify-test-system cleanly (code=%d):\n%s\n%s", code, out.String(), errBuf.String())
	}
}

func writeMiniFile(t *testing.T, root, rel, content string) {
	t.Helper()
	p := filepath.Join(root, filepath.FromSlash(rel))
	if err := os.MkdirAll(filepath.Dir(p), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(p, []byte(content), 0o644); err != nil {
		t.Fatal(err)
	}
}

func seedValidMiniRepo(t *testing.T) string {
	t.Helper()
	root := t.TempDir()
	write := func(rel, content string) {
		p := filepath.Join(root, filepath.FromSlash(rel))
		if err := os.MkdirAll(filepath.Dir(p), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(p, []byte(content), 0o644); err != nil {
			t.Fatal(err)
		}
	}

	write("go.mod", "module sampleapp\n\ngo 1.24\n")
	write("pkg/pub/pub.go", "package pub\n\nfunc Hello() string { return \"hi\" }\n")
	write(".gitattributes", "* text=auto eol=lf\n*.cmd text eol=crlf\n*.bat text eol=crlf\n*.ps1 text eol=crlf\n*.vbs text eol=crlf\n")
	write(".gitleaks.toml", "[extend]\nuseDefault = true\n\n[allowlist]\ndescription = \"cache only\"\npaths = ['''\\.tmp/''']\n")
	write(".golangci.yml", validGolangciYAML())
	write(".dev-tools/go.mod", "module sampleapp-devtools\n\ngo 1.24\n")
	write(".dev-tools/.golangci.yml", validGolangciYAML())
	write("eucli-run.json", `{"actions":{"verify-static":"a","verify-unit":"b","verify-fast":"c","verify-all":"ci-route","verify-all-local":"d"}}`)
	write("eucli-templates.json", `{"schemaVersion":1,"templates":{"eucli-repo-base":"0.1.0","eucli-test-base":"0.1.0"}}`)
	write(".github/workflows/doc-check.yml", "name: Doc\non:\n  push:\njobs:\n  doc:\n    uses: org/repo/.github/workflows/reusable-doc-check.yml@main\n")
	write(".github/workflows/ci.yml", "name: CI\non:\n  push:\n    paths-ignore:\n      - '**/*.md'\njobs:\n  t:\n    steps:\n      - uses: actions/checkout@v4\n        with:\n          fetch-depth: 0\n")
	write("README.md", "# Sample\n- [Docs](docs/README.md)\n- [Dev](.dev-tools/README.md)\n- [Common](.dev-tools/common/README.md)\n- [Run](.dev-tools/cmd/run-actions/README.md)\n- [DocCheck](.dev-tools/cmd/verify-doc-check/README.md)\n- [Sec](.dev-tools/cmd/verify-secret-scan/README.md)\n")
	write("docs/README.md", "# Docs\n")
	write(".dev-tools/README.md", "# DevTools\n")
	write(".dev-tools/common/README.md", "# Common\n")
	write(".dev-tools/cmd/run-actions/README.md", "# Run\n")
	write(".dev-tools/cmd/run-actions/main.go", "package main\nfunc main() {}\n")
	write(".dev-tools/cmd/verify-doc-check/README.md", "# DocCheck\n")
	write(".dev-tools/cmd/verify-doc-check/main.go", "package main\nimport \"os\"\nfunc main() { _ = os.Getenv(\"EDM_BIN\"); _ = \"LookPath\" }\n")
	write(".dev-tools/cmd/verify-doc-check/main_test.go", "package main\n// TempDir depth dead\n")
	write(".dev-tools/cmd/verify-secret-scan/README.md", "# Sec\n")
	write(".dev-tools/cmd/verify-secret-scan/main.go", "package main\nfunc main() { _ = \"--redact\" }\n")
	write(".dev-tools/cmd/verify-secret-scan/main_test.go", "package main\n// TempDir .gitleaks.toml\n")

	if f := auditRepo(root); len(f) > 0 {
		t.Fatalf("seedValidMiniRepo should start with 0 findings, got: %v", f)
	}
	return root
}

func validGolangciYAML() string {
	return `version: "2"
linters:
  default: none
  enable:
    - govet
    - errcheck
    - staticcheck
    - unused
    - ineffassign
    - bodyclose
    - nilerr
    - errorlint
    - unconvert
    - misspell
    - nestif
    - gocognit
    - depguard
    - forbidigo
  settings:
    depguard:
      rules:
        r:
          deny:
            - pkg: "sampleapp-devtools/cmd/"
              desc: "no cross cmd import"
    forbidigo:
      forbid:
        - pattern: '^time\.Sleep$'
          msg: "no bare sleep"
`
}

func assertHitsRule(t *testing.T, root, ruleID string) {
	t.Helper()
	var out, errBuf bytes.Buffer
	code := run([]string{"--root", root, "--json"}, &out, &errBuf)
	if code == 0 {
		t.Fatalf("expected rule %s violation to fail with non-zero exit, got 0", ruleID)
	}
	var payload struct {
		Findings []toolutil.Finding `json:"findings"`
	}
	if err := json.Unmarshal(out.Bytes(), &payload); err != nil {
		t.Fatalf("invalid JSON output: %v\n%s", err, out.String())
	}
	for _, f := range payload.Findings {
		if f.RuleID == ruleID {
			if f.File == "" || f.FixHint == "" {
				t.Fatalf("finding %s missing File or FixHint: %+v", ruleID, f)
			}
			return
		}
	}
	t.Fatalf("expected rule %s in findings, got: %+v", ruleID, payload.Findings)
}

func TestNegativeProofEveryMetaRule(t *testing.T) {
	writeFile := func(t *testing.T, root, rel, content string) {
		t.Helper()
		p := filepath.Join(root, filepath.FromSlash(rel))
		if err := os.MkdirAll(filepath.Dir(p), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(p, []byte(content), 0o644); err != nil {
			t.Fatal(err)
		}
	}

	cases := []struct {
		rule   string
		mutate func(t *testing.T, root string)
	}{
		{"ISO-01", func(t *testing.T, r string) {
			writeFile(t, r, "pkg/bad/bad.go", "package bad\nimport _ \"sampleapp-devtools/common/x\"\n")
		}},
		{"ISO-02", func(t *testing.T, r string) {
			writeFile(t, r, ".dev-tools/cmd/verify-doc-check/bad.go", "package main\nimport _ \"sampleapp-devtools/cmd/verify-secret-scan\"\n")
		}},
		{"ISO-03", func(t *testing.T, r string) {
			writeFile(t, r, ".dev-tools/cmd/verify-doc-check/bad.go", "package main\nimport _ \"sampleapp/internal/secret\"\n")
		}},
		{"ATOM-01", func(t *testing.T, r string) {
			writeFile(t, r, ".dev-tools/cmd/verify-libonly/lib.go", "package verifylib\nfunc Check() {}\n")
		}},
		{"ATOM-03", func(t *testing.T, r string) {
			writeFile(t, r, ".dev-tools/cmd/run-actions/bad.go", "package main\nimport _ \"sampleapp-devtools/cmd/verify-doc-check\"\n")
		}},
		{"ATOM-04", func(t *testing.T, r string) {
			writeFile(t, r, ".dev-tools/seed.sqlite", "fake-db")
		}},
		{"DATA-06", func(t *testing.T, r string) {
			writeFile(t, r, ".dev-tools/common/testdatagen/bad.go", "package testdatagen\nimport \"time\"\nfunc f() { _ = time.Now() }\n")
		}},
		{"DATA-08", func(t *testing.T, r string) {
			writeFile(t, r, ".dev-tools/common/testdatagen/frozen/v1.go", "package frozen\nimport _ \"sampleapp/pkg/pub\"\n")
		}},
		{"LINT-02", func(t *testing.T, r string) {
			_ = os.Remove(filepath.Join(r, ".golangci.yml"))
		}},
		{"LINT-03", func(t *testing.T, r string) {
			writeFile(t, r, ".golangci.yml", "version: \"2\"\nlinters:\n  enable:\n    - govet\n")
		}},
		{"LINT-04", func(t *testing.T, r string) {
			writeFile(t, r, "pkg/pub/sleep.go", "package pub\nimport \"time\"\nfunc slow() { time."+"Sleep(time.Millisecond) }\n")
		}},
		{"LINT-05", func(t *testing.T, r string) {
			writeFile(t, r, ".golangci.yml", validGolangciYAML()+"\n  exclusions:\n    rules:\n      - linters: [bodyclose]\n        path: 'test/'\n")
		}},
		{"LINT-06", func(t *testing.T, r string) {
			writeFile(t, r, "pkg/pub/nolint.go", "package pub\n//nolint:bodyclose // even with comment banned\nfunc x() {}\n")
		}},
		{"LINT-08", func(t *testing.T, r string) {
			writeFile(t, r, ".dev-tools/cmd/verify-notest/main.go", "package main\nfunc main() {}\n")
		}},
		{"TIME-01", func(t *testing.T, r string) {
			writeFile(t, r, ".dev-tools/cmd/verify-doc-check/badtime.go", "package main\nimport (\"context\"; \"time\")\nfunc f() { _, c := context.WithTimeout(context.Background(), 30*time.Second); c() }\n")
		}},
		{"SEC-01", func(t *testing.T, r string) {
			_ = os.RemoveAll(filepath.Join(r, ".dev-tools", "cmd", "verify-secret-scan"))
		}},
		{"SEC-02", func(t *testing.T, r string) {
			writeFile(t, r, ".dev-tools/cmd/verify-secret-scan/main.go", "package main\nfunc main() {}\n")
		}},
		{"SEC-03", func(t *testing.T, r string) {
			writeFile(t, r, ".gitleaks.toml", "[allowlist]\ndescription = \"x\"\n")
		}},
		{"SEC-04", func(t *testing.T, r string) {
			writeFile(t, r, ".gitleaks.toml", "[extend]\nuseDefault = true\n\n[allowlist]\ndescription = \"\"\npaths = ['''foo''']\n")
		}},
		{"SEC-05", func(t *testing.T, r string) {
			writeFile(t, r, ".gitleaks.toml", "[extend]\nuseDefault = true\n\n[allowlist]\ndescription = \"bad\"\npaths = [\n  '''(?:^|[\\\\/])tests[\\\\/]''',\n]\n")
		}},
		{"SEC-06", func(t *testing.T, r string) {
			writeFile(t, r, "pkg/pub/allow.go", "package pub\n// "+gitleaksAllowToken+"\nconst v = 1\n")
		}},
		{"SEC-07", func(t *testing.T, r string) {
			writeFile(t, r, ".dev-tools/cmd/verify-secret-scan/main_test.go", "package main\n")
		}},
		{"DOC-01", func(t *testing.T, r string) {
			writeFile(t, r, "launch/.gitkeep", "")
		}},
		{"DOC-02", func(t *testing.T, r string) {
			writeFile(t, r, "docs/README.md", "# Docs\n- [Missing](missing.md)\n")
		}},
		{"DOC-03", func(t *testing.T, r string) {
			writeFile(t, r, "docs/Bad_Name.md", "# Bad\n")
		}},
		{"DOC-04", func(t *testing.T, r string) {
			writeFile(t, r, "docs/README.md", "# Docs\n- [Bad](../management/README.md)\n")
		}},
		{"DOC-05", func(t *testing.T, r string) {
			writeFile(t, r, "AGENTS.md", "# bad\n")
		}},
		{"DOC-06", func(t *testing.T, r string) {
			writeFile(t, r, ".dev-tools/cmd/verify-doc-check/main.go", "package main\nfunc main() {}\n")
		}},
		{"DOC-07", func(t *testing.T, r string) {
			writeFile(t, r, ".dev-tools/cmd/verify-doc-check/main_test.go", "package main\n")
		}},
		{"DOC-08", func(t *testing.T, r string) {
			_ = os.Remove(filepath.Join(r, ".github", "workflows", "doc-check.yml"))
		}},
		{"DOC-09", func(t *testing.T, r string) {
			writeFile(t, r, ".github/workflows/ci.yml", "name: CI\non:\n  push:\njobs:\n  t:\n    steps:\n      - uses: actions/checkout@v4\n        with:\n          fetch-depth: 0\n")
		}},
		{"GIT-01", func(t *testing.T, r string) {
			writeFile(t, r, ".gitattributes", "* text=auto eol=lf\n")
		}},
		{"GIT-02", func(t *testing.T, r string) {
			writeFile(t, r, "assets/bundled/SHA256SUMS.txt", "abc bin\n")
		}},
		{"HARD-01", func(t *testing.T, r string) {
			writeFile(t, r, "pkg/pub/hard.go", "package pub\nconst p = \"E:\\\\"+"dev\\\\tool\"\n")
		}},
		{"STR-01", func(t *testing.T, r string) {
			writeFile(t, r, "pkg/pub/leak.go", "package pub\nconst k = \""+"Hyper"+"Cortex\"\n")
		}},
		{"ACT-01", func(t *testing.T, r string) {
			writeFile(t, r, "eucli-run.json", `{"actions":{"verify-static":"a"}}`)
		}},
		{"TPL-01", func(t *testing.T, r string) {
			writeFile(t, r, "eucli-templates.json", `{"schemaVersion":1,"templates":{"eucli-repo-base":"v0.1.0"}}`)
		}},
		{"CI-01", func(t *testing.T, r string) {
			writeFile(t, r, ".github/workflows/doc-check.yml", "name: Doc\non:\n  push:\n  pull_request:\nconcurrency:\n  group: ${{ github.workflow }}-${{ github.ref_name }}\n  cancel-in-progress: true\njobs:\n  doc:\n    uses: org/repo/.github/workflows/reusable-doc-check.yml@main\n")
		}},
	}

	for _, tc := range cases {
		t.Run(tc.rule, func(t *testing.T) {
			root := seedValidMiniRepo(t)
			tc.mutate(t, root)
			assertHitsRule(t, root, tc.rule)
		})
	}
}

func TestAntiFalsePositiveRealWorldPatterns(t *testing.T) {
	root := seedValidMiniRepo(t)
	// 1. Prose mentioning //nolint inside a normal Go comment must NOT trigger LINT-06.
	_ = os.WriteFile(filepath.Join(root, "pkg", "pub", "doc.go"), []byte("package pub\n// Rejects bare //nolint directives cleanly.\nfunc Doc() {}\n"), 0o644)
	// 2. .gitleaks.toml description mentioning tests/ must NOT trigger SEC-05.
	_ = os.WriteFile(filepath.Join(root, ".gitleaks.toml"), []byte("[extend]\nuseDefault = true\n\n[allowlist]\ndescription = \"Never allowlist tests/ or testdata/ dirs.\"\npaths = ['''\\.tmp/''']\n"), 0o644)
	// 3. Inline backtick code spans & link titles in Markdown must NOT trigger DOC-02.
	_ = os.WriteFile(filepath.Join(root, "docs", "README.md"), []byte("# Docs\nExample syntax: `[x](nonexistent.md)` and [Home](../README.md \"Root\").\n"), 0o644)
	// 4. Files inside Rust target/ build dir must be ignored.
	_ = os.MkdirAll(filepath.Join(root, "target", "release"), 0o755)
	_ = os.WriteFile(filepath.Join(root, "target", "release", "cache.db"), []byte("ignored-build-output"), 0o644)
	// 5. Standard root CHANGELOG.md must NOT trigger DOC-02/DOC-03.
	_ = os.WriteFile(filepath.Join(root, "CHANGELOG.md"), []byte("# Changelog\n"), 0o644)

	if findings := auditRepo(root); len(findings) > 0 {
		t.Fatalf("expected 0 false positives on valid real-world patterns, got: %+v", findings)
	}
}
