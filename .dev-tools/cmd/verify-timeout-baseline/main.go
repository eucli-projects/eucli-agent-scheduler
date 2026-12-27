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

var timeoutBaselineNotice = toolutil.BaselineNoticeSpec{
	Name:          "verify-timeout-baseline",
	Title:         "防一刀切硬编码超时基线",
	BaselineScope: "已扫描当前仓库非测试 Go 与 JS/TS 源码中的裸写硬编码超时字面量（AP-01：http.Client.Timeout、context.WithTimeout、AbortSignal.timeout）",
	Checklist: []string{
		"其他语言超时入口：若本仓使用 Rust、Python、Dart、C++ 等语言或自定义网络/IPC 封装，请补齐对应硬编码超时拦截或配置契约单测",
		"分级超时与命名常量：按短探活、普通网络/I/O 与长任务判活分别定义清晰命名常量或外部可配置项，禁止一刀切拍脑袋写死",
		"长任务活性管理：耗时不确定的长任务改用活跃心跳、进度判活或可取消上下文，不靠拉长固定硬超时硬扛",
	},
}

// ScanStats summarizes how many non-test source files were inspected per stack.
type ScanStats struct {
	GoFiles   int `json:"goFiles"`
	JSTSFiles int `json:"jstsFiles"`
}

type timeoutBaselineReport struct {
	Name          string             `json:"name"`
	Title         string             `json:"title"`
	Status        string             `json:"status"`
	Passed        bool               `json:"passed"`
	Scanned       ScanStats          `json:"scanned"`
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

	fs := flag.NewFlagSet("verify-timeout-baseline", flag.ContinueOnError)
	fs.SetOutput(stderr)
	root := fs.String("root", ".", "目标仓库根目录")
	asJSON := fs.Bool("json", false, "以结构化 JSON 输出检查结果")
	fs.Usage = func() {}

	if err := fs.Parse(args); err != nil {
		if errors.Is(err, flag.ErrHelp) {
			if _, werr := fmt.Fprintf(stdout, "用法: verify-timeout-baseline [--root <DIR>] [--json] [--help]\n\n全仓扫描非测试 Go 与 JS/TS 源码中的一刀切硬编码超时字面量（AP-01），通过后输出按仓定制提示。\n"); werr != nil {
				_, _ = fmt.Fprintf(stderr, "[verify-timeout-baseline] 写入帮助信息失败: %v\n", werr)
				return 1
			}
			fs.SetOutput(stdout)
			fs.PrintDefaults()
			return 0
		}
		return 2
	}
	if fs.NArg() > 0 {
		_, _ = fmt.Fprintf(stderr, "[verify-timeout-baseline] 不支持额外位置参数: %s\n", strings.Join(fs.Args(), " "))
		return 2
	}

	absRoot, err := toolutil.ResolveExistingDir(*root)
	if err != nil {
		_, _ = fmt.Fprintf(stderr, "[verify-timeout-baseline] %v\n", err)
		return 2
	}

	stats, findings := auditRepoTimeoutBaseline(absRoot)
	if *asJSON {
		return emitJSONReport(stats, findings, stdout, stderr)
	}
	return emitHumanReport(stats, findings, stdout, stderr)
}

func emitJSONReport(stats ScanStats, findings []toolutil.Finding, stdout, stderr io.Writer) int {
	report := timeoutBaselineReport{
		Name:    timeoutBaselineNotice.Name,
		Title:   timeoutBaselineNotice.Title,
		Scanned: stats,
	}
	exitCode := 0
	if len(findings) > 0 {
		report.Status = "failed"
		report.Passed = false
		report.Findings = findings
		exitCode = 1
	} else {
		notice, err := toolutil.NewBaselineNoticeReport(timeoutBaselineNotice)
		if err != nil {
			_, _ = fmt.Fprintf(stderr, "[verify-timeout-baseline] 模板基线说明配置非法: %v\n", err)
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
		_, _ = fmt.Fprintf(stderr, "[verify-timeout-baseline] 编码 JSON 失败: %v\n", err)
		return 1
	}
	return exitCode
}

func emitHumanReport(stats ScanStats, findings []toolutil.Finding, stdout, stderr io.Writer) int {
	if len(findings) > 0 {
		for _, f := range findings {
			_, _ = fmt.Fprintf(stderr, "%s\n", f.String())
		}
		_, _ = fmt.Fprintf(stderr, "[verify-timeout-baseline] FAIL (%d findings)\n", len(findings))
		return 1
	}

	if _, err := fmt.Fprintf(stdout, "[verify-timeout-baseline] PASS: 未发现一刀切硬编码超时字面量 (go=%d, js/ts=%d)\n", stats.GoFiles, stats.JSTSFiles); err != nil {
		_, _ = fmt.Fprintf(stderr, "[verify-timeout-baseline] 写入输出失败: %v\n", err)
		return 1
	}
	if err := toolutil.PrintBaselineNotice(timeoutBaselineNotice, stdout); err != nil {
		_, _ = fmt.Fprintf(stderr, "[verify-timeout-baseline] 输出模板基线提示失败: %v\n", err)
		return 1
	}
	return 0
}
