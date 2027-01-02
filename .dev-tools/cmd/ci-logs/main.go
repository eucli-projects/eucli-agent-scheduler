package main

import (
	"context"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"io"
	"os"
	"os/signal"
	"strings"
	"syscall"

	"eucli-test-base-devtools/common/cilogs"
)

func main() {
	os.Exit(run(os.Args[1:], os.Stdout, os.Stderr))
}

func run(args []string, stdout, stderr io.Writer) int {
	if stdout == nil {
		stdout = io.Discard
	}
	if stderr == nil {
		stderr = io.Discard
	}

	fs := flag.NewFlagSet("ci-logs", flag.ContinueOnError)
	fs.SetOutput(stderr)
	root := fs.String("root", ".", "仓库根目录路径")
	limit := fs.Int("limit", cilogs.DefaultMaxRuns, "滚动保留最近运行次数上限（默认 100）")
	workflow := fs.String("workflow", "", "仅拉取指定工作流名/文件名（留空则拉取 CI 与发版全部工作流）")
	outDir := fs.String("out", "", "自定义归档目录（留空则自动识别单仓主根 .ci-logs 或 dev-space/runtime/ci-logs）")
	runID := fs.Int64("run-id", 0, "仅归档指定的单次云端运行编号")
	force := fs.Bool("force", false, "忽略本地缓存强制重拉选定场次")
	asJSON := fs.Bool("json", false, "以结构化 JSON 输出同步汇总")
	fs.Usage = func() {}

	if err := fs.Parse(args); err != nil {
		if errors.Is(err, flag.ErrHelp) {
			_, _ = fmt.Fprintf(stdout, "用法: ci-logs [选项]\n\n增量拉取云端测试与发版运行日志至本地滚动档案（默认保留最近 100 次，自动写入局部 .gitignore 防入库）。\n")
			fs.SetOutput(stdout)
			fs.PrintDefaults()
			return 0
		}
		return 2
	}
	if fs.NArg() > 0 {
		_, _ = fmt.Fprintf(stderr, "[ci-logs] 不支持额外位置参数: %s\n", strings.Join(fs.Args(), " "))
		return 2
	}
	if *limit <= 0 {
		_, _ = fmt.Fprintf(stderr, "[ci-logs] --limit 必须大于 0（当前: %d）\n", *limit)
		return 2
	}
	if *runID < 0 {
		_, _ = fmt.Fprintf(stderr, "[ci-logs] --run-id 不能为负数（当前: %d）\n", *runID)
		return 2
	}

	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stop()

	syncer := cilogs.NewSyncer(*root)
	var (
		res cilogs.SyncResult
		err error
	)
	if *runID > 0 {
		res, err = syncer.ArchiveRun(ctx, *runID, *limit, *outDir)
	} else {
		res, err = syncer.Sync(ctx, cilogs.SyncOptions{
			MaxRuns:  *limit,
			Workflow: *workflow,
			OutDir:   *outDir,
			Force:    *force,
		})
	}
	if err != nil {
		_, _ = fmt.Fprintf(stderr, "[ci-logs] 同步失败: %v\n", err)
		return 1
	}

	if *asJSON {
		enc := json.NewEncoder(stdout)
		enc.SetIndent("", "  ")
		enc.SetEscapeHTML(false)
		if err := enc.Encode(res); err != nil {
			_, _ = fmt.Fprintf(stderr, "[ci-logs] 编码 JSON 失败: %v\n", err)
			return 1
		}
		return 0
	}

	_, _ = fmt.Fprintf(stdout, "[ci-logs] OK dir=%s fetched=%d skipped=%d pruned=%d retained=%d/%d (success=%d failure=%d cancelled=%d)\n",
		res.ArchiveDir, res.FetchedCount, res.SkippedCount, res.PrunedCount,
		res.TotalRetained, res.MaxRuns,
		res.Stats.SuccessCount, res.Stats.FailureCount, res.Stats.CancelledCount)
	return 0
}
