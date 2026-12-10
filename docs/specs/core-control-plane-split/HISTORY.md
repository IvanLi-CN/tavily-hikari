# 核心与控制面分离：主题历史

> 这里记录主题局部生命周期、替换、兼容性与必要背景；完整 ADR 取舍保留在 `docs/adr/`。单次任务流水账不放这里，规范正文仍以 `./SPEC.md` 为准。

## Lifecycle / Compatibility

- 2026-12-03：主题创建。当前仓库仍为单进程架构，设计尚未实现。
- 兼容目标：现有 `/mcp`、`/api/tavily/search|extract|crawl|map|research`、`/api/tavily/research/:request_id` 客户端路径保持不变；`/api/tavily/usage` 保留路径但由 control 提供。
- 数据兼容：现有 `core` 与 `observability` schema 不回写、不重命名；新增 `control` schema 承载核心版本/实例/部署/配置 revision/租约等编排状态。
- 回滚：迁移阶段允许回退到旧单进程镜像和未被覆盖的业务数据；正式拆分后核心 spool 固定为 v1，旧核心必须能重放，控制面不解析 spool。
- 与旧 HA 的关系：本主题不恢复多节点 active/standby 或 HA outbox。control 仍是单一权威控制面；多实例只属于 core 池的流量与发布单元。
- Compose 归属兼容性：标签在 Docker 容器创建时确定；已有核心随滚动替换获得归属，不需要强制重建在线容器。

## Replacements / Background

- 背景：单进程同时承载数据路径与管理/统计/调度，管理查询和维护任务会与转发共享 PostgreSQL 连接池与进程资源；任何一侧更新都要重启整个业务入口，难以做到平滑切流。
- 参考：用户已有的 `token-ne` 项目采用“Rust 数据面核心 + 控制面 + Caddy 加权核心池 + 配置快照 + 核心私有 usage spool + Docker 生命周期编排”的形态。本主题采用相同边界，并针对 Tavily Hikari 的实时配额要求增加 `quota lease`，避免把控制面放入每次请求的同步路径。
- 2026-12-03：补充交换协议与 Core 本地状态布局，明确消息字段、磁盘格式、恢复顺序和各层生命周期默认值。
- 2026-12-03：修正配额为 user/token 两个独立 scope（归属用户的 token 当前 unlimited）；配置快照改为硬过期，并补充断电重启、核心先启动、control 崩溃/维护窗口和 Caddy 持久化路由合同。
- 2026-12-04：实现阶段 1–3 并合并。`crates/hikari-protocol` 提供 wire 类型与 fixtures；`control` 提供配置签发、租约账本、幂等摄入、亲和 API 与 fleet registry；`core` 以加密快照、本地租约 journal、usage spool、本地 session/affinity cache 运行且不依赖 PostgreSQL；`docker-compose.split.yml` 只常驻 `control`/`socket-proxy`/`caddy`。
- 2026-12-04：fleet 编排落地：control 经 Docker socket proxy 按版本创建核心容器（`hikari-edge` 静态地址、`unless-stopped`、独立状态目录），经 Caddy admin Unix socket 原子加载加权数据路由，提供 instances/releases/deploy/weights/drain/retire/rollback/prune/reconcile 内部端点，并在非 0 权重前校验 `/readyz` 与实例生命周期。
- 2026-12-06：拆分运行期加固：结算事件使用稳定 id 并处理未覆盖的 excess credits；affinity cache 按 owner 分键；本地 revoke 发布 tombstone；spool 对不可重试批次记录 dropped range 后继续上传；快照在 `refresh_after` 后重发；lease journal 中段损坏返回错误而非截断后续记录。
- 2026-12-07：补齐 `REQ-CCP-011`/`REQ-CCP-012`/自动清理证据：control 发布核心版本、实例状态、权重、在途、spool 未确认、租约拒绝、config revision、摄入延迟与按版本请求/错误/延迟指标（复用单一 observability registry、低基数标签）；release 的协议与配置 schema 范围必须在登记、deploy、权重与回滚时与 control 版本相交，否则返回 4xx；prune 只有在拿到核心 `/internal/v1/status` 或最终心跳的 spool 清零证明后才删除实例状态目录，否则只删 registry 行并保留目录，删除改走 `spawn_blocking`。
- 现有约束：ADR 0012 已将存储统一到 PostgreSQL；本主题不改变该决定，只把 PostgreSQL 所有权收窄到 control。
- 现有约束：ADR 0009 的运行指标边界继续有效；核心内部指标只用于调试，外部 Prometheus 只抓 control。

## Related Changes

- [ADR 0013](../../adr/0013-core-control-plane-split.md)：拆分决策。
- [SPEC](./SPEC.md)、[IMPLEMENTATION](./IMPLEMENTATION.md)：目标合同与实现状态。

## References

- [SPEC](./SPEC.md)
- [IMPLEMENTATION](./IMPLEMENTATION.md)
- [ADR 0012](../../adr/0012-sqlite-to-postgresql-storage.md)
- [ADR 0009](../../adr/0009-runtime-metrics-ownership-boundary.md)
