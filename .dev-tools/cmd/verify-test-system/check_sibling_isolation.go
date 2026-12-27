package main

import (
	"io/fs"
	"os"
	"path"
	"path/filepath"
	"regexp"
	"strconv"
	"strings"

	"eucli-test-base-devtools/common/toolutil"
)

var (
	topLevelIsolatedZones = []string{"tools", "plugins"}
	sharedSiblingNames    = map[string]bool{"common": true, "shared": true}

	jsFromImportRe    = regexp.MustCompile(`(?m)\b(?:import|export)\s+[^;]*?\bfrom\s+['"]([^'"\n]+)['"]`)
	jsSideEffectImpRe = regexp.MustCompile(`(?m)\bimport\s+['"]([^'"\n]+)['"]`)
	jsDynamicImpRe    = regexp.MustCompile(`\bimport\s*\(\s*['"]([^'"\n]+)['"]\s*\)`)
	jsRequireRe       = regexp.MustCompile(`\brequire\s*\(\s*['"]([^'"\n]+)['"]\s*\)`)

	pyFromImportRe = regexp.MustCompile(`^\s*from\s+(\.+[a-zA-Z0-9_.]*|[a-zA-Z_][a-zA-Z0-9_.]*)\s+import\s+(.+)$`)
	pyImportRe     = regexp.MustCompile(`^\s*import\s+(.+)$`)
)

type goModuleInfo struct {
	name   string
	relDir string
}

func isSharedSibling(name string) bool {
	return sharedSiblingNames[name]
}

// checkCrossSiblingTarget is the unified sibling isolation verdict shared by
// .dev-tools/* and top-level tools/ + plugins/ zones.
func checkCrossSiblingTarget(relSlash string, line int, srcZone, srcSibling, dstZone, dstSibling, fullImp, fixHint string) []toolutil.Finding {
	if dstSibling == "" || isSharedSibling(dstSibling) {
		return nil
	}
	if srcZone == dstZone && srcSibling == dstSibling {
		return nil
	}
	label := srcSibling
	if label == "" {
		label = srcZone
	}
	return []toolutil.Finding{{
		RuleID:  "ISO-02",
		File:    relSlash,
		Line:    line,
		Message: "同级目录禁止互相导入 (" + label + " -> " + fullImp + ")",
		FixHint: fixHint,
	}}
}

func discoverTopLevelZoneSiblings(absRoot string) map[string]map[string]bool {
	result := make(map[string]map[string]bool)
	for _, zone := range topLevelIsolatedZones {
		entries, err := os.ReadDir(filepath.Join(absRoot, zone))
		if err != nil {
			continue
		}
		subs := make(map[string]bool)
		for _, e := range entries {
			if e.IsDir() && !toolutil.IsIgnoredWalkDir(e.Name()) {
				subs[e.Name()] = true
			}
		}
		if len(subs) >= 2 {
			result[zone] = subs
		}
	}
	return result
}

func topLevelFileZoneAndSibling(relSlash string) (string, string) {
	for _, zone := range topLevelIsolatedZones {
		prefix := zone + "/"
		if !strings.HasPrefix(relSlash, prefix) {
			continue
		}
		rest := strings.TrimPrefix(relSlash, prefix)
		sib, tail, ok := strings.Cut(rest, "/")
		if ok && sib != "" && tail != "" {
			return zone, sib
		}
	}
	return "", ""
}

func topLevelTargetZoneAndSibling(relPath string, zoneSiblings map[string]map[string]bool) (string, string) {
	clean := path.Clean(strings.TrimPrefix(relPath, "./"))
	for _, zone := range topLevelIsolatedZones {
		subs := zoneSiblings[zone]
		if len(subs) == 0 {
			continue
		}
		prefix := zone + "/"
		if !strings.HasPrefix(clean, prefix) {
			continue
		}
		rest := strings.TrimPrefix(clean, prefix)
		sib := strings.Split(rest, "/")[0]
		if subs[sib] {
			return zone, sib
		}
	}
	return "", ""
}

