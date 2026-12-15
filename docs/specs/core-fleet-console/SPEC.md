# 内核运维页（系统设置 → 内核）

> 本文件是长期需求合同。当前实现事实属于 `IMPLEMENTATION.md`，生命周期与变更引用属于 `HISTORY.md`。

## Context and Scope

- Context：控制面已经拥有核心版本登记、实例放置、Caddy 加权切流与排水编排（`REQ-CCP-008`/`REQ-CCP-009`），但这些能力只暴露在 `/internal/v1/fleet/*` 后面，由 `HIKARI_FLEET_TOKEN` 保护，SPA 完全不可见。运维人员无法在管理台查看核心池状态、发起灰度切流、回滚、排水或清理，只能手工调用内部接口。
- In scope：系统设置下新增“内核”页，包含 `部署进度`、`核心实例与版本` 两个 tab、一个二级 `部署记录` 页、8 个动作对话框、复合状态模型、排水窗口内的 spool 清零证明门槛（存量行回退到计数）、部署编排状态机、公共 admin 只读/写入投影接口，以及这些界面和接口的稳定标签与错误语义。
- Out of scope：修改核心数据路径协议、修改 `/internal/v1/fleet/*` 的鉴权方式、跨主机 placement provider、消息队列、SPA 引入 react-query、以及 `--role all` 单进程回滚模式下的 fleet 能力补齐。

## Terms and Interfaces

- `Core version`（核心版本）：已登记、可用于部署的核心制品身份；由精确版本号、镜像、镜像 digest、控制协议范围与配置 Schema 范围标识。`latest` 不是合法版本。
- `Core release`：`core_releases` 表中的登记行，是 `Core version` 的持久形态。
- `Core instance`（核心实例）：由控制面创建并运行的一个核心容器；持有独立状态目录、权重、配置 revision 与 usage spool 观测。
- `Core deployment`（核心部署）：把某个 `Core version` 从零权重引入、按阶段验证并逐步切换流量的**有 ID 编排记录**；是灰度平滑部署的一等实体。
- `Active version`（活跃版本）：当前至少有一个 `Core instance` 持有正权重的 `Core version`。
- `Inactive version`（不活跃版本）：曾经参与部署、当前没有任何正权重实例、且没有进行中部署指向的 `Core version`。
- `Version inventory`（版本清单）：内核页中按版本组织的单一列表；版本为主行，实例为展开子行。
- `Deployment summary`（部署进度摘要）：以多轨道堆叠时间轴展示实际完成请求数或配置权重，标出活跃版本、最后一个不活跃版本和未接流的新版本。
- `Deployment record`（部署记录）：部署详情页中的完整历史行。

- `Core status`（核心状态）：由部署状态、实例状态与正权重派生出的唯一展示状态；每个版本或轨道只允许一个状态 chip。
- `Spool drain proof`（spool 清零证明）：排水开始后观测到 `unacked_events == 0` 的证据；仅最后一次上报为 0 不构成证明。没有排水开始时间的存量行例外：以最后观测到的未确认计数为证据，否则它们永远无法清理。

Interfaces:

- `/admin/system-settings/core/instances`：内核页默认 tab（`部署进度`），只渲染 `Deployment summary` 与进入部署记录页的链接。
- `/admin/system-settings/core/inventory`：`核心实例与版本` tab，只渲染 `Version inventory`。
- `/admin/system-settings/core/deployments`：部署记录二级页；只从部署进度摘要进入，不进入 tab 条。
  -- `GET /api/admin/core`：返回 `versions`、`instances`、`deployments`、`spool`、`fleetAvailable` 的合并只读快照，并 MUST 附带 `openDeployment`（进行中部署或 `null`）、`deploymentPolicy`（阶段、最短停留与超时）与 `servingVersion`：阻塞原因与阶段展示都依赖它们，缺一个就只能在浏览器里重新推断状态机。
