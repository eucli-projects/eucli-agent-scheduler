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

	"eucli-test-base-devtools/common/ciroute"
)

func main() {
	os.Exit(run(os.Args[1:], os.Stdout, os.Stderr))
}

func run(args []string, stdout, stderr io.Writer) int {
	fs := flag.NewFlagSet("ci-route", flag.ContinueOnError)
	fs.SetOutput(stderr)
	root := fs.String("root", ".", "仓库根目录路径")
	action := fs.String("action", "verify-all", "当前逻辑动作名")
	localAction := fs.String("local-action", "", "离线本地兜底动作名（默认 <action>-local）")
	workflow := fs.String("workflow", "ci.yml", "目标 GitHub Actions 工作流文件名")
	interval := fs.Int("interval", 30, "轮询间隔秒数（最小 10 秒）")
	rerun := fs.Bool("rerun", false, "忽略同提交历史结果并强制触发新运行")
	fs.Usage = func() {
		_, _ = fmt.Fprintf(stdout, "用法: ci-route [选项]\n\n将重型验证默认路由到云端 GitHub Actions CI（未推送或离线时阻断并提示 *-local 兜底）。\n")
		fs.SetOutput(stdout)
		fs.PrintDefaults()
	}

	if err := fs.Parse(args); err != nil {
		if errors.Is(err, flag.ErrHelp) {
			return 0
		}
		return ciroute.ExitBlocked
	}

	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stop()
	router := ciroute.NewRouter(*root, stdout, stderr)
	return router.Run(ctx, ciroute.Options{
		Action:      *action,
		LocalAction: *localAction,
		Workflow:    *workflow,
		IntervalSec: *interval,
		ForceRerun:  *rerun,
	})
}
