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

var ssotBaselineNotice = toolutil.BaselineNoticeSpec{
	Name:          "verify-ssot",
	Title:         "单一事实源与跨边界一致性校验",
	BaselineScope: "已自动核对当前仓库现存根清单的版本号一致性（覆盖 eucli-templates.json、version.json、release.json、package.json、src-tauri/tauri.conf*.json、Cargo.toml、pyproject.toml，不存在的文件自动跳过）",
	Checklist: []string{
		"多清单与发版元数据：核对版本号之外的共享元数据（应用标识、动作名、默认端口、依赖锚点等）是否只认唯一权威清单派生或静态互检",
		"跨端/跨语言协议与枚举：接口路径、请求响应结构体、错误码与状态枚举是否只在一处定义并自动生成消费端，并配“重生成零漂移”静态门禁",
		"UI 状态与底层权威源（状态主权）：在动态/重启回环或属性测试中对账“展示视图 vs 底层持久化/服务真相”，防止假更新与双轨状态打架",
		"配置键、路径与领域常量：固定业务键名、存储路径与核心规则常量是否收口单一定义源，禁止多处散写同步漏改",
		"派生索引与缓存：检索索引、摘要缓存与导读目录是否仅由源头生成并配一致性校验，禁止人工双写",
	},
}

type ssotReport struct {
	Name          string             `json:"name"`
	Title         string             `json:"title"`
	Status        string             `json:"status"`
	Passed        bool               `json:"passed"`
	Version       string             `json:"version,omitempty"`
	Checked       []VersionSource    `json:"checked"`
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

	fs := flag.NewFlagSet("verify-ssot", flag.ContinueOnError)
	fs.SetOutput(stderr)
	root := fs.String("root", ".", "目标仓库根目录")
	asJSON := fs.Bool("json", false, "以结构化 JSON 输出检查结果")
	fs.Usage = func() {}

	if err := fs.Parse(args); err != nil {
		if errors.Is(err, flag.ErrHelp) {
			if _, werr := fmt.Fprintf(stdout, "用法: verify-ssot [--root <DIR>] [--json] [--help]\n\n执行跨清单版本一致性通用基线校验，并在通过后打印单一事实源按仓定制提示。\n"); werr != nil {
				_, _ = fmt.Fprintf(stderr, "[verify-ssot] 写入帮助信息失败: %v\n", werr)
				return 1
			}
			fs.SetOutput(stdout)
			fs.PrintDefaults()
			return 0
		}
		return 2
	}
	if fs.NArg() > 0 {
		_, _ = fmt.Fprintf(stderr, "[verify-ssot] 不支持额外位置参数: %s\n", strings.Join(fs.Args(), " "))
		return 2
	}

	absRoot, err := toolutil.ResolveExistingDir(*root)
	if err != nil {
		_, _ = fmt.Fprintf(stderr, "[verify-ssot] %v\n", err)
		return 2
	}

	sources, findings := auditRepoSSOT(absRoot)
	if *asJSON {
		return emitJSONReport(sources, findings, stdout, stderr)
	}
	return emitHumanReport(sources, findings, stdout, stderr)
}

func emitJSONReport(sources []VersionSource, findings []toolutil.Finding, stdout, stderr io.Writer) int {
	if sources == nil {
		sources = []VersionSource{}
	}
	report := ssotReport{
		Name:    ssotBaselineNotice.Name,
		Title:   ssotBaselineNotice.Title,
		Checked: sources,
	}
	exitCode := 0
	if len(findings) > 0 {
		report.Status = "failed"
		report.Passed = false
		report.Findings = findings
		exitCode = 1
	} else {
		notice, err := toolutil.NewBaselineNoticeReport(ssotBaselineNotice)
		if err != nil {
			_, _ = fmt.Fprintf(stderr, "[verify-ssot] 模板基线说明配置非法: %v\n", err)
			return 2
		}
		report.Status = notice.Status
		report.Passed = true
		if len(sources) > 0 {
			report.Version = sources[0].Version
		}
		report.BaselineScope = notice.BaselineScope
		report.Checklist = notice.Checklist
		report.HowToFinalize = notice.HowToFinalize
		report.HowToDrop = notice.HowToDrop
	}

	enc := json.NewEncoder(stdout)
	enc.SetIndent("", "  ")
	enc.SetEscapeHTML(false)
	if err := enc.Encode(report); err != nil {
		_, _ = fmt.Fprintf(stderr, "[verify-ssot] 编码 JSON 失败: %v\n", err)
		return 1
	}
	return exitCode
}

func emitHumanReport(sources []VersionSource, findings []toolutil.Finding, stdout, stderr io.Writer) int {
	if len(findings) > 0 {
		for _, f := range findings {
			_, _ = fmt.Fprintf(stderr, "%s\n", f.String())
		}
		_, _ = fmt.Fprintf(stderr, "[verify-ssot] FAIL (%d findings)\n", len(findings))
		return 1
	}

	summary := formatPassSummary(sources)
	if _, err := fmt.Fprintf(stdout, "%s\n", summary); err != nil {
		_, _ = fmt.Fprintf(stderr, "[verify-ssot] 写入输出失败: %v\n", err)
		return 1
	}
	if err := toolutil.PrintBaselineNotice(ssotBaselineNotice, stdout); err != nil {
		_, _ = fmt.Fprintf(stderr, "[verify-ssot] 输出模板基线提示失败: %v\n", err)
		return 1
	}
	return 0
}

func formatPassSummary(sources []VersionSource) string {
	switch len(sources) {
	case 0:
		return "[verify-ssot] PASS: 未检出受管版本清单 (checked=0)，跳过跨清单版本比对"
	case 1:
		return fmt.Sprintf("[verify-ssot] PASS: 已检出 1 份版本清单 (version=%s, checked=1: %s)，无需跨清单比对", sources[0].Version, sources[0].File)
	default:
		files := make([]string, len(sources))
		for i, src := range sources {
			files[i] = src.File
		}
		return fmt.Sprintf("[verify-ssot] PASS: 跨清单版本一致 (version=%s, checked=%d: %s)", sources[0].Version, len(sources), strings.Join(files, ", "))
	}
}
