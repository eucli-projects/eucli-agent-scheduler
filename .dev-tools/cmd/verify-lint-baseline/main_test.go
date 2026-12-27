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
	p := filepath.Join(root, filepath.FromSlash(rel))
	if err := os.MkdirAll(filepath.Dir(p), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(p, []byte(content), 0o644); err != nil {
		t.Fatal(err)
	}
}

func assertHitsRule(t *testing.T, root, ruleID string) lintBaselineReport {
	t.Helper()
	var stdout, stderr bytes.Buffer
	code := run([]string{"--root", root}, &stdout, &stderr)
	if code != 1 {
		t.Fatalf("expected exit 1 for %s, got %d (stdout=%q stderr=%q)", ruleID, code, stdout.String(), stderr.String())
	}
	if stdout.Len() != 0 {
		t.Fatalf("expected no baseline notice on failure, got stdout=%q", stdout.String())
	}
	if !strings.Contains(stderr.String(), "["+ruleID+"]") {
		t.Fatalf("expected human stderr to contain [%s], got:\n%s", ruleID, stderr.String())
	}

	stdout.Reset()
	stderr.Reset()
	code = run([]string{"--root", root, "--json"}, &stdout, &stderr)
	if code != 1 {
		t.Fatalf("expected --json exit 1 for %s, got %d (stderr=%q)", ruleID, code, stderr.String())
	}
	var rep lintBaselineReport
	if err := json.Unmarshal(stdout.Bytes(), &rep); err != nil {
		t.Fatalf("invalid JSON: %v\n%s", err, stdout.String())
	}
	if rep.Passed || rep.Status != "failed" {
		t.Fatalf("expected failed JSON status, got: %+v", rep)
	}
	for _, f := range rep.Findings {
		if f.RuleID == ruleID {
			if f.File == "" || f.FixHint == "" {
				t.Fatalf("finding %s missing File or FixHint: %+v", ruleID, f)
			}
			return rep
		}
	}
	t.Fatalf("expected rule %s in JSON findings, got: %+v", ruleID, rep.Findings)
	return rep
}

func assertPassesWithBaselineNotice(t *testing.T, root string, wantChecked int) lintBaselineReport {
	t.Helper()
	var stdout, stderr bytes.Buffer
	code := run([]string{"--root", root}, &stdout, &stderr)
	if code != 0 {
		t.Fatalf("expected exit 0, got %d (stdout=%q stderr=%q)", code, stdout.String(), stderr.String())
	}
	if stderr.Len() != 0 {
		t.Fatalf("expected empty stderr on pass, got %q", stderr.String())
	}
	out := stdout.String()
	if !strings.Contains(out, "[verify-lint-baseline] PASS:") {
		t.Fatalf("expected PASS banner, got:\n%s", out)
	}
	if !strings.Contains(out, "[verify-lint-baseline] 模板基线提示（通用基线已通过，仍须按本仓定制）：多栈严格 Lint 配置基线") {
		t.Fatalf("expected baseline notice banner, got:\n%s", out)
	}
	if !strings.Contains(out, "    3. 子项目覆盖确认：") {
		t.Fatalf("expected 3 numbered checklist items, got:\n%s", out)
	}

	stdout.Reset()
	stderr.Reset()
	code = run([]string{"--root", root, "--json"}, &stdout, &stderr)
	if code != 0 {
		t.Fatalf("expected --json exit 0, got %d (stderr=%q)", code, stderr.String())
	}
	var rep lintBaselineReport
	if err := json.Unmarshal(stdout.Bytes(), &rep); err != nil {
		t.Fatalf("invalid JSON: %v\n%s", err, stdout.String())
	}
	if !rep.Passed || rep.Status != toolutil.BaselineNoticeStatusTemplate {
		t.Fatalf("expected template_baseline pass report, got: %+v", rep)
	}
	if wantChecked >= 0 && len(rep.Checked) != wantChecked {
		t.Fatalf("expected checked=%d, got %d (%+v)", wantChecked, len(rep.Checked), rep.Checked)
	}
	if len(rep.Checklist) != 3 {
		t.Fatalf("expected 3 checklist items, got %d", len(rep.Checklist))
	}
	var notice toolutil.BaselineNoticeReport
	if err := json.Unmarshal(stdout.Bytes(), &notice); err != nil {
		t.Fatalf("report must project cleanly into BaselineNoticeReport: %v", err)
	}
	if notice.Name != "verify-lint-baseline" || notice.Status != toolutil.BaselineNoticeStatusTemplate {
		t.Fatalf("unexpected BaselineNoticeReport projection: %+v", notice)
	}
	return rep
}

