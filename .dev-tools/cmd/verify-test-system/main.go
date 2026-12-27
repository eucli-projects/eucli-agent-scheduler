package main

import (
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"io"
	"os"

	"eucli-test-base-devtools/common/toolutil"
)

func main() {
	os.Exit(run(os.Args[1:], os.Stdout, os.Stderr))
}

func run(args []string, stdout, stderr io.Writer) int {
	fs := flag.NewFlagSet("verify-test-system", flag.ContinueOnError)
	fs.SetOutput(stderr)
	root := fs.String("root", ".", "目标仓库根目录")
	asJSON := fs.Bool("json", false, "以结构化 JSON 输出检查结果")
	fs.Usage = func() {
		_, _ = fmt.Fprintf(stdout, "用法: verify-test-system [--root <DIR>] [--json]\n\n对仓库自身的测试与代码治理体系执行全量合规元自检。\n")
		fs.SetOutput(stdout)
		fs.PrintDefaults()
	}
	if err := fs.Parse(args); err != nil {
		if errors.Is(err, flag.ErrHelp) {
			return 0
		}
		return 2
	}

	absRoot, err := toolutil.CanonicalPath(*root)
	if err != nil {
		_, _ = fmt.Fprintf(stderr, "[verify-test-system] %v\n", err)
		return 2
	}

	findings := auditRepo(absRoot)
	toolutil.SortFindings(findings)

	if *asJSON {
		enc := json.NewEncoder(stdout)
		enc.SetIndent("", "  ")
		_ = enc.Encode(map[string]any{
			"passed":   len(findings) == 0,
			"count":    len(findings),
			"findings": findings,
		})
	} else if len(findings) == 0 {
		_, _ = fmt.Fprintf(stdout, "[verify-test-system] PASS (0 findings)\n")
	} else {
		for _, f := range findings {
			_, _ = fmt.Fprintf(stderr, "%s\n", f.String())
		}
		_, _ = fmt.Fprintf(stderr, "[verify-test-system] FAIL (%d findings)\n", len(findings))
	}

	if len(findings) > 0 {
		return 1
	}
	return 0
}

func auditRepo(absRoot string) []toolutil.Finding {
	var all []toolutil.Finding
	all = append(all, checkASTAndIsolation(absRoot)...)
	all = append(all, checkFileSizeLimits(absRoot)...)
	all = append(all, checkConfigsAndCI(absRoot)...)
	all = append(all, checkTemplateManifest(absRoot)...)
	all = append(all, checkAtomsAndNegativeProofs(absRoot)...)
	all = append(all, checkDocsAndHygiene(absRoot)...)
	return all
}
