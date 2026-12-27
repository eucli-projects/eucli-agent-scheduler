package main

import (
	"go/ast"
	"go/parser"
	"go/token"
	"io/fs"
	"os"
	"path/filepath"
	"regexp"
	"sort"
	"strconv"
	"strings"

	"eucli-test-base-devtools/common/toolutil"
)

var (
	nolintDirectiveRe = regexp.MustCompile(`^//\s*nolint(?::([a-zA-Z0-9_, -]+))?(.*)$`)
	bannedSuppressSet = map[string]bool{"depguard": true, "bodyclose": true}
)

func checkASTAndIsolation(absRoot string) []toolutil.Finding {
	var findings []toolutil.Finding
	hostMods := discoverHostGoModules(absRoot)
	devMod := readGoModuleName(filepath.Join(absRoot, ".dev-tools", "go.mod"))
	zoneSiblings := discoverTopLevelZoneSiblings(absRoot)

	findings = append(findings, checkVerifyAtomsStandalone(absRoot)...)
	findings = append(findings, checkTopLevelScriptSiblingImports(absRoot, zoneSiblings)...)

	_ = filepath.WalkDir(absRoot, func(path string, d fs.DirEntry, walkErr error) error {
		if walkErr != nil {
			return walkErr
		}
		if d.IsDir() {
			if path != absRoot && toolutil.IsIgnoredWalkDir(d.Name()) {
				return filepath.SkipDir
			}
			return nil
		}
		if !strings.HasSuffix(d.Name(), ".go") {
			return nil
		}
		rel, rerr := filepath.Rel(absRoot, path)
		if rerr != nil {
			return rerr
		}
		relSlash := filepath.ToSlash(rel)
		findings = append(findings, inspectGoFile(path, relSlash, hostMods, devMod, zoneSiblings)...)
		return nil
	})
	return findings
}

func discoverHostGoModules(absRoot string) []goModuleInfo {
	var mods []goModuleInfo
	seen := make(map[string]bool)
	_ = filepath.WalkDir(absRoot, func(p string, d fs.DirEntry, walkErr error) error {
		if walkErr != nil {
			return walkErr
		}
		if d.IsDir() {
			if p != absRoot && (toolutil.IsIgnoredWalkDir(d.Name()) || d.Name() == ".dev-tools") {
				return filepath.SkipDir
			}
			return nil
		}
		if d.Name() != "go.mod" {
			return nil
		}
		name := readGoModuleName(p)
		if name == "" || seen[name] {
			return nil
		}
		seen[name] = true
		relDir, err := filepath.Rel(absRoot, filepath.Dir(p))
		if err != nil {
			relDir = ""
		}
		relDir = filepath.ToSlash(relDir)
		if relDir == "." {
			relDir = ""
		}
		mods = append(mods, goModuleInfo{name: name, relDir: relDir})
		return nil
	})
	sort.Slice(mods, func(i, j int) bool {
		if len(mods[i].name) != len(mods[j].name) {
			return len(mods[i].name) > len(mods[j].name)
		}
		return mods[i].name < mods[j].name
	})
	return mods
}

func checkVerifyAtomsStandalone(absRoot string) []toolutil.Finding {
	var findings []toolutil.Finding
	for _, parent := range []string{filepath.Join(".dev-tools", "cmd"), filepath.Join(".dev-tools", "general-verification-tools")} {
		dir := filepath.Join(absRoot, parent)
		entries, err := os.ReadDir(dir)
		if err != nil {
			continue
		}
		for _, e := range entries {
			if !e.IsDir() || !strings.HasPrefix(e.Name(), "verify-") {
				continue
			}
			atomDir := filepath.Join(dir, e.Name())
			rel := filepath.ToSlash(filepath.Join(parent, e.Name()))
			if !hasStandaloneEntrypoint(atomDir) {
				findings = append(findings, toolutil.Finding{
					RuleID:  "ATOM-01",
					File:    rel,
					Message: "验证原子目录缺少独立可执行入口（Go package main 或脚本插件入口）",
					FixHint: "为每颗 verify-* 原子提供独立 main.go（或插件脚本 run.mjs/main.py），支持单独直调",
				})
			}
		}
	}
	return findings
}

