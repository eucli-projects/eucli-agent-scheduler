package main

import (
	"archive/tar"
	"archive/zip"
	"compress/gzip"
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"fmt"
	"io"
	"os"
	"path"
	"sort"
	"strings"
	"time"

	"eucli-test-base-devtools/common/toolutil"
)

type archiveEntry struct {
	Name        string
	Kind        string
	Mode        string
	ModTime     string
	MetaExtra   string
	Size        int64
	ContentHash string
}

type archiveSnapshot struct {
	Format       string
	HeaderDetail string
	Entries      []archiveEntry
}

type artifactComparison struct {
	SHA256A       string
	SHA256B       string
	SizeA         int64
	SizeB         int64
	ArchiveFormat string
	EntryCount    int
	ArchiveDiffs  []string
}

func (c artifactComparison) Matches() bool {
	return c.SHA256A == c.SHA256B && len(c.ArchiveDiffs) == 0
}

func detectArchiveFormat(filePath string) string {
	lower := strings.ToLower(filePath)
	switch {
	case strings.HasSuffix(lower, ".zip"):
		return "zip"
	case strings.HasSuffix(lower, ".tar.gz") || strings.HasSuffix(lower, ".tgz"):
		return "tar.gz"
	default:
		return ""
	}
}

func verifyRegularArtifact(artifactPath string) (os.FileInfo, error) {
	isLink, err := toolutil.IsReparseOrSymlink(artifactPath)
	if err != nil {
		if errors.Is(err, os.ErrNotExist) {
			return nil, fmt.Errorf("产物不存在: %q", artifactPath)
		}
		return nil, err
	}
	if isLink {
		return nil, fmt.Errorf("产物禁止为符号链接或重解析点: %q", artifactPath)
	}
	info, err := os.Stat(artifactPath)
	if err != nil {
		return nil, fmt.Errorf("读取产物状态失败 %q: %w", artifactPath, err)
	}
	if !info.Mode().IsRegular() {
		return nil, fmt.Errorf("产物须为常规文件（非目录或设备）: %q", artifactPath)
	}
	return info, nil
}

func compareArtifacts(pathA, pathB string) (artifactComparison, error) {
	infoA, err := verifyRegularArtifact(pathA)
	if err != nil {
		return artifactComparison{}, fmt.Errorf("首次构建产物无效: %w", err)
	}
	infoB, err := verifyRegularArtifact(pathB)
	if err != nil {
		return artifactComparison{}, fmt.Errorf("二次构建产物无效: %w", err)
	}

	shaA, err := toolutil.FileSHA256(pathA)
	if err != nil {
		return artifactComparison{}, fmt.Errorf("计算首次构建 SHA-256 失败: %w", err)
	}
	shaB, err := toolutil.FileSHA256(pathB)
	if err != nil {
		return artifactComparison{}, fmt.Errorf("计算二次构建 SHA-256 失败: %w", err)
	}

	res := artifactComparison{
		SHA256A:       shaA,
		SHA256B:       shaB,
		SizeA:         infoA.Size(),
		SizeB:         infoB.Size(),
		ArchiveFormat: detectArchiveFormat(pathA),
	}

	if res.ArchiveFormat == "" {
		return res, nil
	}

	snapA, err := inspectArchive(pathA, res.ArchiveFormat)
	if err != nil {
		return artifactComparison{}, fmt.Errorf("解析首次构建归档失败: %w", err)
	}
	res.EntryCount = len(snapA.Entries)

	if shaA == shaB {
		return res, nil
	}

	snapB, err := inspectArchive(pathB, res.ArchiveFormat)
	if err != nil {
		return artifactComparison{}, fmt.Errorf("解析二次构建归档失败: %w", err)
	}
	res.ArchiveDiffs = diffArchiveSnapshots(snapA, snapB)
	return res, nil
}

