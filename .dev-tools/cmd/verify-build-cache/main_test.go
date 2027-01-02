package main

import (
	"bytes"
	"encoding/json"
	"strings"
	"testing"

	"eucli-test-base-devtools/common/toolutil"
)

func TestVerifyBuildCachePlaceholder(t *testing.T) {
	var stdout, stderr bytes.Buffer
	if code := run(nil, &stdout, &stderr); code != 0 {
		t.Fatalf("expected exit 0, got %d (stderr=%q)", code, stderr.String())
	}
	if !strings.Contains(stdout.String(), "[verify-build-cache] 未实现（占位）：云端构建缓存配置与同仓互通") {
		t.Fatalf("unexpected human output:\n%s", stdout.String())
	}
	for _, want := range []string{
		"1. 核对缓存键勿混入 job 名",
		"2. 多子模块或混合技术栈仓覆盖全部锁文件依赖路径",
		"3. 核对分支缓存隔离策略",
		"4. 避免构建或测试脚本在短路径下无条件将编译缓存分流至临时目录",
		"5. 云端工具链优先声明向上兼容版本范围以直接命中构建机预装版本",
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
	if rep.Name != "verify-build-cache" || rep.Status != "unimplemented" || len(rep.Checklist) != 5 {
		t.Fatalf("unexpected report: %+v", rep)
	}

	stdout.Reset()
	stderr.Reset()
	if code := run([]string{"--bad-flag"}, &stdout, &stderr); code != 2 {
		t.Fatalf("expected exit 2 on unknown flag, got %d", code)
	}
}
