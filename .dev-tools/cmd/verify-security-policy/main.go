package main

import (
	"io"
	"os"

	"eucli-test-base-devtools/common/toolutil"
)

var spec = toolutil.PlaceholderSpec{
	Name:        "verify-security-policy",
	Title:       "安全策略判定验证",
	WhenNeeded:  "仅包含命令安全分析、路径穿越守卫、输入清洗或权限过滤引擎的仓库需要",
	WhatToBuild: "按本仓判定器就地补齐高危绕过必拦、高频正常样本防误杀与解析失败默认保守拒绝测试",
}

func main() {
	os.Exit(run(os.Args[1:], os.Stdout, os.Stderr))
}

func run(args []string, stdout, stderr io.Writer) int {
	return toolutil.RunPlaceholder(spec, args, stdout, stderr)
}
