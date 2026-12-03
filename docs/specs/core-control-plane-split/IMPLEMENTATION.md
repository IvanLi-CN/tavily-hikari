# 核心与控制面分离：实现状态

> 当前有效规范仍以 `./SPEC.md` 为准；这里记录实现覆盖、交付进度与 rollout 相关事实，避免这些细节散落到 PR / Git 历史里。

## Current Status

- Implementation：设计已锁定，尚未实现。
- Lifecycle：active。
- Catalog note：目标架构与迁移阶段已定义；当前仓库仍是单进程、单 PostgreSQL、无 Caddy/核心编排的形态。

## Implementation Coverage

- Requirement coverage：尚无实现覆盖。当前所有 REQ 都处于待实现状态。
- 当前基线：
  - `src/main.rs` 启动单个 Axum 服务，`src/server/serve.rs` 同时注册 `/mcp`、`/api/tavily/*`、`/api/*`、SPA 和健康路由。
  - `src/tavily_proxy/*` 在请求路径内读取/写入 PostgreSQL，包括 token 校验、settings、配额预检、Key 选择、请求日志、待结算计费和 reconciliation 调度。
  - `src/server/schedulers.rs` 与 `src/server/schedulers_*.rs` 在同一个进程内运行全部后台任务。
  - `docker-compose.yml` 只运行一个 `tavily-hikari` 服务，发布 8787；没有 Caddy、核心池、版本/部署状态机。
- 目标模块归属：
  - core：`src/tavily_proxy/proxy_core.rs`、上游转发/HTTP/MCP 处理器、`src/server/handlers/tavily.rs`、`src/server/proxy/*`、`src/analysis.rs`、`src/forward_proxy*`、`src/upstream_privacy*`、数据面运行指标。
  - control：`src/server/handlers/*`（除数据面）、`src/server/schedulers*`、`src/store/*`、`src/linuxdo_credit_recharge.rs`、`src/web_assets.rs`、`web/` 及管理/用户查询模型。
  - shared：新的协议 crate，承载 `config snapshot`、`usage event`、`quota lease`、`heartbeat`、`status`、错误信封和版本类型。
  - contracts：[外部 API](./contracts/external-api-v1.md)、[交换协议](./contracts/exchange-v1.md)、[Core 状态布局](./contracts/core-state.md) 和 [质量门禁](./contracts/quality-gates.md) 已定义；fixtures 在 `contracts/fixtures/`。
- Verification commands：尚未执行；实现阶段按仓库 `docs/agents/testing.md` 选择 focused/shard/full/release 验证，并补充 Caddy 路由、Compose、spool 重放和多核心租约压力测试。

## Coverage / rollout summary

计划按四个阶段推进，每阶段都必须保持现有客户端路径和计费语义可回滚：

1. **进程拆分，行为不变**：同一数据库上拆出 core/control 两个二进制，Caddy 按路径路由；control 独占调度与维护，core 只保留数据路径。此阶段先解决更新重启和后台任务隔离，不改变请求内 SQL。
2. **断开核心数据库**：引入带硬 `expires_at` 的配置快照、加密缓存、用量 spool、控制面摄入和 user/token 两 scope 配额租约；核心移除 PostgreSQL 依赖，并能在 control 不在线但缓存有效时独立 ready。此阶段是计费正确性与断电恢复的关键迁移，必须先完成租约并发、配置过期和控制面故障验证。
3. **核心实例编排**：control 通过 Docker Engine API 和 Caddy admin socket 管理精确版本实例、0/10/50/100 切流、排水、回滚和按 spool 清零自动清理；active 容器使用可跨主机重启的 restart policy，Caddy 持久化数据路由，draining/retired 不自动 ready。
4. **删除单进程残留**：移除单二进制模式、数据面中的管理路由/调度器和核心的 sqlx/store 依赖；更新 README、Compose、发布工作流和运维 Runbook。生产 SPA 业务代码保持不变；本地 Vite dev proxy 需要按路径拆分 core/control target。

阶段 1 是过渡态：核心仍可访问同一 PostgreSQL，因此尚不满足 `REQ-CCP-002`、`REQ-CCP-005`、`REQ-CCP-006` 的最终合同；只有阶段 2 完成并移除核心数据库依赖后，目标规范才成立。

## Remaining Gaps

- 配置快照、用量事件、租约、心跳和状态协议已有字段合同，但尚未生成共享 Rust 类型或 golden fixtures。
- 配额租约的 user/token scope 并发、unlimited token、过期、保守结算和控制面故障语义尚未实现。
- 配置硬过期、核心先启动、Caddy 恢复持久化路由、维护窗口预刷新和 draining/retired 防复活尚未实现。
- placement registry（`placement_id`/`host_id`/`runtime_ref`/`data_endpoint`）、跨机 outbound `register`/心跳响应和 provider 抽象尚未实现。
- Caddy 边缘、动态核心容器、状态目录、版本/部署表和自动清理尚未实现。
- 核心无 PostgreSQL 的网络与依赖证明、核心/控制面混合版本验证尚未执行。
- 现有请求日志正文保留、脱敏和 GC 需要迁移到控制面摄入路径。
- 现有 `/api/tavily/usage` 需要保留路径但改由 control 提供。
- 前端业务代码目标是不改；本地开发代理和启动脚本需要适配 core/control 双 target。

## Related Changes

- [ADR 0013](../../adr/0013-core-control-plane-split.md)：拆分决策与取舍。
- [SPEC](./SPEC.md)：目标合同与验收。

## References

- [SPEC](./SPEC.md)
- [HISTORY](./HISTORY.md)
- [Testing guidance](../../agents/testing.md)
