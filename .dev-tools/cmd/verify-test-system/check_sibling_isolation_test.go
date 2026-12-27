package main

import (
	"testing"

	"eucli-test-base-devtools/common/toolutil"
)

func assertISO02At(t *testing.T, findings []toolutil.Finding, wantFile string, wantLine int) {
	t.Helper()
	for _, f := range findings {
		if f.RuleID == "ISO-02" && f.File == wantFile && f.Line == wantLine {
			if f.FixHint == "" || f.Message == "" {
				t.Fatalf("ISO-02 finding missing message or fixHint: %+v", f)
			}
			return
		}
	}
	t.Fatalf("expected ISO-02 finding at %s:%d, got: %+v", wantFile, wantLine, findings)
}

func TestTopLevelToolsAndPluginsSiblingIsolationAllowed(t *testing.T) {
	root := seedValidMiniRepo(t)

	// Go: self import, common import, shared import, and product pkg import are all allowed.
	writeMiniFile(t, root, "tools/common/util.go", "package common\nfunc Helper() {}\n")
	writeMiniFile(t, root, "tools/shared/cfg.go", "package shared\nfunc Load() {}\n")
	writeMiniFile(t, root, "tools/foo/sub/sub.go", "package sub\nfunc Sub() {}\n")
	writeMiniFile(t, root, "tools/foo/main.go", `package main
import (
	_ "sampleapp/pkg/pub"
	_ "sampleapp/tools/common"
	_ "sampleapp/tools/shared"
	_ "sampleapp/tools/foo/sub"
)
func main() {}
`)
	writeMiniFile(t, root, "tools/bar/main.go", "package main\nfunc main() {}\n")

	// JS/TS: self relative import, common/shared relative imports, and commented cross-sibling text are allowed.
	writeMiniFile(t, root, "plugins/common/util.ts", "export const ok = true\n")
	writeMiniFile(t, root, "plugins/shared/kit.ts", "export const kit = true\n")
	writeMiniFile(t, root, "plugins/alpha/local.ts", "export const x = 1\n")
	writeMiniFile(t, root, "plugins/alpha/index.ts", `// import { nope } from '../beta/index'
/* require('../beta/index') */
import { x } from './local'
import { ok } from '../common/util'
import { kit } from '../shared/kit'
export const value = { x, ok, kit }
`)
	writeMiniFile(t, root, "plugins/beta/index.ts", "export const b = 2\n")

	// Python: self relative import, common/shared relative & absolute imports, and docstring examples are allowed.
	writeMiniFile(t, root, "plugins/common/helpers.py", "def help_fn():\n    return 1\n")
	writeMiniFile(t, root, "plugins/alpha/sub/mod.py", `"""
Example only (must not trigger):
from ...beta import secret
"""
from .. import local
from ...common import helpers
from plugins.shared import kit
# from plugins.beta import nope
`)
	writeMiniFile(t, root, "plugins/alpha/local.py", "VAL = 1\n")

	if findings := auditRepo(root); len(findings) != 0 {
		t.Fatalf("expected 0 findings for allowed self/common/shared imports, got: %+v", findings)
	}
}