func inspectArchive(archivePath, format string) (archiveSnapshot, error) {
	switch format {
	case "zip":
		return inspectZipArchive(archivePath)
	case "tar.gz":
		return inspectTarGzArchive(archivePath)
	default:
		return archiveSnapshot{}, fmt.Errorf("不支持的归档格式: %s", format)
	}
}

func inspectZipArchive(archivePath string) (archiveSnapshot, error) {
	zr, err := zip.OpenReader(archivePath)
	if err != nil {
		return archiveSnapshot{}, err
	}
	defer func() { _ = zr.Close() }()

	snap := archiveSnapshot{
		Format:  "zip",
		Entries: make([]archiveEntry, 0, len(zr.File)),
	}
	for _, f := range zr.File {
		entry, err := hashZipFile(f)
		if err != nil {
			return archiveSnapshot{}, err
		}
		snap.Entries = append(snap.Entries, entry)
	}
	return snap, nil
}

func hashZipFile(f *zip.File) (archiveEntry, error) {
	rc, err := f.Open()
	if err != nil {
		return archiveEntry{}, fmt.Errorf("打开 zip 条目 %q 失败: %w", f.Name, err)
	}
	defer func() { _ = rc.Close() }()

	h := sha256.New()
	n, err := io.Copy(h, rc)
	if err != nil {
		return archiveEntry{}, fmt.Errorf("读取 zip 条目 %q 失败: %w", f.Name, err)
	}

	kind := "file"
	if f.FileInfo().IsDir() || strings.HasSuffix(f.Name, "/") {
		kind = "dir"
	}
	return archiveEntry{
		Name:        normalizeArchiveEntryName(f.Name),
		Kind:        kind,
		Mode:        f.Mode().String(),
		ModTime:     f.Modified.UTC().Format(time.RFC3339Nano),
		MetaExtra:   fmt.Sprintf("method=%d", f.Method),
		Size:        n,
		ContentHash: hex.EncodeToString(h.Sum(nil)),
	}, nil
}

func inspectTarGzArchive(archivePath string) (archiveSnapshot, error) {
	f, err := os.Open(archivePath)
	if err != nil {
		return archiveSnapshot{}, err
	}
	defer func() { _ = f.Close() }()

	gr, err := gzip.NewReader(f)
	if err != nil {
		return archiveSnapshot{}, fmt.Errorf("gzip 头解析失败: %w", err)
	}
	defer func() { _ = gr.Close() }()

	snap := archiveSnapshot{
		Format: "tar.gz",
		HeaderDetail: fmt.Sprintf(
			"modTime=%s os=%d name=%q comment=%q extra=%x",
			gr.ModTime.UTC().Format(time.RFC3339Nano),
			gr.OS,
			gr.Name,
			gr.Comment,
			gr.Extra,
		),
	}

	tr := tar.NewReader(gr)
	for {
		hdr, err := tr.Next()
		if errors.Is(err, io.EOF) {
			break
		}
		if err != nil {
			return archiveSnapshot{}, fmt.Errorf("tar 条目解析失败: %w", err)
		}
		h := sha256.New()
		n, err := io.Copy(h, tr)
		if err != nil {
			return archiveSnapshot{}, fmt.Errorf("读取 tar 条目 %q 失败: %w", hdr.Name, err)
		}
		snap.Entries = append(snap.Entries, archiveEntry{
			Name:    normalizeArchiveEntryName(hdr.Name),
			Kind:    fmt.Sprintf("type=%d", hdr.Typeflag),
			Mode:    fmt.Sprintf("%#o", hdr.Mode),
			ModTime: hdr.ModTime.UTC().Format(time.RFC3339Nano),
			MetaExtra: fmt.Sprintf(
				"uid=%d gid=%d uname=%q gname=%q link=%q",
				hdr.Uid, hdr.Gid, hdr.Uname, hdr.Gname, hdr.Linkname,
			),
			Size:        n,
			ContentHash: hex.EncodeToString(h.Sum(nil)),
		})
	}
	return snap, nil
}