func checkTopLevelGoSiblingImport(relSlash string, line int, impPath string, hostMods []goModuleInfo, zoneSiblings map[string]map[string]bool) []toolutil.Finding {
	srcZone, srcSib := topLevelFileZoneAndSibling(relSlash)
	if srcZone == "" || len(zoneSiblings[srcZone]) == 0 {
		return nil
	}
	targetRel, ok := resolveGoImportToRepoRel(impPath, hostMods)
	if !ok {
		return nil
	}
	dstZone, dstSib := topLevelTargetZoneAndSibling(targetRel, zoneSiblings)
	if dstZone != srcZone {
		return nil
	}
	return checkCrossSiblingTarget(relSlash, line, srcZone, srcSib, dstZone, dstSib, impPath, topLevelSiblingFixHint(srcZone))
}

func resolveGoImportToRepoRel(impPath string, hostMods []goModuleInfo) (string, bool) {
	for _, mod := range hostMods {
		if !matchesModule(impPath, mod.name) {
			continue
		}
		suffix := strings.TrimPrefix(strings.TrimPrefix(impPath, mod.name), "/")
		if mod.relDir == "" {
			return suffix, true
		}
		if suffix == "" {
			return mod.relDir, true
		}
		return path.Join(mod.relDir, suffix), true
	}
	return "", false
}

func topLevelSiblingFixHint(zone string) string {
	return "公共代码请抽离到 " + zone + "/common/ 或 " + zone + "/shared/，同级子目录禁止互相导入"
}

func checkTopLevelScriptSiblingImports(absRoot string, zoneSiblings map[string]map[string]bool) []toolutil.Finding {
	if len(zoneSiblings) == 0 {
		return nil
	}
	var findings []toolutil.Finding
	for _, zone := range topLevelIsolatedZones {
		if len(zoneSiblings[zone]) == 0 {
			continue
		}
		zoneDir := filepath.Join(absRoot, zone)
		_ = filepath.WalkDir(zoneDir, func(p string, d fs.DirEntry, walkErr error) error {
			if walkErr != nil {
				return walkErr
			}
			if d.IsDir() {
				if p != zoneDir && toolutil.IsIgnoredWalkDir(d.Name()) {
					return filepath.SkipDir
				}
				return nil
			}
			rel, err := filepath.Rel(absRoot, p)
			if err != nil {
				return err
			}
			relSlash := filepath.ToSlash(rel)
			srcZone, srcSib := topLevelFileZoneAndSibling(relSlash)
			if srcZone == "" {
				return nil
			}
			ext := strings.ToLower(filepath.Ext(d.Name()))
			switch {
			case toolutil.IsJSTSExt(ext):
				findings = append(findings, inspectJSTSSiblingImports(p, relSlash, srcZone, srcSib, zoneSiblings)...)
			case ext == ".py":
				findings = append(findings, inspectPythonSiblingImports(p, relSlash, srcZone, srcSib, zoneSiblings)...)
			}
			return nil
		})
	}
	return findings
}

func inspectJSTSSiblingImports(absPath, relSlash, srcZone, srcSib string, zoneSiblings map[string]map[string]bool) []toolutil.Finding {
	raw, err := os.ReadFile(absPath)
	if err != nil {
		return nil
	}
	clean := toolutil.StripJSCommentsPreserveNewlines(string(raw))
	dir := path.Dir(relSlash)
	seen := make(map[string]bool)
	var findings []toolutil.Finding

	regexes := []*regexp.Regexp{jsFromImportRe, jsSideEffectImpRe, jsDynamicImpRe, jsRequireRe}
	for _, re := range regexes {
		for _, loc := range re.FindAllStringSubmatchIndex(clean, -1) {
			spec := strings.TrimSpace(clean[loc[2]:loc[3]])
			if !strings.HasPrefix(spec, "./") && !strings.HasPrefix(spec, "../") {
				continue
			}
			line := 1 + strings.Count(clean[:loc[2]], "\n")
			dedupKey := spec + ":" + strconv.Itoa(line)
			if seen[dedupKey] {
				continue
			}
			seen[dedupKey] = true

			resolved := path.Clean(path.Join(dir, spec))
			dstZone, dstSib := topLevelTargetZoneAndSibling(resolved, zoneSiblings)
			if dstZone != srcZone {
				continue
			}
			findings = append(findings, checkCrossSiblingTarget(relSlash, line, srcZone, srcSib, dstZone, dstSib, spec, topLevelSiblingFixHint(srcZone))...)
		}
	}
	return findings
}

