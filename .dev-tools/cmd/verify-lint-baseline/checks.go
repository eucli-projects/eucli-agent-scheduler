package main

import (
	"encoding/json"
	"io/fs"
	"os"
	"path"
	"path/filepath"
	"regexp"
	"sort"
	"strings"

	"eucli-test-base-devtools/common/toolutil"
)

const maxTSConfigExtendsDepth = 5

var (
	requiredRustAntiSlopLints = []string{"dbg_macro", "todo", "unimplemented"}
	rustComplexityOrPedantic  = []string{"cognitive_complexity", "complexity", "pedantic"}
	eslintConfigCandidates    = []string{
		"eslint.config.mjs",
		"eslint.config.js",
		"eslint.config.cjs",
		"eslint.config.ts",
		"eslint.config.mts",
		"eslint.config.cts",
		".eslintrc.json",
		".eslintrc.js",
		".eslintrc.cjs",
		".eslintrc.yml",
		".eslintrc.yaml",
		".eslintrc",
	}
	eslintNoEmptyRuleRe         = buildESLintRuleRegex("no-empty")
	eslintFloatingPromiseRuleRe = buildESLintRuleRegex("@typescript-eslint/no-floating-promises")
	eslintAllowEmptyCatchTrueRe = regexp.MustCompile(`(?i)\ballowEmptyCatch\b\s*:\s*true\b`)
	eslintFloatingPresetRe      = regexp.MustCompile(`(?:recommendedTypeChecked|strictTypeChecked|recommended-type-checked|strict-type-checked)`)
	eslintEmptyPresetRe         = regexp.MustCompile(`(?:\bjs\.configs\.recommended\b|\beslint\.configs\.recommended\b|['"]eslint:recommended['"])`)
)

func buildESLintRuleRegex(ruleName string) *regexp.Regexp {
	quoted := regexp.QuoteMeta(ruleName)
	return regexp.MustCompile(`(?:['"]` + quoted + `['"]|\b` + quoted + `\b)\s*:\s*(\[[^\]]*\]|['"]?(?:off|warn|error|0|1|2)['"]?)`)
}

type discoveredConfigs struct {
	cargoFiles     []string
	tsconfigFiles  []string
	pyprojectFiles []string
}