func normalizeArchiveEntryName(raw string) string {
	slash := strings.ReplaceAll(raw, "\\", "/")
	trimmed := strings.TrimPrefix(slash, "./")
	clean := path.Clean(trimmed)
	if strings.HasSuffix(slash, "/") && !strings.HasSuffix(clean, "/") {
		return clean + "/"
	}
	return clean
}

func diffArchiveSnapshots(a, b archiveSnapshot) []string {
	var diffs []string
	if a.HeaderDetail != b.HeaderDetail {
		diffs = append(diffs, fmt.Sprintf("gzip header differs: build-a(%s) != build-b(%s)", a.HeaderDetail, b.HeaderDetail))
	}

	mapA := indexArchiveEntries(a.Entries)
	mapB := indexArchiveEntries(b.Entries)
	names := unionSortedKeys(mapA, mapB)

	for _, name := range names {
		ea, okA := mapA[name]
		eb, okB := mapB[name]
		if !okA {
			diffs = append(diffs, fmt.Sprintf("entry %q: only in build-b (size=%d sha256=%s)", name, eb.Size, eb.ContentHash))
			continue
		}
		if !okB {
			diffs = append(diffs, fmt.Sprintf("entry %q: only in build-a (size=%d sha256=%s)", name, ea.Size, ea.ContentHash))
			continue
		}
		if ea.ContentHash != eb.ContentHash || ea.Size != eb.Size {
			diffs = append(diffs, fmt.Sprintf(
				"entry %q: content differs (size %d vs %d, sha256 %s vs %s)",
				name, ea.Size, eb.Size, ea.ContentHash, eb.ContentHash,
			))
		}
		if metaDiff := diffEntryMetadata(ea, eb); metaDiff != "" {
			diffs = append(diffs, fmt.Sprintf("entry %q: metadata differs (%s)", name, metaDiff))
		}
	}

	if len(diffs) == 0 && len(a.Entries) == len(b.Entries) {
		for i := range a.Entries {
			if a.Entries[i].Name != b.Entries[i].Name {
				diffs = append(diffs, fmt.Sprintf(
					"entry order differs at index %d: build-a=%q != build-b=%q",
					i, a.Entries[i].Name, b.Entries[i].Name,
				))
				break
			}
		}
	}
	if len(diffs) == 0 {
		diffs = append(diffs, fmt.Sprintf("%s container bytes differ despite matching normalized entries (check archive compression/extra headers)", a.Format))
	}
	return diffs
}

func diffEntryMetadata(a, b archiveEntry) string {
	var parts []string
	if a.Kind != b.Kind {
		parts = append(parts, fmt.Sprintf("kind %s != %s", a.Kind, b.Kind))
	}
	if a.Mode != b.Mode {
		parts = append(parts, fmt.Sprintf("mode %s != %s", a.Mode, b.Mode))
	}
	if a.ModTime != b.ModTime {
		parts = append(parts, fmt.Sprintf("mtime %s != %s", a.ModTime, b.ModTime))
	}
	if a.MetaExtra != b.MetaExtra {
		parts = append(parts, fmt.Sprintf("attrs %s != %s", a.MetaExtra, b.MetaExtra))
	}
	return strings.Join(parts, "; ")
}

func indexArchiveEntries(entries []archiveEntry) map[string]archiveEntry {
	out := make(map[string]archiveEntry, len(entries))
	counts := make(map[string]int, len(entries))
	for _, e := range entries {
		counts[e.Name]++
		key := e.Name
		if counts[e.Name] > 1 {
			key = fmt.Sprintf("%s#%d", e.Name, counts[e.Name])
		}
		out[key] = e
	}
	return out
}

func unionSortedKeys(a, b map[string]archiveEntry) []string {
	seen := make(map[string]bool, len(a)+len(b))
	for k := range a {
		seen[k] = true
	}
	for k := range b {
		seen[k] = true
	}
	keys := make([]string, 0, len(seen))
	for k := range seen {
		keys = append(keys, k)
	}
	sort.Strings(keys)
	return keys
}
