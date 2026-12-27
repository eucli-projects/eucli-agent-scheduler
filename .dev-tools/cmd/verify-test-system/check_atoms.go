package main

import (
	"os"
	"path/filepath"
	"strings"

	"eucli-test-base-devtools/common/toolutil"
)

func checkAtomsAndNegativeProofs(absRoot string) []toolutil.Finding {
	var findings []toolutil.Finding

	// LINT-08: every verify-* atom directory must carry *_test.go self-tests.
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
			if !dirHasTestGoFile(atomDir) {
				findings = append(findings, toolutil.Finding{
					RuleID:  "LINT-08",
					File:    rel,
					Message: "验证原子缺少自测文件 (*_test.go)",
					FixHint: "为该原子补充隔离临时目录负向反证与单测 *_test.go",
				})
			}
		}
	}

	findings = append(findings, checkSecretAtomContract(absRoot)...)
	findings = append(findings, checkDocAtomContract(absRoot)...)
	return findings
}

func checkSecretAtomContract(absRoot string) []toolutil.Finding {
	atomDir := findAtomDir(absRoot, "verify-secret-scan", "verify-secrets")
	if atomDir == "" {
		return []toolutil.Finding{{
			RuleID:  "SEC-01",
			File:    ".dev-tools/cmd",
			Message: "缺少独立的静态密钥扫描原子 (verify-secret-scan)",
			FixHint: "在 .dev-tools/cmd/verify-secret-scan 中实现独立脱敏密钥扫描原子",
		}}
	}
	rel, _ := filepath.Rel(absRoot, atomDir)
	rel = filepath.ToSlash(rel)
	var findings []toolutil.Finding

	src := readAllGoSources(atomDir, false)
	if !strings.Contains(src, `"--redact"`) {
		findings = append(findings, toolutil.Finding{
			RuleID:  "SEC-02",
			File:    rel,
			Message: "密钥扫描原子源码未强制传递 --redact 脱敏参数",
			FixHint: "在全部扫描模式中强制传入 --redact，杜绝日志明文回显",
		})
	}

	testSrc := readAllGoSources(atomDir, true)
	if !strings.Contains(testSrc, ".gitleaks.toml") || (!strings.Contains(testSrc, "TempDir") && !strings.Contains(testSrc, "MkdirTemp")) {
		findings = append(findings, toolutil.Finding{
			RuleID:  "SEC-07",
			File:    rel,
			Message: "密钥扫描原子缺少基于仓根 .gitleaks.toml 的隔离临时目录负向反证测试",
			FixHint: "在 *_test.go 中运行时拼接合成陷阱凭据写入 TempDir，用仓根 .gitleaks.toml 实测拦截并验证脱敏",
		})
	}
	return findings
}

func checkDocAtomContract(absRoot string) []toolutil.Finding {
	atomDir := findAtomDir(absRoot, "verify-doc-check", "verify-docs")
	if atomDir == "" {
		return []toolutil.Finding{{
			RuleID:  "DOC-06",
			File:    ".dev-tools/cmd",
			Message: "缺少独立的静态文档体检原子 (verify-doc-check)",
			FixHint: "在 .dev-tools/cmd/verify-doc-check 中封装 edm 并遵循 CLI > ENV > PATH 定位",
		}}
	}
	rel, _ := filepath.Rel(absRoot, atomDir)
	rel = filepath.ToSlash(rel)
	var findings []toolutil.Finding

	src := readAllGoSources(atomDir, false)
	hasLookup := strings.Contains(src, "ResolveBinary") || (strings.Contains(src, "Getenv") && strings.Contains(src, "LookPath"))
	if !hasLookup {
		findings = append(findings, toolutil.Finding{
			RuleID:  "DOC-06",
			File:    rel,
			Message: "文档体检原子未遵循 CLI > ENV > PATH 三级定位顺序",
			FixHint: "使用 toolutil.ResolveBinary(*edmBin, \"EDM_BIN\", \"edm\") 定位工具",
		})
	}

	testSrc := readAllGoSources(atomDir, true)
	hasTemp := strings.Contains(testSrc, "TempDir") || strings.Contains(testSrc, "MkdirTemp")
	hasBothProofs := strings.Contains(strings.ToLower(testSrc), "depth") && (strings.Contains(strings.ToLower(testSrc), "dead") || strings.Contains(strings.ToLower(testSrc), "missing"))
	if !hasTemp || !hasBothProofs {
		findings = append(findings, toolutil.Finding{
			RuleID:  "DOC-07",
			File:    rel,
			Message: "文档体检原子缺少覆盖两跳链与死链的隔离临时目录负向反证单测",
			FixHint: "在 *_test.go 中构造临时两跳文档与死链，驱动真实 edm 断言同时命中两类违规",
		})
	}
	return findings
}

func findAtomDir(absRoot string, names ...string) string {
	for _, parent := range []string{filepath.Join(".dev-tools", "cmd"), filepath.Join(".dev-tools", "general-verification-tools")} {
		for _, n := range names {
			candidate := filepath.Join(absRoot, parent, n)
			if info, err := os.Stat(candidate); err == nil && info.IsDir() {
				return candidate
			}
		}
	}
	return ""
}

func dirHasTestGoFile(dir string) bool {
	entries, err := os.ReadDir(dir)
	if err != nil {
		return false
	}
	for _, e := range entries {
		name := e.Name()
		if !e.IsDir() && (strings.HasSuffix(name, "_test.go") || strings.HasSuffix(name, ".test.mjs") || strings.HasSuffix(name, ".test.ts") || (strings.HasPrefix(name, "test_") && strings.HasSuffix(name, ".py"))) {
			return true
		}
		if e.IsDir() && name == "tests" {
			if sub, serr := os.ReadDir(filepath.Join(dir, name)); serr == nil && len(sub) > 0 {
				return true
			}
		}
	}
	return false
}

func readAllGoSources(dir string, testsOnly bool) string {
	entries, err := os.ReadDir(dir)
	if err != nil {
		return ""
	}
	var sb strings.Builder
	for _, e := range entries {
		if e.IsDir() || !strings.HasSuffix(e.Name(), ".go") {
			continue
		}
		isTest := strings.HasSuffix(e.Name(), "_test.go")
		if isTest != testsOnly {
			continue
		}
		if raw, rerr := os.ReadFile(filepath.Join(dir, e.Name())); rerr == nil {
			sb.Write(raw)
			sb.WriteByte('\n')
		}
	}
	return sb.String()
}
