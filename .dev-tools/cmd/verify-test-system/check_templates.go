package main

import (
	"bytes"
	"encoding/json"
	"errors"
	"io"
	"os"
	"path/filepath"
	"regexp"
	"sort"
	"strings"

	"eucli-test-base-devtools/common/toolutil"
)

const (
	templateManifestFile      = "eucli-templates.json"
	supportedTemplateSchemaV1 = 1
)

var (
	templateNameRe   = regexp.MustCompile(`^[a-z0-9]+(-[a-z0-9]+)*$`)
	strictThreePartV = regexp.MustCompile(`^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$`)
)

type templateSelfIdentity struct {
	Name    string `json:"name"`
	Version string `json:"version"`
}

type templateManifest struct {
	SchemaVersion int                   `json:"schemaVersion"`
	Self          *templateSelfIdentity `json:"self,omitempty"`
	Templates     map[string]string     `json:"templates"`
}

func checkTemplateManifest(absRoot string) []toolutil.Finding {
	manifestPath := filepath.Join(absRoot, templateManifestFile)
	raw, err := os.ReadFile(manifestPath)
	if err != nil {
		return []toolutil.Finding{tpl01Finding(
			templateManifestFile,
			"仓库根缺少模板版本印记清单 eucli-templates.json",
			"创建 eucli-templates.json 并在 templates 中登记所对齐的上游模板名与三段式版本号",
		)}
	}

	manifest, parseErr := decodeStrictTemplateManifest(raw)
	if parseErr != nil {
		return []toolutil.Finding{tpl01Finding(
			templateManifestFile,
			"eucli-templates.json 解析失败: "+parseErr.Error(),
			"修正 JSON 语法并仅使用 schemaVersion、self（模板仓专用）、templates 三个合法顶层字段",
		)}
	}

	var findings []toolutil.Finding
	if manifest.SchemaVersion != supportedTemplateSchemaV1 {
		findings = append(findings, tpl01Finding(
			templateManifestFile,
			"eucli-templates.json 缺少合法的 schemaVersion（须为 1）",
			"在 eucli-templates.json 顶层声明 \"schemaVersion\": 1",
		))
	}

	findings = append(findings, validateTemplateEntries(manifest)...)
	if manifest.Self != nil {
		findings = append(findings, validateTemplateSelf(absRoot, manifest)...)
	}
	return findings
}

func decodeStrictTemplateManifest(raw []byte) (templateManifest, error) {
	var manifest templateManifest
	dec := json.NewDecoder(bytes.NewReader(raw))
	dec.DisallowUnknownFields()
	if err := dec.Decode(&manifest); err != nil {
		return templateManifest{}, err
	}
	if err := dec.Decode(&struct{}{}); !errors.Is(err, io.EOF) {
		return templateManifest{}, errors.New("JSON 末尾存在多余内容")
	}
	return manifest, nil
}

func validateTemplateEntries(manifest templateManifest) []toolutil.Finding {
	var findings []toolutil.Finding
	if manifest.Self == nil && len(manifest.Templates) == 0 {
		return []toolutil.Finding{tpl01Finding(
			templateManifestFile,
			"下游仓库的 templates 映射不能为空，须至少记录一项上游模板对齐版本",
			"在 templates 中登记所拉取的上游模板名及三段式版本号（如 \"eucli-repo-base\": \"0.1.0\"）",
		)}
	}

	names := make([]string, 0, len(manifest.Templates))
	for name := range manifest.Templates {
		names = append(names, name)
	}
	sort.Strings(names)

	for _, name := range names {
		ver := manifest.Templates[name]
		if !templateNameRe.MatchString(name) {
			findings = append(findings, tpl01Finding(
				templateManifestFile,
				"上游模板名格式非法（须为小写 kebab-case）: "+name,
				"将模板名规范为英文小写字母、数字与短横线（如 eucli-repo-base）",
			))
		}
		if !strictThreePartV.MatchString(ver) {
			findings = append(findings, tpl01Finding(
				templateManifestFile,
				"上游模板 "+name+" 版本号不符合严格三段式语义化版本: "+ver,
				"使用不带 v 前缀的严格三段式版本号（MAJOR.MINOR.PATCH，如 0.1.0）",
			))
		}
	}
	return findings
}

