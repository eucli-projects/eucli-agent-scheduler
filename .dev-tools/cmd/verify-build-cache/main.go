package main

import (
	"io"
	"os"

	"eucli-test-base-devtools/common/toolutil"
)

var spec = toolutil.PlaceholderSpec{
	Name:        "verify-build-cache",
	Title:       "云端构建缓存配置与同仓互通",
	WhenNeeded:  "存在云端重编译或依赖安装（尤其是同时具备日常 CI 与发版工作流）的仓库需要",
	WhatToBuild: "按本仓实际技术栈核对并固化各工作流的依赖/编译缓存策略，确保日常 CI 与发版流复用一致的缓存键与依赖路径，并避免跨分支污染",
	Checklist: []string{
		"核对缓存键勿混入 job 名，确保日常 CI 与发版工作流实际命中同一缓存",
		"多子模块或混合技术栈仓覆盖全部锁文件依赖路径，避免漏算依赖变动",
		"核对分支缓存隔离策略，防止未合入 PR 缓存污染主干构建",
		"避免构建或测试脚本在短路径下无条件将编译缓存分流至临时目录导致云端缓存脱靶",
		"云端工具链优先声明向上兼容版本范围以直接命中构建机预装版本，避免每次现场下载",
	},
}

func main() {
	os.Exit(run(os.Args[1:], os.Stdout, os.Stderr))
}

func run(args []string, stdout, stderr io.Writer) int {
	return toolutil.RunPlaceholder(spec, args, stdout, stderr)
}
