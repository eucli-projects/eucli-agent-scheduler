package main

import (
	"os"
	"path/filepath"
	"testing"
)

func TestCI01ConcurrencyGroupEventDistinction(t *testing.T) {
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

	t.Run("rejects shared push+PR concurrency group without event_name in ci.yml", func(t *testing.T) {
		root := seedValidMiniRepo(t)
		write(t, root, ".github/workflows/ci.yml", `name: CI
on:
  push:
    paths-ignore:
      - '**/*.md'
  pull_request:
    paths-ignore:
      - '**/*.md'
concurrency:
  group: ${{ github.workflow }}-${{ github.head_ref || github.ref_name }}
  cancel-in-progress: true
jobs:
  t:
    steps:
      - uses: actions/checkout@v4
        with:
          fetch-depth: 0
`)
		assertHitsRule(t, root, "CI-01")
	})

	t.Run("rejects shared push+PR concurrency group without event_name in doc-check.yml", func(t *testing.T) {
		root := seedValidMiniRepo(t)
		write(t, root, ".github/workflows/doc-check.yml", `name: Doc Check
on:
  push:
    branches: [main]
  pull_request:
    branches: [main]
concurrency:
  group: ${{ github.workflow }}-${{ github.ref_name }}
  cancel-in-progress: true
jobs:
  doc:
    uses: org/repo/.github/workflows/reusable-doc-check.yml@main
`)
		assertHitsRule(t, root, "CI-01")
	})

	t.Run("passes when group distinguishes github.event_name", func(t *testing.T) {
		root := seedValidMiniRepo(t)
		write(t, root, ".github/workflows/ci.yml", `name: CI
on:
  push:
    branches:
      - main
    paths-ignore:
      - '**/*.md'
  pull_request:
    branches:
      - main
    paths-ignore:
      - '**/*.md'
concurrency:
  group: ${{ github.workflow }}-${{ github.event_name }}-${{ github.head_ref || github.ref_name }}
  cancel-in-progress: true
jobs:
  t:
    steps:
      - uses: actions/checkout@v4
        with:
          fetch-depth: 0
`)
		write(t, root, ".github/workflows/doc-check.yml", `name: Doc Check
on:
  push:
    branches: [main]
  pull_request:
    branches: [main]
concurrency:
  group: ${{ github.workflow }}-${{ github.event_name }}-${{ github.head_ref || github.ref_name }}
  cancel-in-progress: true
jobs:
  doc:
    uses: org/repo/.github/workflows/reusable-doc-check.yml@main
`)
		if findings := auditRepo(root); len(findings) > 0 {
			t.Fatalf("expected 0 findings with github.event_name in concurrency.group, got: %+v", findings)
		}
	})

	t.Run("passes when cancel-in-progress is false", func(t *testing.T) {
		root := seedValidMiniRepo(t)
		write(t, root, ".github/workflows/doc-check.yml", `name: Doc Check
on:
  push:
    branches: [main]
  pull_request:
    branches: [main]
concurrency:
  group: ${{ github.workflow }}-${{ github.ref_name }}
  cancel-in-progress: false
jobs:
  doc:
    uses: org/repo/.github/workflows/reusable-doc-check.yml@main
`)
		if findings := auditRepo(root); len(findings) > 0 {
			t.Fatalf("expected 0 findings when cancel-in-progress is false, got: %+v", findings)
		}
	})

	t.Run("catches CI-01 across all valid YAML on trigger forms and inline comment tricks", func(t *testing.T) {
		badWorkflows := map[string]string{
			"flow-array-on": `name: Doc
on: [push, pull_request]
concurrency:
  group: ${{ github.workflow }}-${{ github.ref_name }}
  cancel-in-progress: true
jobs:
  doc:
    uses: org/repo/.github/workflows/reusable-doc-check.yml@main
`,
			"block-sequence-on": `name: Doc
on:
  - push
  - pull_request
concurrency:
  group: ${{ github.workflow }}-${{ github.ref_name }}
  cancel-in-progress: true
jobs:
  doc:
    uses: org/repo/.github/workflows/reusable-doc-check.yml@main
`,
			"zero-indent-block-sequence-on": `name: Doc
on:
- push
- pull_request
concurrency:
  group: ${{ github.workflow }}-${{ github.ref_name }}
  cancel-in-progress: true
jobs:
  doc:
    uses: org/repo/.github/workflows/reusable-doc-check.yml@main
`,
			"inline-map-events": `name: Doc
on:
  push: {}
  pull_request: { branches: [main] }
concurrency:
  group: ${{ github.workflow }}-${{ github.ref_name }}
  cancel-in-progress: true
jobs:
  doc:
    uses: org/repo/.github/workflows/reusable-doc-check.yml@main
`,
			"quoted-on-key": `name: Doc
'on':
  push:
  pull_request:
concurrency:
  group: "${{ github.workflow }}-${{ github.ref_name }}"
  cancel-in-progress: "true"
jobs:
  doc:
    uses: org/repo/.github/workflows/reusable-doc-check.yml@main
`,
			"inline-comment-event-name-trick": `name: Doc
on:
  push:
  pull_request:
concurrency:
  group: ${{ github.workflow }}-${{ github.ref_name }} # github.event_name
  cancel-in-progress: true
jobs:
  doc:
    uses: org/repo/.github/workflows/reusable-doc-check.yml@main
`,
		}
		for name, wf := range badWorkflows {
			t.Run(name, func(t *testing.T) {
				root := seedValidMiniRepo(t)
				write(t, root, ".github/workflows/doc-check.yml", wf)
				assertHitsRule(t, root, "CI-01")
			})
		}
	})

	t.Run("passes with missing concurrency single-event trigger or quoted group with event_name", func(t *testing.T) {
		goodWorkflows := map[string]string{
			"missing-concurrency": `name: Doc
on:
  push:
    branches: [main]
  pull_request:
    branches: [main]
jobs:
  doc:
    uses: org/repo/.github/workflows/reusable-doc-check.yml@main
`,
			"single-event-push-only": `name: Doc
on:
  push:
    branches: [main]
concurrency:
  group: ${{ github.workflow }}-${{ github.ref_name }}
  cancel-in-progress: true
jobs:
  doc:
    uses: org/repo/.github/workflows/reusable-doc-check.yml@main
`,
			"quoted-group-with-event-name": `name: Doc
"on":
  push:
    branches:
      - main
  pull_request:
    branches:
      - main
concurrency:
  group: "${{ github.workflow }}-${{ github.event_name }}-${{ github.head_ref || github.ref_name }}"
  cancel-in-progress: "true"
jobs:
  doc:
    uses: org/repo/.github/workflows/reusable-doc-check.yml@main
`,
		}
		for name, wf := range goodWorkflows {
			t.Run(name, func(t *testing.T) {
				root := seedValidMiniRepo(t)
				write(t, root, ".github/workflows/doc-check.yml", wf)
				if findings := auditRepo(root); len(findings) > 0 {
					t.Fatalf("expected 0 findings for %s, got: %+v", name, findings)
				}
			})
		}
	})
}

