package main

import (
	"bytes"
	"strings"
	"testing"
)

func TestCILogsHelpAndFlagValidation(t *testing.T) {
	var out, errBuf bytes.Buffer
	if code := run([]string{"--help"}, &out, &errBuf); code != 0 {
		t.Fatalf("expected --help exit 0, got %d (stderr=%q)", code, errBuf.String())
	}
	help := out.String()
	for _, want := range []string{"-root", "-limit", "-workflow", "-out", "-run-id", "-json"} {
		if !strings.Contains(help, want) {
			t.Fatalf("expected %q in --help output, got:\n%s", want, help)
		}
	}

	out.Reset()
	errBuf.Reset()
	if code := run([]string{"--limit", "0"}, &out, &errBuf); code != 2 {
		t.Fatalf("expected exit 2 for --limit 0, got %d", code)
	}

	out.Reset()
	errBuf.Reset()
	if code := run([]string{"--run-id", "-5"}, &out, &errBuf); code != 2 {
		t.Fatalf("expected exit 2 for negative --run-id, got %d", code)
	}

	out.Reset()
	errBuf.Reset()
	if code := run([]string{"unexpected-positional"}, &out, &errBuf); code != 2 {
		t.Fatalf("expected exit 2 for positional arg, got %d", code)
	}
}
