package main

import (
	"io/fs"
	"os"
	"path/filepath"
	"regexp"
	"strings"

	"eucli-test-base-devtools/common/toolutil"
)

const maxFixtureBinaryBytes = 2 * 1024 * 1024

var (
	mdLinkRe        = regexp.MustCompile(`\[[^\]]*\]\(([^)\n]+)\)`)
	inlineCodeRe    = regexp.MustCompile("`[^`\n]+`")
	kebabDocRe      = regexp.MustCompile(`^[a-z0-9]+(-[a-z0-9]+)*\.md$`)
	hostAbsPathRe   = regexp.MustCompile(`(?i)([A-Z]:(?:\\{1,2}|/)(?:Users|dev)(?:\\{1,2}|/)|/(?:Users|home)/[a-zA-Z0-9._-]+/)`)
	winDriveAbsRe   = regexp.MustCompile(`(?i)^[A-Z]:[\\/]`)
	bannedDBExts    = map[string]bool{".db": true, ".sqlite": true, ".sqlite3": true, ".mdb": true, ".ldb": true, ".wal": true}
	standardRootMDs = map[string]bool{"README.md": true, "CHANGELOG.md": true, "LICENSE.md": true, "SECURITY.md": true, "CONTRIBUTING.md": true}
	aiPollutionFile = map[string]bool{
		"agents.md":               true,
		"claude.md":               true,
		"gemini.md":               true,
		"copilot.md":              true,
		".cursorrules":            true,
		".windsurfrules":          true,
		".clinerules":             true,
		"copilot-instructions.md": true,
	}
	privateKBTokens = []string{
		"Hyper" + "Cortex",
		"开发规范" + "仓库",
		"[[note_" + "id=",
	}
	gitleaksAllowToken = "gitleaks:" + "allow"
	legacyMgmtDirToken = ".dev-" + "management/"
)

func checkDocsAndHygiene(absRoot string) []toolutil.Finding {
	var findings []toolutil.Finding
	findings = append(findings, checkEmptyShellDirs(absRoot)...)
	findings = append(findings, checkDevToolsReadmes(absRoot)...)
	findings = append(findings, checkMarkdownGraphAndNaming(absRoot)...)
	findings = append(findings, checkRepoHygieneWalk(absRoot)...)
	return findings
}

func checkEmptyShellDirs(absRoot string) []toolutil.Finding {
	var findings []toolutil.Finding
	for _, rel := range []string{"docs", ".dev-tools", "dev", "launch"} {
		full := filepath.Join(absRoot, rel)
		info, err := os.Stat(full)
		if err != nil || !info.IsDir() {
			continue
		}
		entries, rerr := os.ReadDir(full)
		if rerr == nil && isEffectivelyEmptyDir(entries) {
			findings = append(findings, toolutil.Finding{
				RuleID:  "DOC-01",
				File:    rel,
				Message: "存在空壳目录（或仅含 .gitkeep 占位），违反按需建目录原则",
				FixHint: "删除空壳目录或放入有效文档与内容",
			})
		}
	}
	return findings
}

func isEffectivelyEmptyDir(entries []os.DirEntry) bool {
	if len(entries) == 0 {
		return true
	}
	for _, e := range entries {
		if e.Name() != ".gitkeep" && e.Name() != ".keep" {
			return false
		}
	}
	return true
}

func checkDevToolsReadmes(absRoot string) []toolutil.Finding {
	dtDir := filepath.Join(absRoot, ".dev-tools")
	info, err := os.Stat(dtDir)
	if err != nil || !info.IsDir() {
		return nil
	}
	var findings []toolutil.Finding
	if !toolutil.PathFileExists(filepath.Join(dtDir, "README.md")) {
		findings = append(findings, toolutil.Finding{
			RuleID:  "DOC-01",
			File:    ".dev-tools",
			Message: ".dev-tools 目录缺少 README.md 总索引",
			FixHint: "添加 .dev-tools/README.md 并在仓根 README.md 一跳直链",
		})
	}
	commonDir := filepath.Join(dtDir, "common")
	if sinfo, serr := os.Stat(commonDir); serr == nil && sinfo.IsDir() && !toolutil.PathFileExists(filepath.Join(commonDir, "README.md")) {
		findings = append(findings, toolutil.Finding{
			RuleID:  "DOC-01",
			File:    ".dev-tools/common",
			Message: "共享支撑分区缺少 README.md",
			FixHint: "补充 .dev-tools/common/README.md",
		})
	}
	for _, parent := range []string{"cmd", "general-verification-tools"} {
		findings = append(findings, checkToolSubdirReadmes(dtDir, parent)...)
	}
	return findings
}

