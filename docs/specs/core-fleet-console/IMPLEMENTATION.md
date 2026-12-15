# 内核运维页：实现状态

> 当前有效规范仍以 `./SPEC.md` 为准；这里记录实现覆盖、交付进度与 rollout 相关事实。

## Current Status

- Implementation：已实现，等待 review 与 rollout。
- Lifecycle：active。
- Catalog note：控制面原有的 fleet 编排能力（`REQ-CCP-008`/`REQ-CCP-009`）保持不变；本主题新增公共 admin 投影、部署编排实体与页面。

## Implementation Coverage

- Requirement coverage：`REQ-CF-001..008`、`REQ-CF-010..013` 已实现。`REQ-CF-009` 随“数据面设置”一并撤除，编号不复用。单测覆盖复合状态派生、排水证明、阶段解析与制品来源解析。八个动作均有控制台入口：切换权重与回滚位于部署记录页的操作列。

- 后端落点：
  - `src/store/pg/migrations/0016_core_deployments.sql`：新增 `control.core_deployments`（阶段状态机、`target_weights`、`next_weights`、`weight_history`、`stage_not_before`）；`core_releases.image_digest`；`core_instances` 新增 `deployment_id`、`draining_started_at`、`spool_zero_at`、`drain_forced`、`cleanup_blocked_at` 与 spool 观测列。
  - `src/control/deployment.rs`：阶段编排。默认 `0 → 10 → 50 → 100`、最短停留 60 秒，无人工闸门；阶段与超时由 `HIKARI_DEPLOY_STAGES`、`HIKARI_DEPLOY_MIN_DWELL_SECS`、`HIKARI_DEPLOY_WARMUP_TIMEOUT_SECS`、`HIKARI_DEPLOY_DRAIN_TIMEOUT_SECS`、`HIKARI_DEPLOY_STAGE_TIMEOUT_SECS` 配置；非终态部署唯一；保留最近 100 条。阶段推进只为运行中的实例分配正权重，停止的实例显式写 0。失败时把该部署放置的实例权重归零并交回来源版本；即使失败发生在来源已被置零的 `draining_old`，也会先把来源重新入池。
  - `src/control/fleet.rs`：核心制品来源与启动切流。release 镜像取 control 容器自身的镜像 ID（`DockerClient::self_image_id` 读取 `HOSTNAME` 对应容器的 `Image`），实例创建直接使用该引用；不再接受单独指定的核心镜像。这里刻意不依赖 pull 或镜像 inspect：Docker 权限面按容器接口收窄（socket proxy `IMAGES=0`），`<repository>:v<version>` 这类构造引用在本地未打 tag 时会 `404`，而镜像 ID 一定在本地存储里。启动时若该版本无实例且旧版本仍在接流，则以部署编排引入自身版本，交给 60 秒 tick 自动推进并在 `draining_old` 排空旧版本；首次启动仍直接放置并在就绪后给满权重。镜像 ID 无法解析只告警并跳过放置。
    心跳记录 spool 观测，并在排水窗口内盖下 `spool_zero_at`。
    `drain_proof_satisfied` 定义清理门槛：一旦 `draining_started_at` 存在，只接受窗口内记录的零；
    没有窗口的存量行回退到最后观测到的计数，否则存量实例将永远无法清理。
  - `src/control/fleet/console_ops.rs`：`Fleet` 的子模块，承载控制台专用的
    `list_releases`、`pull_release`（Docker 拉取并固定 digest）与 `prune_instances`（按实例返回结果）。
  - `src/control/console.rs`：`/api/admin/core/*` 投影与写入，全部要求管理员会话。每次写操作发出 `event = core_audit` 的结构化审计记录（`action`/`subject`/`reason` 为独立字段）；审计汇就是结构化日志，没有单独的审计表。
  - `src/control/mod.rs`：部署推进挂在每 60 秒的 reconcile tick 上。

- 前端落点：
  - `web/src/admin/core-fleet/`：`CoreFleetPage`（两 tab）、`DeploymentSummary` + `DeploymentTimeline`（堆叠面积时间轴）、`VersionInventory`（版本主行 + 实例子行）、`DeploymentsPage`、`actions.tsx`（动作对话框与两段式强制排水）、`status.ts`（复合状态与阻塞规则）、`useCorePolling`（可见性感知轮询）。
  - `web/src/admin/routes.ts`：`core` 视图与 `instances`/`inventory` 子路径；`core/deployments` 独立页。
  - `web/src/api/demoCoreFleet.ts`：demo 模式的 fleet 夹具与路由。

- 图表库：时间轴用 `recharts` 的自定义 shape 绘制。`chart.js` 的折线方法集是硬编码的（`lineTo`/`_steppedLineTo`/`_bezierCurveTo`），没有自定义路径钩子，`borderRadius` 只作用于柱状与弧形；`borderJoinStyle: 'round'` 只能把转角修成半个线宽（2px 线约 1px），得不到设计要求的圆角方型。`recharts` 可接管整个 path，填充与描边共用同一条圆角路径。该依赖只被内核页使用，随页面按需加载。

- Compose 约定：`docker-compose.split.yml` 不声明 `HIKARI_CORE_IMAGE`，control 与 core 共用同一镜像通道；该环境变量已从代码中移除，配置了也不再生效。
- 权限边界：socket proxy 保持 `IMAGES=0`，控制台的“拉取镜像”在这种部署下会直接收到 `403`；自身版本的放置与升级不依赖它。

- 与参考实现的差异（有意）：
  - 参考项目的“数据面设置”卡（`stream_usage_injection`、请求压缩默认值、亲和档位阈值）依赖它自己的上游协议与账号池分层，Hikari 没有对应语义，因此整体不移植。内核页只保留与产品无关的通用运维能力：部署编排、实例与版本、排水与清理、部署记录。

## Coverage / rollout summary

- 迁移顺序：`0016` 迁移为增量，不改既有列语义；页面可独立下线。
- 已知边界：`--role all` 单进程模式不挂载 fleet，页面显示整页空态（`REQ-CF-002`）。
- 升级路径：control 换版本后由启动切流自动引入同版本 core，旧 core 随之排水；无需任何镜像环境变量。

## Remaining Gaps

- 部署编排的集成测试依赖 PostgreSQL，本地默认跳过；CI 覆盖。
- 浏览器端到端以 demo 模式验证渲染与交互；真实 fleet 的端到端需要 Docker + Caddy 环境。

## References

- `docs/specs/core-control-plane-split/SPEC.md`：`REQ-CCP-008`、`REQ-CCP-009` 是本主题的编排前置。
- `docs/adr/0015-core-deployment-orchestration-entity.md`：部署实体的取舍。
- `docs/adr/0013-core-control-plane-split.md`：角色边界。
