package main

import (
	"bytes"
	"strings"
	"testing"
)

func TestRunActionsHelpAndList(t *testing.T) {
	var out, errBuf bytes.Buffer
	if code := run([]string{"--help"}, &out, &errBuf); code != 0 {
		t.Fatalf("expected --help exit 0, got %d", code)
	}
	out.Reset()
	errBuf.Reset()
	if code := run([]string{"--root", "../../..", "--list"}, &out, &errBuf); code != 0 {
		t.Fatalf("expected --list exit 0, got %d stderr=%q", code, errBuf.String())
	}
	if !strings.Contains(out.String(), "verify-fast") || !strings.Contains(out.String(), "verify-all") {
		t.Fatalf("expected core verify actions in list output: %q", out.String())
	}
}
