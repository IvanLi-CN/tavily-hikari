# 内核运维页：实现状态

> 当前有效规范仍以 `./SPEC.md` 为准；这里记录实现覆盖、交付进度与 rollout 相关事实。

## Current Status

- Implementation：已实现，等待 review 与 rollout。
- Lifecycle：active。
- Catalog note：控制面原有的 fleet 编排能力（`REQ-CCP-008`/`REQ-CCP-009`）保持不变；本主题新增公共 admin 投影、部署编排实体与页面。

## Implementation Coverage

- Requirement coverage：`REQ-CF-001..008`、`REQ-CF-010..012` 已实现；`REQ-CF-009` 未定义。单测覆盖复合状态派生、排水证明与阶段解析。切换权重与回滚的服务端路由已就绪，但控制台尚无入口。

- 后端落点：
  - `src/store/pg/migrations/0016_core_deployments.sql`：新增 `control.core_deployments`（阶段状态机、`target_weights`、`next_weights`、`weight_history`、`auto_advance`、`stage_not_before`）；`core_releases.image_digest`；`core_instances` 新增 `deployment_id`、`draining_started_at`、`spool_zero_at`、`cleanup_blocked_at`、`lifecycle_error` 与 spool 观测列。
  - `src/control/deployment.rs`：阶段编排。默认 `0 → 10 → 50 → 100`、最短停留 60 秒、`auto_advance` 默认开启；阶段与超时由 `HIKARI_DEPLOY_STAGES`、`HIKARI_DEPLOY_MIN_DWELL_SECS`、`HIKARI_DEPLOY_WARMUP_TIMEOUT_SECS`、`HIKARI_DEPLOY_DRAIN_TIMEOUT_SECS` 配置；非终态部署唯一；保留最近 100 条。
  - `src/control/fleet.rs`：心跳记录 spool 观测，并在排水窗口内盖下 `spool_zero_at`。
    `drain_proof_satisfied` 定义清理门槛：一旦 `draining_started_at` 存在，只接受窗口内记录的零；
    没有窗口的存量行回退到最后观测到的计数，否则存量实例将永远无法清理。
  - `src/control/fleet/console_ops.rs`：`Fleet` 的子模块，承载控制台专用的
    `list_releases`、`pull_release`（Docker 拉取并固定 digest）与 `prune_instances`（按实例返回结果）。
  - `src/control/console.rs`：`/api/admin/core/*` 投影与写入，全部要求管理员会话。
  - `src/control/mod.rs`：部署推进挂在每 60 秒的 reconcile tick 上。

- 前端落点：
  - `web/src/admin/core-fleet/`：`CoreFleetPage`（两 tab）、`DeploymentSummary` + `DeploymentTimeline`（堆叠面积时间轴）、`VersionInventory`（版本主行 + 实例子行）、`DeploymentsPage`、`actions.tsx`（动作对话框与两段式强制排水）、`status.ts`（复合状态与阻塞规则）、`useCorePolling`（可见性感知轮询）。
  - `web/src/admin/routes.ts`：`core` 视图与 `instances`/`inventory` 子路径；`core/deployments` 独立页。
  - `web/src/api/demoCoreFleet.ts`：demo 模式的 fleet 夹具与路由。

- 与参考实现的差异（有意）：
  - 参考项目的“数据面设置”卡（`stream_usage_injection`、请求压缩默认值、亲和档位阈值）依赖它自己的上游协议与账号池分层，Hikari 没有对应语义，因此整体不移植。内核页只保留与产品无关的通用运维能力：部署编排、实例与版本、排水与清理、部署记录。

## Coverage / rollout summary

- 迁移顺序：`0016` 迁移为增量，不改既有列语义；页面可独立下线。
- 已知边界：`--role all` 单进程模式不挂载 fleet，页面显示整页空态（`REQ-CF-002`）。

## Remaining Gaps

- 部署编排的集成测试依赖 PostgreSQL，本地默认跳过；CI 覆盖。
- 浏览器端到端以 demo 模式验证渲染与交互；真实 fleet 的端到端需要 Docker + Caddy 环境。

## References

- `docs/specs/core-control-plane-split/SPEC.md`：`REQ-CCP-008`、`REQ-CCP-009` 是本主题的编排前置。
- `docs/adr/0015-core-deployment-orchestration-entity.md`：部署实体的取舍。
- `docs/adr/0013-core-control-plane-split.md`：角色边界。
