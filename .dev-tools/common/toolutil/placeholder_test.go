package toolutil

import (
	"bytes"
	"encoding/json"
	"errors"
	"strings"
	"testing"
)

type failingWriter struct {
	err error
}

func (w failingWriter) Write([]byte) (int, error) {
	return 0, w.err
}

func samplePlaceholderSpec() PlaceholderSpec {
	return PlaceholderSpec{
		Name:        "verify-sample",
		Title:       "示例占位验证",
		WhenNeeded:  "仅包含示例模块的仓库需要",
		WhatToBuild: "按本仓语言在此就地补齐核心断言与回归验证",
	}
}

func TestRunPlaceholderHumanOutputAndDefaultHowToDrop(t *testing.T) {
	spec := samplePlaceholderSpec()
	var stdout, stderr bytes.Buffer

	code := RunPlaceholder(spec, nil, &stdout, &stderr)
	if code != 0 {
		t.Fatalf("expected exit 0, got %d (stderr=%q)", code, stderr.String())
	}
	if stderr.Len() != 0 {
		t.Fatalf("expected empty stderr, got %q", stderr.String())
	}

	lines := strings.Split(strings.TrimSuffix(stdout.String(), "\n"), "\n")
	if len(lines) != 3 {
		t.Fatalf("expected exactly 3 lines, got %d:\n%s", len(lines), stdout.String())
	}
	wantLine1 := "[verify-sample] 未实现（占位）：示例占位验证"
	wantLine2 := "  适用与补全：仅包含示例模块的仓库需要；按本仓语言在此就地补齐核心断言与回归验证"
	if lines[0] != wantLine1 {
		t.Fatalf("line 1 mismatch:\n got: %q\nwant: %q", lines[0], wantLine1)
	}
	if lines[1] != wantLine2 {
		t.Fatalf("line 2 mismatch:\n got: %q\nwant: %q", lines[1], wantLine2)
	}
	if !strings.HasPrefix(lines[2], "  不适用丢弃：") {
		t.Fatalf("line 3 missing prefix: %q", lines[2])
	}
	if !strings.Contains(lines[2], ".dev-tools/cmd/verify-sample") || !strings.Contains(lines[2], "eucli-run.json") {
		t.Fatalf("default HowToDrop should reference command dir and eucli-run.json, got %q", lines[2])
	}
}

func TestRunPlaceholderCustomHowToDrop(t *testing.T) {
	spec := samplePlaceholderSpec()
	spec.HowToDrop = "自定义丢弃说明"
	var stdout, stderr bytes.Buffer

	code := RunPlaceholder(spec, nil, &stdout, &stderr)
	if code != 0 {
		t.Fatalf("expected exit 0, got %d (stderr=%q)", code, stderr.String())
	}
	if !strings.Contains(stdout.String(), "  不适用丢弃：自定义丢弃说明\n") {
		t.Fatalf("expected custom HowToDrop in stdout, got:\n%s", stdout.String())
	}
}

func TestRunPlaceholderJSONMode(t *testing.T) {
	spec := samplePlaceholderSpec()
	var stdout, stderr bytes.Buffer

	code := RunPlaceholder(spec, []string{"--json"}, &stdout, &stderr)
	if code != 0 {
		t.Fatalf("expected exit 0 for --json, got %d (stderr=%q)", code, stderr.String())
	}
	if stderr.Len() != 0 {
		t.Fatalf("expected empty stderr for --json, got %q", stderr.String())
	}

	var got struct {
		Name        string `json:"name"`
		Title       string `json:"title"`
		Status      string `json:"status"`
		WhenNeeded  string `json:"whenNeeded"`
		WhatToBuild string `json:"whatToBuild"`
		HowToDrop   string `json:"howToDrop"`
	}
	if err := json.Unmarshal(stdout.Bytes(), &got); err != nil {
		t.Fatalf("invalid JSON output: %v\nraw:\n%s", err, stdout.String())
	}
	if got.Name != spec.Name || got.Title != spec.Title || got.Status != "unimplemented" {
		t.Fatalf("unexpected JSON header fields: %+v", got)
	}
	if got.WhenNeeded != spec.WhenNeeded || got.WhatToBuild != spec.WhatToBuild {
		t.Fatalf("unexpected JSON guidance fields: %+v", got)
	}
	if !strings.Contains(got.HowToDrop, ".dev-tools/cmd/verify-sample") || !strings.Contains(got.HowToDrop, "eucli-run.json") {
		t.Fatalf("unexpected JSON default howToDrop: %q", got.HowToDrop)
	}
	if strings.Contains(stdout.String(), `"checklist"`) {
		t.Fatalf("empty checklist should be omitted from JSON, got:\n%s", stdout.String())
	}
}