- `GET /api/admin/core/traffic?minutes=15`：按完成时间返回每个核心版本的完成请求数时间桶，桶宽固定 5 秒。
- `POST /api/admin/core/versions`、`POST /api/admin/core/versions/:version/pull`：登记版本与拉取镜像。
- `POST /api/admin/core/deploy`：创建 `Core deployment`，实例以权重 0 入池。
- `POST /api/admin/core/deployments/:id/{shift,rollback}`：推进或回滚一次部署。
- `POST /api/admin/core/instances/:id/drain`：排水；`{"force":true,"reason":"…"}` 为强制排水。
- `POST /api/admin/core/instances/prune`：清理给定实例集合。

## Requirements

### REQ-CF-001：内核页位置与 tab 结构

- 系统设置 MUST 在二级导航中增加一项“内核”，路径前缀 `/admin/system-settings/core`；默认进入 `instances` tab。
- 内核页 MUST 使用页内标签切换两张子界面，顺序依次为“部署进度”“核心实例与版本”。
- 当前 tab MUST 写入子路径（`/core/instances`、`/core/inventory`），刷新与深链 MUST 保持所选 tab。
- 页内标签 MUST 使用项目既有标签原语，小视口 MUST 降级为下拉选择，不得另造第二套 tab 视觉。
- `部署记录` MUST NOT 出现在 tab 条或侧栏二级导航中；只能从部署进度摘要的“查看全部部署记录”进入，且该页 MUST 提供返回内核页的入口。
- Inputs：侧栏点击、页内标签点击、URL 路径。
- Outputs：高亮的导航项、选中的 tab、可分享的子路径。

### REQ-CF-002：角色与可用性降级

- 控制面未配置 fleet 放置能力时（例如 `--role all` 单进程模式或缺少 Docker 配置），内核页 MUST 显示整页空态，说明当前角色不支持内核运维并给出所需启动配置；MUST NOT 渲染空白表格或伪造数据。
- 侧栏“内核”项 MUST 在该模式下仍然可选，不得由前端猜测角色而隐藏。
- 单次读请求失败 MUST 显示错误态与重试入口；MUST NOT 把失败渲染成“暂无数据”。
- Inputs：`GET /api/admin/core` 的 `fleetAvailable`、HTTP 状态。
- Outputs：整页空态、错误态或正常内容。

### REQ-CF-003：版本清单

- `Version inventory` MUST 用一张列表取代分离的版本表与实例表：每个 `Core version` 只占一个主行，实例只出现在该版本的展开子行中。
- 版本 MUST 按语义版本数值降序排列；版本号相同时按登记时间降序；MUST NOT 使用字典序。
- 版本清单 MUST 每页显示 10 个版本并提供页码与总数；分页 MUST 在已获取数据上完成。
- 首次渲染 MUST 自动展开所有 `Active version`；其余版本默认折叠；操作者可逐行展开或折叠。
- 轮询刷新 MUST 保留当前页码；仅在版本总数缩小导致越界时钳制到最后一页；排序集合变化时回到第 1 页。
- 版本主行 MUST 显示版本号、登记时间、镜像、镜像 digest（缺失时明确显示“未登记 digest”）、控制协议范围、配置 Schema 范围、活跃实例数与实例总数、最近一次相关部署时间，以及“开始部署”“拉取镜像”操作。
- 版本主行 MUST 只显示一个 `Core status` chip。
- 展开子行 MUST 显示实例容器引用、版本、生命周期状态（纯文本，不得再渲染第二个 chip）、权重、在途请求、配置已应用/目标 revision 与来源、Spool 未确认事件数与字节数、丢弃总数、最近心跳，以及“排水”“强制排水”“清理”操作。
- 没有版本时 MUST 显示登记版本的入口；某版本没有实例时 MUST 在该版本的展开区域显示明确空态。
- Inputs：`GET /api/admin/core` 的 `versions`、`instances`、`deployments`、`spool`。
- Outputs：分页后的版本行、展开状态、页码控件、可执行或禁用的操作。

### REQ-CF-004：复合状态模型

