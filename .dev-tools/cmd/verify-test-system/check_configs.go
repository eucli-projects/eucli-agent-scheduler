package main

import (
	"io/fs"
	"os"
	"path/filepath"
	"regexp"
	"strings"

	"eucli-test-base-devtools/common/toolutil"
)

var (
	requiredGoLinters = []string{
		"govet", "errcheck", "staticcheck", "unused", "ineffassign",
		"bodyclose", "nilerr", "errorlint", "unconvert", "misspell",
		"nestif", "gocognit", "depguard", "forbidigo",
	}
	standardDefaultLinters = []string{
		"errcheck", "govet", "ineffassign", "staticcheck", "unused",
	}
	forbiddenTestExemptLinters = []string{
		"unused", "bodyclose", "depguard", "nilerr", "errorlint", "govet", "staticcheck", "ineffassign",
	}
	// Matches whole-dir test/fixture allowlist patterns including cross-platform `[\\/]` regex syntax.
	forbiddenAllowlistTestRe = regexp.MustCompile(`(?i)(?:^|[\\/(\[]|\b)(?:tests?|fixtures?|testdata|__tests__|spec)(?:[\\/.\[]|$)|_test\\\.go|\\\.test\\\.|\\\.spec\\\.|\.dev-tools(?:[\\/\[]|$)`)
	requiredCRLFExts         = []string{"*.cmd", "*.bat", "*.ps1", "*.vbs"}
)

func checkConfigsAndCI(absRoot string) []toolutil.Finding {
	var findings []toolutil.Finding
	findings = append(findings, checkGolangciConfigs(absRoot)...)
	findings = append(findings, checkGitleaksConfig(absRoot)...)
	findings = append(findings, checkGitattributes(absRoot)...)
	findings = append(findings, checkCIWorkflows(absRoot)...)
	findings = append(findings, checkActionManifest(absRoot)...)
	return findings
}

func checkGolangciConfigs(absRoot string) []toolutil.Finding {
	var findings []toolutil.Finding
	devMod := readGoModuleName(filepath.Join(absRoot, ".dev-tools", "go.mod"))
	_ = filepath.WalkDir(absRoot, func(p string, d fs.DirEntry, walkErr error) error {
		if walkErr != nil {
			return walkErr
		}
		if d.IsDir() {
			if p != absRoot && toolutil.IsIgnoredWalkDir(d.Name()) {
				return filepath.SkipDir
			}
			return nil
		}
		if d.Name() != "go.mod" {
			return nil
		}
		modDir := filepath.Dir(p)
		cfgFile := filepath.Join(modDir, ".golangci.yml")
		relCfg, _ := filepath.Rel(absRoot, cfgFile)
		relCfg = filepath.ToSlash(relCfg)
		if !toolutil.PathFileExists(cfgFile) {
			findings = append(findings, toolutil.Finding{
				RuleID:  "LINT-02",
				File:    relCfg,
				Message: "Go 模块缺少版本化 .golangci.yml 配置文件",
				FixHint: "在模块目录放置 .golangci.yml v2 并启用 14 项通用基线规则",
			})
			return nil
		}
		raw, err := os.ReadFile(cfgFile)
		if err != nil {
			return err
		}
		isDevToolsCfg := relCfg == ".dev-tools/.golangci.yml"
		text := strings.ReplaceAll(string(raw), "\r\n", "\n")
		findings = append(findings, validateGolangciContent(relCfg, text, isDevToolsCfg, devMod)...)
		return nil
	})
	return findings
}

