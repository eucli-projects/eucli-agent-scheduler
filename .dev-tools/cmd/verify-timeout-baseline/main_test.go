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

func assertHitsAP01(t *testing.T, root, wantFile string) timeoutBaselineReport {
	t.Helper()
	var stdout, stderr bytes.Buffer
	code := run([]string{"--root", root}, &stdout, &stderr)
	if code != 1 {
		t.Fatalf("expected exit 1 on AP-01 violation, got %d (stdout=%q stderr=%q)", code, stdout.String(), stderr.String())
	}
	if stdout.Len() != 0 {
		t.Fatalf("expected no baseline notice on failure, got stdout=%q", stdout.String())
	}
	if !strings.Contains(stderr.String(), "[AP-01]") {
		t.Fatalf("expected human stderr to contain [AP-01], got:\n%s", stderr.String())
	}

	stdout.Reset()
	stderr.Reset()
	code = run([]string{"--root", root, "--json"}, &stdout, &stderr)
	if code != 1 {
		t.Fatalf("expected --json exit 1 on AP-01 violation, got %d (stderr=%q)", code, stderr.String())
	}
	var rep timeoutBaselineReport
	if err := json.Unmarshal(stdout.Bytes(), &rep); err != nil {
		t.Fatalf("invalid JSON: %v\n%s", err, stdout.String())
	}
	if rep.Passed || rep.Status != "failed" || len(rep.Findings) == 0 {
		t.Fatalf("expected failed JSON report with findings, got: %+v", rep)
	}
	for _, f := range rep.Findings {
		if f.RuleID == "AP-01" && (wantFile == "" || f.File == wantFile) {
			if f.File == "" || f.FixHint == "" {
				t.Fatalf("finding AP-01 missing File or FixHint: %+v", f)
			}
			return rep
		}
	}
	t.Fatalf("expected AP-01 on %q in findings, got: %+v", wantFile, rep.Findings)
	return rep
}

func assertPassesWithBaselineNotice(t *testing.T, root string, wantGo, wantJSTS int) timeoutBaselineReport {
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
	if !strings.Contains(out, "[verify-timeout-baseline] PASS:") {
		t.Fatalf("expected PASS banner, got:\n%s", out)
	}
	if !strings.Contains(out, "[verify-timeout-baseline] 模板基线提示（通用基线已通过，仍须按本仓定制）：防一刀切硬编码超时基线") {
		t.Fatalf("expected baseline notice banner, got:\n%s", out)
	}
	if !strings.Contains(out, "    3. 长任务活性管理：") {
		t.Fatalf("expected 3 numbered checklist items, got:\n%s", out)
	}

	stdout.Reset()
	stderr.Reset()
	code = run([]string{"--root", root, "--json"}, &stdout, &stderr)
	if code != 0 {
		t.Fatalf("expected --json exit 0, got %d (stderr=%q)", code, stderr.String())
	}
	var rep timeoutBaselineReport
	if err := json.Unmarshal(stdout.Bytes(), &rep); err != nil {
		t.Fatalf("invalid JSON: %v\n%s", err, stdout.String())
	}
	if !rep.Passed || rep.Status != toolutil.BaselineNoticeStatusTemplate {
		t.Fatalf("expected template_baseline pass report, got: %+v", rep)
	}
	if wantGo >= 0 && rep.Scanned.GoFiles != wantGo {
		t.Fatalf("expected goFiles=%d, got %d", wantGo, rep.Scanned.GoFiles)
	}
	if wantJSTS >= 0 && rep.Scanned.JSTSFiles != wantJSTS {
		t.Fatalf("expected jstsFiles=%d, got %d", wantJSTS, rep.Scanned.JSTSFiles)
	}
	if len(rep.Checklist) != 3 {
		t.Fatalf("expected 3 checklist items, got %d", len(rep.Checklist))
	}
	var notice toolutil.BaselineNoticeReport
	if err := json.Unmarshal(stdout.Bytes(), &notice); err != nil {
		t.Fatalf("report must project cleanly into BaselineNoticeReport: %v", err)
	}
	if notice.Name != "verify-timeout-baseline" || notice.Status != toolutil.BaselineNoticeStatusTemplate {
		t.Fatalf("unexpected BaselineNoticeReport projection: %+v", notice)
	}
	return rep
}