- 每个版本主行、部署进度轨道与图例项 MUST 只显示一个 `Core status` chip；同一个版本 MUST NOT 出现第二个状态 chip。
- `Core status` MUST 由部署状态、实例状态与权重派生，MUST NOT 新增数据库状态列或 API 字段来承载它。
- 派生 MUST 使用本文“Composite Status Model”的优先级与状态表；未知后端值 MUST 降级为“历史”，MUST NOT 把原始英文值渲染成 chip。
- 实例行、摘要说明与图例中的版本号、实例数 MUST 使用普通文本。
- Inputs：版本的实例集合（容器状态与 `desired_state`）、相关部署（进行中优先，否则最近终态）及其角色、是否存在正权重实例。
- Outputs：每个版本唯一的 chip 与色调。

### REQ-CF-005：部署编排状态机

- `Core deployment` MUST 是持久记录，包含 ID、来源版本、目标版本、状态、目标权重、下一阶段权重、权重历史、错误文本、创建与更新时间。
- 状态集合 MUST 为 `pending`、`warming`、`ready`、`shifting`、`draining_old`、`completed`、`failed`、`rolling_back`、`rolled_back`；`completed`、`failed`、`rolled_back` 是终态。

- 状态推进 MUST 为 `pending → warming → ready → shifting → draining_old → completed`；`failed` 与 `rolling_back → rolled_back` 为旁支。
- `rolling_back` MUST 可从任何非终态进入；回滚与阶段推进共享同一把权重闸门，不得交错。
- `draining_old` MUST 在全部来源实例权重为 0 且（容器已非 `running` 或已取得 spool 清零证明）时进入 `completed`；否则保持等待直到排水截止时间。
- 阶段 MUST 默认为 `0 → 10 → 50 → 100`，每阶段 MUST 有最短停留时间，默认 60 秒；阶段权重与最短停留时间 MUST 可配置。操作者手动切换权重时 MUST 清除剩余最短停留时间：那是显式要求立即推进。
- 控制面 MUST 按阶段自动推进权重：发起部署本身就是操作者的决策，不提供停在 `ready` 的人工闸门。需要中止时使用回滚，而不是冻结阶段。
- `pending`/`warming`/`ready`/`shifting` 超过超时阈值 MUST 进入 `failed`；失败由超时、明确的启动/健康检查错误，或无法计算/应用权重表触发。`pending` 尚未写入实例行、目标为空本身 MUST NOT 被当作失败。排水阶段 MUST 有截止时间。
- 部署进入 `failed` 时 MUST 把该部署放置的实例权重归零，并把流量交回来源版本，避免失败的版本继续承接流量；即使失败发生在来源版本已被置零的最终阶段，MUST 仍先把来源版本重新入池再落终态。
  -- 阶段推进 MUST 只在仍有运行中实例的版本之间分配正权重：停止的实例 MUST 显式写 0，而不是从请求中省略。无法让权重表求和为 100 时 MUST 判 `failed`，MUST NOT 用全零权重表掩盖一次失败的阶段推进；只有全部实例都已停止、没有任何版本能接流时，全零才是正确结果。
- 同一时刻 MUST 最多存在一条非终态部署；存在非终态部署时新的部署请求 MUST 被拒绝。
- Inputs：部署请求、阶段推进结果、实例就绪与权重变化、排水结果。
- Outputs：部署记录、下一阶段权重、权重历史条目、审计事件。

### REQ-CF-006：部署进度摘要

- `部署进度` tab MUST 只显示 `Deployment summary` 与进入部署记录页的链接；MUST NOT 在该 tab 渲染完整部署历史表。
- 摘要 MUST 使用多轨道堆叠时间轴；不同版本 MUST 使用不同颜色区分；堆叠顶部 MUST 是总量。
- 摘要 MUST 支持在“实际完成请求数”与“配置权重”两个口径间切换，并 MUST 明确区分两者；UI MUST NOT 假设最多只有两个活跃版本，轨道数 MUST 随数据增长。
- 实际流量 MUST 使用完成时间桶，默认 5 秒桶、最近 15 分钟，并 MUST 保留长请求的完成尾流量。
- 配置权重 MUST 使用部署记录的权重历史；默认窗口为最近 24 小时；最新部署未终态时可扩展到该部署开始时间，上限 7 天。
- 实际流量尚未就绪时 MUST 回退到配置权重并提示；两个口径都无数据时 MUST 显示明确空态；配置权重窗口内无样本时 MUST 显示明确提示。
- 悬浮详情 MUST 显示桶内完成请求数量、桶间隔，以及该快照时刻各版本归一化后的设定比例；图例 MUST NOT 重复显示请求数或设定比例。
- Inputs：`GET /api/admin/core` 的 `deployments`、`instances`、`versions`；`GET /api/admin/core/traffic`。
- Outputs：轨道、图例、口径说明、详情页链接。