func inspectPythonSiblingImports(absPath, relSlash, srcZone, srcSib string, zoneSiblings map[string]map[string]bool) []toolutil.Finding {
	raw, err := os.ReadFile(absPath)
	if err != nil {
		return nil
	}
	clean := stripPythonCommentsAndDocstrings(string(raw))
	lines := strings.Split(clean, "\n")
	var findings []toolutil.Finding

	for i := 0; i < len(lines); i++ {
		lineNo := i + 1
		stmt := lines[i]
		// Join simple parenthesized multi-line import statements.
		if strings.Contains(stmt, "import") && strings.Contains(stmt, "(") && !strings.Contains(stmt, ")") {
			var sb strings.Builder
			sb.WriteString(stmt)
			for i+1 < len(lines) {
				i++
				sb.WriteByte(' ')
				sb.WriteString(lines[i])
				if strings.Contains(lines[i], ")") {
					break
				}
			}
			stmt = sb.String()
		}

		if m := pyFromImportRe.FindStringSubmatch(stmt); m != nil {
			findings = append(findings, checkPythonFromImport(relSlash, lineNo, srcZone, srcSib, m[1], m[2], zoneSiblings)...)
			continue
		}
		if m := pyImportRe.FindStringSubmatch(stmt); m != nil {
			findings = append(findings, checkPythonPlainImport(relSlash, lineNo, srcZone, srcSib, m[1], zoneSiblings)...)
		}
	}
	return findings
}

func checkPythonFromImport(relSlash string, line int, srcZone, srcSib, modSpec, namesSpec string, zoneSiblings map[string]map[string]bool) []toolutil.Finding {
	if strings.HasPrefix(modSpec, ".") {
		return checkPythonRelativeFrom(relSlash, line, srcZone, srcSib, modSpec, namesSpec, zoneSiblings)
	}
	if modSpec == srcZone {
		var findings []toolutil.Finding
		for _, name := range parsePythonImportedNames(namesSpec) {
			if zoneSiblings[srcZone][name] {
				findings = append(findings, checkCrossSiblingTarget(relSlash, line, srcZone, srcSib, srcZone, name, modSpec+"."+name, topLevelSiblingFixHint(srcZone))...)
			}
		}
		return findings
	}
	if strings.HasPrefix(modSpec, srcZone+".") {
		rest := strings.TrimPrefix(modSpec, srcZone+".")
		targetSib := strings.Split(rest, ".")[0]
		if zoneSiblings[srcZone][targetSib] {
			return checkCrossSiblingTarget(relSlash, line, srcZone, srcSib, srcZone, targetSib, modSpec, topLevelSiblingFixHint(srcZone))
		}
	}
	return nil
}