func TestAP01HardcodedTimeoutGoNegativeAndPositive(t *testing.T) {
	t.Run("rejects hardcoded http.Client Timeout literal", func(t *testing.T) {
		root := t.TempDir()
		writeTestFile(t, root, "pkg/pub/client.go", `package pub

import (
	"net/http"
	"time"
)

func NewClient() *http.Client {
	return &http.Client{Timeout: 5 * time.Second}
}
`)
		assertHitsAP01(t, root, "pkg/pub/client.go")
	})

	t.Run("rejects hardcoded context.WithTimeout literal in host code", func(t *testing.T) {
		root := t.TempDir()
		writeTestFile(t, root, "pkg/pub/fetch.go", `package pub

import (
	"context"
	"time"
)

func Fetch(ctx context.Context) context.CancelFunc {
	_, cancel := context.WithTimeout(ctx, 3000*time.Millisecond)
	return cancel
}
`)
		assertHitsAP01(t, root, "pkg/pub/fetch.go")
	})

	t.Run("rejects bare unit literal context.WithTimeout", func(t *testing.T) {
		root := t.TempDir()
		writeTestFile(t, root, "pkg/pub/bare.go", `package pub

import (
	"context"
	"time"
)

func Fetch(ctx context.Context) context.CancelFunc {
	_, cancel := context.WithTimeout(ctx, time.Second)
	return cancel
}
`)
		assertHitsAP01(t, root, "pkg/pub/bare.go")
	})

	t.Run("rejects Duration conversion binary unary raw integer expressions and aliased imports", func(t *testing.T) {
		badSnippets := map[string]string{
			"duration-cast-mul": `package pub
import ("net/http"; "time")
func F() *http.Client { return &http.Client{Timeout: time.Duration(5) * time.Second} }
`,
			"unary-plus": `package pub
import ("context"; "time")
func F(ctx context.Context) context.CancelFunc { _, c := context.WithTimeout(ctx, +5*time.Second); return c }
`,
			"unary-minus-unit": `package pub
import ("context"; "time")
func F(ctx context.Context) context.CancelFunc { _, c := context.WithTimeout(ctx, -time.Second); return c }
`,
			"duration-cast-neg": `package pub
import ("net/http"; "time")
func F() *http.Client { return &http.Client{Timeout: time.Duration(-1)} }
`,
			"duration-cast-expr": `package pub
import ("net/http"; "time")
func F() *http.Client { return &http.Client{Timeout: time.Duration(5 * 1000)} }
`,
			"raw-ns-product": `package pub
import "net/http"
func F() *http.Client { return &http.Client{Timeout: 5 * 1000 * 1000 * 1000} }
`,
			"aliased-with-timeout-cause": `package pub
import (
	ctxpkg "context"
	"errors"
	httppkg "net/http"
	t "time"
)
func F(ctx ctxpkg.Context) (*httppkg.Client, ctxpkg.CancelFunc) {
	_, c := ctxpkg.WithTimeoutCause(ctx, 3*t.Second, errors.New("boom"))
	return &httppkg.Client{Timeout: 2 * t.Second}, c
}
`,
		}
		for name, src := range badSnippets {
			t.Run(name, func(t *testing.T) {
				root := t.TempDir()
				writeTestFile(t, root, "pkg/pub/case.go", src)
				assertHitsAP01(t, root, "pkg/pub/case.go")
			})
		}
	})

	t.Run("allows named constant configurable field dynamic Duration cast and all explicit zero forms", func(t *testing.T) {
		root := t.TempDir()
		writeTestFile(t, root, "pkg/pub/good.go", `package pub

import (
	"context"
	"net/http"
	"time"
)

const defaultRequestBudget = 30 * time.Second

type Config struct {
	Timeout time.Duration
	Sec     int
}

func NewClients(cfg Config) []*http.Client {
	return []*http.Client{
		{Timeout: defaultRequestBudget},
		{Timeout: cfg.Timeout},
		{Timeout: time.Duration(cfg.Sec) * time.Second},
		{Timeout: 0},
		{Timeout: 0 * time.Second},
		{Timeout: time.Second * 0},
		{Timeout: time.Duration(0)},
	}
}

func WithBudget(ctx context.Context, budget time.Duration) context.CancelFunc {
	_, cancel := context.WithTimeout(ctx, budget)
	return cancel
}
`)
		writeTestFile(t, root, "pkg/pub/good_test.go", `package pub

import (
	"context"
	"net/http"
	"testing"
	"time"
)

func TestSomething(t *testing.T) {
	_ = &http.Client{Timeout: 5 * time.Second}
	_, c := context.WithTimeout(context.Background(), 2*time.Second)
	c()
}
`)
		assertPassesWithBaselineNotice(t, root, 1, 0)
	})
}