### REQ-CF-007：部署记录页

- `/admin/system-settings/core/deployments` MUST 是独立页面，标题为“部署记录”，并 MUST 提供返回内核页的入口。
- 部署记录 MUST 按创建时间倒序，每页 10 条，并提供页码与总数。
- 记录 MUST 保留部署阶段、来源与目标版本、目标权重与下一阶段权重、阻塞或错误文本、最近更新时间，以及切换权重与回滚操作。
- 页面 MUST 明确说明服务端只保留最近 100 条部署记录，MUST NOT 暗示可浏览无限历史。
- Inputs：`GET /api/admin/core` 的 `deployments`。
- Outputs：分页后的完整部署记录与操作。

### REQ-CF-008：核心动作与阻塞规则

- 内核页与部署记录页合计 MUST 提供 8 个动作：登记版本、拉取镜像、开始部署、排水、强制排水、清理在内核页；切换权重、回滚在部署记录页。
- 每个动作 MUST 在打开前计算并冻结阻塞原因；被阻塞的按钮 MUST 可聚焦但禁用，并 MUST 可读地说明原因。
- 阻塞规则 MUST 至少覆盖：无法确认最新状态、存在进行中部署、实例已不存在、实例不可排水、强制排水目标已不在排水状态、部署阶段已更新导致复核失效、清理缺少 spool 清零证明。
- 清理 MUST 逐实例判定：不满足条件的实例保留，不得连带放弃其余实例。对已记录排水开始时间的实例，排水开始后 MUST 观测到 spool 清零才构成证明，排水前的清零 MUST NOT 替代该证明；没有排水开始时间的存量行以未确认计数为证据，否则它们将永远无法清理。
- 服务端 MUST NOT 在删除注册行后保留状态目录：目录只能通过注册行寻址，孤立的目录既无法重试也无法解释。缺少证明的实例 MUST 整行保留，并 MUST 记录阻塞原因（`cleanup_blocked_at`）供实例行与审计读取。
- 记录的阻塞原因 MUST 在证明取得后清除，否则实例行会长期说明一个已经不存在的阻塞；清除只发生在取得证明的同一次写入内。
- 强制排水 MUST 要求填写原因，并 MUST 采用两段式确认：先核对原因，再确认执行。
- 动作提交中 MUST 禁止关闭对话框与重复提交；提交完成后 MUST 显示服务端回执并刷新列表；关闭后 MUST 把焦点还原到触发按钮。
- 清理 MUST 按实例返回 `pruned` / `retained` 结果并以 200 应答：缺少证明或状态不满足的实例整行保留，MUST 在回执中连同原因一并列出，而不是整批拒绝。对状态已变化的部署操作 MUST 返回冲突错误。
- Inputs：动作类型、目标版本/部署/实例、当前快照、表单输入。
- Outputs：执行或拒绝、回执文本、刷新后的列表。

### REQ-CF-010：公共 admin 投影接口

- 内核页 MUST 通过 `/api/admin/core/*` 访问，MUST NOT 让 SPA 取得 `HIKARI_FLEET_TOKEN` 或任何内部凭据。
- 所有 `/api/admin/core/*` 路由 MUST 要求管理员会话；未授权 MUST 返回 403，不得泄漏内部错误细节。
- 读接口 MUST 投影出浏览器需要的形状，MUST NOT 直接序列化内部 registry 结构；写接口 MUST 复用既有编排语义而不是另建一套状态。
- 写操作 MUST 写审计记录；破坏性动作（排水、强制排水、清理、回滚）MUST 记录原因或目标。
- fleet 未配置时读接口 MUST 返回可识别的不可用信号，而不是 500。
- Inputs：管理员会话、动作请求体。
- Outputs：JSON 快照、动作回执、审计记录。

