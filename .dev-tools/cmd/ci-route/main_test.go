package main

import (
	"bytes"
	"strings"
	"testing"
)

func TestCIRouteHelpExitsZero(t *testing.T) {
	var out, errBuf bytes.Buffer
	if code := run([]string{"--help"}, &out, &errBuf); code != 0 {
		t.Fatalf("expected --help exit 0, got %d", code)
	}
	if !strings.Contains(out.String(), "ci-route") {
		t.Fatalf("unexpected help output: %q", out.String())
	}
}
