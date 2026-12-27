package main

import (
	"bytes"
	"encoding/json"
	"strings"
	"testing"

	"eucli-test-base-devtools/common/toolutil"
)

func TestVerifySecurityPolicyPlaceholder(t *testing.T) {
	var stdout, stderr bytes.Buffer
	if code := run(nil, &stdout, &stderr); code != 0 {
		t.Fatalf("expected exit 0, got %d (stderr=%q)", code, stderr.String())
	}
	if !strings.Contains(stdout.String(), "[verify-security-policy] 未实现（占位）：安全策略判定验证") {
		t.Fatalf("unexpected human output:\n%s", stdout.String())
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
	if rep.Name != "verify-security-policy" || rep.Status != "unimplemented" {
		t.Fatalf("unexpected report: %+v", rep)
	}

	stdout.Reset()
	stderr.Reset()
	if code := run([]string{"--bad-flag"}, &stdout, &stderr); code != 2 {
		t.Fatalf("expected exit 2 on unknown flag, got %d", code)
	}
}
