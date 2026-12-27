package main

import (
	"go/ast"
	"go/parser"
	"go/token"
	"io/fs"
	"os"
	"path/filepath"
	"regexp"
	"strconv"
	"strings"
	"time"

	"eucli-test-base-devtools/common/toolutil"
)

var (
	timeDurationUnitValues = map[string]float64{
		"Nanosecond":  float64(time.Nanosecond),
		"Microsecond": float64(time.Microsecond),
		"Millisecond": float64(time.Millisecond),
		"Second":      float64(time.Second),
		"Minute":      float64(time.Minute),
		"Hour":        float64(time.Hour),
	}
	abortSignalTimeoutLitRe = regexp.MustCompile(`\bAbortSignal\s*\.\s*timeout\s*\(\s*([0-9][0-9_]*(?:\s*[*+\-/]\s*[0-9][0-9_]*)*)\s*\)`)
)

func isTimeoutBaselineSkipDir(name string) bool {
	if toolutil.IsIgnoredWalkDir(name) {
		return true
	}
	switch name {
	case "testdata", "__tests__", "build", "out", "coverage":
		return true
	default:
		return false
	}
}

// auditRepoTimeoutBaseline scans all non-test Go and JS/TS source files repo-wide
// for hardcoded one-size-fits-all timeout literals (AP-01), regardless of root tsconfig.json.
func auditRepoTimeoutBaseline(absRoot string) (ScanStats, []toolutil.Finding) {
	var stats ScanStats
	var findings []toolutil.Finding

	_ = filepath.WalkDir(absRoot, func(p string, d fs.DirEntry, walkErr error) error {
		if walkErr != nil {
			return walkErr
		}
		if d.IsDir() {
			if p != absRoot && isTimeoutBaselineSkipDir(d.Name()) {
				return filepath.SkipDir
			}
			return nil
		}
		rel, err := filepath.Rel(absRoot, p)
		if err != nil {
			return err
		}
		relSlash := filepath.ToSlash(rel)
		name := d.Name()

		if strings.HasSuffix(name, ".go") && !strings.HasSuffix(name, "_test.go") {
			stats.GoFiles++
			findings = append(findings, inspectGoTimeoutAntiPatterns(p, relSlash)...)
			return nil
		}
		if isNonTestJSTSFile(name) {
			stats.JSTSFiles++
			findings = append(findings, inspectJSTSTimeoutAntiPatterns(p, relSlash)...)
		}
		return nil
	})
	toolutil.SortFindings(findings)
	return stats, findings
}

func isNonTestJSTSFile(name string) bool {
	lower := strings.ToLower(name)
	if strings.HasSuffix(lower, ".min.js") {
		return false
	}
	if !toolutil.IsJSTSExt(filepath.Ext(lower)) {
		return false
	}
	return !strings.Contains(lower, ".test.") && !strings.Contains(lower, ".spec.")
}

func inspectGoTimeoutAntiPatterns(absPath, relSlash string) []toolutil.Finding {
	fset := token.NewFileSet()
	file, err := parser.ParseFile(fset, absPath, nil, 0)
	if err != nil {
		return nil
	}
	aliasToImport := toolutil.BuildGoImportAliasMap(file)
	var findings []toolutil.Finding

	ast.Inspect(file, func(n ast.Node) bool {
		switch node := n.(type) {
		case *ast.CompositeLit:
			if f, hit := inspectHTTPClientTimeout(fset, node, relSlash, aliasToImport); hit {
				findings = append(findings, f)
			}
		case *ast.CallExpr:
			if f, hit := inspectContextTimeoutLiteral(fset, node, relSlash, aliasToImport); hit {
				findings = append(findings, f)
			}
		}
		return true
	})
	return findings
}

func inspectHTTPClientTimeout(fset *token.FileSet, comp *ast.CompositeLit, relSlash string, aliases map[string]string) (toolutil.Finding, bool) {
	if !isSelectorFromPkg(comp.Type, aliases, "net/http", "Client") {
		return toolutil.Finding{}, false
	}
	for _, elt := range comp.Elts {
		kv, ok := elt.(*ast.KeyValueExpr)
		if !ok {
			continue
		}
		key, ok := kv.Key.(*ast.Ident)
		if !ok || key.Name != "Timeout" {
			continue
		}
		if isRawDurationLiteral(kv.Value, aliases) {
			return ap01Finding(
				relSlash,
				fset.Position(kv.Pos()).Line,
				"检测到一刀切硬编码超时（http.Client.Timeout 直接内联数字字面量时长）",
				"将超时提取为可配置字段、调用方预算参数或具名超时常量，避免共享客户端强杀合法长任务",
			), true
		}
	}
	return toolutil.Finding{}, false
}

