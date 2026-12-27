package main

import (
	"io"
	"os"

	"eucli-test-base-devtools/common/toolutil"
)

var spec = toolutil.PlaceholderSpec{
	Name:        "verify-service-auth",
	Title:       "服务启动与鉴权访问隔离",
	WhenNeeded:  "仅包含常驻服务端或本地 HTTP/IPC 接口的仓库需要",
	WhatToBuild: "按本仓技术栈就地补齐独立沙箱冷启动持久化、缺/错密钥拒接、探活不泄密与通道隔离实测（基于服务端模板的仓已内置完整实现）",
}

func main() {
	os.Exit(run(os.Args[1:], os.Stdout, os.Stderr))
}

func run(args []string, stdout, stderr io.Writer) int {
	return toolutil.RunPlaceholder(spec, args, stdout, stderr)
}