func checkToolSubdirReadmes(dtDir, parent string) []toolutil.Finding {
	entries, err := os.ReadDir(filepath.Join(dtDir, parent))
	if err != nil {
		return nil
	}
	var findings []toolutil.Finding
	for _, e := range entries {
		if !e.IsDir() {
			continue
		}
		if !toolutil.PathFileExists(filepath.Join(dtDir, parent, e.Name(), "README.md")) {
			findings = append(findings, toolutil.Finding{
				RuleID:  "DOC-01",
				File:    ".dev-tools/" + parent + "/" + e.Name(),
				Message: "工具/验证原子目录缺少 README.md",
				FixHint: "为每个工具子目录提供 README.md 并在仓根 README.md 一跳直链",
			})
		}
	}
	return findings
}

func checkMarkdownGraphAndNaming(absRoot string) []toolutil.Finding {
	var findings []toolutil.Finding
	allDocs := make(map[string]bool)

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
		if !strings.HasSuffix(strings.ToLower(d.Name()), ".md") {
			return nil
		}
		rel, rerr := filepath.Rel(absRoot, p)
		if rerr != nil {
			return rerr
		}
		relSlash := filepath.ToSlash(rel)
		allDocs[relSlash] = true

		findings = append(findings, checkDocFilename(relSlash, d.Name())...)
		if raw, err := os.ReadFile(p); err == nil {
			findings = append(findings, inspectMarkdownLinks(absRoot, relSlash, string(raw))...)
		}
		return nil
	})

	rootRaw, err := os.ReadFile(filepath.Join(absRoot, "README.md"))
	if err != nil {
		findings = append(findings, toolutil.Finding{
			RuleID:  "DOC-02",
			File:    "README.md",
			Message: "仓库根缺少 README.md 总入口",
			FixHint: "创建根 README.md 并一跳直链全仓所有有效文档",
		})
		return findings
	}
	rootLinks := extractDocTargets(absRoot, "README.md", string(rootRaw))
	for docRel := range allDocs {
		if docRel == "README.md" || aiPollutionFile[strings.ToLower(filepath.Base(docRel))] || standardRootMDs[docRel] {
			continue
		}
		if !rootLinks[docRel] {
			findings = append(findings, toolutil.Finding{
				RuleID:  "DOC-02",
				File:    docRel,
				Message: "文档未从仓根 README.md 一跳直达（野文档或超一跳隐藏）",
				FixHint: "在仓库根 README.md 的完整总目录中添加指向该文档的相对链接",
			})
		}
	}
	return findings
}

func checkDocFilename(relSlash, base string) []toolutil.Finding {
	if strings.EqualFold(base, "readme.md") && base != "README.md" {
		return []toolutil.Finding{{
			RuleID:  "DOC-03",
			File:    relSlash,
			Message: "目录索引必须使用大写 README.md",
			FixHint: "重命名为 README.md",
		}}
	}
	if strings.EqualFold(base, "index.md") {
		return []toolutil.Finding{{
			RuleID:  "DOC-03",
			File:    relSlash,
			Message: "禁止使用 index.md 作为目录索引",
			FixHint: "统一改名为大写 README.md",
		}}
	}
	if standardRootMDs[relSlash] || base == "README.md" || aiPollutionFile[strings.ToLower(base)] {
		return nil
	}
	if !kebabDocRe.MatchString(base) {
		return []toolutil.Finding{{
			RuleID:  "DOC-03",
			File:    relSlash,
			Message: "源码仓专题文档须使用英文小写短横线命名: " + base,
			FixHint: "重命名为小写 kebab-case（如 usage-guide.md）",
		}}
	}
	return nil
}

func parseMarkdownLinkDestination(raw string) string {
	trimmed := strings.TrimSpace(raw)
	if trimmed == "" {
		return ""
	}
	if strings.HasPrefix(trimmed, "<") {
		if end := strings.Index(trimmed, ">"); end > 1 {
			return strings.TrimSpace(trimmed[1:end])
		}
	}
	// Strip optional Markdown link title: `path/to/doc.md "Title"`
	if fields := strings.Fields(trimmed); len(fields) > 0 {
		return fields[0]
	}
	return trimmed
}