func inspectContextTimeoutLiteral(fset *token.FileSet, call *ast.CallExpr, relSlash string, aliases map[string]string) (toolutil.Finding, bool) {
	if len(call.Args) < 2 {
		return toolutil.Finding{}, false
	}
	if !isSelectorFromPkg(call.Fun, aliases, "context", "WithTimeout") &&
		!isSelectorFromPkg(call.Fun, aliases, "context", "WithTimeoutCause") {
		return toolutil.Finding{}, false
	}
	if !isRawDurationLiteral(call.Args[1], aliases) {
		return toolutil.Finding{}, false
	}
	return ap01Finding(
		relSlash,
		fset.Position(call.Pos()).Line,
		"检测到一刀切硬编码超时（context.WithTimeout 直接内联数字字面量时长）",
		"改为由调用方按操作类型传入预算参数、配置字段或具名预算常量（长任务优先使用活动看门狗超时）",
	), true
}

func isSelectorFromPkg(expr ast.Expr, aliases map[string]string, pkgPath, selName string) bool {
	sel, ok := expr.(*ast.SelectorExpr)
	if !ok || sel.Sel.Name != selName {
		return false
	}
	ident, ok := sel.X.(*ast.Ident)
	if !ok {
		return false
	}
	return aliases[ident.Name] == pkgPath
}

// isRawDurationLiteral reports whether expr is a non-zero hardcoded inline duration literal
// (e.g. 5*time.Second, time.Duration(5)*time.Second, +5*time.Second, -time.Second, 5*1000)
// rather than a named constant, variable, struct field, or explicit zero (0, 0*time.Second, time.Duration(0)).
func isRawDurationLiteral(expr ast.Expr, aliases map[string]string) bool {
	val, ok := evalRawDurationLiteral(expr, aliases)
	return ok && val != 0
}

func evalRawDurationLiteral(expr ast.Expr, aliases map[string]string) (float64, bool) {
	switch e := expr.(type) {
	case *ast.ParenExpr:
		return evalRawDurationLiteral(e.X, aliases)
	case *ast.BasicLit:
		return parseNumberLit(e)
	case *ast.SelectorExpr:
		return evalTimeUnitSelector(e, aliases)
	case *ast.UnaryExpr:
		return evalUnaryDurationLiteral(e, aliases)
	case *ast.BinaryExpr:
		return evalBinaryDurationLiteral(e, aliases)
	case *ast.CallExpr:
		return evalDurationConversion(e, aliases)
	default:
		return 0, false
	}
}

func evalUnaryDurationLiteral(u *ast.UnaryExpr, aliases map[string]string) (float64, bool) {
	if u.Op != token.ADD && u.Op != token.SUB {
		return 0, false
	}
	v, ok := evalRawDurationLiteral(u.X, aliases)
	if !ok {
		return 0, false
	}
	if u.Op == token.SUB {
		return -v, true
	}
	return v, true
}

func evalBinaryDurationLiteral(bin *ast.BinaryExpr, aliases map[string]string) (float64, bool) {
	l, okL := evalRawDurationLiteral(bin.X, aliases)
	r, okR := evalRawDurationLiteral(bin.Y, aliases)
	if !okL || !okR {
		return 0, false
	}
	switch bin.Op {
	case token.MUL:
		return l * r, true
	case token.QUO:
		if r == 0 {
			return 0, false
		}
		return l / r, true
	case token.ADD:
		return l + r, true
	case token.SUB:
		return l - r, true
	default:
		return 0, false
	}
}

func evalDurationConversion(call *ast.CallExpr, aliases map[string]string) (float64, bool) {
	if len(call.Args) != 1 || !isSelectorFromPkg(call.Fun, aliases, "time", "Duration") {
		return 0, false
	}
	return evalRawDurationLiteral(call.Args[0], aliases)
}

func evalTimeUnitSelector(sel *ast.SelectorExpr, aliases map[string]string) (float64, bool) {
	ident, ok := sel.X.(*ast.Ident)
	if !ok || aliases[ident.Name] != "time" {
		return 0, false
	}
	val, exists := timeDurationUnitValues[sel.Sel.Name]
	return val, exists
}

func parseNumberLit(lit *ast.BasicLit) (float64, bool) {
	if lit.Kind != token.INT && lit.Kind != token.FLOAT {
		return 0, false
	}
	clean := strings.ReplaceAll(lit.Value, "_", "")
	if v, err := strconv.ParseInt(clean, 0, 64); err == nil {
		return float64(v), true
	}
	if v, err := strconv.ParseFloat(clean, 64); err == nil {
		return v, true
	}
	return 0, false
}

func inspectJSTSTimeoutAntiPatterns(absPath, relSlash string) []toolutil.Finding {
	raw, err := os.ReadFile(absPath)
	if err != nil {
		return nil
	}
	clean := blankJSNonCodePreserveNewlines(string(raw))
	matches := abortSignalTimeoutLitRe.FindAllStringSubmatchIndex(clean, -1)
	if len(matches) == 0 {
		return nil
	}
	findings := make([]toolutil.Finding, 0, len(matches))
	for _, loc := range matches {
		line := 1 + strings.Count(clean[:loc[0]], "\n")
		findings = append(findings, ap01Finding(
			relSlash,
			line,
			"检测到一刀切硬编码超时（AbortSignal.timeout 直接内联数字字面量）",
			"将超时时长改为可配置参数、配置项或具名预算常量，避免共享封装误杀正常长任务",
		))
	}
	return findings
}