func hasStandaloneEntrypoint(dir string) bool {
	if hasMainFunc(dir) {
		return true
	}
	for _, scriptEntry := range []string{"run.mjs", "index.mjs", "main.py"} {
		if toolutil.PathFileExists(filepath.Join(dir, scriptEntry)) {
			return true
		}
	}
	return false
}

func hasMainFunc(dir string) bool {
	entries, err := os.ReadDir(dir)
	if err != nil {
		return false
	}
	fset := token.NewFileSet()
	for _, e := range entries {
		if e.IsDir() || !strings.HasSuffix(e.Name(), ".go") || strings.HasSuffix(e.Name(), "_test.go") {
			continue
		}
		file, perr := parser.ParseFile(fset, filepath.Join(dir, e.Name()), nil, 0)
		if perr != nil || file.Name.Name != "main" {
			continue
		}
		for _, decl := range file.Decls {
			fn, ok := decl.(*ast.FuncDecl)
			if ok && fn.Recv == nil && fn.Name.Name == "main" {
				return true
			}
		}
	}
	return false
}

func inspectGoFile(absPath, relSlash string, hostMods []goModuleInfo, devMod string, zoneSiblings map[string]map[string]bool) []toolutil.Finding {
	fset := token.NewFileSet()
	file, err := parser.ParseFile(fset, absPath, nil, parser.ParseComments)
	if err != nil {
		return nil
	}

	isTest := strings.HasSuffix(relSlash, "_test.go")
	inDevTools := strings.HasPrefix(relSlash, ".dev-tools/")
	var findings []toolutil.Finding

	findings = append(findings, inspectImports(fset, file, relSlash, inDevTools, hostMods, devMod, zoneSiblings)...)
	findings = append(findings, inspectNolintComments(fset, file, relSlash)...)
	if !isTest {
		findings = append(findings, inspectCalls(fset, file, relSlash, inDevTools)...)
	}
	return findings
}

func inspectImports(fset *token.FileSet, file *ast.File, relSlash string, inDevTools bool, hostMods []goModuleInfo, devMod string, zoneSiblings map[string]map[string]bool) []toolutil.Finding {
	var findings []toolutil.Finding
	toolZone, toolName := devToolsZoneAndName(relSlash)
	inFrozen := strings.Contains(relSlash, "/frozen/")

	for _, imp := range file.Imports {
		impPath, err := strconv.Unquote(imp.Path.Value)
		if err != nil {
			continue
		}
		line := fset.Position(imp.Pos()).Line
		if !inDevTools {
			if strings.Contains(impPath, "/.dev-tools") || (devMod != "" && (impPath == devMod || strings.HasPrefix(impPath, devMod+"/"))) {
				findings = append(findings, toolutil.Finding{
					RuleID:  "ISO-01",
					File:    relSlash,
					Line:    line,
					Message: "产品源码禁止导入 .dev-tools 开发治理包: " + impPath,
					FixHint: "仅允许产品代码依赖自身包或公开契约包，彻底移除对 .dev-tools/ 的依赖",
				})
			}
			findings = append(findings, checkTopLevelGoSiblingImport(relSlash, line, impPath, hostMods, zoneSiblings)...)
			continue
		}
		findings = append(findings, checkDevToolsImport(relSlash, line, toolZone, toolName, inFrozen, impPath, hostMods, devMod)...)
	}
	return findings
}

func checkDevToolsImport(relSlash string, line int, toolZone, toolName string, inFrozen bool, impPath string, hostMods []goModuleInfo, devMod string) []toolutil.Finding {
	var findings []toolutil.Finding

	// ISO-03 & DATA-08 across all host Go modules (including nested multi-module repos).
	for _, hostMod := range hostMods {
		if !matchesModule(impPath, hostMod.name) {
			continue
		}
		if impPath == hostMod.name+"/internal" || strings.HasPrefix(impPath, hostMod.name+"/internal/") || strings.Contains(impPath, "/internal/") || strings.HasSuffix(impPath, "/internal") {
			findings = append(findings, toolutil.Finding{
				RuleID:  "ISO-03",
				File:    relSlash,
				Line:    line,
				Message: "开发工具禁止导入宿主私有 internal 包: " + impPath,
				FixHint: "仅允许导入自身目录、.dev-tools/common/ 或宿主公开契约包",
			})
		}
		if inFrozen {
			findings = append(findings, toolutil.Finding{
				RuleID:  "DATA-08",
				File:    relSlash,
				Line:    line,
				Message: "冻结历史/故障造数原子禁止导入现行产品包: " + impPath,
				FixHint: "冻结样本须独立维护旧版字节结构，绝不随现行数据结构联动漂移",
			})
		}
	}

	// ISO-02 & ATOM-03 across both .dev-tools/cmd/* and .dev-tools/general-verification-tools/*.
	if devMod != "" && strings.HasPrefix(impPath, devMod+"/") {
		findings = append(findings, checkSiblingDevToolsImport(relSlash, line, toolZone, toolName, strings.TrimPrefix(impPath, devMod+"/"), impPath)...)
	}
	return findings
}

