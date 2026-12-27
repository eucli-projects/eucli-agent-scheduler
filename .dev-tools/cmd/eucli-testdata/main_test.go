package main

import (
	"bytes"
	"path/filepath"
	"strings"
	"testing"
)

func TestCLIListGenerateAndClean(t *testing.T) {
	var out, errBuf bytes.Buffer
	if code := run([]string{"list", "--json"}, &out, &errBuf); code != 0 {
		t.Fatalf("list failed: %d %s", code, errBuf.String())
	}
	if !strings.Contains(out.String(), "showcase") {
		t.Fatalf("expected showcase preset in list: %s", out.String())
	}

	target := filepath.Join(t.TempDir(), "cli-out")
	repo := t.TempDir()
	out.Reset()
	errBuf.Reset()
	if code := run([]string{"generate", "--out", target, "--repo-root", repo, "--preset", "showcase", "--json"}, &out, &errBuf); code != 0 {
		t.Fatalf("generate failed: %d %s", code, errBuf.String())
	}
	if !strings.Contains(out.String(), `"batchPrefix": "b001"`) {
		t.Fatalf("unexpected generate JSON: %s", out.String())
	}

	out.Reset()
	errBuf.Reset()
	if code := run([]string{"clean", "--out", target, "--repo-root", repo}, &out, &errBuf); code != 0 {
		t.Fatalf("clean failed: %d %s", code, errBuf.String())
	}
}