func validateGolangciContent(relCfg, text string, isDevToolsCfg bool, devMod string) []toolutil.Finding {
	var findings []toolutil.Finding
	if !hasActiveYAMLKeyValue(text, "version", "2") {
		findings = append(findings, toolutil.Finding{
			RuleID:  "LINT-02",
			File:    relCfg,
			Message: ".golangci.yml 未声明 v2 配置格式（version: \"2\"）",
			FixHint: "在文件顶部声明 version: \"2\"",
		})
	}

	enabled := parseEnabledLinters(text)
	var missing []string
	for _, req := range requiredGoLinters {
		if !enabled[req] {
			missing = append(missing, req)
		}
	}
	if len(missing) > 0 {
		findings = append(findings, toolutil.Finding{
			RuleID:  "LINT-03",
			File:    relCfg,
			Message: "缺少通用 Go Lint 基线规则: " + strings.Join(missing, ", "),
			FixHint: "在 linters.enable 中补齐全部 14 项基线规则",
		})
	}

	if !hasForbidigoSleepWithMsg(text) {
		findings = append(findings, toolutil.Finding{
			RuleID:  "LINT-04",
			File:    relCfg,
			Message: ".golangci.yml 的 forbidigo 未配置禁用裸 time.Sleep 或缺少非空 msg 说明",
			FixHint: "在 linters.settings.forbidigo 下配置 ^time\\.Sleep$ 并提供非空替代方案 msg",
		})
	}
	if !hasDepguardWithDesc(text, isDevToolsCfg, devMod) {
		findings = append(findings, toolutil.Finding{
			RuleID:  "LINT-04",
			File:    relCfg,
			Message: ".golangci.yml 的 depguard 缺少有效隔离规则、非空 desc 或与当前模块名不匹配",
			FixHint: "在 linters.settings.depguard 中配置匹配本模块路径的导入隔离规则及非空 desc",
		})
	}

	findings = append(findings, checkGolangciTestExclusions(relCfg, text)...)
	return findings
}

func hasActiveYAMLKeyValue(text, key, wantVal string) bool {
	for _, line := range strings.Split(text, "\n") {
		clean := toolutil.StripYAMLComment(line)
		k, v, ok := strings.Cut(clean, ":")
		if !ok || strings.TrimSpace(k) != key {
			continue
		}
		if unquoteYAML(v) == wantVal {
			return true
		}
	}
	return false
}

func hasForbidigoSleepWithMsg(text string) bool {
	hasSleepPattern := false
	hasNonEmptyMsg := false
	for _, line := range strings.Split(text, "\n") {
		clean := toolutil.StripYAMLComment(line)
		if clean == "" {
			continue
		}
		if strings.Contains(clean, "pattern:") && (strings.Contains(clean, `time\.Sleep`) || strings.Contains(clean, `time\\.Sleep`)) {
			hasSleepPattern = true
		}
		if k, v, ok := strings.Cut(clean, ":"); ok && strings.TrimSpace(k) == "msg" && unquoteYAML(v) != "" {
			hasNonEmptyMsg = true
		}
	}
	return hasSleepPattern && hasNonEmptyMsg
}

func hasDepguardWithDesc(text string, isDevToolsCfg bool, devMod string) bool {
	hasDepguard := false
	hasNonEmptyDesc := false
	hasMatchingMod := !isDevToolsCfg || devMod == ""
	for _, line := range strings.Split(text, "\n") {
		clean := toolutil.StripYAMLComment(line)
		if clean == "" {
			continue
		}
		if clean == "depguard:" {
			hasDepguard = true
		}
		if k, v, ok := strings.Cut(clean, ":"); ok && strings.TrimSpace(k) == "desc" && unquoteYAML(v) != "" {
			hasNonEmptyDesc = true
		}
		if isDevToolsCfg && devMod != "" && strings.Contains(clean, devMod+"/") {
			hasMatchingMod = true
		}
	}
	return hasDepguard && hasNonEmptyDesc && hasMatchingMod
}

func parseEnabledLinters(text string) map[string]bool {
	enabled := make(map[string]bool)
	if hasActiveYAMLKeyValue(text, "default", "standard") {
		for _, s := range standardDefaultLinters {
			enabled[s] = true
		}
	}
	inEnable := false
	enableIndent := -1
	for _, line := range strings.Split(text, "\n") {
		clean := toolutil.StripYAMLComment(line)
		if clean == "" {
			continue
		}
		indent := len(line) - len(strings.TrimLeft(line, " "))
		if clean == "enable:" {
			inEnable = true
			enableIndent = indent
			continue
		}
		if inEnable {
			if indent <= enableIndent && !strings.HasPrefix(clean, "-") {
				inEnable = false
				continue
			}
			if strings.HasPrefix(clean, "-") {
				name := unquoteYAML(strings.TrimPrefix(clean, "-"))
				if name != "" {
					enabled[name] = true
				}
			}
		}
	}
	return enabled
}