func checkSiblingDevToolsImport(relSlash string, line int, toolZone, toolName, relImp, fullImp string) []toolutil.Finding {
	if isSharedSibling(strings.Split(relImp, "/")[0]) {
		return nil
	}
	var targetZone, targetTool string
	switch {
	case strings.HasPrefix(relImp, "cmd/"):
		targetZone = "cmd"
		targetTool = strings.Split(strings.TrimPrefix(relImp, "cmd/"), "/")[0]
	case strings.HasPrefix(relImp, "general-verification-tools/"):
		targetZone = "general-verification-tools"
		targetTool = strings.Split(strings.TrimPrefix(relImp, "general-verification-tools/"), "/")[0]
	default:
		return nil
	}
	if toolName == "run-actions" && strings.HasPrefix(targetTool, "verify-") {
		return []toolutil.Finding{{
			RuleID:  "ATOM-03",
			File:    relSlash,
			Line:    line,
			Message: "动作编排器 run-actions 禁止直接导入验证原子包: " + fullImp,
			FixHint: "上层薄封装只能经外部命令调用独立原子，不可直引原子 Go 包",
		}}
	}
	return checkCrossSiblingTarget(
		relSlash, line,
		toolZone, toolName,
		targetZone, targetTool,
		fullImp,
		"公共代码请抽离到 .dev-tools/common/，仅允许导入自身目录或 .dev-tools/common/",
	)
}

func matchesModule(impPath, mod string) bool {
	return impPath == mod || strings.HasPrefix(impPath, mod+"/")
}

func inspectCalls(fset *token.FileSet, file *ast.File, relSlash string, inDevTools bool) []toolutil.Finding {
	var findings []toolutil.Finding
	inTestDataGen := strings.Contains(relSlash, "/testdatagen/") || strings.Contains(relSlash, "/eucli-testdata/")
	inTestSystem := strings.Contains(relSlash, "/verify-test-system/")
	aliasToImport := toolutil.BuildGoImportAliasMap(file)

	ast.Inspect(file, func(n ast.Node) bool {
		call, ok := n.(*ast.CallExpr)
		if !ok {
			return true
		}
		sel, ok := call.Fun.(*ast.SelectorExpr)
		if !ok {
			return true
		}
		pkgIdent, ok := sel.X.(*ast.Ident)
		if !ok {
			return true
		}
		line := fset.Position(call.Pos()).Line
		impPkg := aliasToImport[pkgIdent.Name]
		fnName := sel.Sel.Name

		if impPkg == "time" && fnName == "Sleep" {
			findings = append(findings, toolutil.Finding{
				RuleID:  "LINT-04",
				File:    relSlash,
				Line:    line,
				Message: "生产与工具代码禁止直接调用裸 time.Sleep",
				FixHint: "改用事件通知，或使用 context + time.NewTimer 实现可取消等待",
			})
		}

		if inDevTools && !inTestSystem && isTimeoutCall(impPkg, fnName) && hasInlineMagicDuration(call) {
			findings = append(findings, toolutil.Finding{
				RuleID:  "TIME-01",
				File:    relSlash,
				Line:    line,
				Message: "超时调用中禁止直接写裸魔法数字时长",
				FixHint: "将超时时长提取为具名常量或可配置参数（见超时设计规范）",
			})
		}

		if inTestDataGen && isNonDeterministicCall(impPkg, fnName) {
			findings = append(findings, toolutil.Finding{
				RuleID:  "DATA-06",
				File:    relSlash,
				Line:    line,
				Message: "确定性造数模块禁止调用非确定性入口: " + impPkg + "." + fnName,
				FixHint: "改用 AtomContext 注入的固定 Clock 与固定种子 PCG RNG",
			})
		}
		return true
	})
	return findings
}