func isCrossPlatformAbsPath(p string) bool {
	return strings.HasPrefix(p, "/") || strings.HasPrefix(p, `\`) || strings.HasPrefix(p, "file://") || winDriveAbsRe.MatchString(p) || hostAbsPathRe.MatchString(p)
}

func inspectMarkdownLinks(absRoot, docRel, content string) []toolutil.Finding {
	var findings []toolutil.Finding
	cleanContent := stripCodeForLinkScan(content)
	for _, m := range mdLinkRe.FindAllStringSubmatch(cleanContent, -1) {
		target := parseMarkdownLinkDestination(m[1])
		if target == "" || strings.HasPrefix(target, "#") || strings.HasPrefix(target, "http://") || strings.HasPrefix(target, "https://") || strings.HasPrefix(target, "mailto:") {
			continue
		}
		pathOnly, _, _ := strings.Cut(target, "#")
		if pathOnly == "" {
			continue
		}
		if isCrossPlatformAbsPath(pathOnly) {
			findings = append(findings, toolutil.Finding{
				RuleID:  "DOC-03",
				File:    docRel,
				Message: "文档链接禁止使用绝对路径: " + target,
				FixHint: "统一改用树内相对路径",
			})
			continue
		}
		if strings.Contains(pathOnly, legacyMgmtDirToken) {
			findings = append(findings, toolutil.Finding{
				RuleID:  "DOC-03",
				File:    docRel,
				Message: "文档链接包含已废弃旧目录名: " + target,
				FixHint: "清理过时路径引用",
			})
			continue
		}
		if strings.Contains(pathOnly, "management/") || pathOnly == "management" {
			findings = append(findings, toolutil.Finding{
				RuleID:  "DOC-04",
				File:    docRel,
				Message: "公开源码仓文档禁止反向引用外部 management/: " + target,
				FixHint: "保持源码仓完全独立，移除指向 management/ 的链接",
			})
			continue
		}
		resolved := filepath.Clean(filepath.Join(filepath.Dir(filepath.Join(absRoot, filepath.FromSlash(docRel))), filepath.FromSlash(pathOnly)))
		if _, err := os.Stat(resolved); err != nil {
			findings = append(findings, toolutil.Finding{
				RuleID:  "DOC-02",
				File:    docRel,
				Message: "发现死链: " + target,
				FixHint: "修复或移除指向不存在目标的链接",
			})
		}
	}
	return findings
}

func extractDocTargets(absRoot, docRel, content string) map[string]bool {
	out := make(map[string]bool)
	cleanContent := stripCodeForLinkScan(content)
	baseDir := filepath.Dir(filepath.Join(absRoot, filepath.FromSlash(docRel)))
	for _, m := range mdLinkRe.FindAllStringSubmatch(cleanContent, -1) {
		target := parseMarkdownLinkDestination(m[1])
		if target == "" || strings.HasPrefix(target, "#") || strings.Contains(target, "://") {
			continue
		}
		pathOnly, _, _ := strings.Cut(target, "#")
		if pathOnly == "" {
			continue
		}
		resolved := filepath.Clean(filepath.Join(baseDir, filepath.FromSlash(pathOnly)))
		if info, err := os.Stat(resolved); err == nil && info.IsDir() {
			resolved = filepath.Join(resolved, "README.md")
		}
		if rel, err := filepath.Rel(absRoot, resolved); err == nil {
			out[filepath.ToSlash(rel)] = true
		}
	}
	return out
}

func stripCodeForLinkScan(md string) string {
	var out strings.Builder
	inFence := false
	for _, line := range strings.Split(strings.ReplaceAll(md, "\r\n", "\n"), "\n") {
		if strings.HasPrefix(strings.TrimSpace(line), "```") {
			inFence = !inFence
			continue
		}
		if !inFence {
			out.WriteString(inlineCodeRe.ReplaceAllString(line, ""))
			out.WriteByte('\n')
		}
	}
	return out.String()
}