func TestZeroConfigsPassesWithBaselineNotice(t *testing.T) {
	root := t.TempDir()
	writeTestFile(t, root, "go.mod", "module purego\n\ngo 1.24\n")
	assertPassesWithBaselineNotice(t, root, 0)
}

func TestRustLintConfigChecksAndRecursiveWorkspace(t *testing.T) {
	validCrateCargo := `[package]
name = "sample-app"
version = "0.1.0"
edition = "2021"

[lints.clippy]
cognitive_complexity = "deny"
dbg_macro = "deny"
disallowed_methods = "deny"
todo = "deny"
unimplemented = "deny"
`
	validWorkspaceCargo := `[workspace]
members = ["crates/a", "crates/b", "src-tauri"]
resolver = "2"

[workspace.lints.clippy]
pedantic = { level = "warn", priority = -1 }
dbg_macro = "deny"
todo = "deny"
unimplemented = "deny"
`
	validMemberCargo := `[package]
name = "sample-member"
version = "0.1.0"
edition = "2021"

[lints]
workspace = true
`
	validInlineMemberCargo := `lints = { workspace = true }

[package]
name = "sample-member-inline"
version = "0.1.0"
edition = "2021"
`

	t.Run("valid root Cargo.toml passes", func(t *testing.T) {
		root := t.TempDir()
		writeTestFile(t, root, "Cargo.toml", validCrateCargo)
		assertPassesWithBaselineNotice(t, root, 1)
	})

	t.Run("valid src-tauri/Cargo.toml passes", func(t *testing.T) {
		root := t.TempDir()
		writeTestFile(t, root, "src-tauri/Cargo.toml", validCrateCargo)
		assertPassesWithBaselineNotice(t, root, 1)
	})

	t.Run("valid nested services/worker/Cargo.toml passes", func(t *testing.T) {
		root := t.TempDir()
		writeTestFile(t, root, "services/worker/Cargo.toml", validCrateCargo)
		rep := assertPassesWithBaselineNotice(t, root, 1)
		if rep.Checked[0].File != "services/worker/Cargo.toml" {
			t.Fatalf("unexpected checked file: %+v", rep.Checked)
		}
	})

	t.Run("valid workspace Cargo.toml inherited by multiple nested members passes", func(t *testing.T) {
		root := t.TempDir()
		writeTestFile(t, root, "Cargo.toml", validWorkspaceCargo)
		writeTestFile(t, root, "src-tauri/Cargo.toml", validMemberCargo)
		writeTestFile(t, root, "crates/a/Cargo.toml", validMemberCargo)
		writeTestFile(t, root, "crates/b/Cargo.toml", validInlineMemberCargo)
		assertPassesWithBaselineNotice(t, root, 4)
	})

	t.Run("valid nested workspace rust/Cargo.toml inherited by rust/crates/worker passes", func(t *testing.T) {
		root := t.TempDir()
		writeTestFile(t, root, "rust/Cargo.toml", validWorkspaceCargo)
		writeTestFile(t, root, "rust/crates/worker/Cargo.toml", validMemberCargo)
		assertPassesWithBaselineNotice(t, root, 2)
	})

	t.Run("valid inline table and forbid levels pass", func(t *testing.T) {
		root := t.TempDir()
		writeTestFile(t, root, "Cargo.toml", `[package]
name = "sample"
version = "0.1.0"

[lints.clippy]
complexity = { level = "deny", priority = -1 }
dbg_macro = "forbid"
todo = { level = "deny" }
unimplemented = "forbid"
`)
		assertPassesWithBaselineNotice(t, root, 1)
	})

	t.Run("workspace lacking workspace.lints.clippy is reported once without double-reporting members", func(t *testing.T) {
		root := t.TempDir()
		writeTestFile(t, root, "Cargo.toml", "[workspace]\nmembers = [\"crates/a\", \"crates/b\"]\n")
		writeTestFile(t, root, "crates/a/Cargo.toml", validMemberCargo)
		writeTestFile(t, root, "crates/b/Cargo.toml", validMemberCargo)
		rep := assertHitsRule(t, root, "LINT-09")
		if len(rep.Findings) != 1 || rep.Findings[0].File != "Cargo.toml" {
			t.Fatalf("expected exactly 1 workspace-level LINT-09 finding on Cargo.toml, got: %+v", rep.Findings)
		}
	})

	negCases := []struct {
		name     string
		wantFile string
		setup    func(t *testing.T, root string)
	}{
		{
			name:     "missing lints.clippy section in root Cargo.toml",
			wantFile: "Cargo.toml",
			setup: func(t *testing.T, root string) {
				writeTestFile(t, root, "Cargo.toml", "[package]\nname = \"a\"\nversion = \"0.1.0\"\n")
			},
		},
		{
			name:     "missing lints.clippy in src-tauri/Cargo.toml",
			wantFile: "src-tauri/Cargo.toml",
			setup: func(t *testing.T, root string) {
				writeTestFile(t, root, "src-tauri/Cargo.toml", "[package]\nname = \"a\"\nversion = \"0.1.0\"\n")
			},
		},
		{
			name:     "missing lints.clippy in nested services/worker/Cargo.toml",
			wantFile: "services/worker/Cargo.toml",
			setup: func(t *testing.T, root string) {
				writeTestFile(t, root, "services/worker/Cargo.toml", "[package]\nname = \"worker\"\nversion = \"0.1.0\"\n")
			},
		},
		{
			name:     "member declares lints.workspace=true without any ancestor workspace",
			wantFile: "services/orphan/Cargo.toml",
			setup: func(t *testing.T, root string) {
				writeTestFile(t, root, "services/orphan/Cargo.toml", validMemberCargo)
			},
		},
		{
			name:     "globally allows warnings in lints.rust",
			wantFile: "Cargo.toml",
			setup: func(t *testing.T, root string) {
				writeTestFile(t, root, "Cargo.toml", validCrateCargo+"\n[lints.rust]\nwarnings = \"allow\"\n")
			},
		},
		{
			name:     "globally allows all in lints.clippy",
			wantFile: "Cargo.toml",
			setup: func(t *testing.T, root string) {
				writeTestFile(t, root, "Cargo.toml", validCrateCargo+"all = \"allow\"\n")
			},
		},
		{
			name:     "missing dbg_macro rule",
			wantFile: "Cargo.toml",
			setup: func(t *testing.T, root string) {
				writeTestFile(t, root, "Cargo.toml", `[package]
name = "a"
version = "0.1.0"

[lints.clippy]
cognitive_complexity = "deny"
todo = "deny"
unimplemented = "deny"
`)
			},
		},
		{
			name:     "todo explicitly allowed instead of denied",
			wantFile: "Cargo.toml",
			setup: func(t *testing.T, root string) {
				writeTestFile(t, root, "Cargo.toml", `[package]
name = "a"
version = "0.1.0"

[lints.clippy]
cognitive_complexity = "deny"
dbg_macro = "deny"
todo = "allow"
unimplemented = "deny"
`)
			},
		},
		{
			name:     "unimplemented only warn instead of deny",
			wantFile: "Cargo.toml",
			setup: func(t *testing.T, root string) {
				writeTestFile(t, root, "Cargo.toml", `[package]
name = "a"
version = "0.1.0"

[lints.clippy]
cognitive_complexity = "deny"
dbg_macro = "deny"
todo = "deny"
unimplemented = "warn"
`)
			},
		},
		{
			name:     "missing complexity or pedantic lint",
			wantFile: "Cargo.toml",
			setup: func(t *testing.T, root string) {
				writeTestFile(t, root, "Cargo.toml", `[package]
name = "a"
version = "0.1.0"

[lints.clippy]
dbg_macro = "deny"
todo = "deny"
unimplemented = "deny"
`)
			},
		},
	}

	for _, tc := range negCases {
		t.Run("rejects "+tc.name, func(t *testing.T) {
			root := t.TempDir()
			tc.setup(t, root)
			rep := assertHitsRule(t, root, "LINT-09")
			if rep.Findings[0].File != tc.wantFile {
				t.Fatalf("expected finding on %s, got: %+v", tc.wantFile, rep.Findings)
			}
		})
	}
}

