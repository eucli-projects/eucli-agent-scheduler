package main

import (
	"archive/tar"
	"archive/zip"
	"bytes"
	"compress/gzip"
	"fmt"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"testing"
	"time"
)

func TestVerifyReproBuildEndToEnd(t *testing.T) {
	var out, errBuf bytes.Buffer
	if code := run([]string{"--help"}, &out, &errBuf); code != 0 {
		t.Fatalf("expected --help exit 0, got %d", code)
	}
	out.Reset()
	errBuf.Reset()
	if code := run([]string{"--root", "../../.."}, &out, &errBuf); code != 0 {
		t.Fatalf("verify-repro-build failed (code=%d):\nstdout=%s\nstderr=%s", code, out.String(), errBuf.String())
	}
	if !strings.Contains(out.String(), "PASS") {
		t.Fatalf("expected PASS output, got: %q", out.String())
	}
}

// TestReproHelperProcess acts as a cross-platform mock build command when
// EUCLI_REPRO_TEST_HELPER is set by generic-mode tests.
func TestReproHelperProcess(t *testing.T) {
	mode := os.Getenv("EUCLI_REPRO_TEST_HELPER")
	if mode == "" {
		return
	}

	outEnv := os.Getenv("EUCLI_REPRO_TEST_OUT_VAR")
	if outEnv == "" {
		outEnv = "EUCLI_REPRO_OUT_DIR"
	}
	outDir := os.Getenv(outEnv)
	if outDir == "" {
		t.Fatalf("missing output dir env %s", outEnv)
	}

	callNum := nextHelperInvocation(t, os.Getenv("EUCLI_REPRO_TEST_COUNTER"))
	fixedTime := time.Date(2026, 1, 2, 3, 4, 5, 0, time.UTC)

	switch mode {
	case "regular-det":
		mustWriteArtifact(t, filepath.Join(outDir, "dist", "app.bin"), []byte("deterministic-binary-v1"))
	case "regular-nondet":
		mustWriteArtifact(t, filepath.Join(outDir, "dist", "app.bin"), []byte(fmt.Sprintf("build-run-%d", callNum)))
	case "zip-det":
		writeTestZip(t, filepath.Join(outDir, "dist", "pkg.zip"), []testArchiveFile{
			{name: "a.txt", body: "alpha", modTime: fixedTime},
			{name: "sub/b.txt", body: "beta", modTime: fixedTime},
		})
	case "zip-nondet-content":
		bBody := "beta-1"
		if callNum > 1 {
			bBody = "beta-2"
		}
		writeTestZip(t, filepath.Join(outDir, "dist", "pkg.zip"), []testArchiveFile{
			{name: "a.txt", body: "alpha", modTime: fixedTime},
			{name: "sub/b.txt", body: bBody, modTime: fixedTime},
		})
	case "zip-nondet-mtime":
		mt := fixedTime
		if callNum > 1 {
			mt = fixedTime.Add(2 * time.Minute)
		}
		writeTestZip(t, filepath.Join(outDir, "dist", "pkg.zip"), []testArchiveFile{
			{name: "a.txt", body: "alpha", modTime: fixedTime},
			{name: "sub/b.txt", body: "beta", modTime: mt},
		})
	case "zip-nondet-extra-entry":
		files := []testArchiveFile{
			{name: "a.txt", body: "alpha", modTime: fixedTime},
		}
		if callNum > 1 {
			files = append(files, testArchiveFile{name: "extra.txt", body: "surprise", modTime: fixedTime})
		}
		writeTestZip(t, filepath.Join(outDir, "dist", "pkg.zip"), files)
	case "zip-nondet-order":
		files := []testArchiveFile{
			{name: "a.txt", body: "alpha", modTime: fixedTime},
			{name: "b.txt", body: "beta", modTime: fixedTime},
		}
		if callNum > 1 {
			files[0], files[1] = files[1], files[0]
		}
		writeTestZip(t, filepath.Join(outDir, "dist", "pkg.zip"), files)
	case "targz-det":
		writeTestTarGz(t, filepath.Join(outDir, "dist", "pkg.tar.gz"), fixedTime, []testArchiveFile{
			{name: "a.txt", body: "alpha", modTime: fixedTime},
			{name: "sub/b.txt", body: "beta", modTime: fixedTime},
		})
	case "targz-nondet-content":
		bBody := "beta-1"
		if callNum > 1 {
			bBody = "beta-2"
		}
		writeTestTarGz(t, filepath.Join(outDir, "dist", "pkg.tar.gz"), fixedTime, []testArchiveFile{
			{name: "a.txt", body: "alpha", modTime: fixedTime},
			{name: "sub/b.txt", body: bBody, modTime: fixedTime},
		})
	case "targz-nondet-gzip-header":
		gzTime := fixedTime
		if callNum > 1 {
			gzTime = fixedTime.Add(time.Hour)
		}
		writeTestTarGz(t, filepath.Join(outDir, "dist", "pkg.tar.gz"), gzTime, []testArchiveFile{
			{name: "a.txt", body: "alpha", modTime: fixedTime},
		})
	case "missing-output":
		// Intentionally succeeds without creating the expected artifact.
	case "corrupt-zip":
		mustWriteArtifact(t, filepath.Join(outDir, "dist", "broken.zip"), []byte("not-a-valid-zip-stream"))
	default:
		t.Fatalf("unknown helper mode: %s", mode)
	}
}