func checkRepoHygieneWalk(absRoot string) []toolutil.Finding {
	var findings []toolutil.Finding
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
		rel, rerr := filepath.Rel(absRoot, p)
		if rerr != nil {
			return rerr
		}
		relSlash := filepath.ToSlash(rel)
		lowerBase := strings.ToLower(d.Name())

		if aiPollutionFile[lowerBase] {
			findings = append(findings, toolutil.Finding{
				RuleID:  "DOC-05",
				File:    relSlash,
				Message: "公开源码仓禁止提交 AI 工具专属污染文件: " + d.Name(),
				FixHint: "删除该文件，改以通用一跳文档体系为 AI 提供入口",
			})
		}
		if lowerBase == ".gitleaksignore" {
			findings = append(findings, toolutil.Finding{
				RuleID:  "SEC-06",
				File:    relSlash,
				Message: "禁止使用长期 .gitleaksignore 基线忽略文件掩盖密钥告警",
				FixHint: "删除 .gitleaksignore；真实凭据须立即轮换并清理历史，误报写入带注释的最小白名单",
			})
		}
		ext := strings.ToLower(filepath.Ext(d.Name()))
		if bannedDBExts[ext] {
			findings = append(findings, toolutil.Finding{
				RuleID:  "ATOM-04",
				File:    relSlash,
				Message: "禁止将成品数据库样本直接提交进源码树: " + d.Name(),
				FixHint: "改用 eucli-testdata 以代码方式按外部目录注入生成测试数据",
			})
		}
		if info, ierr := d.Info(); ierr == nil && info.Size() > maxFixtureBinaryBytes && !hasLocalNoTextLock(filepath.Dir(p)) {
			findings = append(findings, toolutil.Finding{
				RuleID:  "ATOM-04",
				File:    relSlash,
				Message: "发现未登记指纹锁的大体积文件（>2MB），疑似静态成品样本",
				FixHint: "测试样本请改由造数代码生成；合法随包资产请放入带 * -text 锁的资产目录",
			})
		}
		if isTextInspectable(ext, lowerBase) {
			findings = append(findings, inspectTextHygiene(p, relSlash)...)
		}
		return nil
	})
	return findings
}

func hasLocalNoTextLock(dir string) bool {
	raw, err := os.ReadFile(filepath.Join(dir, ".gitattributes"))
	return err == nil && strings.Contains(string(raw), "* -text")
}

func isTextInspectable(ext, lowerBase string) bool {
	if lowerBase == ".gitattributes" || lowerBase == ".gitignore" || lowerBase == ".gitleaks.toml" || lowerBase == ".golangci.yml" {
		return true
	}
	switch ext {
	case ".go", ".md", ".json", ".toml", ".yml", ".yaml", ".sh", ".ps1", ".ts", ".tsx", ".mjs", ".js", ".py", ".rs":
		return true
	default:
		return false
	}
}

func inspectTextHygiene(absPath, relSlash string) []toolutil.Finding {
	raw, err := os.ReadFile(absPath)
	if err != nil {
		return nil
	}
	var findings []toolutil.Finding
	isMetaTest := strings.HasSuffix(relSlash, "_test.go") && strings.Contains(relSlash, "verify-test-system")
	isTestFile := strings.HasSuffix(relSlash, "_test.go") || strings.HasSuffix(relSlash, ".test.mjs") || strings.HasSuffix(relSlash, ".test.ts")

	for idx, line := range strings.Split(strings.ReplaceAll(string(raw), "\r\n", "\n"), "\n") {
		lineNo := idx + 1
		if !isMetaTest {
			for _, tok := range privateKBTokens {
				if strings.Contains(line, tok) {
					rule := "STR-01"
					if strings.HasSuffix(relSlash, ".md") {
						rule = "DOC-04"
					}
					findings = append(findings, toolutil.Finding{
						RuleID:  rule,
						File:    relSlash,
						Line:    lineNo,
						Message: "检测到私有知识库或作者私有上下文泄漏",
						FixHint: "改用公开自包含表述，绝不向公开源码仓或通用模板写入私有知识库引用",
					})
				}
			}
			if !isTestFile && !strings.HasSuffix(relSlash, ".md") && hostAbsPathRe.MatchString(line) {
				findings = append(findings, toolutil.Finding{
					RuleID:  "HARD-01",
					File:    relSlash,
					Line:    lineNo,
					Message: "检测到硬编码宿主机绝对路径",
					FixHint: "改为外部参数、环境变量或相对路径推导",
				})
			}
		}
		if !strings.HasSuffix(relSlash, ".md") && strings.Contains(line, gitleaksAllowToken) && !strings.Contains(line, "reason:") {
			findings = append(findings, toolutil.Finding{
				RuleID:  "SEC-06",
				File:    relSlash,
				Line:    lineNo,
				Message: "检测到未经说明的行内 gitleaks 放行注释",
				FixHint: "移除行内放行，或补充 reason: 理由说明（首选 .gitleaks.toml 带注释最小白名单）",
			})
		}
	}
	return findings
}
