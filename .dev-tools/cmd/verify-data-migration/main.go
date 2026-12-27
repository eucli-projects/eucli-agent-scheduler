package main

import (
	"io"
	"os"

	"eucli-test-base-devtools/common/toolutil"
)

var spec = toolutil.PlaceholderSpec{
	Name:        "verify-data-migration",
	Title:       "数据迁移与故障恢复安全",
	WhenNeeded:  "存在本地持久化结构演进、跨版本升级或旧版数据兼容需求的仓库需要",
	WhatToBuild: "按本仓存储格式就地补齐多步跨版升级、缺步中断不留脏状态、备份回滚、坏备份显式报错与局部损坏不引发全量清空实测",
}

func main() {
	os.Exit(run(os.Args[1:], os.Stdout, os.Stderr))
}

func run(args []string, stdout, stderr io.Writer) int {
	return toolutil.RunPlaceholder(spec, args, stdout, stderr)
}