func TestRunPlaceholderWithChecklist(t *testing.T) {
	spec := samplePlaceholderSpec()
	spec.Checklist = []string{"  核查方向一  ", "核查方向二"}

	var stdout, stderr bytes.Buffer
	code := RunPlaceholder(spec, nil, &stdout, &stderr)
	if code != 0 {
		t.Fatalf("expected exit 0, got %d (stderr=%q)", code, stderr.String())
	}
	if stderr.Len() != 0 {
		t.Fatalf("expected empty stderr, got %q", stderr.String())
	}
	out := stdout.String()
	for _, want := range []string{
		"[verify-sample] 未实现（占位）：示例占位验证\n",
		"  核查方向：\n",
		"    1. 核查方向一\n",
		"    2. 核查方向二\n",
		"  不适用丢弃：",
	} {
		if !strings.Contains(out, want) {
			t.Fatalf("human output missing %q:\n%s", want, out)
		}
	}

	stdout.Reset()
	stderr.Reset()
	code = RunPlaceholder(spec, []string{"--json"}, &stdout, &stderr)
	if code != 0 {
		t.Fatalf("expected exit 0 for --json, got %d (stderr=%q)", code, stderr.String())
	}
	var rep PlaceholderReport
	if err := json.Unmarshal(stdout.Bytes(), &rep); err != nil {
		t.Fatalf("invalid JSON: %v\n%s", err, stdout.String())
	}
	if len(rep.Checklist) != 2 || rep.Checklist[0] != "核查方向一" || rep.Checklist[1] != "核查方向二" {
		t.Fatalf("unexpected JSON checklist: %+v", rep.Checklist)
	}

	badSpec := samplePlaceholderSpec()
	badSpec.Checklist = []string{"有效项", "   "}
	stdout.Reset()
	stderr.Reset()
	if code := RunPlaceholder(badSpec, nil, &stdout, &stderr); code != 2 {
		t.Fatalf("expected exit 2 for blank checklist item, got %d (stdout=%q stderr=%q)", code, stdout.String(), stderr.String())
	}
}

func sampleBaselineNoticeSpec() BaselineNoticeSpec {
	return BaselineNoticeSpec{
		Name:          "verify-sample-baseline",
		Title:         "示例通用基线校验",
		BaselineScope: "已检查跨清单核心字段一致性",
		Checklist: []string{
			"核查方向一",
			"核查方向二",
		},
	}
}

func TestNormalizeBaselineNoticeSpecAndDefaults(t *testing.T) {
	spec := sampleBaselineNoticeSpec()
	norm, err := NormalizeBaselineNoticeSpec(spec)
	if err != nil {
		t.Fatalf("unexpected error: %v", err)
	}
	if !strings.Contains(norm.HowToFinalize, "按本仓实际结构补齐专属校验并定型后，移除本模板基线提示") {
		t.Fatalf("unexpected default HowToFinalize: %q", norm.HowToFinalize)
	}
	if !strings.Contains(norm.HowToDrop, ".dev-tools/cmd/verify-sample-baseline") || !strings.Contains(norm.HowToDrop, "eucli-run.json") {
		t.Fatalf("unexpected default HowToDrop: %q", norm.HowToDrop)
	}

	custom := sampleBaselineNoticeSpec()
	custom.HowToFinalize = "  自定义定型说明  "
	custom.HowToDrop = "  自定义裁剪说明  "
	normCustom, err := NormalizeBaselineNoticeSpec(custom)
	if err != nil {
		t.Fatalf("unexpected error for custom spec: %v", err)
	}
	if normCustom.HowToFinalize != "自定义定型说明" || normCustom.HowToDrop != "自定义裁剪说明" {
		t.Fatalf("expected trimmed custom fields, got %+v", normCustom)
	}

	invalidCases := []struct {
		name   string
		mutate func(*BaselineNoticeSpec)
	}{
		{name: "empty Name", mutate: func(s *BaselineNoticeSpec) { s.Name = " " }},
		{name: "empty Title", mutate: func(s *BaselineNoticeSpec) { s.Title = "" }},
		{name: "empty BaselineScope", mutate: func(s *BaselineNoticeSpec) { s.BaselineScope = "\t" }},
		{name: "empty Checklist", mutate: func(s *BaselineNoticeSpec) { s.Checklist = nil }},
		{name: "blank Checklist item", mutate: func(s *BaselineNoticeSpec) { s.Checklist = []string{"ok", "  "} }},
	}
	for _, tc := range invalidCases {
		t.Run(tc.name, func(t *testing.T) {
			s := sampleBaselineNoticeSpec()
			tc.mutate(&s)
			if _, err := NormalizeBaselineNoticeSpec(s); err == nil {
				t.Fatalf("expected validation error for %s", tc.name)
			}
		})
	}
}

