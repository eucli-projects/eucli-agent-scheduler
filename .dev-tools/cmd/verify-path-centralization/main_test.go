package main

import (
	"bytes"
	"encoding/json"
	"strings"
	"testing"

	"eucli-test-base-devtools/common/toolutil"
)

func TestVerifyPathCentralizationPlaceholder(t *testing.T) {
	var stdout, stderr bytes.Buffer
	if code := run(nil, &stdout, &stderr); code != 0 {
		t.Fatalf("expected exit 0, got %d (stderr=%q)", code, stderr.String())
	}
	if !strings.Contains(stdout.String(), "[verify-path-centralization] 未实现（占位）：路径与文件名函数化归口（去硬拼接）") {
		t.Fatalf("unexpected human output:\n%s", stdout.String())
	}
	for _, want := range []string{
		"1. 盘点配置、数据、缓存、日志与导出等全部固定文件名及相对路径",
		"2. 统一收口至单一路径构造模块",
		"3. 落地静态检查或单测",
	} {
		if !strings.Contains(stdout.String(), want) {
			t.Fatalf("human output missing checklist item %q:\n%s", want, stdout.String())
		}
	}

	stdout.Reset()
	stderr.Reset()
	if code := run([]string{"--json"}, &stdout, &stderr); code != 0 {
		t.Fatalf("expected --json exit 0, got %d (stderr=%q)", code, stderr.String())
	}
	var rep toolutil.PlaceholderReport
	if err := json.Unmarshal(stdout.Bytes(), &rep); err != nil {
		t.Fatalf("invalid JSON: %v\n%s", err, stdout.String())
	}
	if rep.Name != "verify-path-centralization" || rep.Status != "unimplemented" || len(rep.Checklist) != 3 {
		t.Fatalf("unexpected report: %+v", rep)
	}

	stdout.Reset()
	stderr.Reset()
	if code := run([]string{"--bad-flag"}, &stdout, &stderr); code != 2 {
		t.Fatalf("expected exit 2 on unknown flag, got %d", code)
	}
}