func TestTopLevelToolsAndPluginsSiblingIsolationRejectsCrossSiblingImports(t *testing.T) {
	cases := []struct {
		name     string
		setup    func(t *testing.T, root string)
		wantFile string
		wantLine int
	}{
		{
			name: "Go tools/foo imports tools/bar",
			setup: func(t *testing.T, root string) {
				writeMiniFile(t, root, "tools/bar/bar.go", "package bar\nfunc B() {}\n")
				writeMiniFile(t, root, "tools/foo/foo.go", "package foo\n\nimport _ \"sampleapp/tools/bar\"\n")
			},
			wantFile: "tools/foo/foo.go",
			wantLine: 3,
		},
		{
			name: "Go plugins/a imports plugins/b via nested module",
			setup: func(t *testing.T, root string) {
				writeMiniFile(t, root, "plugins/go.mod", "module sample-plugins\n\ngo 1.24\n")
				writeMiniFile(t, root, "plugins/.golangci.yml", validGolangciYAML())
				writeMiniFile(t, root, "plugins/b/b.go", "package b\nfunc B() {}\n")
				writeMiniFile(t, root, "plugins/a/a.go", "package a\n\nimport (\n\t_ \"sample-plugins/b\"\n)\n")
			},
			wantFile: "plugins/a/a.go",
			wantLine: 4,
		},
		{
			name: "Go tools/common must not import concrete sibling tools/bar",
			setup: func(t *testing.T, root string) {
				writeMiniFile(t, root, "tools/bar/bar.go", "package bar\nfunc B() {}\n")
				writeMiniFile(t, root, "tools/common/bad.go", "package common\nimport _ \"sampleapp/tools/bar\"\n")
			},
			wantFile: "tools/common/bad.go",
			wantLine: 2,
		},
		{
			name: "TS tools/foo ESM relative import from tools/bar",
			setup: func(t *testing.T, root string) {
				writeMiniFile(t, root, "tools/bar/util.ts", "export const b = 1\n")
				writeMiniFile(t, root, "tools/foo/index.ts", "const a = 1\nimport {\n  b,\n} from '../bar/util'\nexport const c = a + b\n")
			},
			wantFile: "tools/foo/index.ts",
			wantLine: 4,
		},
		{
			name: "JS plugins/a CommonJS require from plugins/b",
			setup: func(t *testing.T, root string) {
				writeMiniFile(t, root, "plugins/b/index.js", "module.exports = {}\n")
				writeMiniFile(t, root, "plugins/a/sub/run.js", "const x = 1\n// comment\nconst b = require('../../b/index')\nmodule.exports = { x, b }\n")
			},
			wantFile: "plugins/a/sub/run.js",
			wantLine: 3,
		},
		{
			name: "TS plugins/a dynamic import from plugins/b",
			setup: func(t *testing.T, root string) {
				writeMiniFile(t, root, "plugins/b/mod.mjs", "export default 1\n")
				writeMiniFile(t, root, "plugins/a/load.mts", "export async function load() {\n  return import('../b/mod.mjs')\n}\n")
			},
			wantFile: "plugins/a/load.mts",
			wantLine: 2,
		},
		{
			name: "Python tools/foo relative from ..bar import",
			setup: func(t *testing.T, root string) {
				writeMiniFile(t, root, "tools/bar/mod.py", "X = 1\n")
				writeMiniFile(t, root, "tools/foo/run.py", "import os\nfrom ..bar import mod\n")
			},
			wantFile: "tools/foo/run.py",
			wantLine: 2,
		},
		{
			name: "Python tools/foo/sub relative from ... import bar",
			setup: func(t *testing.T, root string) {
				writeMiniFile(t, root, "tools/bar/__init__.py", "X = 1\n")
				writeMiniFile(t, root, "tools/foo/sub/run.py", "# header\n\nfrom ... import bar\n")
			},
			wantFile: "tools/foo/sub/run.py",
			wantLine: 3,
		},
		{
			name: "Python plugins/a absolute from plugins.b import",
			setup: func(t *testing.T, root string) {
				writeMiniFile(t, root, "plugins/b/core.py", "X = 1\n")
				writeMiniFile(t, root, "plugins/a/run.py", "from plugins.b import core\n")
			},
			wantFile: "plugins/a/run.py",
			wantLine: 1,
		},
		{
			name: "Python plugins/a absolute import plugins.b.core",
			setup: func(t *testing.T, root string) {
				writeMiniFile(t, root, "plugins/b/core.py", "X = 1\n")
				writeMiniFile(t, root, "plugins/a/run.py", "import sys\nimport plugins.b.core as bcore\n")
			},
			wantFile: "plugins/a/run.py",
			wantLine: 2,
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			root := seedValidMiniRepo(t)
			tc.setup(t, root)
			findings := auditRepo(root)
			assertISO02At(t, findings, tc.wantFile, tc.wantLine)
		})
	}
}