func checkPythonRelativeFrom(relSlash string, line int, srcZone, srcSib, modSpec, namesSpec string, zoneSiblings map[string]map[string]bool) []toolutil.Finding {
	dots := 0
	for dots < len(modSpec) && modSpec[dots] == '.' {
		dots++
	}
	restMod := modSpec[dots:]
	baseDir := path.Dir(relSlash)
	for step := 1; step < dots; step++ {
		if baseDir == "." || baseDir == "" {
			return nil
		}
		baseDir = path.Dir(baseDir)
	}

	if restMod != "" {
		resolved := path.Clean(path.Join(baseDir, strings.ReplaceAll(restMod, ".", "/")))
		dstZone, dstSib := topLevelTargetZoneAndSibling(resolved, zoneSiblings)
		if dstZone != srcZone {
			return nil
		}
		return checkCrossSiblingTarget(relSlash, line, srcZone, srcSib, dstZone, dstSib, modSpec, topLevelSiblingFixHint(srcZone))
	}

	var findings []toolutil.Finding
	for _, name := range parsePythonImportedNames(namesSpec) {
		resolved := path.Clean(path.Join(baseDir, name))
		dstZone, dstSib := topLevelTargetZoneAndSibling(resolved, zoneSiblings)
		if dstZone != srcZone {
			continue
		}
		findings = append(findings, checkCrossSiblingTarget(relSlash, line, srcZone, srcSib, dstZone, dstSib, modSpec+" "+name, topLevelSiblingFixHint(srcZone))...)
	}
	return findings
}

func checkPythonPlainImport(relSlash string, line int, srcZone, srcSib, targetsSpec string, zoneSiblings map[string]map[string]bool) []toolutil.Finding {
	var findings []toolutil.Finding
	for _, item := range strings.Split(targetsSpec, ",") {
		mod := strings.TrimSpace(item)
		if before, _, ok := strings.Cut(mod, " as "); ok {
			mod = strings.TrimSpace(before)
		}
		if !strings.HasPrefix(mod, srcZone+".") {
			continue
		}
		targetSib := strings.Split(strings.TrimPrefix(mod, srcZone+"."), ".")[0]
		if zoneSiblings[srcZone][targetSib] {
			findings = append(findings, checkCrossSiblingTarget(relSlash, line, srcZone, srcSib, srcZone, targetSib, mod, topLevelSiblingFixHint(srcZone))...)
		}
	}
	return findings
}

func parsePythonImportedNames(raw string) []string {
	trimmed := strings.TrimSpace(raw)
	trimmed = strings.TrimPrefix(trimmed, "(")
	trimmed = strings.TrimSuffix(trimmed, ")")
	var out []string
	for _, part := range strings.Split(trimmed, ",") {
		name := strings.TrimSpace(part)
		if before, _, ok := strings.Cut(name, " as "); ok {
			name = strings.TrimSpace(before)
		}
		if name != "" && name != "*" {
			out = append(out, name)
		}
	}
	return out
}

// stripPythonCommentsAndDocstrings blanks # comments and triple-quoted strings
// while preserving line breaks so line numbers remain exact.
func stripPythonCommentsAndDocstrings(src string) string {
	b := []byte(strings.ReplaceAll(src, "\r\n", "\n"))
	for i := 0; i < len(b); i++ {
		ch := b[i]
		if (ch == '"' || ch == '\'') && isTripleQuoteAt(b, i, ch) {
			i = blankPythonTripleQuote(b, i, ch)
			continue
		}
		if ch == '"' || ch == '\'' {
			i = toolutil.AdvancePastQuoted(b, i, ch, true)
			continue
		}
		if ch == '#' {
			i = toolutil.BlankUntilNewline(b, i)
		}
	}
	return string(b)
}

func isTripleQuoteAt(b []byte, pos int, quote byte) bool {
	return pos+2 < len(b) && b[pos] == quote && b[pos+1] == quote && b[pos+2] == quote
}

func blankPythonTripleQuote(b []byte, start int, quote byte) int {
	b[start], b[start+1], b[start+2] = ' ', ' ', ' '
	for i := start + 3; i < len(b); i++ {
		if b[i] == '\\' && i+1 < len(b) {
			b[i] = ' '
			if b[i+1] != '\n' {
				b[i+1] = ' '
			}
			i++
			continue
		}
		if isTripleQuoteAt(b, i, quote) {
			b[i], b[i+1], b[i+2] = ' ', ' ', ' '
			return i + 2
		}
		if b[i] != '\n' {
			b[i] = ' '
		}
	}
	return len(b) - 1
}