func isLintBaselineSkipDir(name string) bool {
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

// auditRepoLintBaseline recursively discovers and validates Rust, TypeScript/ESLint,
// and Python lint configurations across the repository.
func auditRepoLintBaseline(absRoot string) ([]CheckedConfig, []toolutil.Finding) {
	disc := discoverLintConfigs(absRoot)
	var checked []CheckedConfig
	var findings []toolutil.Finding

	rustChecked, rustFindings := checkRustLintConfigs(absRoot, disc.cargoFiles)
	checked = append(checked, rustChecked...)
	findings = append(findings, rustFindings...)

	tsChecked, tsFindings := checkTypeScriptLintConfigs(absRoot, disc.tsconfigFiles)
	checked = append(checked, tsChecked...)
	findings = append(findings, tsFindings...)

	pyChecked, pyFindings := checkPythonLintConfigs(absRoot, disc.pyprojectFiles)
	checked = append(checked, pyChecked...)
	findings = append(findings, pyFindings...)

	sort.Slice(checked, func(i, j int) bool {
		if checked[i].File != checked[j].File {
			return checked[i].File < checked[j].File
		}
		return checked[i].Stack < checked[j].Stack
	})
	toolutil.SortFindings(findings)
	return checked, findings
}

func discoverLintConfigs(absRoot string) discoveredConfigs {
	var disc discoveredConfigs
	_ = filepath.WalkDir(absRoot, func(p string, d fs.DirEntry, walkErr error) error {
		if walkErr != nil {
			return walkErr
		}
		if d.IsDir() {
			if p != absRoot && isLintBaselineSkipDir(d.Name()) {
				return filepath.SkipDir
			}
			return nil
		}
		rel, err := filepath.Rel(absRoot, p)
		if err != nil {
			return err
		}
		relSlash := filepath.ToSlash(rel)
		switch d.Name() {
		case "Cargo.toml":
			disc.cargoFiles = append(disc.cargoFiles, relSlash)
		case "tsconfig.json":
			disc.tsconfigFiles = append(disc.tsconfigFiles, relSlash)
		case "pyproject.toml":
			disc.pyprojectFiles = append(disc.pyprojectFiles, relSlash)
		}
		return nil
	})
	sort.Strings(disc.cargoFiles)
	sort.Strings(disc.tsconfigFiles)
	sort.Strings(disc.pyprojectFiles)
	return disc
}

type cargoManifest struct {
	relPath     string
	dirRel      string
	doc         *tomlDoc
	isWorkspace bool
	isPackage   bool
	usesWSLints bool
}

func checkRustLintConfigs(absRoot string, cargoRels []string) ([]CheckedConfig, []toolutil.Finding) {
	if len(cargoRels) == 0 {
		return nil, nil
	}
	var checked []CheckedConfig
	var findings []toolutil.Finding
	manifests := make([]*cargoManifest, 0, len(cargoRels))
	byDir := make(map[string]*cargoManifest, len(cargoRels))

	for _, rel := range cargoRels {
		checked = append(checked, CheckedConfig{Stack: "rust", File: rel})
		raw, err := os.ReadFile(filepath.Join(absRoot, filepath.FromSlash(rel)))
		if err != nil {
			findings = append(findings, lint09Finding(rel, 0, "无法读取 "+rel+": "+err.Error(), "检查文件权限并配置 [lints.clippy]"))
			continue
		}
		doc := parseTOML(string(raw))
		dirRel := path.Dir(rel)
		if dirRel == "." {
			dirRel = ""
		}
		m := &cargoManifest{
			relPath:     rel,
			dirRel:      dirRel,
			doc:         doc,
			isWorkspace: doc.hasSection("workspace") || doc.hasSectionPrefix("workspace"),
			isPackage:   doc.hasSection("package"),
			usesWSLints: usesWorkspaceLints(doc),
		}
		manifests = append(manifests, m)
		byDir[dirRel] = m
	}

	checkedWS := make(map[string]bool)
	for _, m := range manifests {
		findings = append(findings, validateCargoManifest(m, byDir, checkedWS)...)
	}
	return checked, findings
}

func validateCargoManifest(m *cargoManifest, byDir map[string]*cargoManifest, checkedWS map[string]bool) []toolutil.Finding {
	if m.isWorkspace {
		return validateWorkspaceCargo(m, checkedWS)
	}
	if !m.usesWSLints {
		return validateClippyTable(m.relPath, m.doc, "lints")
	}
	ws := findEnclosingWorkspace(m.dirRel, byDir)
	if ws == nil {
		return []toolutil.Finding{lint09Finding(
			m.relPath, 0,
			"声明了 lints.workspace = true，但祖先目录缺少 Cargo.toml 工作区定义",
			"在工作区根 Cargo.toml 配置 [workspace.lints.clippy] 或在 "+m.relPath+" 直接声明 [lints.clippy]",
		)}
	}
	if checkedWS[ws.relPath] {
		return nil
	}
	checkedWS[ws.relPath] = true
	return validateClippyTable(ws.relPath, ws.doc, "workspace.lints")
}

func validateWorkspaceCargo(m *cargoManifest, checkedWS map[string]bool) []toolutil.Finding {
	var findings []toolutil.Finding
	if m.doc.hasSection("workspace.lints.clippy") || !m.isPackage || m.usesWSLints {
		if !checkedWS[m.relPath] {
			checkedWS[m.relPath] = true
			findings = append(findings, validateClippyTable(m.relPath, m.doc, "workspace.lints")...)
		}
		if !m.isPackage || m.usesWSLints {
			return findings
		}
	}
	findings = append(findings, validateClippyTable(m.relPath, m.doc, "lints")...)
	return findings
}

func findEnclosingWorkspace(dirRel string, byDir map[string]*cargoManifest) *cargoManifest {
	cur := dirRel
	for cur != "" {
		parent := path.Dir(cur)
		if parent == "." {
			parent = ""
		}
		if ws, ok := byDir[parent]; ok && ws.isWorkspace {
			return ws
		}
		if parent == cur {
			break
		}
		cur = parent
	}
	return nil
}

func usesWorkspaceLints(doc *tomlDoc) bool {
	if entry, ok := doc.get("lints", "workspace"); ok {
		val, valid := parseTOMLBool(entry.raw)
		return valid && val
	}
	entry, ok := doc.get("", "lints")
	if !ok {
		return false
	}
	tbl, isTbl := parseTOMLInlineTable(entry.raw)
	if !isTbl {
		return false
	}
	rawWS, has := tbl["workspace"]
	if !has {
		return false
	}
	val, valid := parseTOMLBool(rawWS)
	return valid && val
}

func validateClippyTable(fileRel string, doc *tomlDoc, lintPrefix string) []toolutil.Finding {
	clippySec := lintPrefix + ".clippy"
	rustSec := lintPrefix + ".rust"
	var findings []toolutil.Finding

	if lvl, line, ok := tomlLintLevel(doc, rustSec, "warnings"); ok && lvl == "allow" {
		findings = append(findings, lint09Finding(
			fileRel, line,
			"禁止在 ["+rustSec+"] 中全局放行 warnings = \"allow\"",
			"移除 warnings = \"allow\"，保持 Rust 编译器告警门禁生效",
		))
	}
	if lvl, line, ok := tomlLintLevel(doc, clippySec, "warnings"); ok && lvl == "allow" {
		findings = append(findings, lint09Finding(
			fileRel, line,
			"禁止在 ["+clippySec+"] 中全局放行 warnings = \"allow\"",
			"移除 warnings = \"allow\"",
		))
	}
	if lvl, line, ok := tomlLintLevel(doc, clippySec, "all"); ok && lvl == "allow" {
		findings = append(findings, lint09Finding(
			fileRel, line,
			"禁止在 ["+clippySec+"] 中全局放行 all = \"allow\"",
			"移除 all = \"allow\"，保留 Clippy 核心与反敷衍规则门禁",
		))
	}

	if !doc.hasSection(clippySec) {
		findings = append(findings, lint09Finding(
			fileRel, 0,
			"Rust 清单缺少 ["+clippySec+"] Clippy 静态检查基线配置",
			"添加 ["+clippySec+"] 并配置 dbg_macro/todo/unimplemented = \"deny\" 及 cognitive_complexity/complexity/pedantic 基线",
		))
		return findings
	}

	var missingOrWeak []string
	for _, rule := range requiredRustAntiSlopLints {
		lvl, _, ok := tomlLintLevel(doc, clippySec, rule)
		if !ok || (lvl != "deny" && lvl != "forbid") {
			missingOrWeak = append(missingOrWeak, rule)
		}
	}
	if len(missingOrWeak) > 0 {
		findings = append(findings, lint09Finding(
			fileRel, 0,
			"["+clippySec+"] 未将关键反敷衍规则设为 deny/forbid: "+strings.Join(missingOrWeak, ", "),
			"在 ["+clippySec+"] 中为 dbg_macro、todo、unimplemented 设置 \"deny\" 或 \"forbid\"",
		))
	}

	hasComplexityOrPedantic := false
	for _, rule := range rustComplexityOrPedantic {
		if lvl, _, ok := tomlLintLevel(doc, clippySec, rule); ok && (lvl == "deny" || lvl == "forbid" || lvl == "warn") {
			hasComplexityOrPedantic = true
			break
		}
	}
	if !hasComplexityOrPedantic {
		findings = append(findings, lint09Finding(
			fileRel, 0,
			"["+clippySec+"] 缺少复杂度或严格性基线（须启用 cognitive_complexity、complexity 或 pedantic）",
			"在 ["+clippySec+"] 中启用 cognitive_complexity = \"deny\"、complexity 或 pedantic 规则",
		))
	}
	return findings
}

func tomlLintLevel(doc *tomlDoc, section, rule string) (string, int, bool) {
	if entry, ok := doc.get(section, rule); ok {
		if lvl, found := extractTOMLLintLevel(entry.raw); found {
			return lvl, entry.line, true
		}
	}
	subEntry, ok := doc.get(section+"."+rule, "level")
	if !ok {
		return "", 0, false
	}
	if s, isStr := parseTOMLString(subEntry.raw); isStr {
		return strings.ToLower(strings.TrimSpace(s)), subEntry.line, true
	}
	return "", 0, false
}

func extractTOMLLintLevel(raw string) (string, bool) {
	if s, isStr := parseTOMLString(raw); isStr {
		return strings.ToLower(strings.TrimSpace(s)), true
	}
	tbl, isTbl := parseTOMLInlineTable(raw)
	if !isTbl {
		return "", false
	}
	rawLvl, has := tbl["level"]
	if !has {
		return "", false
	}
	s, isStr := parseTOMLString(rawLvl)
	if !isStr {
		return "", false
	}
	return strings.ToLower(strings.TrimSpace(s)), true
}

func lint09Finding(file string, line int, msg, hint string) toolutil.Finding {
	return toolutil.Finding{
		RuleID:  "LINT-09",
		File:    file,
		Line:    line,
		Message: msg,
		FixHint: hint,
	}
}

type tsConfigDoc struct {
	Extends         string `json:"extends"`
	CompilerOptions *struct {
		Strict *bool `json:"strict"`
	} `json:"compilerOptions"`
}

func checkTypeScriptLintConfigs(absRoot string, tsconfigRels []string) ([]CheckedConfig, []toolutil.Finding) {
	if len(tsconfigRels) == 0 {
		return nil, nil
	}
	var checked []CheckedConfig
	var findings []toolutil.Finding
	seenESLint := make(map[string]bool)

	for _, tsRel := range tsconfigRels {
		checked = append(checked, CheckedConfig{Stack: "typescript", File: tsRel})
		tsAbs := filepath.Join(absRoot, filepath.FromSlash(tsRel))
		findings = append(findings, checkTSConfigStrict(absRoot, tsAbs, tsRel, 0, map[string]bool{})...)

		tsDir := filepath.Dir(tsAbs)
		localFound, localChecked, localFindings := checkESLintConfigsInDir(absRoot, tsDir, seenESLint)
		checked = append(checked, localChecked...)
		findings = append(findings, localFindings...)

		if !localFound && tsDir != absRoot {
			_, rootChecked, rootFindings := checkESLintConfigsInDir(absRoot, absRoot, seenESLint)
			checked = append(checked, rootChecked...)
			findings = append(findings, rootFindings...)
		}
	}
	return checked, findings
}

func checkESLintConfigsInDir(absRoot, dirAbs string, seen map[string]bool) (foundAny bool, checked []CheckedConfig, findings []toolutil.Finding) {
	for _, name := range eslintConfigCandidates {
		cfgPath := filepath.Join(dirAbs, name)
		if !toolutil.PathFileExists(cfgPath) {
			continue
		}
		foundAny = true
		rel, err := filepath.Rel(absRoot, cfgPath)
		if err != nil {
			continue
		}
		relSlash := filepath.ToSlash(rel)
		if seen[relSlash] {
			continue
		}
		seen[relSlash] = true
		checked = append(checked, CheckedConfig{Stack: "eslint", File: relSlash})
		findings = append(findings, checkESLintConfigFile(cfgPath, relSlash)...)
	}
	return foundAny, checked, findings
}

func checkTSConfigStrict(absRoot, absFile, relFile string, depth int, visited map[string]bool) []toolutil.Finding {
	if depth > maxTSConfigExtendsDepth || visited[absFile] {
		return []toolutil.Finding{lint10Finding(
			relFile, 0,
			relFile+" 的 extends 继承链过深或存在循环引用，无法确认 strict: true",
			"在 "+relFile+" 的 compilerOptions 中直接声明 \"strict\": true",
		)}
	}
	visited[absFile] = true

	raw, err := os.ReadFile(absFile)
	if err != nil {
		return []toolutil.Finding{lint10Finding(relFile, 0, "无法读取 "+relFile+": "+err.Error(), "检查文件可读性")}
	}
	cleanJSON := stripJSONC(string(raw))
	var parsed tsConfigDoc
	if err := json.Unmarshal([]byte(cleanJSON), &parsed); err != nil {
		return []toolutil.Finding{lint10Finding(
			relFile, 0,
			relFile+" JSON/JSONC 解析失败: "+err.Error(),
			"修正语法错误并在 compilerOptions 中声明 \"strict\": true",
		)}
	}

	if parsed.CompilerOptions != nil && parsed.CompilerOptions.Strict != nil {
		if *parsed.CompilerOptions.Strict {
			return nil
		}
		return []toolutil.Finding{lint10Finding(
			relFile, 0,
			relFile+" 显式关闭了严格类型检查（compilerOptions.strict = false）",
			"将 compilerOptions.strict 设置为 true",
		)}
	}

	if nextAbs, ok := resolveLocalTSConfigExtends(absRoot, filepath.Dir(absFile), parsed.Extends); ok {
		return checkTSConfigStrict(absRoot, nextAbs, relFile, depth+1, visited)
	}

	return []toolutil.Finding{lint10Finding(
		relFile, 0,
		relFile+" 未启用 TypeScript 严格模式（缺少 compilerOptions.strict: true）",
		"在 "+relFile+" 的 compilerOptions 中添加 \"strict\": true",
	)}
}

func resolveLocalTSConfigExtends(absRoot, baseDir, extends string) (string, bool) {
	trimmed := strings.TrimSpace(extends)
	if !strings.HasPrefix(trimmed, "./") && !strings.HasPrefix(trimmed, "../") {
		return "", false
	}
	candidate := filepath.Clean(filepath.Join(baseDir, filepath.FromSlash(trimmed)))
	if !toolutil.PathFileExists(candidate) && !strings.HasSuffix(strings.ToLower(candidate), ".json") {
		candidate += ".json"
	}
	if !toolutil.PathFileExists(candidate) {
		return "", false
	}
	rel, err := filepath.Rel(absRoot, candidate)
	if err != nil || strings.HasPrefix(rel, "..") {
		return "", false
	}
	return candidate, true
}

func checkESLintConfigFile(absPath, relFile string) []toolutil.Finding {
	raw, err := os.ReadFile(absPath)
	if err != nil {
		return []toolutil.Finding{lint10Finding(relFile, 0, "无法读取 "+relFile+": "+err.Error(), "检查文件可读性")}
	}
	text := strings.ReplaceAll(string(raw), "\r\n", "\n")
	var clean string
	lower := strings.ToLower(relFile)
	if strings.HasSuffix(lower, ".yml") || strings.HasSuffix(lower, ".yaml") {
		clean = stripYAMLCommentsPreserveNewlines(text)
	} else {
		clean = toolutil.StripJSCommentsPreserveNewlines(text)
	}

	var findings []toolutil.Finding
	noEmptyEnabled, noEmptyDisabled, emptyCatchAllowed, noEmptyLine := inspectESLintRule(clean, eslintNoEmptyRuleRe)
	fpEnabled, fpDisabled, _, fpLine := inspectESLintRule(clean, eslintFloatingPromiseRuleRe)

	if noEmptyDisabled {
		findings = append(findings, lint10Finding(
			relFile, noEmptyLine,
			"ESLint 配置禁止关闭 no-empty 规则（不允许 'off' 或 0）",
			"启用 'no-empty': ['error', { allowEmptyCatch: false }] 防止静默吞错空块",
		))
	}
	if emptyCatchAllowed {
		findings = append(findings, lint10Finding(
			relFile, noEmptyLine,
			"ESLint 配置中 no-empty 不得开启 allowEmptyCatch: true",
			"将 allowEmptyCatch 设为 false，禁止静默空 catch 块",
		))
	}
	if !noEmptyDisabled && !noEmptyEnabled && !eslintEmptyPresetRe.MatchString(clean) {
		findings = append(findings, lint10Finding(
			relFile, 0,
			"ESLint 配置缺少空块保护（未启用 no-empty 或 @eslint/js recommended 预设）",
			"启用 js.configs.recommended 并配置 'no-empty': ['error', { allowEmptyCatch: false }]",
		))
	}

	if fpDisabled {
		findings = append(findings, lint10Finding(
			relFile, fpLine,
			"ESLint 配置禁止关闭 @typescript-eslint/no-floating-promises 规则",
			"启用 '@typescript-eslint/no-floating-promises': 'error' 防止未处理异步 Promise",
		))
	}
	if !fpDisabled && !fpEnabled && !eslintFloatingPresetRe.MatchString(clean) {
		findings = append(findings, lint10Finding(
			relFile, 0,
			"ESLint 配置缺少悬空 Promise 保护（未启用 @typescript-eslint/no-floating-promises 或 type-checked 预设）",
			"配置 '@typescript-eslint/no-floating-promises': 'error' 或启用 recommendedTypeChecked / strictTypeChecked",
		))
	}
	return findings
}

func inspectESLintRule(clean string, ruleRe *regexp.Regexp) (enabled, disabled, allowEmptyCatch bool, hitLine int) {
	matches := ruleRe.FindAllStringSubmatchIndex(clean, -1)
	for _, loc := range matches {
		val := strings.TrimSpace(clean[loc[2]:loc[3]])
		line := 1 + strings.Count(clean[:loc[0]], "\n")
		sev := extractESLintSeverity(val)
		switch sev {
		case "off", "0":
			disabled = true
			if hitLine == 0 {
				hitLine = line
			}
		case "error", "warn", "2", "1":
			enabled = true
			if eslintAllowEmptyCatchTrueRe.MatchString(val) {
				allowEmptyCatch = true
				if hitLine == 0 {
					hitLine = line
				}
			}
		}
	}
	return enabled, disabled, allowEmptyCatch, hitLine
}

func extractESLintSeverity(val string) string {
	trimmed := strings.TrimSpace(val)
	if strings.HasPrefix(trimmed, "[") && strings.HasSuffix(trimmed, "]") {
		inner := strings.TrimSpace(trimmed[1 : len(trimmed)-1])
		first, _, _ := strings.Cut(inner, ",")
		trimmed = strings.TrimSpace(first)
	}
	return strings.ToLower(strings.Trim(trimmed, `"'`))
}

func lint10Finding(file string, line int, msg, hint string) toolutil.Finding {
	return toolutil.Finding{
		RuleID:  "LINT-10",
		File:    file,
		Line:    line,
		Message: msg,
		FixHint: hint,
	}
}

func checkPythonLintConfigs(absRoot string, pyprojectRels []string) ([]CheckedConfig, []toolutil.Finding) {
	if len(pyprojectRels) == 0 {
		return nil, nil
	}
	var checked []CheckedConfig
	var findings []toolutil.Finding

	for _, pyRel := range pyprojectRels {
		checked = append(checked, CheckedConfig{Stack: "python", File: pyRel})
		pyAbs := filepath.Join(absRoot, filepath.FromSlash(pyRel))
		findings = append(findings, checkSinglePyproject(pyAbs, pyRel)...)
	}
	return checked, findings
}

func checkSinglePyproject(pyAbs, pyRel string) []toolutil.Finding {
	raw, err := os.ReadFile(pyAbs)
	if err != nil {
		return []toolutil.Finding{lint11Finding(pyRel, 0, "无法读取 "+pyRel+": "+err.Error(), "检查文件权限并配置 [tool.ruff]")}
	}
	doc := parseTOML(string(raw))
	if !doc.hasSectionPrefix("tool.ruff") {
		return []toolutil.Finding{lint11Finding(
			pyRel, 0,
			"Python 项目 "+pyRel+" 缺少 [tool.ruff] 或 [tool.ruff.lint] 静态检查配置",
			"在 "+pyRel+" 中声明 [tool.ruff] 或 [tool.ruff.lint] 并启用核心规则集",
		)}
	}

	var findings []toolutil.Finding
	for _, sec := range []string{"tool.ruff", "tool.ruff.lint"} {
		for _, ignoreKey := range []string{"ignore", "extend-ignore"} {
			if entry, ok := doc.get(sec, ignoreKey); ok {
				if items, isArr := parseTOMLStringArray(entry.raw); isArr && containsAllToken(items) {
					findings = append(findings, lint11Finding(
						pyRel, entry.line,
						"禁止在 ["+sec+"] 中通过 "+ignoreKey+" = [\"ALL\"] 全局屏蔽 Ruff 检查",
						"移除 \"ALL\"，仅精确豁免必要规则并写明原因",
					))
				}
			}
		}
		if entry, ok := doc.get(sec, "select"); ok {
			if items, isArr := parseTOMLStringArray(entry.raw); isArr && len(items) == 0 {
				findings = append(findings, lint11Finding(
					pyRel, entry.line,
					"禁止在 ["+sec+"] 中设置 select = [] 清空全部 Ruff 检查规则",
					"配置有效规则集合（如 select = [\"E\", \"F\", \"B\", \"I\"]）或移除空 select",
				))
			}
		}
	}
	return findings
}

func containsAllToken(items []string) bool {
	for _, item := range items {
		if strings.EqualFold(strings.TrimSpace(item), "ALL") {
			return true
		}
	}
	return false
}

func lint11Finding(file string, line int, msg, hint string) toolutil.Finding {
	return toolutil.Finding{
		RuleID:  "LINT-11",
		File:    file,
		Line:    line,
		Message: msg,
		FixHint: hint,
	}
}

// stripJSONC removes // and /* */ comments and trailing commas outside string literals.
func stripJSONC(src string) string {
	noComments := toolutil.StripJSCommentsPreserveNewlines(src)
	return stripJSONTrailingCommas(noComments)
}

func stripJSONTrailingCommas(src string) string {
	var out strings.Builder
	out.Grow(len(src))
	inString := false
	escaped := false

	for i := 0; i < len(src); i++ {
		ch := src[i]
		if inString {
			out.WriteByte(ch)
			if escaped {
				escaped = false
				continue
			}
			if ch == '\\' {
				escaped = true
				continue
			}
			if ch == '"' {
				inString = false
			}
			continue
		}
		if ch == '"' {
			inString = true
			out.WriteByte(ch)
			continue
		}
		if ch == ',' && nextNonSpaceIsClosingBracket(src, i+1) {
			continue
		}
		out.WriteByte(ch)
	}
	return out.String()
}

func nextNonSpaceIsClosingBracket(s string, start int) bool {
	for i := start; i < len(s); i++ {
		switch s[i] {
		case ' ', '\t', '\r', '\n':
			continue
		case '}', ']':
			return true
		default:
			return false
		}
	}
	return false
}

func stripYAMLCommentsPreserveNewlines(src string) string {
	lines := strings.Split(src, "\n")
	for i, line := range lines {
		lines[i] = toolutil.StripYAMLComment(line)
	}
	return strings.Join(lines, "\n")
}
