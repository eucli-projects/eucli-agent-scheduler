package toolutil

import (
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"io"
	"strings"
)

const (
	placeholderStatusUnimplemented = "unimplemented"

	// BaselineNoticeStatusTemplate is the structured JSON status emitted by
	// template-baseline checks once their universal baseline succeeds.
	BaselineNoticeStatusTemplate = "template_baseline"
)

// PlaceholderSpec defines the metadata for a runnable repo-specific verification placeholder.
type PlaceholderSpec struct {
	Name        string
	Title       string
	WhenNeeded  string
	WhatToBuild string
	Checklist   []string
	HowToDrop   string
}

// PlaceholderReport is the structured JSON payload emitted when running a placeholder with --json.
type PlaceholderReport struct {
	Name        string   `json:"name"`
	Title       string   `json:"title"`
	Status      string   `json:"status"`
	WhenNeeded  string   `json:"whenNeeded"`
	WhatToBuild string   `json:"whatToBuild"`
	Checklist   []string `json:"checklist,omitempty"`
	HowToDrop   string   `json:"howToDrop"`
}

// BaselineNoticeSpec defines the customization guidance printed after a
// universal-baseline verification atom succeeds.
type BaselineNoticeSpec struct {
	Name          string
	Title         string
	BaselineScope string
	Checklist     []string
	HowToFinalize string
	HowToDrop     string
}

// BaselineNoticeReport is the structured JSON payload for a template-baseline notice.
type BaselineNoticeReport struct {
	Name          string   `json:"name"`
	Title         string   `json:"title"`
	Status        string   `json:"status"`
	BaselineScope string   `json:"baselineScope"`
	Checklist     []string `json:"checklist,omitempty"`
	HowToFinalize string   `json:"howToFinalize"`
	HowToDrop     string   `json:"howToDrop"`
}

// RunPlaceholder executes a minimal runnable placeholder verification entrypoint.
// It prints actionable implementation/removal guidance and exits 0, or exits 2 on invalid spec/flags.
func RunPlaceholder(spec PlaceholderSpec, args []string, stdout, stderr io.Writer) int {
	if stdout == nil {
		stdout = io.Discard
	}
	if stderr == nil {
		stderr = io.Discard
	}

	norm, err := normalizePlaceholderSpec(spec)
	if err != nil {
		_, _ = fmt.Fprintf(stderr, "[placeholder] %v\n", err)
		return 2
	}

	fs := flag.NewFlagSet(norm.Name, flag.ContinueOnError)
	fs.SetOutput(stderr)
	asJSON := fs.Bool("json", false, "以结构化 JSON 输出占位说明")
	fs.Usage = func() {}

	if err := fs.Parse(args); err != nil {
		if errors.Is(err, flag.ErrHelp) {
			if _, werr := fmt.Fprintf(stdout, "用法: %s [--json] [--help]\n\n未实现占位验证入口：%s\n", norm.Name, norm.Title); werr != nil {
				_, _ = fmt.Fprintf(stderr, "[%s] 写入帮助信息失败: %v\n", norm.Name, werr)
				return 1
			}
			fs.SetOutput(stdout)
			fs.PrintDefaults()
			return 0
		}
		return 2
	}
	if fs.NArg() > 0 {
		_, _ = fmt.Fprintf(stderr, "[%s] 不支持额外位置参数: %s\n", norm.Name, strings.Join(fs.Args(), " "))
		return 2
	}

	if *asJSON {
		enc := json.NewEncoder(stdout)
		enc.SetIndent("", "  ")
		enc.SetEscapeHTML(false)
		if err := enc.Encode(PlaceholderReport{
			Name:        norm.Name,
			Title:       norm.Title,
			Status:      placeholderStatusUnimplemented,
			WhenNeeded:  norm.WhenNeeded,
			WhatToBuild: norm.WhatToBuild,
			Checklist:   norm.Checklist,
			HowToDrop:   norm.HowToDrop,
		}); err != nil {
			_, _ = fmt.Fprintf(stderr, "[%s] 编码 JSON 失败: %v\n", norm.Name, err)
			return 1
		}
		return 0
	}

	if err := writePlaceholderHuman(norm, stdout); err != nil {
		_, _ = fmt.Fprintf(stderr, "[%s] 写入输出失败: %v\n", norm.Name, err)
		return 1
	}
	return 0
}

func writePlaceholderHuman(norm PlaceholderSpec, stdout io.Writer) error {
	var b strings.Builder
	fmt.Fprintf(&b, "[%s] 未实现（占位）：%s\n", norm.Name, norm.Title)
	fmt.Fprintf(&b, "  适用与补全：%s；%s\n", norm.WhenNeeded, norm.WhatToBuild)
	writeNumberedChecklist(&b, norm.Checklist)
	fmt.Fprintf(&b, "  不适用丢弃：%s\n", norm.HowToDrop)
	_, err := io.WriteString(stdout, b.String())
	return err
}