type exclusionRuleBlock struct {
	isTestPath bool
	linters    []linterLineRef
}

type linterLineRef struct {
	name string
	line int
}

func checkGolangciTestExclusions(relCfg, text string) []toolutil.Finding {
	blocks := parseExclusionBlocks(text)
	var findings []toolutil.Finding
	for _, blk := range blocks {
		if !blk.isTestPath {
			continue
		}
		for _, lr := range blk.linters {
			for _, banned := range forbiddenTestExemptLinters {
				if lr.name == banned {
					findings = append(findings, toolutil.Finding{
						RuleID:  "LINT-05",
						File:    relCfg,
						Line:    lr.line,
						Message: "测试目录豁免规则非法排除了核心规则: " + banned,
						FixHint: "测试豁免仅允许放宽复杂度与清理 errcheck，严禁排除正确性/死代码/资源关闭/导入隔离",
					})
				}
			}
		}
	}
	return findings
}

type exclusionParser struct {
	blocks        []exclusionRuleBlock
	inExclusions  bool
	exclIndent    int
	inLinters     bool
	lintersIndent int
	cur           *exclusionRuleBlock
}

func (p *exclusionParser) flush() {
	if p.cur != nil {
		p.blocks = append(p.blocks, *p.cur)
		p.cur = nil
	}
}

func (p *exclusionParser) feed(line string, lineNo int) {
	clean := toolutil.StripYAMLComment(line)
	if clean == "" {
		return
	}
	indent := len(line) - len(strings.TrimLeft(line, " "))
	if clean == "exclusions:" {
		p.inExclusions = true
		p.exclIndent = indent
		return
	}
	if p.inExclusions && indent <= p.exclIndent {
		p.flush()
		p.inExclusions = false
		p.inLinters = false
		return
	}
	if !p.inExclusions {
		return
	}
	if strings.HasPrefix(clean, "- ") && (strings.Contains(clean, "path:") || strings.Contains(clean, "linters:")) {
		p.flush()
		p.cur = &exclusionRuleBlock{}
		p.inLinters = false
		clean = strings.TrimSpace(strings.TrimPrefix(clean, "- "))
	}
	if p.cur == nil {
		return
	}
	p.feedRuleField(clean, indent, lineNo)
}

func (p *exclusionParser) feedRuleField(clean string, indent, lineNo int) {
	if strings.HasPrefix(clean, "path:") {
		p.inLinters = false
		val := strings.ToLower(clean)
		if strings.Contains(val, "_test") || strings.Contains(val, "testdata") || strings.Contains(val, "test/") || strings.Contains(val, "tests") {
			p.cur.isTestPath = true
		}
		return
	}
	if strings.HasPrefix(clean, "linters:") {
		p.parseLintersHeader(strings.TrimSpace(strings.TrimPrefix(clean, "linters:")), indent, lineNo)
		return
	}
	if !p.inLinters {
		return
	}
	if indent <= p.lintersIndent && !strings.HasPrefix(clean, "-") {
		p.inLinters = false
		return
	}
	if strings.HasPrefix(clean, "-") {
		if name := unquoteYAML(strings.TrimPrefix(clean, "-")); name != "" {
			p.cur.linters = append(p.cur.linters, linterLineRef{name: name, line: lineNo})
		}
	}
}

func (p *exclusionParser) parseLintersHeader(rest string, indent, lineNo int) {
	if strings.HasPrefix(rest, "[") && strings.HasSuffix(rest, "]") {
		for _, item := range strings.Split(strings.Trim(rest, "[]"), ",") {
			if name := unquoteYAML(item); name != "" {
				p.cur.linters = append(p.cur.linters, linterLineRef{name: name, line: lineNo})
			}
		}
		p.inLinters = false
		return
	}
	p.inLinters = true
	p.lintersIndent = indent
}

