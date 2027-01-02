package main

import (
	"bytes"
	"encoding/json"
	"path/filepath"
	"strings"
	"testing"

	"eucli-test-base-devtools/common/testdatagen"
	"eucli-test-base-devtools/common/toolutil"
)

func TestVerifyTestdataFlagsAndHelp(t *testing.T) {
	var out, errBuf bytes.Buffer
	if code := run([]string{"--help"}, &out, &errBuf); code != 0 {
		t.Fatalf("expected --help exit 0, got %d (stderr=%q)", code, errBuf.String())
	}
	help := out.String()
	for _, want := range []string{"--static", "--json", "--root"} {
		if !strings.Contains(help, want) {
			t.Fatalf("expected %q in --help output, got:\n%s", want, help)
		}
	}

	out.Reset()
	errBuf.Reset()
	if code := run([]string{"--static", "unexpected-arg"}, &out, &errBuf); code != 2 {
		t.Fatalf("expected exit 2 on positional arg, got %d", code)
	}

	out.Reset()
	errBuf.Reset()
	missing := filepath.Join(t.TempDir(), "does-not-exist")
	if code := run([]string{"--root", missing, "--static"}, &out, &errBuf); code != 2 {
		t.Fatalf("expected exit 2 on nonexistent --root, got %d (stderr=%q)", code, errBuf.String())
	}
}

func TestVerifyTestdataStaticNoticeHuman(t *testing.T) {
	var out, errBuf bytes.Buffer
	code := run([]string{"--root", "../../..", "--static"}, &out, &errBuf)
	if code != 0 {
		t.Fatalf("expected --static exit 0, got %d; stdout=%q stderr=%q", code, out.String(), errBuf.String())
	}
	got := out.String()
	for _, want := range []string{
		"[verify-testdata] PASS",
		"模板基线提示",
		"eucli-testdata",
		"定型摘牌",
		"裁剪丢弃",
	} {
		if !strings.Contains(got, want) {
			t.Fatalf("expected %q in --static human output, got:\n%s", want, got)
		}
	}
}

func TestVerifyTestdataStaticNoticeJSON(t *testing.T) {
	var out, errBuf bytes.Buffer
	code := run([]string{"--root", "../../..", "--static", "--json"}, &out, &errBuf)
	if code != 0 {
		t.Fatalf("expected --static --json exit 0, got %d; stdout=%q stderr=%q", code, out.String(), errBuf.String())
	}

	var rep testdataReport
	if err := json.Unmarshal(out.Bytes(), &rep); err != nil {
		t.Fatalf("invalid JSON output: %v\nraw=%s", err, out.String())
	}
	if rep.Name != "verify-testdata" || !rep.Passed || rep.Status != toolutil.BaselineNoticeStatusTemplate {
		t.Fatalf("unexpected static JSON report header: %+v", rep)
	}
	if rep.Mode != "static" {
		t.Fatalf("expected mode=static, got %q", rep.Mode)
	}
	if rep.PresetCount < 1 || rep.TopicCount < 1 {
		t.Fatalf("expected non-empty catalog counts, got presets=%d topics=%d", rep.PresetCount, rep.TopicCount)
	}
	if rep.BaselineScope == "" || len(rep.Checklist) < 3 || rep.HowToFinalize == "" || rep.HowToDrop == "" {
		t.Fatalf("incomplete template-baseline fields in JSON report: %+v", rep)
	}
}

func TestVerifyTestdataStaticCatalogValidationFailsOnEmptyCatalog(t *testing.T) {
	if err := validateCatalog(testdatagen.Catalog{}); err == nil {
		t.Fatalf("expected empty catalog to fail validation")
	}
	onlyTopics := testdatagen.Catalog{
		Topics: []testdatagen.TopicInfo{{Name: "minimal", Description: "d"}},
	}
	if err := validateCatalog(onlyTopics); err == nil {
		t.Fatalf("expected catalog without presets to fail validation")
	}
	onlyPresets := testdatagen.Catalog{
		Presets: []testdatagen.Preset{{Name: "minimal", Topics: []string{"minimal"}}},
	}
	if err := validateCatalog(onlyPresets); err == nil {
		t.Fatalf("expected catalog without topics to fail validation")
	}
}

func TestVerifyTestdataEndToEnd(t *testing.T) {
	var out, errBuf bytes.Buffer
	if code := run([]string{"--root", "../../.."}, &out, &errBuf); code != 0 {
		t.Fatalf("verify-testdata failed (code=%d):\nstdout=%s\nstderr=%s", code, out.String(), errBuf.String())
	}
	got := out.String()
	for _, want := range []string{
		"[verify-testdata] PASS",
		"determinism",
		"模板基线提示",
		"eucli-testdata",
	} {
		if !strings.Contains(got, want) {
			t.Fatalf("expected %q in end-to-end output, got:\n%s", want, got)
		}
	}
}

func TestVerifyTestdataEndToEndJSON(t *testing.T) {
	var out, errBuf bytes.Buffer
	if code := run([]string{"--root", "../../..", "--json"}, &out, &errBuf); code != 0 {
		t.Fatalf("verify-testdata --json failed (code=%d):\nstdout=%s\nstderr=%s", code, out.String(), errBuf.String())
	}
	var rep testdataReport
	if err := json.Unmarshal(out.Bytes(), &rep); err != nil {
		t.Fatalf("invalid end-to-end JSON output: %v\nraw=%s", err, out.String())
	}
	if !rep.Passed || rep.Status != toolutil.BaselineNoticeStatusTemplate || rep.Mode != "full" {
		t.Fatalf("unexpected end-to-end JSON report: %+v", rep)
	}
	if rep.PresetCount < 1 || rep.TopicCount < 1 || len(rep.Checklist) < 3 {
		t.Fatalf("incomplete end-to-end JSON report: %+v", rep)
	}
}