func validateTemplateSelf(absRoot string, manifest templateManifest) []toolutil.Finding {
	var findings []toolutil.Finding
	self := manifest.Self

	if !templateNameRe.MatchString(self.Name) {
		findings = append(findings, tpl01Finding(
			templateManifestFile,
			"模板仓 self.name 格式非法（须为小写 kebab-case）: "+self.Name,
			"将 self.name 规范为英文小写短横线仓库名",
		))
	}
	if !strictThreePartV.MatchString(self.Version) {
		findings = append(findings, tpl01Finding(
			templateManifestFile,
			"模板仓 self.version 不符合严格三段式语义化版本: "+self.Version,
			"使用不带 v 前缀的严格三段式版本号（MAJOR.MINOR.PATCH，如 0.1.0）",
		))
	}
	if self.Name != "" {
		if _, dup := manifest.Templates[self.Name]; dup {
			findings = append(findings, tpl01Finding(
				templateManifestFile,
				"模板仓 templates 中不得自引用自身模板名: "+self.Name,
				"从 templates 中移除自身条目，仅保留真正叠加的上游模板",
			))
		}
	}

	if strictThreePartV.MatchString(self.Version) {
		findings = append(findings, validateTemplateChangelog(absRoot, self.Version)...)
		findings = append(findings, validateTemplateVersionJSONSync(absRoot, self.Version)...)
	}
	return findings
}

func validateTemplateChangelog(absRoot, version string) []toolutil.Finding {
	raw, err := os.ReadFile(filepath.Join(absRoot, "CHANGELOG.md"))
	if err != nil {
		return []toolutil.Finding{tpl01Finding(
			"CHANGELOG.md",
			"模板仓声明了 self 版本但仓库根缺少 CHANGELOG.md",
			"创建 CHANGELOG.md 并记录 ## ["+version+"] 版本变更摘要",
		)}
	}
	if !changelogHasVersionHeading(string(raw), version) {
		return []toolutil.Finding{tpl01Finding(
			"CHANGELOG.md",
			"CHANGELOG.md 未包含当前模板版本标题: "+version,
			"在 CHANGELOG.md 中补充 ## ["+version+"] 标题及本版本面向下游的变更摘要",
		)}
	}
	return nil
}

func changelogHasVersionHeading(content, version string) bool {
	pat := regexp.MustCompile(`^##\s+\[?v?` + regexp.QuoteMeta(version) + `\]?(?:\s|$)`)
	for _, line := range strings.Split(strings.ReplaceAll(content, "\r\n", "\n"), "\n") {
		if pat.MatchString(strings.TrimSpace(line)) {
			return true
		}
	}
	return false
}

func validateTemplateVersionJSONSync(absRoot, selfVersion string) []toolutil.Finding {
	versionPath := filepath.Join(absRoot, "version.json")
	raw, err := os.ReadFile(versionPath)
	if err != nil {
		return nil
	}
	var parsed struct {
		Version string `json:"version"`
	}
	if uerr := json.Unmarshal(raw, &parsed); uerr != nil {
		return []toolutil.Finding{tpl01Finding(
			"version.json",
			"模板仓 version.json 解析失败: "+uerr.Error(),
			"修复 version.json 语法并保持与 eucli-templates.json 的 self.version 一致",
		)}
	}
	if parsed.Version != selfVersion {
		return []toolutil.Finding{tpl01Finding(
			"version.json",
			"模板仓 version.json 版本（"+parsed.Version+"）与 eucli-templates.json 的 self.version（"+selfVersion+"）不一致",
			"同步两处版本号为同一三段式语义化版本",
		)}
	}
	return nil
}

func tpl01Finding(file, msg, hint string) toolutil.Finding {
	return toolutil.Finding{
		RuleID:  "TPL-01",
		File:    file,
		Message: msg,
		FixHint: hint,
	}
}
