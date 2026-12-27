> 归属：[仓库总入口](../README.md)

# 插件商店、离线导入与原子激活流水线

本文档规定 `eucli-agent-scheduler` 的插件获取渠道（离线 ZIP 导入与静态商店索引安装/更新）、安全校验红线与原子激活/回滚流程。

---

## 一、静态商店索引范式

在线安装与更新遵循中心纯索引仓与各源码仓自发布分离原则：

1. **O(1) 一次直读静态 JSON 索引**：服务端默认内置官方静态插件目录地址（`https://raw.githubusercontent.com/eucli-projects/eucli-agent-scheduler-plugins/main/registry/index.json`），直读单份静态目录 JSON（`schemaVersion = 1`），绝不扫描远端 Release 列表 API；可通过 `EUCLI_AGENT_SCHEDULER_STORE_INDEX_URL` 覆盖为自定义索引，或设为 `none` / `off` / `disabled` 显式关闭在线商店。
2. **SemVer 版本裁决、上游声明透传与 UTC 时间**：版本比较严格遵循 SemVer，时间戳采用 RFC 3339 UTC；自动筛选满足 `protocolVersion == 1`、当前 `schedulerCompatibility` 及目标平台二进制（或 `any/any`）的最高兼容版本，并原生透传插件声明的可选 `upstreamCompatibility` 上游适配区间元数据。
3. **跨仓白名单与 SHA-256 强校验**：下载地址域名须命中 `EUCLI_AGENT_SCHEDULER_STORE_ALLOWED_HOSTS` 白名单（远端强制 HTTPS）；流式落盘期间严格执行字节上限与逐字节 SHA-256 核验，不符即丢弃报错。
4. **失败如实暴露**：索引不可达或损坏时保留内存/磁盘旧快照并显式报错，绝不静默伪装“已是最新”。

---

## 二、统一原子激活流水线

离线 ZIP 导入（`POST /v1/plugins/import`）与在线安装/更新（`POST /v1/plugins/{id}/install|update`）汇入同一条受每插件互斥锁保护的流水线：

```text
downloading / preparing（ZIP 安全解压与清单校验）
  → draining（排空并停止旧版常驻进程）
  → probing（在隔离临时目录执行 hello/ready/stop 探活）
  → migrating（执行 --data-migration 校验数据兼容）
  → switching（写临时文件 + fsync + 原子重命名 current.json）
  → refreshing（刷新宿主注册表，失败则自动回滚至上一版 current.json）
```

- **可取消边界**：进入 `switching` 阶段之前，可通过 `POST /v1/plugins/{id}/cancel` 取消在途操作并清理暂存目录；进入 `switching` 后不可中途取消，确保状态原子收敛。
- **防 ZIP 穿越与配额保护**：解压阶段拒绝符号链接、绝对路径与 `..` 目录穿越，并限制归档解压体积与文件数上限。
- **崩溃自愈对账**：服务端每次启动自动清理上次异常中断遗留的 `.staging/` 暂存目录，绝不破坏已激活的 `current.json` 与用户既有 `state.json` 启停/配置记录。
