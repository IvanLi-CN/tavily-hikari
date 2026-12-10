# 核心与控制面分离：实现状态

> 当前有效规范仍以 `./SPEC.md` 为准；这里记录实现覆盖、交付进度与 rollout 相关事实，避免这些细节散落到 PR / Git 历史里。

## Current Status

- Implementation：阶段 1–3 已实现并合并；阶段 4 以 `all` 单进程回滚模式保留（不删除）。
- Lifecycle：active。
- Catalog note：仓库现在支持 `all`（单进程回滚）与 `control`/`core` 拆分两种运行形态；`core` 角色不依赖 PostgreSQL，`control` 通过 Docker socket proxy 与 Caddy admin socket 编排核心池并加权切流。

## Implementation Coverage

- Requirement coverage：`REQ-CCP-002..015` 已有实现与测试覆盖；`REQ-CCP-001` 的“删除单进程残留”有意保留为阶段 4 的回滚路径，未执行删除。
- 当前基线：
  - `src/main.rs` 通过 `--role all|core|control` 选择运行形态；`all` 仍是单 Axum 服务，`control` 独占管理面与调度器，`core` 只保留数据面。
  - `crates/hikari-protocol` 承载配置快照、用量事件、配额租约、心跳、状态、drain 与错误信封类型；`crates/hikari-protocol/src/tests.rs` 与 `contracts/fixtures` 校验 wire shape。
  - `src/core/*` 实现加密快照缓存、control client、租约 journal、usage spool、本地 MCP session/affinity cache 与 drain。
  - `src/control/*` 实现配置签发、租约账本、幂等用量摄入、亲和 resolve/observe/invalidate，以及 fleet registry/Docker placement/Caddy cutover。
  - `docker-compose.split.yml` 只常驻 `control`、`socket-proxy` 与 `caddy`；`core` 由 control 按版本创建，使用 `hikari-edge` 静态地址与 `unless-stopped` 策略。
  - Compose 将实际项目名通过 `HIKARI_CORE_COMPOSE_PROJECT` 传给 control；Docker placement 在启动前检查容器实际标签，移除继承 Compose 配置哈希或归属不符的容器。拆栈复用启动参数，在 control 和 Caddy 在线时确认全部目标核心排空后退役并移除，最后按 fleet 的 `runtime_ref`、项目标签和 Core 网络检查残留再执行 `down`。
  - `core` 容器不加入数据网络、不挂载 Docker socket/Caddy 管理目录/数据库凭据；core 只从快照与本地 spool 读取业务事实。
- 目标模块归属：
  - core：`src/tavily_proxy/proxy_core.rs`、上游转发/HTTP/MCP 处理器、`src/server/handlers/tavily.rs`、`src/server/proxy/*`、`src/analysis.rs`、`src/forward_proxy*`、`src/upstream_privacy*`、数据面运行指标。
  - control：`src/server/handlers/*`（除数据面）、`src/server/schedulers*`、`src/store/*`、`src/linuxdo_credit_recharge.rs`、`src/web_assets.rs`、`web/` 及管理/用户查询模型。
  - shared：新的协议 crate，承载 `config snapshot`、`usage event`、`quota lease`、`heartbeat`、`status`、错误信封和版本类型。
  - contracts：[外部 API](./contracts/external-api-v1.md)、[交换协议](./contracts/exchange-v1.md)、[Core 状态布局](./contracts/core-state.md) 和 [质量门禁](./contracts/quality-gates.md) 已定义；fixtures 在 `contracts/fixtures/`。
- Verification commands：`cargo check/clippy/fmt`、`bun run contracts:check`、`cargo test --test rust_source_line_budgets`，以及 `scripts/ci_backend_tests.py` 的 shard；CI 覆盖 core 无 DB 启动、control PG 摄入、Caddy/Compose、多核心租约与 spool 重放。

## Coverage / rollout summary

计划按四个阶段推进，每阶段都必须保持现有客户端路径和计费语义可回滚：

1. **进程拆分，行为不变**：同一数据库上拆出 core/control 两个二进制，Caddy 按路径路由；control 独占调度与维护，core 只保留数据路径。此阶段先解决更新重启和后台任务隔离，不改变请求内 SQL。
2. **断开核心数据库**：引入带硬 `expires_at` 的配置快照、加密缓存、用量 spool、控制面摄入和 user/token 两 scope 配额租约；核心移除 PostgreSQL 依赖，并能在 control 不在线但缓存有效时独立 ready。此阶段是计费正确性与断电恢复的关键迁移，必须先完成租约并发、配置过期和控制面故障验证。
3. **核心实例编排**：control 通过 Docker Engine API 和 Caddy admin socket 管理精确版本实例、0/10/50/100 切流、排水、回滚和按 spool 清零自动清理；active 容器使用可跨主机重启的 restart policy，Caddy 持久化数据路由，draining/retired 不自动 ready。
4. **删除单进程残留**：移除单二进制模式、数据面中的管理路由/调度器和核心的 sqlx/store 依赖；更新 README、Compose、发布工作流和运维 Runbook。生产 SPA 业务代码保持不变；本地 Vite dev proxy 需要按路径拆分 core/control target。

阶段 1–3 均已实现：拆分后的 `core` 不依赖 PostgreSQL，配置快照硬过期与本地租约生效，control 通过 Docker socket proxy 与 Caddy admin socket 编排核心池。阶段 4 的删除动作有意未执行，保留单进程回滚入口（见 Future Directions）。

## Future Directions（非当前交付）

- 跨机/多主机 placement：当前只实现同机 Docker provider。`REQ-CCP-015` 要求的是 provider 可替换与协议解耦（已满足），不是同时实现远程 provider；当真正跨机时，再按该条要求为控制与数据链路加 TLS/mTLS 或受控私网，并保持 `placement_id`/`host_id`/`runtime_ref`/`data_endpoint` 语义。
- 阶段 4：删除 `--role all`、数据面内的管理路由/调度器与 `web/` 资产，并将 `core` 从 `src/lib.rs` 完全拆出、去掉 sqlx/store 链接。当前有意保留单进程作为回滚入口。

## Remaining Gaps

- token 禁用尚未即时 bump 配置 revision（缺 store/admin hook），仍等 `refresh_after`；revoke publish 命中 `stale_revision` 时本地 tombstone 到下次 heartbeat 前为权威。
- fleet 运维 Runbook（指标告警阈值、切流/回滚/排水操作手册）尚未编写；指标本体已由 `REQ-CCP-012` 实现。
- 静态 edge IP 分配未限制在 Docker 动态地址池之外；异常/未知容器不会被 prune 纳入。
- 请求日志正文保留、脱敏和 GC 在拆分模式下由 control 摄入路径承担，但仍需按 control 配置验证全链路。

## Related Changes

- [ADR 0013](../../adr/0013-core-control-plane-split.md)：拆分决策与取舍。
- [SPEC](./SPEC.md)：目标合同与验收。

## References

- [SPEC](./SPEC.md)
- [HISTORY](./HISTORY.md)
- [Testing guidance](../../agents/testing.md)