// blankJSNonCodePreserveNewlines blanks JS/TS comments, quoted strings, regex literals,
// and template literal static text while preserving newlines and ${...} template expressions.
func blankJSNonCodePreserveNewlines(src string) string {
	b := []byte(strings.ReplaceAll(src, "\r\n", "\n"))
	scanJSSegment(b, 0, false)
	return string(b)
}

func scanJSSegment(b []byte, start int, stopOnCloseBrace bool) int {
	braceDepth := 0
	for i := start; i < len(b); i++ {
		ch := b[i]
		if stopOnCloseBrace {
			if ch == '{' {
				braceDepth++
				continue
			}
			if ch == '}' {
				if braceDepth == 0 {
					return i
				}
				braceDepth--
				continue
			}
		}
		switch ch {
		case '\'', '"':
			i = blankJSQuotedString(b, i, ch)
		case '`':
			i = blankJSTemplateLiteral(b, i)
		case '/':
			i = handleJSSlash(b, i)
		}
	}
	return len(b) - 1
}

func handleJSSlash(b []byte, pos int) int {
	if pos+1 < len(b) && b[pos+1] == '/' {
		return toolutil.BlankUntilNewline(b, pos)
	}
	if pos+1 < len(b) && b[pos+1] == '*' {
		return toolutil.BlankJSBlockComment(b, pos)
	}
	if canStartJSRegex(b, pos) {
		return blankJSRegexLiteral(b, pos)
	}
	return pos
}

func canStartJSRegex(b []byte, slashPos int) bool {
	i := slashPos - 1
	for i >= 0 && (b[i] == ' ' || b[i] == '\t' || b[i] == '\n') {
		i--
	}
	if i < 0 {
		return true
	}
	switch b[i] {
	case '=', '(', ',', ':', ';', '!', '&', '|', '?', '{', '[', '+', '-', '*', '%', '^', '~':
		return true
	}
	return endsWithJSKeyword(b, i)
}

func endsWithJSKeyword(b []byte, end int) bool {
	start := end
	for start >= 0 && isJSIdentChar(b[start]) {
		start--
	}
	word := string(b[start+1 : end+1])
	switch word {
	case "return", "case", "throw", "in", "of", "typeof", "void", "delete", "new", "yield", "await":
		return true
	default:
		return false
	}
}

func isJSIdentChar(ch byte) bool {
	return (ch >= 'a' && ch <= 'z') || (ch >= 'A' && ch <= 'Z') || (ch >= '0' && ch <= '9') || ch == '_' || ch == '$'
}

func findJSRegexLiteralEnd(b []byte, start int) int {
	inClass := false
	for i := start + 1; i < len(b); i++ {
		ch := b[i]
		if ch == '\n' {
			return -1
		}
		if ch == '\\' && i+1 < len(b) && b[i+1] != '\n' {
			i++
			continue
		}
		if ch == '[' {
			inClass = true
		} else if ch == ']' {
			inClass = false
		} else if ch == '/' && !inClass {
			return i
		}
	}
	return -1
}

func blankJSRegexLiteral(b []byte, start int) int {
	end := findJSRegexLiteralEnd(b, start)
	if end < 0 {
		return start
	}
	for i := start; i <= end; i++ {
		b[i] = ' '
	}
	return end
}

// blankJSQuotedString blanks '...' or "..." content, stopping at unescaped newline
// so malformed or regex-adjacent apostrophes cannot swallow later lines.
func blankJSQuotedString(b []byte, start int, quote byte) int {
	b[start] = ' '
	for i := start + 1; i < len(b); i++ {
		ch := b[i]
		if ch == '\n' {
			return i
		}
		if ch == '\\' && i+1 < len(b) {
			b[i] = ' '
			if b[i+1] != '\n' {
				b[i+1] = ' '
			}
			i++
			continue
		}
		b[i] = ' '
		if ch == quote {
			return i
		}
	}
	return len(b) - 1
}

func blankJSTemplateLiteral(b []byte, start int) int {
	b[start] = ' '
	for i := start + 1; i < len(b); i++ {
		ch := b[i]
		if ch == '\\' && i+1 < len(b) {
			b[i] = ' '
			if b[i+1] != '\n' {
				b[i+1] = ' '
			}
			i++
			continue
		}
		if ch == '`' {
			b[i] = ' '
			return i
		}
		if ch == '$' && i+1 < len(b) && b[i+1] == '{' {
			i = scanJSSegment(b, i+2, true)
			continue
		}
		if ch != '\n' {
			b[i] = ' '
		}
	}
	return len(b) - 1
}

func ap01Finding(file string, line int, msg, hint string) toolutil.Finding {
	return toolutil.Finding{
		RuleID:  "AP-01",
		File:    file,
		Line:    line,
		Message: msg,
		FixHint: hint,
	}
}
