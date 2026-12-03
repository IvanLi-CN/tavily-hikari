# 核心 / 控制面合同索引

本目录是 `core-control-plane-split` 的可执行合同集合。合同变更与实现同步，不允许只改代码。

| 文件                                         | 范围                                             | 版本 | 状态               |
| -------------------------------------------- | ------------------------------------------------ | ---- | ------------------ |
| [`external-api-v1.md`](./external-api-v1.md) | 浏览器、SDK、MCP 客户端和运维脚本可见的 HTTP/SSE | v1   | 设计已锁定，未实现 |
| [`exchange-v1.md`](./exchange-v1.md)         | core ↔ control 内部 HTTP/JSON 协议               | v1   | 设计已锁定，未实现 |
| [`core-state.md`](./core-state.md)           | core 本地状态布局、磁盘格式、恢复与生命周期      | v1   | 设计已锁定，未实现 |
| [`quality-gates.md`](./quality-gates.md)     | 合同优先流程、门禁、测试矩阵、DoD                | -    | 生效               |

## 规范优先级

1. [`../SPEC.md`](../SPEC.md) 的需求和验收。
2. 本目录的合同文档。
3. 实现代码和生成物。

三者冲突时停止合并，先修合同或 Spec。

## 变更流程

- **新增字段/端点/事件**：允许，但必须更新合同和 fixtures；客户端忽略未知字段/事件。
- **删除、重命名、改类型、改状态码语义、改 cursor 格式、改 SSE 事件名**：破坏性变更；必须新版本路径/端点并保留旧版本迁移期。
- **协议主版本**：内部使用 `/internal/vN`；配置 schema 用 `config_schema_min/max` 独立协商。
- **数据面路径**：`/mcp` 与 `/api/tavily/*` 保持稳定；`/api/tavily/usage` 由 control 提供。
- **前端合同**：生产业务代码不需要因拆分修改；只允许 Vite dev proxy/启动脚本按 core/control 拆分。

## 必带证据

触及 API/协议/DTO/SSE/部署的 PR 必须附：

- 合同 diff 与 API 影响分类（`none` / `additive` / `breaking`）。
- 新增/更新的 golden fixtures 或兼容矩阵。
- 合同测试、受影响模块测试、调用方测试结果。
- 相关故障/性能/安全门禁结果；未跑完整套件时说明原因。
- 回滚/迁移说明。

## 相关文档

- [`../SPEC.md`](../SPEC.md)：主题需求合同。
- [`../IMPLEMENTATION.md`](../IMPLEMENTATION.md)：实现状态与 rollout 缺口。
- [`../HISTORY.md`](../HISTORY.md)：生命周期与兼容历史。
- [`../../../adr/0013-core-control-plane-split.md`](../../../adr/0013-core-control-plane-split.md)：拆分决策与取舍。