### REQ-CF-011：轮询与新鲜度

- 内核主快照 MUST 以固定间隔轮询，MUST 在页面不可见时暂停。
- 实际流量 MUST 以比主快照更短的间隔轮询，MUST 在页面不可见时暂停。
- 页面 MUST NOT 在没有用户操作时改变选中 tab 或展开状态。
- Inputs：页面可见性、上次成功时间。
- Outputs：刷新后的快照、由快照派生的展示状态。

### REQ-CF-012：术语与文案一致性

- UI MUST 使用本文术语：核心版本、核心实例、核心部署、活跃版本、不活跃版本、部署进度、核心实例与版本。
  -- MUST NOT 用“内核版本”指代整个合并区域。
- `REQ-CF-009` 已随数据面设置一并撤除，编号不复用。
- 既有 `Core database` 词条与“核心进程”语义冲突时，界面文案 MUST 使用“核心实例/数据面核心”表述，MUST NOT 使用“内核库”之类组合。
- Inputs：导航、tab 标签、区域标题、表头、空态与确认文案。
- Outputs：一致的用户可见术语。

### REQ-CF-013：核心制品来源与升级切流

- 核心实例 MUST 运行与 control 同一制品：自身版本的 release 镜像 MUST 取 control 所在容器的镜像 ID（`sha256:…`），部署侧 MUST NOT 再单独写死核心镜像。
- 该系统 MUST NOT 接受单独指定的核心镜像（环境变量或 Compose 值）：任何与 control 版本解耦的核心镜像都会让登记的 release 与实际运行的字节脱钩。MUST NOT 回退到 `:latest` 或不带标签的引用。
- 放置 MUST NOT 依赖镜像拉取或镜像 inspect：Docker 权限面按容器接口收窄（socket proxy `IMAGES=0`），创建 MUST 只用本地必然存在的引用。运营者登记的 tag 版本仍以 pull 记录的 digest 固定为 `<repository>@sha256:…`。
- 自身版本的 release MUST 把该镜像 ID 同时记入 digest 列；已存在的同版本行若指向不同字节，MUST 保留该行并记录告警，MUST NOT 因此阻断启动。
- 镜像 ID 无法解析 MUST 只关闭放置能力并记录告警，MUST NOT 阻断 API、SPA、Caddy 路由或启动。
- 存在正在接流的旧版本时，control 启动 MUST 以部署编排引入自身版本，由 reconcile tick 自动推进到 100% 并排空旧版本；MUST NOT 只做权重 0 的裸放置后留给内部权重接口手工提权。
- 首次启动（没有任何活跃实例）仍 MUST 直接放置，并在就绪后立即给满权重，不得因缺少来源版本而卡住。
- Inputs：control 自身版本与容器镜像、已登记 release、当前实例池。
- Outputs：release 行（镜像 ID）、core 容器、部署记录及其自动推进的权重。

## Composite Status Model

复合状态解决两个状态机在界面上并列显示的问题：部署状态机描述编排阶段，实例状态机描述容器生命周期；同一个版本只能有一个用户可见状态。

### 输入

- `relevant deployment`：若存在涉及该版本的非终态部署，取最新一条；否则取最近一条涉及该版本的终态部署。
- `role`：该版本在 `relevant deployment` 中是 `target`、`source` 或 `none`。
- `active`：该版本至少一个实例 `weight > 0`。
- `instance states`：该版本全部实例的容器状态集合。该字段承载运行时自己的词汇（`running`、`exited`、`dead` 等）与控制面写入的 `stopped`。
- `desired_state`：该版本全部实例的目标状态（`active` / `draining` / `retired`）。排水意图与容器状态是两个独立维度，判定同时需要两者。

### 复合状态列表（按优先级从上到下）