func TestWorkflowDuplicateBranchTriggerRule(t *testing.T) {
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

	badWorkflows := map[string]string{
		"feature-globs-block-list": `name: Doc Check
on:
  push:
    branches:
      - main
      - 'feat/**'
      - 'fix/**'
  pull_request:
    branches:
      - main
concurrency:
  group: ${{ github.workflow }}-${{ github.event_name }}-${{ github.head_ref || github.ref_name }}
  cancel-in-progress: true
jobs:
  doc:
    uses: org/repo/.github/workflows/reusable-doc-check.yml@main
`,
		"feature-globs-flow-array": `name: Doc Check
on:
  push:
    branches: [main, "chore/**"]
  pull_request:
    branches: [main]
concurrency:
  group: ${{ github.workflow }}-${{ github.event_name }}-${{ github.head_ref || github.ref_name }}
  cancel-in-progress: true
jobs:
  doc:
    uses: org/repo/.github/workflows/reusable-doc-check.yml@main
`,
		"unfiltered-push-with-pr": `name: Doc Check
on:
  push:
  pull_request:
    branches: [main]
concurrency:
  group: ${{ github.workflow }}-${{ github.event_name }}-${{ github.head_ref || github.ref_name }}
  cancel-in-progress: true
jobs:
  doc:
    uses: org/repo/.github/workflows/reusable-doc-check.yml@main
`,
		"flow-on-array-push-and-pr": `name: Doc Check
on: [push, pull_request]
concurrency:
  group: ${{ github.workflow }}-${{ github.event_name }}-${{ github.head_ref || github.ref_name }}
  cancel-in-progress: true
jobs:
  doc:
    uses: org/repo/.github/workflows/reusable-doc-check.yml@main
`,
		"push-inline-empty-map-with-pr": `name: Doc Check
on:
  push: {}
  pull_request:
    branches: [main]
concurrency:
  group: ${{ github.workflow }}-${{ github.event_name }}-${{ github.head_ref || github.ref_name }}
  cancel-in-progress: true
jobs:
  doc:
    uses: org/repo/.github/workflows/reusable-doc-check.yml@main
`,
		"push-only-paths-ignore-no-branches": `name: CI
on:
  push:
    paths-ignore:
      - '**/*.md'
  pull_request:
    branches:
      - main
    paths-ignore:
      - '**/*.md'
concurrency:
  group: ${{ github.workflow }}-${{ github.event_name }}-${{ github.head_ref || github.ref_name }}
  cancel-in-progress: true
jobs:
  t:
    steps:
      - uses: actions/checkout@v4
        with:
          fetch-depth: 0
`,
	}

	for name, wf := range badWorkflows {
		t.Run("rejects/"+name, func(t *testing.T) {
			root := seedValidMiniRepo(t)
			target := ".github/workflows/doc-check.yml"
			if name == "push-only-paths-ignore-no-branches" {
				target = ".github/workflows/ci.yml"
			}
			write(t, root, target, wf)
			assertHitsRule(t, root, "CI-02")
		})
	}

	goodWorkflows := map[string]string{
		"main-only-block-list": `name: Doc Check
on:
  workflow_dispatch:
  push:
    branches:
      - main
  pull_request:
    branches:
      - main
concurrency:
  group: ${{ github.workflow }}-${{ github.event_name }}-${{ github.head_ref || github.ref_name }}
  cancel-in-progress: true
jobs:
  doc:
    uses: org/repo/.github/workflows/reusable-doc-check.yml@main
`,
		"master-and-main-flow-array": `name: Doc Check
on:
  push:
    branches: [master, main]
  pull_request:
    branches: [master, main]
concurrency:
  group: ${{ github.workflow }}-${{ github.event_name }}-${{ github.head_ref || github.ref_name }}
  cancel-in-progress: true
jobs:
  doc:
    uses: org/repo/.github/workflows/reusable-doc-check.yml@main
`,
		"push-tags-only-with-pr": `name: Doc Check
on:
  push:
    tags:
      - 'v*'
  pull_request:
    branches:
      - main
concurrency:
  group: ${{ github.workflow }}-${{ github.event_name }}-${{ github.head_ref || github.ref_name }}
  cancel-in-progress: true
jobs:
  doc:
    uses: org/repo/.github/workflows/reusable-doc-check.yml@main
`,
		"pr-only-no-push": `name: Doc Check
on:
  pull_request:
    branches:
      - main
concurrency:
  group: ${{ github.workflow }}-${{ github.event_name }}-${{ github.head_ref || github.ref_name }}
  cancel-in-progress: true
jobs:
  doc:
    uses: org/repo/.github/workflows/reusable-doc-check.yml@main
`,
	}

	for name, wf := range goodWorkflows {
		t.Run("passes/"+name, func(t *testing.T) {
			root := seedValidMiniRepo(t)
			write(t, root, ".github/workflows/doc-check.yml", wf)
			if findings := auditRepo(root); len(findings) > 0 {
				t.Fatalf("expected 0 findings for %s, got: %+v", name, findings)
			}
		})
	}
}