func TestTypeScriptLintConfigChecksAndNestedDiscovery(t *testing.T) {
	validTSConfig := `{
  // JSONC comment with URL https://example.com
  "compilerOptions": {
    "target": "ES2020",
    "strict": true, /* inline block comment */
  },
  "include": ["src/**/*"],
}
`
	validHouseESLint := `import js from '@eslint/js'
import tseslint from 'typescript-eslint'

export default tseslint.config(
  js.configs.recommended,
  ...tseslint.configs.recommended,
  {
    rules: {
      '@typescript-eslint/no-floating-promises': 'error',
      'no-empty': ['error', { allowEmptyCatch: false }],
    },
  },
)
`
	validPresetESLint := `import js from '@eslint/js'
import tseslint from 'typescript-eslint'

// Comment mentioning 'no-empty': 'off' must not false-positive
export default tseslint.config(
  js.configs.recommended,
  ...tseslint.configs.recommendedTypeChecked,
)
`

	t.Run("valid JSONC tsconfig without eslint passes", func(t *testing.T) {
		root := t.TempDir()
		writeTestFile(t, root, "tsconfig.json", validTSConfig)
		assertPassesWithBaselineNotice(t, root, 1)
	})

	t.Run("valid tsconfig with house eslint.config.mjs passes", func(t *testing.T) {
		root := t.TempDir()
		writeTestFile(t, root, "tsconfig.json", validTSConfig)
		writeTestFile(t, root, "eslint.config.mjs", validHouseESLint)
		assertPassesWithBaselineNotice(t, root, 2)
	})

	t.Run("valid nested apps/web tsconfig + eslint passes", func(t *testing.T) {
		root := t.TempDir()
		writeTestFile(t, root, "apps/web/tsconfig.json", validTSConfig)
		writeTestFile(t, root, "apps/web/eslint.config.mjs", validPresetESLint)
		assertPassesWithBaselineNotice(t, root, 2)
	})

	t.Run("monorepo nested tsconfigs share root eslint without double-checking", func(t *testing.T) {
		root := t.TempDir()
		writeTestFile(t, root, "apps/web/tsconfig.json", validTSConfig)
		writeTestFile(t, root, "apps/admin/tsconfig.json", validTSConfig)
		writeTestFile(t, root, "eslint.config.mjs", validHouseESLint)
		assertPassesWithBaselineNotice(t, root, 3)
	})

	t.Run("valid tsconfig inheriting strict via local extends passes", func(t *testing.T) {
		root := t.TempDir()
		writeTestFile(t, root, "tsconfig.base.json", `{"compilerOptions":{"strict":true}}`)
		writeTestFile(t, root, "apps/web/tsconfig.json", `{"extends":"../../tsconfig.base.json","include":["src"]}`)
		assertPassesWithBaselineNotice(t, root, 1)
	})

	negCases := []struct {
		name     string
		wantFile string
		setup    func(t *testing.T, root string)
	}{
		{
			name:     "root tsconfig missing strict",
			wantFile: "tsconfig.json",
			setup: func(t *testing.T, root string) {
				writeTestFile(t, root, "tsconfig.json", `{"compilerOptions":{"target":"ES2020"}}`)
			},
		},
		{
			name:     "nested apps/web/tsconfig.json strict false",
			wantFile: "apps/web/tsconfig.json",
			setup: func(t *testing.T, root string) {
				writeTestFile(t, root, "apps/web/tsconfig.json", `{"compilerOptions":{"strict":false}}`)
			},
		},
		{
			name:     "tsconfig invalid JSON",
			wantFile: "tsconfig.json",
			setup: func(t *testing.T, root string) {
				writeTestFile(t, root, "tsconfig.json", `{"compilerOptions": { bad`)
			},
		},
		{
			name:     "tsconfig explicitly overrides strict false over strict base",
			wantFile: "tsconfig.json",
			setup: func(t *testing.T, root string) {
				writeTestFile(t, root, "tsconfig.base.json", `{"compilerOptions":{"strict":true}}`)
				writeTestFile(t, root, "tsconfig.json", `{"extends":"./tsconfig.base.json","compilerOptions":{"strict":false}}`)
			},
		},
		{
			name:     "eslint disables no-empty with off",
			wantFile: "eslint.config.mjs",
			setup: func(t *testing.T, root string) {
				writeTestFile(t, root, "tsconfig.json", validTSConfig)
				writeTestFile(t, root, "eslint.config.mjs", validPresetESLint+"\nexport const extra = { rules: { 'no-empty': 'off' } }\n")
			},
		},
		{
			name:     "nested eslint disables no-floating-promises with off",
			wantFile: "apps/web/eslint.config.mjs",
			setup: func(t *testing.T, root string) {
				writeTestFile(t, root, "apps/web/tsconfig.json", validTSConfig)
				writeTestFile(t, root, "apps/web/eslint.config.mjs", `export default [{ rules: { 'no-empty': 'error', '@typescript-eslint/no-floating-promises': 'off' } }]`)
			},
		},
		{
			name:     "eslint disables no-floating-promises with numeric 0",
			wantFile: ".eslintrc.json",
			setup: func(t *testing.T, root string) {
				writeTestFile(t, root, "tsconfig.json", validTSConfig)
				writeTestFile(t, root, ".eslintrc.json", `{"extends":["eslint:recommended","plugin:@typescript-eslint/recommended-type-checked"],"rules":{"@typescript-eslint/no-floating-promises":0}}`)
			},
		},
		{
			name:     "eslint allows empty catch blocks",
			wantFile: "eslint.config.mjs",
			setup: func(t *testing.T, root string) {
				writeTestFile(t, root, "tsconfig.json", validTSConfig)
				writeTestFile(t, root, "eslint.config.mjs", `export default [{ rules: { 'no-empty': ['error', { allowEmptyCatch: true }], '@typescript-eslint/no-floating-promises': 'error' } }]`)
			},
		},
		{
			name:     "eslint missing floating-promises protection",
			wantFile: "eslint.config.mjs",
			setup: func(t *testing.T, root string) {
				writeTestFile(t, root, "tsconfig.json", validTSConfig)
				writeTestFile(t, root, "eslint.config.mjs", `import js from '@eslint/js'
import tseslint from 'typescript-eslint'
export default tseslint.config(js.configs.recommended, ...tseslint.configs.recommended)
`)
			},
		},
		{
			name:     "eslint missing empty-block protection",
			wantFile: "eslint.config.mjs",
			setup: func(t *testing.T, root string) {
				writeTestFile(t, root, "tsconfig.json", validTSConfig)
				writeTestFile(t, root, "eslint.config.mjs", `export default [{ rules: { '@typescript-eslint/no-floating-promises': 'error' } }]`)
			},
		},
		{
			name:     "eslint rules only exist inside comments",
			wantFile: "eslint.config.mjs",
			setup: func(t *testing.T, root string) {
				writeTestFile(t, root, "tsconfig.json", validTSConfig)
				writeTestFile(t, root, "eslint.config.mjs", `export default [{
  rules: {
    // 'no-empty': 'error',
    /* '@typescript-eslint/no-floating-promises': 'error', */
  }
}]`)
			},
		},
	}

	for _, tc := range negCases {
		t.Run("rejects "+tc.name, func(t *testing.T) {
			root := t.TempDir()
			tc.setup(t, root)
			rep := assertHitsRule(t, root, "LINT-10")
			if rep.Findings[0].File != tc.wantFile {
				t.Fatalf("expected finding on %s, got: %+v", tc.wantFile, rep.Findings)
			}
		})
	}
}

