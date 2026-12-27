package main

import (
	"bytes"
	"strings"
	"testing"
)

func TestVerifyIsolationEndToEnd(t *testing.T) {
	var out, errBuf bytes.Buffer
	if code := run([]string{"--help"}, &out, &errBuf); code != 0 {
		t.Fatalf("expected --help exit 0, got %d", code)
	}
	out.Reset()
	errBuf.Reset()
	if code := run([]string{"--root", "../../.."}, &out, &errBuf); code != 0 {
		t.Fatalf("verify-isolation failed (code=%d):\nstdout=%s\nstderr=%s", code, out.String(), errBuf.String())
	}
	if !strings.Contains(out.String(), "PASS") {
		t.Fatalf("expected PASS output, got: %q", out.String())
	}
}