func TestPrintBaselineNoticeAndReport(t *testing.T) {
	spec := sampleBaselineNoticeSpec()
	var stdout bytes.Buffer
	if err := PrintBaselineNotice(spec, &stdout); err != nil {
		t.Fatalf("unexpected error: %v", err)
	}
	out := stdout.String()
	for _, want := range []string{
		"[verify-sample-baseline] 模板基线提示（通用基线已通过，仍须按本仓定制）：示例通用基线校验\n",
		"  通用基线覆盖：已检查跨清单核心字段一致性\n",
		"  核查方向：\n",
		"    1. 核查方向一\n",
		"    2. 核查方向二\n",
		"  定型摘牌：按本仓实际结构补齐专属校验并定型后，移除本模板基线提示",
		"  裁剪丢弃：若本仓不涉及某项可直接裁剪；整体不适用时删除 .dev-tools/cmd/verify-sample-baseline 并移出 eucli-run.json 与 README 索引",
	} {
		if !strings.Contains(out, want) {
			t.Fatalf("PrintBaselineNotice output missing %q:\n%s", want, out)
		}
	}

	if err := PrintBaselineNotice(spec, nil); err != nil {
		t.Fatalf("expected nil stdout to succeed via io.Discard, got %v", err)
	}

	boom := errors.New("broken pipe")
	if err := PrintBaselineNotice(spec, failingWriter{err: boom}); !errors.Is(err, boom) {
		t.Fatalf("expected write error %v, got %v", boom, err)
	}

	bad := sampleBaselineNoticeSpec()
	bad.Name = ""
	if err := PrintBaselineNotice(bad, &stdout); err == nil {
		t.Fatalf("expected validation error on invalid spec")
	}

	rep, err := NewBaselineNoticeReport(spec)
	if err != nil {
		t.Fatalf("NewBaselineNoticeReport failed: %v", err)
	}
	if rep.Status != "template_baseline" || rep.Name != spec.Name || len(rep.Checklist) != 2 {
		t.Fatalf("unexpected BaselineNoticeReport: %+v", rep)
	}
	raw, err := json.Marshal(rep)
	if err != nil {
		t.Fatalf("marshal failed: %v", err)
	}
	if !strings.Contains(string(raw), `"status":"template_baseline"`) {
		t.Fatalf("expected template_baseline status in JSON, got %s", string(raw))
	}
}

func TestRunPlaceholderHelpAndBadArgs(t *testing.T) {
	spec := samplePlaceholderSpec()

	for _, helpArg := range []string{"--help", "-h"} {
		var stdout, stderr bytes.Buffer
		code := RunPlaceholder(spec, []string{helpArg}, &stdout, &stderr)
		if code != 0 {
			t.Fatalf("expected exit 0 for %s, got %d (stderr=%q)", helpArg, code, stderr.String())
		}
		if stderr.Len() != 0 {
			t.Fatalf("expected empty stderr for %s, got %q", helpArg, stderr.String())
		}
		if !strings.Contains(stdout.String(), spec.Name) || !strings.Contains(stdout.String(), "-json") {
			t.Fatalf("expected usage in stdout for %s, got:\n%s", helpArg, stdout.String())
		}
	}

	badArgCases := [][]string{
		{"--unknown-flag"},
		{"unexpected-positional"},
	}
	for _, args := range badArgCases {
		var stdout, stderr bytes.Buffer
		code := RunPlaceholder(spec, args, &stdout, &stderr)
		if code != 2 {
			t.Fatalf("expected exit 2 for args %v, got %d (stdout=%q stderr=%q)", args, code, stdout.String(), stderr.String())
		}
		if stdout.Len() != 0 {
			t.Fatalf("expected empty stdout for invalid args %v, got %q", args, stdout.String())
		}
		if stderr.Len() == 0 {
			t.Fatalf("expected error message in stderr for invalid args %v", args)
		}
	}
}

func TestRunPlaceholderValidationFailFast(t *testing.T) {
	cases := []struct {
		name   string
		mutate func(*PlaceholderSpec)
	}{
		{name: "empty Name", mutate: func(s *PlaceholderSpec) { s.Name = "   " }},
		{name: "empty Title", mutate: func(s *PlaceholderSpec) { s.Title = "" }},
		{name: "empty WhenNeeded", mutate: func(s *PlaceholderSpec) { s.WhenNeeded = "\t" }},
		{name: "empty WhatToBuild", mutate: func(s *PlaceholderSpec) { s.WhatToBuild = "" }},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			spec := samplePlaceholderSpec()
			tc.mutate(&spec)
			var stdout, stderr bytes.Buffer
			code := RunPlaceholder(spec, nil, &stdout, &stderr)
			if code != 2 {
				t.Fatalf("expected exit 2 for %s, got %d (stdout=%q stderr=%q)", tc.name, code, stdout.String(), stderr.String())
			}
			if stdout.Len() != 0 {
				t.Fatalf("expected empty stdout on invalid spec, got %q", stdout.String())
			}
			if stderr.Len() == 0 {
				t.Fatalf("expected clear diagnostic on stderr for %s", tc.name)
			}
		})
	}
}

func TestRunPlaceholderWriteErrorsReported(t *testing.T) {
	spec := samplePlaceholderSpec()
	boom := errors.New("disk full")

	for _, args := range [][]string{nil, {"--json"}} {
		var stderr bytes.Buffer
		code := RunPlaceholder(spec, args, failingWriter{err: boom}, &stderr)
		if code != 1 {
			t.Fatalf("expected exit 1 on stdout write failure (args=%v), got %d (stderr=%q)", args, code, stderr.String())
		}
		if !strings.Contains(stderr.String(), boom.Error()) {
			t.Fatalf("expected stderr to contain write error %q, got %q", boom.Error(), stderr.String())
		}
	}
}
