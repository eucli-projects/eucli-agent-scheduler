> 归属：[仓库总入口](../README.md)

# launch：启动配置

让同一个服务端在一台机器上同时跑多份、互不干扰。

## 文件

- `launch.example.json`：示例，进 git。花括号里的是占位，开分支时由 eucli-cf 替换成这个分支的值。
- `launch.local.json`：真正生效的那份，不进 git。开分支时自动生成；手工使用时把示例复制过来，把占位换成实际的值。

## 配置项

| 项 | 作用 | 不写时 |
|---|---|---|
| `instance` | 实例名（`instance_suffix`），对外暴露在健康检查与服务画像中 | 无 |
| `dataDir` | 数据目录（绝对路径），存放 `scheduler.db`、`service-profile.json` 等 | 程序本体旁边的 `data` 目录（`package/` 形态取上一级的 `data`） |
| `port` | HTTP 服务监听端口（`1..=65535`） | `9380` |

三项都可省略；整个文件不存在时，服务按默认方式启动。

## 生效路径与优先级

- 程序启动时只读可执行文件旁边的 `launch.local.json`，与从哪个工作目录启动无关。
- 优先级：`EUCLI_AGENT_SCHEDULER_*` 环境变量 > 程序旁边的 `launch.local.json` > 默认值。
- 开发编译（debug）时构建脚本会把 `launch/launch.local.json` 同步到开发产物目录旁边；本地没有这份文件时，会清掉产物目录里残留的旧副本。
- 正式发版编译（release）绝不会复制或包含这份文件。

<!-- edm-dep: launch/launch.example.json @ a9dd9f2776a9 -->
