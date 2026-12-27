package main

import (
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"io"
	"os"
	"strings"

	"eucli-test-base-devtools/common/toolutil"
)

var lintBaselineNotice = toolutil.BaselineNoticeSpec{
	Name:          "verify-lint-baseline",
	Title:         "多栈严格 Lint 配置基线",
	BaselineScope: "已递归扫描并核对当前仓库现存的 Rust（Cargo.toml）、TypeScript（tsconfig.json/ESLint）与 Python（pyproject.toml）严格 Lint 配置基线（不包含的栈自动跳过，不假设仓库必须使用这些语言）",
	Checklist: []string{
		"其他语言严格 Lint：若本仓使用 Flutter/Dart、C++、Java、Swift、Shell 等基线未覆盖语言，请补齐对应严格静态分析配置并纳入 verify-static-lint",
		"反偷懒与复杂度门禁：核对所有业务语言均启用空异常禁止、未用代码/调试残留拦截、圈复杂度或严格类型检查，禁止测试目录大范围豁免",
		"子项目覆盖确认：确认多子包或混合技术栈仓库的每一处子模块均纳入静态检查入口，不留检查盲区",
	},
}

// CheckedConfig records a discovered lint/language configuration audited by the baseline.
type CheckedConfig struct {
	Stack string `json:"stack"`
	File  string `json:"file"`
}

type lintBaselineReport struct {
	Name          string             `json:"name"`
	Title         string             `json:"title"`
	Status        string             `json:"status"`
	Passed        bool               `json:"passed"`
	Checked       []CheckedConfig    `json:"checked"`
	Findings      []toolutil.Finding `json:"findings,omitempty"`
	BaselineScope string             `json:"baselineScope,omitempty"`
	Checklist     []string           `json:"checklist,omitempty"`
	HowToFinalize string             `json:"howToFinalize,omitempty"`
	HowToDrop     string             `json:"howToDrop,omitempty"`
}

func main() {
	os.Exit(run(os.Args[1:], os.Stdout, os.Stderr))
}

func run(args []string, stdout, stderr io.Writer) int {
	if stdout == nil {
		stdout = io.Discard
	}
	if stderr == nil {
		stderr = io.Discard
	}

	fs := flag.NewFlagSet("verify-lint-baseline", flag.ContinueOnError)
	fs.SetOutput(stderr)
	root := fs.String("root", ".", "目标仓库根目录")
	asJSON := fs.Bool("json", false, "以结构化 JSON 输出检查结果")
	fs.Usage = func() {}

	if err := fs.Parse(args); err != nil {
		if errors.Is(err, flag.ErrHelp) {
			if _, werr := fmt.Fprintf(stdout, "用法: verify-lint-baseline [--root <DIR>] [--json] [--help]\n\n递归扫描并核对仓库现存 Rust/TypeScript/Python 严格 Lint 配置基线，通过后输出按仓定制提示。\n"); werr != nil {
				_, _ = fmt.Fprintf(stderr, "[verify-lint-baseline] 写入帮助信息失败: %v\n", werr)
				return 1
			}
			fs.SetOutput(stdout)
			fs.PrintDefaults()
			return 0
		}
		return 2
	}
	if fs.NArg() > 0 {
		_, _ = fmt.Fprintf(stderr, "[verify-lint-baseline] 不支持额外位置参数: %s\n", strings.Join(fs.Args(), " "))
		return 2
	}

	absRoot, err := toolutil.ResolveExistingDir(*root)
	if err != nil {
		_, _ = fmt.Fprintf(stderr, "[verify-lint-baseline] %v\n", err)
		return 2
	}

	checked, findings := auditRepoLintBaseline(absRoot)
	if *asJSON {
		return emitJSONReport(checked, findings, stdout, stderr)
	}
	return emitHumanReport(checked, findings, stdout, stderr)
}

func emitJSONReport(checked []CheckedConfig, findings []toolutil.Finding, stdout, stderr io.Writer) int {
	if checked == nil {
		checked = []CheckedConfig{}
	}
	report := lintBaselineReport{
		Name:    lintBaselineNotice.Name,
		Title:   lintBaselineNotice.Title,
		Checked: checked,
	}
	exitCode := 0
	if len(findings) > 0 {
		report.Status = "failed"
		report.Passed = false
		report.Findings = findings
		exitCode = 1
	} else {
		notice, err := toolutil.NewBaselineNoticeReport(lintBaselineNotice)
		if err != nil {
			_, _ = fmt.Fprintf(stderr, "[verify-lint-baseline] 模板基线说明配置非法: %v\n", err)
			return 2
		}
		report.Status = notice.Status
		report.Passed = true
		report.BaselineScope = notice.BaselineScope
		report.Checklist = notice.Checklist
		report.HowToFinalize = notice.HowToFinalize
		report.HowToDrop = notice.HowToDrop
	}

	enc := json.NewEncoder(stdout)
	enc.SetIndent("", "  ")
	enc.SetEscapeHTML(false)
	if err := enc.Encode(report); err != nil {
		_, _ = fmt.Fprintf(stderr, "[verify-lint-baseline] 编码 JSON 失败: %v\n", err)
		return 1
	}
	return exitCode
}

func emitHumanReport(checked []CheckedConfig, findings []toolutil.Finding, stdout, stderr io.Writer) int {
	if len(findings) > 0 {
		for _, f := range findings {
			_, _ = fmt.Fprintf(stderr, "%s\n", f.String())
		}
		_, _ = fmt.Fprintf(stderr, "[verify-lint-baseline] FAIL (%d findings)\n", len(findings))
		return 1
	}

	if _, err := fmt.Fprintf(stdout, "%s\n", formatPassSummary(checked)); err != nil {
		_, _ = fmt.Fprintf(stderr, "[verify-lint-baseline] 写入输出失败: %v\n", err)
		return 1
	}
	if err := toolutil.PrintBaselineNotice(lintBaselineNotice, stdout); err != nil {
		_, _ = fmt.Fprintf(stderr, "[verify-lint-baseline] 输出模板基线提示失败: %v\n", err)
		return 1
	}
	return 0
}

func formatPassSummary(checked []CheckedConfig) string {
	if len(checked) == 0 {
		return "[verify-lint-baseline] PASS: 未检出 Rust/TypeScript/Python 配置文件 (checked=0)，跳过对应语言基线核对"
	}
	files := make([]string, len(checked))
	for i, cfg := range checked {
		files[i] = cfg.File
	}
	return fmt.Sprintf("[verify-lint-baseline] PASS: 多栈严格 Lint 配置基线通过 (checked=%d: %s)", len(checked), strings.Join(files, ", "))
}