| #  | 状态           | chip   | 适用角色        | 判定                                                                                                                                                                                                                                                                                       |
| -- | -------------- | ------ | --------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| 1  | `failed`       | 失败   | any             | 相关部署为 `failed` 且版本是 target；或存在至少一个实例且全部实例容器状态为 `dead`（`retired` 行除外）；或该版本 `desired_state` 为 `active` 且全部实例容器状态不属于 `running`。排水中的实例停止属于正常排水，由状态 9 处理；来源版本在排水期崩溃（容器 `dead`）MUST 报失败，不得归入历史 |
| 2  | `rolling_back` | 回滚中 | target / source | 相关部署为 `rolling_back`                                                                                                                                                                                                                                                                  |
| 3  | `rolled_back`  | 已回滚 | target          | 最近相关部署为 `rolled_back`，且该版本没有正权重实例                                                                                                                                                                                                                                       |
| 4  | `draining`     | 排水中 | source / 无部署 | 相关部署为 `draining_old` 且版本是 source；或没有正权重实例且存在 `desired_state` 为 `draining` 且容器状态仍为 `running` 的实例。容器已停止的实例不再算作排水中，交由状态 9 处理                                                                                                           |
| 5  | `warming`      | 预热中 | target          | 相关部署为 `pending` / `warming` 且版本是 target                                                                                                                                                                                                                                           |
| 6  | `ready`        | 待切换 | target          | 相关部署为 `ready`，版本是 target，且没有正权重实例                                                                                                                                                                                                                                        |
| 7  | `shifting`     | 切换中 | target / source | 相关部署为 `shifting`，且版本是 target 或 source                                                                                                                                                                                                                                           |
| 8  | `serving`      | 接流中 | any             | 存在正权重实例                                                                                                                                                                                                                                                                             |
| 9  | `stopped`      | 已停止 | any             | 存在至少一个实例，没有正权重实例，且全部实例容器状态属于 `stopped` / `exited` / `created`                                                                                                                                                                                                  |
| 10 | `unused`       | 未部署 | any             | 该版本没有任何实例，且没有任何涉及该版本的部署记录。清理过的版本落在状态 11                                                                                                                                                                                                                |
| 11 | `historical`   | 历史   | any             | 未命中以上状态（包括未知后端值）                                                                                                                                                                                                                                                           |

### 组合规则

- `draining_old` MUST 映射为 `draining`；`completed` 不作为 chip：target 接流后显示 `serving`，source 排水后显示 `draining` / `stopped`。
- 多个活跃版本不会产生多个 chip：每个版本仍是自己的 `serving` 或 `shifting`，版级信息用文本显示“N 个活跃版本”。
- 未知部署或实例值 MUST 归入 `historical`。

### 复合状态机

```mermaid
stateDiagram-v2
    [*] --> unused
    unused --> warming: 创建目标版本部署
    warming --> ready: 实例就绪且权重为 0
    warming --> failed: 启动/健康检查失败
    ready --> shifting: target 首次获得正权重
    ready --> failed: 就绪超时
    serving --> shifting: 该版本成为进行中部署的 source
    shifting --> serving: target 达到 100% 且部署进入 draining_old
    shifting --> draining: source 权重归零
    shifting --> rolling_back: 触发回滚
    shifting --> failed: 无法应用权重/健康检查失败
    draining --> stopped: 在途与 spool 清零且容器停止
    draining --> failed: 排水失败或超时
    stopped --> historical: 清理完成（注册行与状态目录一并删除）
    stopped --> stopped: 清理被拒（缺排水后清零证明，注册行保留并记录阻塞原因）
    rolling_back --> rolled_back: target 回滚完成
    rolling_back --> serving: source 恢复权重
    rolling_back --> failed: 回滚失败
    serving --> warming: 新部署指向该版本
    serving --> failed: 实例全部退出运行且 desired_state 仍为 active
    failed --> warming: 重新部署
    rolled_back --> warming: 重新部署
    stopped --> warming: 新部署指向
    historical --> warming: 新部署指向
    serving --> historical: 版本退出接流且无相关部署
```

## Verification

### VER-CF-001

- Method：访问 `/admin/system-settings/core`，检查二级导航、tab 顺序、子路径与深链。
- covers: `REQ-CF-001`
- Pass condition：侧栏仅有“内核”一项；默认落在 `instances`；tab 依次为“部署进度”“核心实例与版本”；刷新与非默认 tab 深链保持选中；`部署记录` 不出现在 tab 与侧栏中。

