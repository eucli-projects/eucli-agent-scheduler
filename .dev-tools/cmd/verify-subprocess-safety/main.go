package main

import (
	"io"
	"os"

	"eucli-test-base-devtools/common/toolutil"
)

var spec = toolutil.PlaceholderSpec{
	Name:        "verify-subprocess-safety",
	Title:       "子进程限流与进程树安全终止",
	WhenNeeded:  "仅业务代码会派生外部子进程的仓库需要",
	WhatToBuild: "按本仓语言就地补齐子进程输出截断限流、高频事件防洪与超时取消后整棵进程树彻底清理实测",
}

func main() {
	os.Exit(run(os.Args[1:], os.Stdout, os.Stderr))
}

func run(args []string, stdout, stderr io.Writer) int {
	return toolutil.RunPlaceholder(spec, args, stdout, stderr)
}