func inspectNolintComments(fset *token.FileSet, file *ast.File, relSlash string) []toolutil.Finding {
	var findings []toolutil.Finding
	for _, cg := range file.Comments {
		for _, c := range cg.List {
			m := nolintDirectiveRe.FindStringSubmatch(strings.TrimSpace(c.Text))
			if m == nil {
				continue
			}
			lintersPart := strings.TrimSpace(m[1])
			rest := strings.TrimSpace(m[2])
			line := fset.Position(c.Pos()).Line

			if lintersPart == "" {
				findings = append(findings, toolutil.Finding{
					RuleID:  "LINT-06",
					File:    relSlash,
					Line:    line,
					Message: "禁止使用裸 //nolint 笼统抑制全部静态检查",
					FixHint: "优先真改代码达标；确需豁免须精确指定规则名并写明理由注释",
				})
				continue
			}
			for _, l := range strings.Split(lintersPart, ",") {
				lname := strings.TrimSpace(l)
				if bannedSuppressSet[lname] {
					findings = append(findings, toolutil.Finding{
						RuleID:  "LINT-06",
						File:    relSlash,
						Line:    line,
						Message: "禁止行内抑制高危门禁规则: " + lname,
						FixHint: "通过架构重构或正确关闭资源达标，不得行内逃避检查",
					})
				}
			}
			if !strings.HasPrefix(rest, "//") || strings.TrimSpace(strings.TrimPrefix(rest, "//")) == "" {
				findings = append(findings, toolutil.Finding{
					RuleID:  "LINT-06",
					File:    relSlash,
					Line:    line,
					Message: "行内抑制 //nolint:" + lintersPart + " 缺少理由注释",
					FixHint: "补充 // 原因说明，或直接重构消除告警",
				})
			}
		}
	}
	return findings
}

func isTimeoutCall(impPkg, fn string) bool {
	if impPkg == "context" && fn == "WithTimeout" {
		return true
	}
	return impPkg == "time" && (fn == "After" || fn == "NewTimer" || fn == "NewTicker")
}

func hasInlineMagicDuration(call *ast.CallExpr) bool {
	for _, arg := range call.Args {
		bin, ok := arg.(*ast.BinaryExpr)
		if !ok || bin.Op != token.MUL {
			continue
		}
		if isMagicIntLit(bin.X) || isMagicIntLit(bin.Y) {
			return true
		}
	}
	return false
}

func isMagicIntLit(expr ast.Expr) bool {
	lit, ok := expr.(*ast.BasicLit)
	if !ok || lit.Kind != token.INT {
		return false
	}
	val, err := strconv.Atoi(lit.Value)
	return err == nil && val > 1
}

func isNonDeterministicCall(impPkg, fn string) bool {
	if impPkg == "time" && fn == "Now" {
		return true
	}
	if impPkg == "net/http" && (fn == "Get" || fn == "Post" || fn == "Head" || fn == "Do" || fn == "NewRequest") {
		return true
	}
	if impPkg == "net" && strings.HasPrefix(fn, "Dial") {
		return true
	}
	if impPkg == "crypto/rand" && fn == "Read" {
		return true
	}
	if (impPkg == "math/rand" || impPkg == "math/rand/v2") && (strings.HasPrefix(fn, "Int") || strings.HasPrefix(fn, "Float") || fn == "N") {
		return true
	}
	return false
}

func devToolsZoneAndName(relSlash string) (string, string) {
	for _, zone := range []string{"cmd", "general-verification-tools"} {
		prefix := ".dev-tools/" + zone + "/"
		if strings.HasPrefix(relSlash, prefix) {
			rest := strings.TrimPrefix(relSlash, prefix)
			return zone, strings.Split(rest, "/")[0]
		}
	}
	return "", ""
}

func readGoModuleName(goModPath string) string {
	raw, err := os.ReadFile(goModPath)
	if err != nil {
		return ""
	}
	for _, line := range strings.Split(strings.ReplaceAll(string(raw), "\r\n", "\n"), "\n") {
		trimmed := strings.TrimSpace(line)
		if strings.HasPrefix(trimmed, "module ") {
			return strings.TrimSpace(strings.TrimPrefix(trimmed, "module "))
		}
	}
	return ""
}
