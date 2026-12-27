package main

import (
	"os"
	"path/filepath"
	"testing"
)

func TestCheckTemplateManifestValidCases(t *testing.T) {
	write := func(t *testing.T, root, rel, content string) {
		t.Helper()
		p := filepath.Join(root, filepath.FromSlash(rel))
		if err := os.MkdirAll(filepath.Dir(p), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(p, []byte(content), 0o644); err != nil {
			t.Fatal(err)
		}
	}

	t.Run("downstream repo with independent app version.json", func(t *testing.T) {
		root := t.TempDir()
		write(t, root, "eucli-templates.json", `{
  "schemaVersion": 1,
  "templates": {
    "eucli-repo-base": "0.1.0",
    "eucli-test-base": "0.2.3"
  }
}`)
		// Downstream product version is independent of upstream template versions.
		write(t, root, "version.json", `{"version":"2.4.1"}`)
		if findings := checkTemplateManifest(root); len(findings) != 0 {
			t.Fatalf("expected 0 findings for valid downstream repo, got: %+v", findings)
		}
	})

	t.Run("layer-1 template repo with self and empty templates", func(t *testing.T) {
		root := t.TempDir()
		write(t, root, "eucli-templates.json", `{
  "schemaVersion": 1,
  "self": {
    "name": "eucli-repo-base",
    "version": "0.1.0"
  },
  "templates": {}
}`)
		write(t, root, "CHANGELOG.md", "# Changelog\n\n## [0.1.0] - 2026-12-25\n\n- Initial release.\n")
		if findings := checkTemplateManifest(root); len(findings) != 0 {
			t.Fatalf("expected 0 findings for valid layer-1 template repo, got: %+v", findings)
		}
	})

	t.Run("layer-3 template repo with matching version.json and plain heading", func(t *testing.T) {
		root := t.TempDir()
		write(t, root, "eucli-templates.json", `{
  "schemaVersion": 1,
  "self": {
    "name": "eucli-cli-base",
    "version": "1.2.0"
  },
  "templates": {
    "eucli-repo-base": "0.1.0",
    "eucli-test-base": "0.1.0"
  }
}`)
		write(t, root, "version.json", `{"version":"1.2.0"}`)
		write(t, root, "CHANGELOG.md", "# Changelog\n\n## v1.2.0\n\n- Added feature.\n")
		if findings := checkTemplateManifest(root); len(findings) != 0 {
			t.Fatalf("expected 0 findings for valid layer-3 template repo, got: %+v", findings)
		}
	})
}

func TestCheckTemplateManifestRejectsInvalidCases(t *testing.T) {
	write := func(t *testing.T, root, rel, content string) {
		t.Helper()
		p := filepath.Join(root, filepath.FromSlash(rel))
		if err := os.MkdirAll(filepath.Dir(p), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(p, []byte(content), 0o644); err != nil {
			t.Fatal(err)
		}
	}

	cases := []struct {
		name  string
		setup func(t *testing.T, root string)
	}{
		{
			name:  "missing manifest",
			setup: func(t *testing.T, root string) {},
		},
		{
			name: "invalid json",
			setup: func(t *testing.T, root string) {
				write(t, root, "eucli-templates.json", `{bad`)
			},
		},
		{
			name: "unknown top-level key",
			setup: func(t *testing.T, root string) {
				write(t, root, "eucli-templates.json", `{"schemaVersion":1,"template":{"eucli-repo-base":"0.1.0"}}`)
			},
		},
		{
			name: "trailing garbage after json object",
			setup: func(t *testing.T, root string) {
				write(t, root, "eucli-templates.json", `{"schemaVersion":1,"templates":{"eucli-repo-base":"0.1.0"}} trailing`)
			},
		},
		{
			name: "wrong schemaVersion",
			setup: func(t *testing.T, root string) {
				write(t, root, "eucli-templates.json", `{"schemaVersion":2,"templates":{"eucli-repo-base":"0.1.0"}}`)
			},
		},
		{
			name: "downstream with empty templates",
			setup: func(t *testing.T, root string) {
				write(t, root, "eucli-templates.json", `{"schemaVersion":1,"templates":{}}`)
			},
		},
		{
			name: "invalid template name uppercase",
			setup: func(t *testing.T, root string) {
				write(t, root, "eucli-templates.json", `{"schemaVersion":1,"templates":{"Eucli_Base":"0.1.0"}}`)
			},
		},
		{
			name: "version with leading v prefix",
			setup: func(t *testing.T, root string) {
				write(t, root, "eucli-templates.json", `{"schemaVersion":1,"templates":{"eucli-repo-base":"v0.1.0"}}`)
			},
		},
		{
			name: "two-part version rejected",
			setup: func(t *testing.T, root string) {
				write(t, root, "eucli-templates.json", `{"schemaVersion":1,"templates":{"eucli-repo-base":"0.1"}}`)
			},
		},
		{
			name: "four-part dev version rejected",
			setup: func(t *testing.T, root string) {
				write(t, root, "eucli-templates.json", `{"schemaVersion":1,"templates":{"eucli-repo-base":"0.1.0.1"}}`)
			},
		},
		{
			name: "leading zero segment rejected",
			setup: func(t *testing.T, root string) {
				write(t, root, "eucli-templates.json", `{"schemaVersion":1,"templates":{"eucli-repo-base":"01.0.0"}}`)
			},
		},
		{
			name: "prerelease or range version rejected",
			setup: func(t *testing.T, root string) {
				write(t, root, "eucli-templates.json", `{"schemaVersion":1,"templates":{"eucli-repo-base":"0.1.0-alpha"}}`)
			},
		},
		{
			name: "self with invalid name",
			setup: func(t *testing.T, root string) {
				write(t, root, "eucli-templates.json", `{"schemaVersion":1,"self":{"name":"BadName","version":"0.1.0"},"templates":{}}`)
				write(t, root, "CHANGELOG.md", "## [0.1.0]\n")
			},
		},
		{
			name: "self with invalid version",
			setup: func(t *testing.T, root string) {
				write(t, root, "eucli-templates.json", `{"schemaVersion":1,"self":{"name":"eucli-repo-base","version":"latest"},"templates":{}}`)
				write(t, root, "CHANGELOG.md", "## [latest]\n")
			},
		},
		{
			name: "self referenced in templates",
			setup: func(t *testing.T, root string) {
				write(t, root, "eucli-templates.json", `{"schemaVersion":1,"self":{"name":"eucli-repo-base","version":"0.1.0"},"templates":{"eucli-repo-base":"0.1.0"}}`)
				write(t, root, "CHANGELOG.md", "## [0.1.0]\n")
			},
		},
		{
			name: "template repo missing CHANGELOG.md",
			setup: func(t *testing.T, root string) {
				write(t, root, "eucli-templates.json", `{"schemaVersion":1,"self":{"name":"eucli-repo-base","version":"0.1.0"},"templates":{}}`)
			},
		},
		{
			name: "template repo CHANGELOG missing matching version heading",
			setup: func(t *testing.T, root string) {
				write(t, root, "eucli-templates.json", `{"schemaVersion":1,"self":{"name":"eucli-repo-base","version":"0.2.0"},"templates":{}}`)
				write(t, root, "CHANGELOG.md", "# Changelog\n\n## [0.1.0] - 2026-12-25\n")
			},
		},
		{
			name: "template repo CHANGELOG substring version does not falsely satisfy",
			setup: func(t *testing.T, root string) {
				write(t, root, "eucli-templates.json", `{"schemaVersion":1,"self":{"name":"eucli-repo-base","version":"0.1.0"},"templates":{}}`)
				write(t, root, "CHANGELOG.md", "# Changelog\n\n## [10.1.0] - 2026-12-25\n\n## [0.1.0-beta] - 2026-12-25\n")
			},
		},
		{
			name: "template repo version.json mismatch with self.version",
			setup: func(t *testing.T, root string) {
				write(t, root, "eucli-templates.json", `{"schemaVersion":1,"self":{"name":"eucli-cli-base","version":"0.2.0"},"templates":{"eucli-repo-base":"0.1.0"}}`)
				write(t, root, "CHANGELOG.md", "# Changelog\n\n## [0.2.0]\n")
				write(t, root, "version.json", `{"version":"0.1.0"}`)
			},
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			root := t.TempDir()
			tc.setup(t, root)
			findings := checkTemplateManifest(root)
			if len(findings) == 0 {
				t.Fatalf("expected TPL-01 finding for %q, got none", tc.name)
			}
			for _, f := range findings {
				if f.RuleID != "TPL-01" {
					t.Fatalf("expected RuleID TPL-01, got %+v", f)
				}
				if f.File == "" || f.Message == "" || f.FixHint == "" {
					t.Fatalf("finding missing required fields: %+v", f)
				}
			}
		})
	}
}