func parseExclusionBlocks(text string) []exclusionRuleBlock {
	p := &exclusionParser{exclIndent: -1, lintersIndent: -1}
	for idx, line := range strings.Split(text, "\n") {
		p.feed(line, idx+1)
	}
	p.flush()
	return p.blocks
}

func unquoteYAML(s string) string {
	t := strings.TrimSpace(s)
	t = strings.Trim(t, `"'`)
	return strings.TrimSpace(t)
}

func checkGitleaksConfig(absRoot string) []toolutil.Finding {
	cfgPath := filepath.Join(absRoot, ".gitleaks.toml")
	raw, err := os.ReadFile(cfgPath)
	if err != nil {
		return []toolutil.Finding{{
			RuleID:  "SEC-03",
			File:    ".gitleaks.toml",
			Message: "仓库根缺少 .gitleaks.toml 静态密钥扫描配置",
			FixHint: "创建 .gitleaks.toml 并显式声明 [extend] useDefault = true",
		}}
	}

	var findings []toolutil.Finding
	lines := strings.Split(strings.ReplaceAll(string(raw), "\r\n", "\n"), "\n")
	section := ""
	hasUseDefault := false
	inAllowlist := false
	inPatternList := false
	allowlistStartLine := 0
	allowlistHasReason := false
	prevComment := false

	flushAllowlist := func() {
		if inAllowlist && !allowlistHasReason {
			findings = append(findings, toolutil.Finding{
				RuleID:  "SEC-04",
				File:    ".gitleaks.toml",
				Line:    allowlistStartLine,
				Message: ".gitleaks.toml 的白名单块缺少非空 description 或注释说明",
				FixHint: "为每条白名单块补充非空 description 或简短 # 注释说明排除原因",
			})
		}
	}

	for i, line := range lines {
		trimmed := strings.TrimSpace(line)
		if trimmed == "" {
			prevComment = false
			continue
		}
		if strings.HasPrefix(trimmed, "#") {
			prevComment = true
			if inAllowlist {
				allowlistHasReason = true
			}
			continue
		}
		if strings.HasPrefix(trimmed, "[") && strings.HasSuffix(trimmed, "]") && !inPatternList {
			flushAllowlist()
			section = trimmed
			inAllowlist = section == "[allowlist]" || section == "[[allowlists]]"
			inPatternList = false
			allowlistStartLine = i + 1
			allowlistHasReason = prevComment
			prevComment = false
			continue
		}
		prevComment = false
		if section == "[extend]" {
			k, v, ok := strings.Cut(toolutil.StripYAMLComment(trimmed), "=")
			if ok && strings.TrimSpace(k) == "useDefault" && strings.TrimSpace(v) == "true" {
				hasUseDefault = true
			}
		}
		if inAllowlist {
			checkAllowlistLine(trimmed, i+1, &inPatternList, &allowlistHasReason, &findings)
		}
	}
	flushAllowlist()

	if !hasUseDefault {
		findings = append(findings, toolutil.Finding{
			RuleID:  "SEC-03",
			File:    ".gitleaks.toml",
			Message: ".gitleaks.toml 未在 [extend] 下显式声明 useDefault = true",
			FixHint: "添加 [extend] 与 useDefault = true 以继承官方默认高置信度规则集",
		})
	}
	return findings
}

func checkAllowlistLine(trimmed string, lineNo int, inPatternList, allowlistHasReason *bool, findings *[]toolutil.Finding) {
	if strings.HasPrefix(trimmed, "description") {
		if _, v, ok := strings.Cut(trimmed, "="); ok && unquoteYAML(v) != "" {
			*allowlistHasReason = true
		}
		return
	}
	if strings.HasPrefix(trimmed, "paths") || strings.HasPrefix(trimmed, "regexes") {
		if strings.Contains(trimmed, "[") && !strings.HasSuffix(trimmed, "]") {
			*inPatternList = true
		}
		if forbiddenAllowlistTestRe.MatchString(trimmed) {
			*findings = append(*findings, sec05Finding(lineNo))
		}
		return
	}
	if *inPatternList {
		if strings.HasPrefix(trimmed, "]") {
			*inPatternList = false
			return
		}
		if forbiddenAllowlistTestRe.MatchString(trimmed) {
			*findings = append(*findings, sec05Finding(lineNo))
		}
	}
}