func TestAP01HardcodedAbortSignalTimeoutJSTSWithoutTSConfigGate(t *testing.T) {
	t.Run("catches pure .mjs script even without root tsconfig.json", func(t *testing.T) {
		root := t.TempDir()
		writeTestFile(t, root, "scripts/probe.mjs", "export function probe(url) {\n  return fetch(url, { signal: AbortSignal.timeout(5_000) });\n}\n")
		assertHitsAP01(t, root, "scripts/probe.mjs")
	})

	t.Run("catches nested .js/.cjs/.ts files without tsconfig.json", func(t *testing.T) {
		for _, rel := range []string{"tools/a.js", "tools/b.cjs", "apps/web/src/http.ts"} {
			root := t.TempDir()
			writeTestFile(t, root, rel, "export function load(url) {\n  return fetch(url, { signal: AbortSignal.timeout(3000) });\n}\n")
			assertHitsAP01(t, root, rel)
		}
	})

	t.Run("allows configurable variable or named constant and ignores strings templates block comments tests and ignored dirs", func(t *testing.T) {
		root := t.TempDir()
		writeTestFile(t, root, "src/http.ts", `const DEFAULT_BUDGET_MS = 30000;
// Example not executed: AbortSignal.timeout(5000)
/* Block comment example:
   AbortSignal.timeout(5000)
*/
export const docSingle = 'Avoid hardcoding AbortSignal.timeout(5000) in wrappers';
export const docDouble = "Avoid hardcoding AbortSignal.timeout(3000) in wrappers";
export const docTemplate = `+"`"+`multi-line template
  AbortSignal.timeout(2000)
`+"`"+`;
export function load(url: string, timeoutMs: number = DEFAULT_BUDGET_MS) {
  return fetch(url, { signal: AbortSignal.timeout(timeoutMs) });
}
`)
		writeTestFile(t, root, "src/http.test.ts", `export function runTest(url: string) {
  return fetch(url, { signal: AbortSignal.timeout(2000) });
}
`)
		writeTestFile(t, root, "scripts/helper.test.mjs", `export const s = AbortSignal.timeout(1000);`)
		writeTestFile(t, root, "node_modules/pkg/index.js", `export const s = AbortSignal.timeout(1000);`)
		writeTestFile(t, root, "__tests__/case.mjs", `export const s = AbortSignal.timeout(1000);`)
		writeTestFile(t, root, "testdata/sample.mjs", `export const s = AbortSignal.timeout(1000);`)
		assertPassesWithBaselineNotice(t, root, 0, 1)
	})

	t.Run("regex with apostrophe does not mask real AbortSignal.timeout literal", func(t *testing.T) {
		root := t.TempDir()
		writeTestFile(t, root, "src/regex.ts", `export const re = /don't/;
export function load(url: string) {
  return fetch(url, { signal: AbortSignal.timeout(5000) });
}
`)
		assertHitsAP01(t, root, "src/regex.ts")
	})

	t.Run("same-line regex with apostrophe does not mask real AbortSignal.timeout literal", func(t *testing.T) {
		root := t.TempDir()
		writeTestFile(t, root, "src/regex_inline.ts", `export function load(url: string) { const re = /don't/; return fetch(url, { signal: AbortSignal.timeout(5000) }); }
`)
		assertHitsAP01(t, root, "src/regex_inline.ts")
	})

	t.Run("TSX closing tag does not mask same-line AbortSignal.timeout literal", func(t *testing.T) {
		root := t.TempDir()
		writeTestFile(t, root, "src/view.tsx", `export function run(u: string) { const a = <span>hi</span>; return fetch(u, { signal: AbortSignal.timeout(5000) }); }
`)
		assertHitsAP01(t, root, "src/view.tsx")
	})

	t.Run("TSX inline JSX component with multiple closing tags does not mask AbortSignal.timeout literal", func(t *testing.T) {
		root := t.TempDir()
		writeTestFile(t, root, "src/button.tsx", `export const C = (u: string) => <div><span>hi</span><button onClick={() => fetch(u, { signal: AbortSignal.timeout(5000) })}>go</button></div>;
`)
		assertHitsAP01(t, root, "src/button.tsx")
	})
}

func TestFlagsAndSelfRepoPass(t *testing.T) {
	var stdout, stderr bytes.Buffer
	if code := run([]string{"--help"}, &stdout, &stderr); code != 0 {
		t.Fatalf("expected exit 0 on --help, got %d (stderr=%q)", code, stderr.String())
	}
	if !strings.Contains(stdout.String(), "verify-timeout-baseline") || !strings.Contains(stdout.String(), "-root") {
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

	rep := assertPassesWithBaselineNotice(t, "../../..", -1, -1)
	if rep.Scanned.GoFiles == 0 {
		t.Fatalf("expected self-repo scan to inspect >0 Go files, got %+v", rep.Scanned)
	}
}