type testArchiveFile struct {
	name    string
	body    string
	modTime time.Time
}

func nextHelperInvocation(t *testing.T, counterPath string) int {
	t.Helper()
	if counterPath == "" {
		return 1
	}
	n := 0
	if raw, err := os.ReadFile(counterPath); err == nil {
		n, _ = strconv.Atoi(strings.TrimSpace(string(raw)))
	}
	n++
	if err := os.WriteFile(counterPath, []byte(strconv.Itoa(n)), 0o644); err != nil {
		t.Fatal(err)
	}
	return n
}

func mustWriteArtifact(t *testing.T, path string, data []byte) {
	t.Helper()
	if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(path, data, 0o644); err != nil {
		t.Fatal(err)
	}
}

func writeTestZip(t *testing.T, path string, files []testArchiveFile) {
	t.Helper()
	if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
		t.Fatal(err)
	}
	f, err := os.Create(path)
	if err != nil {
		t.Fatal(err)
	}
	zw := zip.NewWriter(f)
	for _, item := range files {
		hdr := &zip.FileHeader{
			Name:     item.name,
			Method:   zip.Deflate,
			Modified: item.modTime,
		}
		hdr.SetMode(0o644)
		w, err := zw.CreateHeader(hdr)
		if err != nil {
			t.Fatal(err)
		}
		if _, err := w.Write([]byte(item.body)); err != nil {
			t.Fatal(err)
		}
	}
	if err := zw.Close(); err != nil {
		t.Fatal(err)
	}
	if err := f.Close(); err != nil {
		t.Fatal(err)
	}
}

func writeTestTarGz(t *testing.T, path string, gzModTime time.Time, files []testArchiveFile) {
	t.Helper()
	if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
		t.Fatal(err)
	}
	f, err := os.Create(path)
	if err != nil {
		t.Fatal(err)
	}
	gw := gzip.NewWriter(f)
	gw.ModTime = gzModTime
	gw.OS = 3
	tw := tar.NewWriter(gw)
	for _, item := range files {
		hdr := &tar.Header{
			Name:     item.name,
			Mode:     0o644,
			Size:     int64(len(item.body)),
			ModTime:  item.modTime,
			Typeflag: tar.TypeReg,
		}
		if err := tw.WriteHeader(hdr); err != nil {
			t.Fatal(err)
		}
		if _, err := tw.Write([]byte(item.body)); err != nil {
			t.Fatal(err)
		}
	}
	if err := tw.Close(); err != nil {
		t.Fatal(err)
	}
	if err := gw.Close(); err != nil {
		t.Fatal(err)
	}
	if err := f.Close(); err != nil {
		t.Fatal(err)
	}
}

func helperBuildCommand(t *testing.T) string {
	t.Helper()
	exe, err := os.Executable()
	if err != nil {
		t.Fatal(err)
	}
	return fmt.Sprintf(`"%s" -test.run=TestReproHelperProcess`, exe)
}

func TestVerifyReproBuildGenericModePositive(t *testing.T) {
	buildCmd := helperBuildCommand(t)

	cases := []struct {
		name      string
		mode      string
		output    string
		outDirEnv string
	}{
		{
			name:   "deterministic regular file",
			mode:   "regular-det",
			output: "dist/app.bin",
		},
		{
			name:      "deterministic regular file with custom out-dir-env",
			mode:      "regular-det",
			output:    "dist/app.bin",
			outDirEnv: "CUSTOM_BUILD_OUT",
		},
		{
			name:   "deterministic zip archive",
			mode:   "zip-det",
			output: "dist/pkg.zip",
		},
		{
			name:   "deterministic tar.gz archive",
			mode:   "targz-det",
			output: "dist/pkg.tar.gz",
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			repoRoot := t.TempDir()
			counter := filepath.Join(t.TempDir(), "counter.txt")
			t.Setenv("EUCLI_REPRO_TEST_HELPER", tc.mode)
			t.Setenv("EUCLI_REPRO_TEST_COUNTER", counter)
			t.Setenv("EUCLI_REPRO_TEST_OUT_VAR", tc.outDirEnv)

			args := []string{"--root", repoRoot, "--build-cmd", buildCmd, "--output", tc.output}
			if tc.outDirEnv != "" {
				args = append(args, "--out-dir-env", tc.outDirEnv)
			}

			var out, errBuf bytes.Buffer
			code := run(args, &out, &errBuf)
			if code != 0 {
				t.Fatalf("expected PASS (exit 0), got %d\nstdout=%s\nstderr=%s", code, out.String(), errBuf.String())
			}
			if !strings.Contains(out.String(), "PASS") {
				t.Fatalf("expected PASS in stdout, got: %q", out.String())
			}
		})
	}
}