// NormalizeBaselineNoticeSpec validates and applies defaults to a BaselineNoticeSpec.
func NormalizeBaselineNoticeSpec(spec BaselineNoticeSpec) (BaselineNoticeSpec, error) {
	norm := BaselineNoticeSpec{
		Name:          strings.TrimSpace(spec.Name),
		Title:         strings.TrimSpace(spec.Title),
		BaselineScope: strings.TrimSpace(spec.BaselineScope),
		HowToFinalize: strings.TrimSpace(spec.HowToFinalize),
		HowToDrop:     strings.TrimSpace(spec.HowToDrop),
	}
	switch {
	case norm.Name == "":
		return BaselineNoticeSpec{}, errors.New("BaselineNoticeSpec.Name 不能为空")
	case norm.Title == "":
		return BaselineNoticeSpec{}, fmt.Errorf("BaselineNoticeSpec.Title 不能为空 (name=%s)", norm.Name)
	case norm.BaselineScope == "":
		return BaselineNoticeSpec{}, fmt.Errorf("BaselineNoticeSpec.BaselineScope 不能为空 (name=%s)", norm.Name)
	}
	checklist, err := normalizeChecklist(spec.Checklist, "BaselineNoticeSpec.Checklist", norm.Name)
	if err != nil {
		return BaselineNoticeSpec{}, err
	}
	if len(checklist) == 0 {
		return BaselineNoticeSpec{}, fmt.Errorf("BaselineNoticeSpec.Checklist 不能为空 (name=%s)", norm.Name)
	}
	norm.Checklist = checklist
	if norm.HowToFinalize == "" {
		norm.HowToFinalize = "按本仓实际结构补齐专属校验并定型后，移除本模板基线提示。"
	}
	if norm.HowToDrop == "" {
		norm.HowToDrop = "若本仓不涉及某项可直接裁剪；整体不适用时删除 .dev-tools/cmd/" + norm.Name + " 并移出 eucli-run.json 与 README 索引。"
	}
	return norm, nil
}

// NewBaselineNoticeReport validates spec and returns its structured JSON representation.
func NewBaselineNoticeReport(spec BaselineNoticeSpec) (BaselineNoticeReport, error) {
	norm, err := NormalizeBaselineNoticeSpec(spec)
	if err != nil {
		return BaselineNoticeReport{}, err
	}
	return BaselineNoticeReport{
		Name:          norm.Name,
		Title:         norm.Title,
		Status:        BaselineNoticeStatusTemplate,
		BaselineScope: norm.BaselineScope,
		Checklist:     norm.Checklist,
		HowToFinalize: norm.HowToFinalize,
		HowToDrop:     norm.HowToDrop,
	}, nil
}

// PrintBaselineNotice formats and prints the template-baseline customization guidance to stdout.
func PrintBaselineNotice(spec BaselineNoticeSpec, stdout io.Writer) error {
	if stdout == nil {
		stdout = io.Discard
	}
	norm, err := NormalizeBaselineNoticeSpec(spec)
	if err != nil {
		return err
	}
	var b strings.Builder
	fmt.Fprintf(&b, "[%s] 模板基线提示（通用基线已通过，仍须按本仓定制）：%s\n", norm.Name, norm.Title)
	fmt.Fprintf(&b, "  通用基线覆盖：%s\n", norm.BaselineScope)
	writeNumberedChecklist(&b, norm.Checklist)
	fmt.Fprintf(&b, "  定型摘牌：%s\n", norm.HowToFinalize)
	fmt.Fprintf(&b, "  裁剪丢弃：%s\n", norm.HowToDrop)
	_, err = io.WriteString(stdout, b.String())
	return err
}

func normalizePlaceholderSpec(spec PlaceholderSpec) (PlaceholderSpec, error) {
	norm := PlaceholderSpec{
		Name:        strings.TrimSpace(spec.Name),
		Title:       strings.TrimSpace(spec.Title),
		WhenNeeded:  strings.TrimSpace(spec.WhenNeeded),
		WhatToBuild: strings.TrimSpace(spec.WhatToBuild),
		HowToDrop:   strings.TrimSpace(spec.HowToDrop),
	}
	switch {
	case norm.Name == "":
		return PlaceholderSpec{}, errors.New("PlaceholderSpec.Name 不能为空")
	case norm.Title == "":
		return PlaceholderSpec{}, fmt.Errorf("PlaceholderSpec.Title 不能为空 (name=%s)", norm.Name)
	case norm.WhenNeeded == "":
		return PlaceholderSpec{}, fmt.Errorf("PlaceholderSpec.WhenNeeded 不能为空 (name=%s)", norm.Name)
	case norm.WhatToBuild == "":
		return PlaceholderSpec{}, fmt.Errorf("PlaceholderSpec.WhatToBuild 不能为空 (name=%s)", norm.Name)
	}
	checklist, err := normalizeChecklist(spec.Checklist, "PlaceholderSpec.Checklist", norm.Name)
	if err != nil {
		return PlaceholderSpec{}, err
	}
	norm.Checklist = checklist
	if norm.HowToDrop == "" {
		norm.HowToDrop = "本仓不涉及此场景时，直接删除 .dev-tools/cmd/" + norm.Name + " 并从 eucli-run.json 与 README 索引移除对应条目。"
	}
	return norm, nil
}

func normalizeChecklist(items []string, fieldName, specName string) ([]string, error) {
	if len(items) == 0 {
		return nil, nil
	}
	out := make([]string, 0, len(items))
	for i, raw := range items {
		trimmed := strings.TrimSpace(raw)
		if trimmed == "" {
			return nil, fmt.Errorf("%s 第 %d 项不能为空白 (name=%s)", fieldName, i+1, specName)
		}
		out = append(out, trimmed)
	}
	return out, nil
}

func writeNumberedChecklist(b *strings.Builder, items []string) {
	if len(items) == 0 {
		return
	}
	b.WriteString("  核查方向：\n")
	for i, item := range items {
		fmt.Fprintf(b, "    %d. %s\n", i+1, item)
	}
}
