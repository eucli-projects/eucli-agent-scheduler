package main

import (
	"io"
	"os"

	"eucli-test-base-devtools/common/toolutil"
)

var spec = toolutil.PlaceholderSpec{
	Name:        "verify-path-centralization",
	Title:       "路径与文件名函数化归口（去硬拼接）",
	WhenNeeded:  "存在配置、数据、缓存、日志或固定业务文件读写的仓库需要",
	WhatToBuild: "盘点本仓所有业务路径与文件名，统一收敛到路径入口函数派生；并落地静态门禁或单测，拦截业务代码多处手拼固定文件名或路径串（落位后删除本占位）",
	Checklist: []string{
		"盘点配置、数据、缓存、日志与导出等全部固定文件名及相对路径",
		"统一收口至单一路径构造模块，业务代码仅通过路径函数派生而不手拼字符串",
		"落地静态检查或单测，拦截路径模块之外再次散写物理文件名或目录串",
	},
}

func main() {
	os.Exit(run(os.Args[1:], os.Stdout, os.Stderr))
}

func run(args []string, stdout, stderr io.Writer) int {
	return toolutil.RunPlaceholder(spec, args, stdout, stderr)
}
