package toolutil

import (
	"go/ast"
	"path/filepath"
	"strconv"
	"strings"
)

var ignoredWalkDirs = map[string]bool{
	".git":                 true,
	"node_modules":         true,
	"dist":                 true,
	"dist-app":             true,
	"dist-ssr":             true,
	"target":               true,
	"vendor":               true,
	".tmp":                 true,
	".cache":               true,
	".venv":                true,
	"venv":                 true,
	"__pycache__":          true,
	".pnpm":                true,
	".vite":                true,
	".vite-temp":           true,
	".vitest-cache":        true,
	".dart_tool":           true,
	".next":                true,
	".nuxt":                true,
	".worktrees":           true,
	".dev-workspace":       true,
	".ci-logs":             true,
	"release-raw-artifact": true,
	"management":           true,
}

// IsIgnoredWalkDir reports whether a directory name should be skipped during repository walks.
func IsIgnoredWalkDir(name string) bool {
	return ignoredWalkDirs[name]
}

// IsJSTSExt reports whether a lowercase file extension (including leading dot) is JavaScript or TypeScript.
func IsJSTSExt(ext string) bool {
	switch ext {
	case ".js", ".mjs", ".cjs", ".jsx", ".ts", ".mts", ".cts", ".tsx":
		return true
	default:
		return false
	}
}

// BuildGoImportAliasMap maps local package identifiers in a parsed Go file to their import paths.
func BuildGoImportAliasMap(file *ast.File) map[string]string {
	m := make(map[string]string, len(file.Imports))
	for _, imp := range file.Imports {
		pathStr, err := strconv.Unquote(imp.Path.Value)
		if err != nil {
			continue
		}
		alias := filepath.Base(pathStr)
		if strings.HasPrefix(alias, "v") && len(alias) >= 2 && alias[1] >= '0' && alias[1] <= '9' {
			// e.g. math/rand/v2 -> default identifier is "rand"
			alias = filepath.Base(filepath.Dir(pathStr))
		}
		if imp.Name != nil {
			alias = imp.Name.Name
		}
		m[alias] = pathStr
	}
	return m
}

// StripYAMLComment removes trailing # comments outside single/double quotes and trims whitespace.
func StripYAMLComment(line string) string {
	inSingle := false
	inDouble := false
	for i := 0; i < len(line); i++ {
		switch line[i] {
		case '\'':
			if !inDouble {
				inSingle = !inSingle
			}
		case '"':
			if !inSingle {
				inDouble = !inDouble
			}
		case '#':
			if !inSingle && !inDouble {
				return strings.TrimSpace(line[:i])
			}
		}
	}
	return strings.TrimSpace(line)
}

// StripJSCommentsPreserveNewlines replaces // and /* */ comments with spaces
// while keeping string literals and line numbers completely intact.
func StripJSCommentsPreserveNewlines(src string) string {
	b := []byte(strings.ReplaceAll(src, "\r\n", "\n"))
	for i := 0; i < len(b); i++ {
		switch b[i] {
		case '"', '\'', '`':
			i = AdvancePastQuoted(b, i, b[i], false)
		case '/':
			if i+1 < len(b) && b[i+1] == '/' {
				i = BlankUntilNewline(b, i)
			} else if i+1 < len(b) && b[i+1] == '*' {
				i = BlankJSBlockComment(b, i)
			}
		}
	}
	return string(b)
}

// AdvancePastQuoted returns the index of the closing quote (or newline if stopAtNewline is true).
func AdvancePastQuoted(b []byte, start int, quote byte, stopAtNewline bool) int {
	for i := start + 1; i < len(b); i++ {
		if b[i] == '\\' && i+1 < len(b) {
			i++
			continue
		}
		if b[i] == quote || (stopAtNewline && b[i] == '\n') {
			return i
		}
	}
	return len(b) - 1
}

// BlankUntilNewline replaces bytes from start until the next newline with spaces.
func BlankUntilNewline(b []byte, start int) int {
	i := start
	for i < len(b) && b[i] != '\n' {
		b[i] = ' '
		i++
	}
	return i
}

// BlankJSBlockComment replaces a /* ... */ block comment with spaces while preserving newlines.
func BlankJSBlockComment(b []byte, start int) int {
	b[start] = ' '
	b[start+1] = ' '
	for i := start + 2; i < len(b); i++ {
		if b[i] == '*' && i+1 < len(b) && b[i+1] == '/' {
			b[i] = ' '
			b[i+1] = ' '
			return i + 1
		}
		if b[i] != '\n' {
			b[i] = ' '
		}
	}
	return len(b) - 1
}
