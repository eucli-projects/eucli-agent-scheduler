package main

import (
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"io"
	"os"
	"strings"

	"eucli-test-base-devtools/common/testdatagen"
)

type multiString []string

func (m *multiString) String() string { return strings.Join(*m, ",") }
func (m *multiString) Set(v string) error {
	for _, part := range strings.Split(v, ",") {
		if t := strings.TrimSpace(part); t != "" {
			*m = append(*m, t)
		}
	}
	return nil
}

func main() {
	os.Exit(run(os.Args[1:], os.Stdout, os.Stderr))
}

func run(args []string, stdout, stderr io.Writer) int {
	if len(args) == 0 || args[0] == "-h" || args[0] == "--help" || args[0] == "help" {
		printTopUsage(stdout)
		return 0
	}
	reg := testdatagen.NewReferenceRegistry()
	switch args[0] {
	case "list":
		return runList(reg, args[1:], stdout, stderr)
	case "generate":
		return runGenerate(reg, args[1:], stdout, stderr)
	case "clean":
		return runClean(args[1:], stdout, stderr)
	default:
		_, _ = fmt.Fprintf(stderr, "[eucli-testdata] 未知子命令 %q（可选: list | generate | clean）\n", args[0])
		return 2
	}
}

func printTopUsage(w io.Writer) {
	_, _ = fmt.Fprintln(w, "用法: eucli-testdata <list|generate|clean> [选项]")
	_, _ = fmt.Fprintln(w, "  list      列出已注册预设与主题原子")
	_, _ = fmt.Fprintln(w, "  generate  向显式外部目录 --out 生成/追加/重置确定性测试数据")
	_, _ = fmt.Fprintln(w, "  clean     按标记清单安全清理已生成的外部测试数据目录")
}

func runList(reg *testdatagen.Registry, args []string, stdout, stderr io.Writer) int {
	fs := flag.NewFlagSet("list", flag.ContinueOnError)
	fs.SetOutput(stderr)
	asJSON := fs.Bool("json", false, "以 JSON 输出清单")
	fs.Usage = func() {
		_, _ = fmt.Fprintln(stdout, "用法: eucli-testdata list [--json]")
		fs.SetOutput(stdout)
		fs.PrintDefaults()
	}
	if err := fs.Parse(args); err != nil {
		if errors.Is(err, flag.ErrHelp) {
			return 0
		}
		return 2
	}
	cat := reg.Catalog()
	if *asJSON {
		enc := json.NewEncoder(stdout)
		enc.SetIndent("", "  ")
		_ = enc.Encode(cat)
		return 0
	}
	_, _ = fmt.Fprintln(stdout, "Presets:")
	for _, p := range cat.Presets {
		_, _ = fmt.Fprintf(stdout, "  %-16s [%s] %s\n", p.Name, strings.Join(p.Topics, ","), p.Description)
	}
	_, _ = fmt.Fprintln(stdout, "Topics:")
	for _, t := range cat.Topics {
		_, _ = fmt.Fprintf(stdout, "  %-16s %s\n", t.Name, t.Description)
	}
	return 0
}