func sec05Finding(lineNo int) toolutil.Finding {
	return toolutil.Finding{
		RuleID:  "SEC-05",
		File:    ".gitleaks.toml",
		Line:    lineNo,
		Message: "严禁在 .gitleaks.toml 中将测试目录或夹具整体加入白名单",
		FixHint: "移除整目录测试豁免；负向反证样本请用运行时字符串拼接构造",
	}
}

func checkGitattributes(absRoot string) []toolutil.Finding {
	var findings []toolutil.Finding
	attrPath := filepath.Join(absRoot, ".gitattributes")
	raw, err := os.ReadFile(attrPath)
	if err != nil {
		return []toolutil.Finding{{
			RuleID:  "GIT-01",
			File:    ".gitattributes",
			Message: "仓库根缺少 .gitattributes 换行锁定配置",
			FixHint: "配置 * text=auto eol=lf 并为 *.cmd/*.bat/*.ps1/*.vbs 锁定 text eol=crlf",
		}}
	}
	var activeLines []string
	for _, line := range strings.Split(strings.ReplaceAll(string(raw), "\r\n", "\n"), "\n") {
		t := strings.TrimSpace(line)
		if t != "" && !strings.HasPrefix(t, "#") {
			activeLines = append(activeLines, t)
		}
	}
	joined := "\n" + strings.Join(activeLines, "\n") + "\n"
	if !strings.Contains(joined, "* text=auto eol=lf") {
		findings = append(findings, toolutil.Finding{
			RuleID:  "GIT-01",
			File:    ".gitattributes",
			Message: ".gitattributes 缺少全局 LF 锁定规则（* text=auto eol=lf）",
			FixHint: "添加 * text=auto eol=lf",
		})
	}
	for _, ext := range requiredCRLFExts {
		want := ext + " text eol=crlf"
		if !strings.Contains(joined, want) {
			findings = append(findings, toolutil.Finding{
				RuleID:  "GIT-01",
				File:    ".gitattributes",
				Message: ".gitattributes 缺少 Windows 脚本 CRLF 锁定规则: " + want,
				FixHint: "添加 " + want,
			})
		}
	}

	_ = filepath.WalkDir(absRoot, func(p string, d fs.DirEntry, werr error) error {
		if werr != nil {
			return werr
		}
		if !d.IsDir() || p == absRoot {
			return nil
		}
		if toolutil.IsIgnoredWalkDir(d.Name()) {
			return filepath.SkipDir
		}
		if hasChecksumManifest(p) {
			localAttr := filepath.Join(p, ".gitattributes")
			content, rerr := os.ReadFile(localAttr)
			rel, _ := filepath.Rel(absRoot, p)
			if rerr != nil || !strings.Contains(string(content), "* -text") {
				findings = append(findings, toolutil.Finding{
					RuleID:  "GIT-02",
					File:    filepath.ToSlash(rel),
					Message: "含字节校验清单的资产目录缺少局部 .gitattributes (* -text)",
					FixHint: "在该资产目录放置 .gitattributes 并写入 * -text 锁定原始字节",
				})
			}
		}
		return nil
	})
	return findings
}

func hasChecksumManifest(dir string) bool {
	entries, err := os.ReadDir(dir)
	if err != nil {
		return false
	}
	for _, e := range entries {
		if e.IsDir() {
			continue
		}
		upper := strings.ToUpper(e.Name())
		if strings.HasPrefix(upper, "SHA256SUMS") || strings.Contains(upper, "CHECKSUMS") {
			return true
		}
	}
	return false
}
