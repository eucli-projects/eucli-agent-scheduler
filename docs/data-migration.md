> 归属：[仓库总入口](../README.md)

# 数据存储与版本化迁移规范

本文档说明 `eucli-agent-scheduler` 本体 SQLite 存储（`<data_dir>/scheduler.db`）的架构版本演进与旧版数据兼容边界。

---

## 一、核心原则

- **启动时显式版本检查**：通过 SQLite `PRAGMA user_version` 维护当前架构版本（当前为 `v2`）。
- **版本过高快速失败**：若磁盘数据库版本高于当前程序支持上限，启动直接报错拒绝，防止静默降级或破坏高版本数据。
- **先验证备份，再原子升级**：检测到旧版 `v1` 数据库（`user_version = 0` 且存在既有 `sessions` 表，或 `user_version = 1`）时，先通过 `VACUUM INTO` 生成完整单文件备份 `<db_path>.v1.bak.<timestamp>` 并校验完整性，随后在单一事务内原子升至 `v2`。
- **数据自治边界**：本体迁移仅负责调度器自身的会话、事件与附件索引表；外部插件私有运行态数据由各插件自行通过 `--data-migration` 演进，宿主严禁跨界改写插件内部数据。

---

## 二、版本演进记录

- **`v1 → v2`**：
  - 将既有 `sessions.agent` 与 `sessions.agent_session_id` 无损迁入 `plugin_id` 与 `external_session_id`；
  - 将历史 `model` / `effort` / `mode` 字段归并迁移至通用 `options_json` 透传对象，并新增 `resume_count` 计数；
  - 新增 `attachments` 元数据表配合 `<data_dir>/attachments/` 内容寻址多模态图片存储；
  - 既有事件日志保持向后可读（兼容解码旧版字段别名）。