func runGenerate(reg *testdatagen.Registry, args []string, stdout, stderr io.Writer) int {
	fs := flag.NewFlagSet("generate", flag.ContinueOnError)
	fs.SetOutput(stderr)
	outDir := fs.String("out", "", "必填：外部输出目录路径")
	repoRoot := fs.String("repo-root", ".", "受保护源码仓库根目录")
	fs.Usage = func() {
		_, _ = fmt.Fprintln(stdout, "用法: eucli-testdata clean --out <DIR> [--repo-root <DIR>]")
		fs.SetOutput(stdout)
		fs.PrintDefaults()
	}
	preset := fs.String("preset", "", "场景预设名")
	var topics multiString
	fs.Var(&topics, "topic", "主题原子名（可重复或逗号分隔）")
	seed := fs.Int64("seed", testdatagen.DefaultSeed, "确定性随机种子")
	scale := fs.Int("scale", testdatagen.DefaultScale, "随机/压力主题规模")
	appendMode := fs.Bool("append", false, "在既有合法数据目录防重增量追加")
	resetMode := fs.Bool("reset", false, "清空既有合法数据目录并重建")
	customJSON := fs.String("custom-json", "", "自定义参数 JSON 对象")
	customFile := fs.String("custom-file", "", "自定义参数 JSON 文件路径")
	asJSON := fs.Bool("json", false, "以 JSON 输出结果")
	fs.Usage = func() {
		_, _ = fmt.Fprintln(stdout, "用法: eucli-testdata generate --out <DIR> [选项]")
		fs.SetOutput(stdout)
		fs.PrintDefaults()
	}

	if err := fs.Parse(args); err != nil {
		if errors.Is(err, flag.ErrHelp) {
			return 0
		}
		return 2
	}
	custom, err := loadCustomParams(*customJSON, *customFile)
	if err != nil {
		_, _ = fmt.Fprintf(stderr, "[eucli-testdata] %v\n", err)
		return 2
	}

	res, err := reg.Generate(testdatagen.GenerateOptions{
		OutDir:   *outDir,
		RepoRoot: *repoRoot,
		Preset:   *preset,
		Topics:   topics,
		Seed:     *seed,
		Scale:    *scale,
		Append:   *appendMode,
		Reset:    *resetMode,
		Custom:   custom,
	})
	if err != nil {
		_, _ = fmt.Fprintf(stderr, "[eucli-testdata] 生成失败: %v\n", err)
		return 1
	}
	if *asJSON {
		enc := json.NewEncoder(stdout)
		enc.SetIndent("", "  ")
		_ = enc.Encode(res)
		return 0
	}
	_, _ = fmt.Fprintf(stdout, "[eucli-testdata] OK mode=%s batch=%s topics=%s out=%s\n",
		res.Mode, res.BatchPrefix, strings.Join(res.Topics, ","), res.OutDir)
	return 0
}

func runClean(args []string, stdout, stderr io.Writer) int {
	fs := flag.NewFlagSet("clean", flag.ContinueOnError)
	fs.SetOutput(stderr)
	outDir := fs.String("out", "", "必填：待清理外部目录路径")
	repoRoot := fs.String("repo-root", ".", "受保护源码仓库根目录")
	fs.Usage = func() {
		_, _ = fmt.Fprintln(stdout, "用法: eucli-testdata clean --out <DIR> [--repo-root <DIR>]")
		fs.SetOutput(stdout)
		fs.PrintDefaults()
	}
	if err := fs.Parse(args); err != nil {
		if errors.Is(err, flag.ErrHelp) {
			return 0
		}
		return 2
	}
	if err := testdatagen.Clean(testdatagen.CleanOptions{OutDir: *outDir, RepoRoot: *repoRoot}); err != nil {
		_, _ = fmt.Fprintf(stderr, "[eucli-testdata] 清理失败: %v\n", err)
		return 1
	}
	_, _ = fmt.Fprintf(stdout, "[eucli-testdata] CLEANED %s\n", *outDir)
	return 0
}

func loadCustomParams(rawJSON, filePath string) (map[string]any, error) {
	if strings.TrimSpace(rawJSON) != "" && strings.TrimSpace(filePath) != "" {
		return nil, fmt.Errorf("--custom-json 与 --custom-file 不能同时指定")
	}
	var payload []byte
	switch {
	case strings.TrimSpace(rawJSON) != "":
		payload = []byte(rawJSON)
	case strings.TrimSpace(filePath) != "":
		b, err := os.ReadFile(filePath)
		if err != nil {
			return nil, fmt.Errorf("读取 --custom-file 失败: %w", err)
		}
		payload = b
	default:
		return nil, nil
	}
	var m map[string]any
	if err := json.Unmarshal(payload, &m); err != nil {
		return nil, fmt.Errorf("解析自定义 JSON 参数失败: %w", err)
	}
	return m, nil
}
