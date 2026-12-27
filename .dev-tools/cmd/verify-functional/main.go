package main

import (
	"io"
	"os"

	"eucli-test-base-devtools/common/toolutil"
)

var spec = toolutil.PlaceholderSpec{
	Name:        "verify-functional",
	Title:       "功能正确性验证",
	WhenNeeded:  "几乎所有含业务逻辑或对外契约的仓库均需落地",
	WhatToBuild: "按本仓语言在此就地补齐核心契约断言、异常分支、历史回归、局部故障不连带抹除健康状态及必要属性/模糊测试",
}

func main() {
	os.Exit(run(os.Args[1:], os.Stdout, os.Stderr))
}

func run(args []string, stdout, stderr io.Writer) int {
	return toolutil.RunPlaceholder(spec, args, stdout, stderr)
}
