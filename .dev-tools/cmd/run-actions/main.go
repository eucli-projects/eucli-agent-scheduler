package main

import (
	"context"
	"errors"
	"flag"
	"fmt"
	"io"
	"os"
	"os/signal"
	"syscall"

	"eucli-test-base-devtools/common/actionrunner"
)

func main() {
	os.Exit(run(os.Args[1:], os.Stdout, os.Stderr))
}

func run(args []string, stdout, stderr io.Writer) int {
	fs := flag.NewFlagSet("run-actions", flag.ContinueOnError)
	fs.SetOutput(stderr)
	root := fs.String("root", ".", "仓库根目录路径")
	manifest := fs.String("manifest", "", "自定义动作清单路径（默认 <root>/eucli-run.json）")
	listOnly := fs.Bool("list", false, "列出全部可用动作名")
	parallel := fs.Bool("parallel", false, "开启有界并发执行（各动作独立缓冲输出，任一失败立即终止其余子进程树）")
	maxJobs := fs.Int("max-jobs", 0, "与 --parallel 搭配使用的最大并发数（0 表示自动按 CPU 核心数与默认上限 4 取较小值）")
	fs.Usage = func() {
		_, _ = fmt.Fprintf(stdout, "用法: run-actions [--root <DIR>] [--manifest <FILE>] [--list] [--parallel] [--max-jobs <N>] <action>...\n\n按 eucli-run.json 顺序或有界并行执行动作，并透传首个非零退出码（带循环调用栈与整树取消保护）。\n")
		fs.SetOutput(stdout)
		fs.PrintDefaults()
	}

	if err := fs.Parse(args); err != nil {
		if errors.Is(err, flag.ErrHelp) {
			return 0
		}
		return actionrunner.ExitUsage
	}

	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stop()
	return actionrunner.Run(ctx, actionrunner.RunOptions{
		RootDir:      *root,
		ManifestPath: *manifest,
		ActionNames:  fs.Args(),
		ListOnly:     *listOnly,
		Parallel:     *parallel,
		MaxJobs:      *maxJobs,
		Stdout:       stdout,
		Stderr:       stderr,
	})
}
