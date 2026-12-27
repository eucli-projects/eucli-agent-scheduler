package main

import (
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"strings"

	"eucli-test-base-devtools/common/toolutil"
)

// VersionSource records a single project version declared by a present manifest.
type VersionSource struct {
	File    string `json:"file"`
	Field   string `json:"field"`
	Version string `json:"version"`
}

type manifestKind int

const (
	kindJSONVersion manifestKind = iota
	kindTemplateSelfVersion
	kindTOMLSectionVersion
)

type manifestSpec struct {
	relPath string
	kind    manifestKind
	section string
	field   string
}

var trackedManifests = []manifestSpec{
	{relPath: "eucli-templates.json", kind: kindTemplateSelfVersion, field: "self.version"},
	{relPath: "version.json", kind: kindJSONVersion, field: "version"},
	{relPath: "release.json", kind: kindJSONVersion, field: "version"},
	{relPath: "package.json", kind: kindJSONVersion, field: "version"},
	{relPath: "src-tauri/tauri.conf.json", kind: kindJSONVersion, field: "version"},
	{relPath: "src-tauri/tauri.conf.dev.json", kind: kindJSONVersion, field: "version"},
	{relPath: "src-tauri/Cargo.toml", kind: kindTOMLSectionVersion, section: "package", field: "[package].version"},
	{relPath: "Cargo.toml", kind: kindTOMLSectionVersion, section: "package", field: "[package].version"},
	{relPath: "pyproject.toml", kind: kindTOMLSectionVersion, section: "project", field: "[project].version"},
}

func auditRepoSSOT(absRoot string) ([]VersionSource, []toolutil.Finding) {
	var sources []VersionSource
	var findings []toolutil.Finding

	for _, spec := range trackedManifests {
		src, found, finding := inspectManifest(absRoot, spec)
		if finding != nil {
			findings = append(findings, *finding)
			continue
		}
		if found {
			sources = append(sources, src)
		}
	}

	if len(findings) == 0 && len(sources) >= 2 {
		findings = append(findings, checkVersionConsistency(sources)...)
	}
	return sources, findings
}

func inspectManifest(absRoot string, spec manifestSpec) (VersionSource, bool, *toolutil.Finding) {
	fullPath := filepath.Join(absRoot, filepath.FromSlash(spec.relPath))
	raw, err := os.ReadFile(fullPath)
	if err != nil {
		if errors.Is(err, os.ErrNotExist) {
			return VersionSource{}, false, nil
		}
		f := ssotParseFinding(spec.relPath, "读取清单失败: "+err.Error())
		return VersionSource{}, false, &f
	}

	trimmedRaw := bytes.TrimPrefix(raw, []byte{0xEF, 0xBB, 0xBF})
	var (
		ver   string
		found bool
	)
	switch spec.kind {
	case kindTemplateSelfVersion:
		ver, found, err = extractTemplateSelfVersion(trimmedRaw)
	case kindJSONVersion:
		ver, found, err = extractTopLevelJSONVersion(trimmedRaw)
	case kindTOMLSectionVersion:
		ver, found, err = extractTOMLSectionVersion(spec.section, "version", string(trimmedRaw))
	default:
		err = fmt.Errorf("不支持的清单类型: %d", spec.kind)
	}
	if err != nil {
		f := ssotParseFinding(spec.relPath, "解析清单失败: "+err.Error())
		return VersionSource{}, false, &f
	}
	if !found {
		return VersionSource{}, false, nil
	}
	return VersionSource{
		File:    spec.relPath,
		Field:   spec.field,
		Version: ver,
	}, true, nil
}

func decodeStrictJSONObject(raw []byte) (map[string]json.RawMessage, error) {
	var obj map[string]json.RawMessage
	dec := json.NewDecoder(bytes.NewReader(raw))
	if err := dec.Decode(&obj); err != nil {
		return nil, err
	}
	if obj == nil {
		return nil, errors.New("顶层必须是 JSON 对象")
	}
	if err := dec.Decode(&struct{}{}); !errors.Is(err, io.EOF) {
		return nil, errors.New("JSON 末尾存在多余内容")
	}
	return obj, nil
}

func extractJSONStringField(obj map[string]json.RawMessage, key string) (string, bool, error) {
	rawVal, ok := obj[key]
	if !ok {
		return "", false, nil
	}
	if bytes.Equal(bytes.TrimSpace(rawVal), []byte("null")) {
		return "", false, nil
	}
	var s string
	if err := json.Unmarshal(rawVal, &s); err != nil {
		return "", false, fmt.Errorf("字段 %q 须为字符串: %w", key, err)
	}
	s = strings.TrimSpace(s)
	if s == "" {
		return "", false, nil
	}
	return s, true, nil
}

func extractTopLevelJSONVersion(raw []byte) (string, bool, error) {
	obj, err := decodeStrictJSONObject(raw)
	if err != nil {
		return "", false, err
	}
	return extractJSONStringField(obj, "version")
}

func extractTemplateSelfVersion(raw []byte) (string, bool, error) {
	obj, err := decodeStrictJSONObject(raw)
	if err != nil {
		return "", false, err
	}
	rawSelf, ok := obj["self"]
	if !ok || bytes.Equal(bytes.TrimSpace(rawSelf), []byte("null")) {
		return "", false, nil
	}
	selfObj, err := decodeStrictJSONObject(rawSelf)
	if err != nil {
		return "", false, fmt.Errorf("字段 \"self\" 须为对象: %w", err)
	}
	return extractJSONStringField(selfObj, "version")
}

func checkVersionConsistency(sources []VersionSource) []toolutil.Finding {
	distinct := make(map[string][]VersionSource)
	var order []string
	for _, src := range sources {
		if _, exists := distinct[src.Version]; !exists {
			order = append(order, src.Version)
		}
		distinct[src.Version] = append(distinct[src.Version], src)
	}
	if len(order) <= 1 {
		return nil
	}

	details := make([]string, 0, len(sources))
	for _, src := range sources {
		details = append(details, fmt.Sprintf("%s (%s=%s)", src.File, src.Field, src.Version))
	}
	summary := "跨清单版本号不一致: " + strings.Join(details, " | ")

	var findings []toolutil.Finding
	baseVersion := sources[0].Version
	for _, src := range sources[1:] {
		if src.Version == baseVersion {
			continue
		}
		findings = append(findings, toolutil.Finding{
			RuleID:  "SSOT-02",
			File:    src.File,
			Message: fmt.Sprintf("%s=%s 与 %s (%s=%s) 不一致；%s", src.Field, src.Version, sources[0].File, sources[0].Field, baseVersion, summary),
			FixHint: "以唯一版本权威源统一同步所有受管清单的版本号，禁止各清单手工分头改版",
		})
	}
	return findings
}

func ssotParseFinding(file, msg string) toolutil.Finding {
	return toolutil.Finding{
		RuleID:  "SSOT-01",
		File:    file,
		Message: msg,
		FixHint: "修复该清单文件语法或字段类型后再运行 verify-ssot",
	}
}