func TestPythonLintConfigChecksAndNestedDiscovery(t *testing.T) {
	t.Run("valid root and nested pyproject.toml pass", func(t *testing.T) {
		root := t.TempDir()
		writeTestFile(t, root, "pyproject.toml", `[project]
name = "sample-py"
version = "0.1.0"

[tool.ruff]
line-length = 100

[tool.ruff.lint]
select = ["E", "F", "B", "I"]
ignore = ["E501"]
`)
		writeTestFile(t, root, "tools/py/pyproject.toml", `[project]
name = "nested-py"
version = "0.1.0"

[tool.ruff]
target-version = "py312"
`)
		assertPassesWithBaselineNotice(t, root, 2)
	})

	negCases := []struct {
		name    string
		rel     string
		content string
	}{
		{
			name:    "missing tool.ruff section at root",
			rel:     "pyproject.toml",
			content: "[project]\nname = \"sample\"\nversion = \"0.1.0\"\n",
		},
		{
			name:    "missing tool.ruff section in nested tools/py/pyproject.toml",
			rel:     "tools/py/pyproject.toml",
			content: "[project]\nname = \"nested\"\nversion = \"0.1.0\"\n",
		},
		{
			name: "tool.ruff.lint ignore ALL",
			rel:  "pyproject.toml",
			content: `[tool.ruff.lint]
ignore = ["ALL"]
`,
		},
		{
			name: "tool.ruff.lint multiline ignore ALL with other codes",
			rel:  "pyproject.toml",
			content: `[tool.ruff.lint]
ignore = [
  "E501",
  "ALL",
]
`,
		},
		{
			name: "tool.ruff legacy ignore ALL",
			rel:  "pyproject.toml",
			content: `[tool.ruff]
ignore = ["ALL"]
`,
		},
		{
			name: "tool.ruff.lint extend-ignore ALL",
			rel:  "pyproject.toml",
			content: `[tool.ruff.lint]
extend-ignore = ["ALL"]
`,
		},
		{
			name: "tool.ruff.lint select empty",
			rel:  "pyproject.toml",
			content: `[tool.ruff.lint]
select = []
`,
		},
		{
			name: "tool.ruff dotted lint.select empty",
			rel:  "tools/py/pyproject.toml",
			content: `[tool.ruff]
lint.select = []
`,
		},
	}

	for _, tc := range negCases {
		t.Run("rejects "+tc.name, func(t *testing.T) {
			root := t.TempDir()
			writeTestFile(t, root, tc.rel, tc.content)
			rep := assertHitsRule(t, root, "LINT-11")
			if rep.Findings[0].File != tc.rel {
				t.Fatalf("expected finding on %s, got: %+v", tc.rel, rep.Findings)
			}
		})
	}
}

func TestSkipsIgnoredAndBuildDirs(t *testing.T) {
	root := t.TempDir()
	writeTestFile(t, root, "node_modules/pkg/tsconfig.json", `{"compilerOptions":{"strict":false}}`)
	writeTestFile(t, root, "target/debug/Cargo.toml", "[package]\nname = \"x\"\n")
	writeTestFile(t, root, "vendor/lib/Cargo.toml", "[package]\nname = \"y\"\n")
	writeTestFile(t, root, "testdata/bad/pyproject.toml", "[project]\nname = \"z\"\n")
	assertPassesWithBaselineNotice(t, root, 0)
}

func TestFlagsAndSelfRepoPass(t *testing.T) {
	var stdout, stderr bytes.Buffer
	if code := run([]string{"--help"}, &stdout, &stderr); code != 0 {
		t.Fatalf("expected exit 0 on --help, got %d (stderr=%q)", code, stderr.String())
	}
	if !strings.Contains(stdout.String(), "verify-lint-baseline") || !strings.Contains(stdout.String(), "-root") {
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

	assertPassesWithBaselineNotice(t, "../../..", -1)
}