func TestVerifyReproBuildGenericModeNegative(t *testing.T) {
	buildCmd := helperBuildCommand(t)

	cases := []struct {
		name           string
		mode           string
		output         string
		wantErrContain string
	}{
		{
			name:           "non-deterministic regular file",
			mode:           "regular-nondet",
			output:         "dist/app.bin",
			wantErrContain: "shaA=",
		},
		{
			name:           "zip entry content drift",
			mode:           "zip-nondet-content",
			output:         "dist/pkg.zip",
			wantErrContain: "sub/b.txt",
		},
		{
			name:           "zip entry metadata mtime drift",
			mode:           "zip-nondet-mtime",
			output:         "dist/pkg.zip",
			wantErrContain: "sub/b.txt",
		},
		{
			name:           "zip extra entry drift",
			mode:           "zip-nondet-extra-entry",
			output:         "dist/pkg.zip",
			wantErrContain: "extra.txt",
		},
		{
			name:           "zip entry order drift",
			mode:           "zip-nondet-order",
			output:         "dist/pkg.zip",
			wantErrContain: "order",
		},
		{
			name:           "tar.gz entry content drift",
			mode:           "targz-nondet-content",
			output:         "dist/pkg.tar.gz",
			wantErrContain: "sub/b.txt",
		},
		{
			name:           "tar.gz gzip header mtime drift",
			mode:           "targz-nondet-gzip-header",
			output:         "dist/pkg.tar.gz",
			wantErrContain: "gzip",
		},
		{
			name:           "missing output artifact",
			mode:           "missing-output",
			output:         "dist/missing.bin",
			wantErrContain: "dist/missing.bin",
		},
		{
			name:           "corrupt zip archive rejected even if byte-identical",
			mode:           "corrupt-zip",
			output:         "dist/broken.zip",
			wantErrContain: "dist/broken.zip",
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			repoRoot := t.TempDir()
			counter := filepath.Join(t.TempDir(), "counter.txt")
			t.Setenv("EUCLI_REPRO_TEST_HELPER", tc.mode)
			t.Setenv("EUCLI_REPRO_TEST_COUNTER", counter)
			t.Setenv("EUCLI_REPRO_TEST_OUT_VAR", "")

			args := []string{"--root", repoRoot, "--build-cmd", buildCmd, "--output", tc.output}
			var out, errBuf bytes.Buffer
			code := run(args, &out, &errBuf)
			if code == 0 {
				t.Fatalf("expected non-zero exit for %s, got 0\nstdout=%s", tc.name, out.String())
			}
			if !strings.Contains(strings.ToLower(errBuf.String()), strings.ToLower(tc.wantErrContain)) {
				t.Fatalf("expected stderr to contain %q, got:\n%s", tc.wantErrContain, errBuf.String())
			}
		})
	}
}

func TestVerifyReproBuildGenericModeUsageValidation(t *testing.T) {
	repoRoot := t.TempDir()
	cases := []struct {
		name string
		args []string
	}{
		{"build-cmd without output", []string{"--root", repoRoot, "--build-cmd", "echo ok"}},
		{"output without build-cmd", []string{"--root", repoRoot, "--output", "dist/a.bin"}},
		{"output escapes dir", []string{"--root", repoRoot, "--build-cmd", "echo ok", "--output", "../escape.bin"}},
		{"invalid out-dir-env", []string{"--root", repoRoot, "--build-cmd", "echo ok", "--output", "a.bin", "--out-dir-env", "123BAD"}},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			var out, errBuf bytes.Buffer
			code := run(tc.args, &out, &errBuf)
			if code != 2 {
				t.Fatalf("expected exit 2 for %s, got %d (stderr=%s)", tc.name, code, errBuf.String())
			}
		})
	}
}
