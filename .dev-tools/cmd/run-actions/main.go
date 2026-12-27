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
	fs.Usage = func() {
		_, _ = fmt.Fprintf(stdout, "用法: run-actions [--root <DIR>] [--manifest <FILE>] [--list] <action>...\n\n按 eucli-run.json 顺序执行动作并透传非零退出码（带循环调用栈保护）。\n")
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
		Stdout:       stdout,
		Stderr:       stderr,
	})
}