### VER-CF-002

- Method：在未配置 fleet 的形态下打开内核页，并模拟读接口失败。
- covers: `REQ-CF-002`
- Pass condition：整页显示角色不支持空态；侧栏项仍可选；读失败显示错误态与重试，不显示“暂无数据”。

### VER-CF-003

- Method：使用含 `0.10.0`、`0.9.0`、同级版本、多实例与 11 个以上版本的 fixture 渲染版本清单，并做交互测试。
- covers: `REQ-CF-003`
- Pass condition：`0.10.0` 排在 `0.9.0` 之前；同级按登记时间降序；每页 10 个版本；活跃版本默认展开；轮询不改页码；主行与子行字段完整；空版本与空实例有明确空态。

### VER-CF-004

- Method：构造覆盖 11 个复合状态优先级的组合，断言每个版本恰好一个 chip。
- covers: `REQ-CF-004`
- Pass condition：每个版本只渲染一个 chip；未知值归入“历史”；chip 色调与状态匹配。

### VER-CF-005

- Method：对编排状态机做单元与集成测试，覆盖自动推进、阶段最短停留、超时失败、失败清理、回滚与并发部署拒绝。
- covers: `REQ-CF-005`
- Pass condition：状态只沿允许的边推进；阶段权重与最短停留生效；非终态部署唯一；失败或回滚后目标实例权重为 0 且来源版本重新接流，**包括失败发生在 `draining_old`（来源版本已被置零）的情形**；停止的实例不会让后续阶段被权重接口拒绝；无法凑满 100 权重时判 `failed` 而不是写入全零表；`rolling_back` 崩溃可由 tick 收敛；冲突路径返回可识别错误。

### VER-CF-006

- Method：使用多版本、多实例 fixture 渲染部署进度，切换两个口径并检查空态与回退。
- covers: `REQ-CF-006`
- Pass condition：轨道数随版本增长；口径切换生效；实际流量缺失时回退并提示；图例每个版本只有一个 chip；无数据时显示明确空态。

### VER-CF-007

- Method：渲染 `/core/deployments` 并测试分页与操作。
- covers: `REQ-CF-007`
- Pass condition：标题为“部署记录”；每页 10 条；显示保留上限说明；返回入口可用；切换权重与回滚仅在允许状态出现。

### VER-CF-008

- Method：对 8 个动作逐一验证阻塞规则、强制排水两段确认、提交中锁定与焦点还原。`切换权重` 与 `回滚` 位于部署记录页，其余动作位于内核页。
- covers: `REQ-CF-008`
- Pass condition：阻塞时按钮可聚焦但禁用并带原因；强制排水先核对再确认；提交中不可关闭；关闭后焦点回到触发按钮；缺证明的清理保留该实例并在回执中说明原因。

### VER-CF-010

- Method：请求 `/api/admin/core/*` 的未授权与已授权路径，并检查写操作审计。
- covers: `REQ-CF-010`
- Pass condition：未授权返回 403；已授权返回投影形状；写操作产生审计记录；fleet 未配置返回可识别不可用。

### VER-CF-011

- Method：模拟页面不可见与恢复，检查轮询行为。
- covers: `REQ-CF-011`
- Pass condition：不可见时暂停；恢复后继续；tab 与展开状态不被轮询改变。

### VER-CF-012

- Method：审阅导航、tab、表头、空态与确认文案。
- covers: `REQ-CF-012`
- Pass condition：术语与本文一致；不出现“内核版本”指代整个区域。

### VER-CF-013

- Method：在一个已有版本接流的库上把 control 升级到新版本，不设置任何核心镜像变量，观察 release 行、部署记录、权重与旧版本排水。
- covers: `REQ-CF-013`
- Pass condition：新版本 release 的镜像等于新 control 容器自身的镜像 ID，且 Docker 能直接以它创建容器；页面出现一条自动推进的部署；权重最终到 100、旧版本排水完成；不出现缺少核心镜像、拉取失败或缺权重的手工步骤。
