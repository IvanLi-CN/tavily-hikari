# 核心与控制面分离

> 本文件是长期需求合同。当前实现事实属于 `IMPLEMENTATION.md`，生命周期与变更引用属于 `HISTORY.md`。

## Context and Scope

- Context：当前单个 Axum 进程同时承载下游请求、上游转发、管理 API、用户控制台、充值、统计投影和后台调度。请求热路径与后台维护共享进程、PostgreSQL 连接池和发布窗口，导致管理查询/维护任务影响转发延迟，且任一侧更新都会重启整个业务入口。
- In scope：把系统拆成数据面 `core` 与控制面 `control` 两个可独立部署单元；定义边缘路由、职责边界、配置快照、用量 spool、配额租约、核心实例编排、平滑切流和回滚合同。
- Out of scope：具体数据库表结构调整、某个 UI 页面迁移、上游 Tavily 协议变化、计费价格策略变化、跨主机高可用和消息队列选型。

## Terms and Interfaces

- `data-plane core`：只承接客户端业务流量的 Rust 进程。负责下游认证、路由、上游调用、提交前重试、流式透传、配额预留和调用事件落盘。
- `control plane`：管理面 Rust 进程。负责 Web API、SPA、充值、记录与统计、公告、告警、后台调度、PostgreSQL、核心实例编排和配额权威账本。
- `edge`：项目内 Caddy HTTP 入口。按路径把数据面流量转发到核心池，把管理面流量转发到控制面；默认由外部 TLS 反向代理终止公网 TLS。
- `config snapshot`：控制面生成、带 `revision`、`config_schema_version`、`issued_at`、`expires_at` 和 `refresh_after` 的完整不可变配置。核心原子应用并加密缓存；`expires_at` 是硬有效期。
- `usage event`：核心在请求终态生成、包含计费与调用事实的不可变事件。控制面按 `event_id` 幂等摄入。
- `usage spool`：核心实例私有的追加式本地日志，只由该实例读写；控制面只通过心跳/状态观察摘要，不读取、不解析、不重放。
- `quota scope`：用户（`user`）与 Token（`token`）两个独立配额主体。每个 scope 可启用或停用；归属用户的 Token 当前业务上 token scope 为 unlimited，只由 user scope 限制。
- `quota metric`：每个启用 scope 内的 `credits`（小时/日/月 credits 窗口）、`raw_requests`（原始请求限频窗口）和 `business_calls`（1h 业务调用窗口）。
- `quota lease`：控制面按 scope 从权威账本划给核心的有限额度束，包含每个启用 scope 的 `lease_id`、授予 metric、窗口和过期时间；核心在调用上游前消费全部启用 scope 的租约。
- `core version`：一个精确镜像版本或 digest，连同协议版本、配置 schema 范围和能力列表登记。
- `core instance`：一个运行中的核心容器，拥有独立实例 ID、状态目录和心跳。
- `core deployment`：把一个 `core version` 以分阶段权重引入流量的编排记录。
- `placement`：核心实例所在的主机/运行时位置。当前是同机 Docker；合同允许未来同机多实例或跨机实例。
- `data endpoint`：控制面/边缘可访问的核心数据地址（host:port 或稳定 DNS）。Caddy 上游使用它，不假设容器本地 DNS。
- `control endpoint`：核心可访问的控制面地址；跨机时必须经私网、VPN 或 TLS/mTLS 可达。
- `drain`：权重归零、`/readyz` 失败、停止接收新请求并等待在途请求与 spool 清零的过程。
- Interfaces：`/internal/v1/meta`、`/internal/v1/register`、`/internal/v1/config`、`/internal/v1/usage/batch`、`/internal/v1/usage/bodies`、`/internal/v1/quota/lease`、`/internal/v1/heartbeat`、`/internal/v1/status`、`/internal/v1/drain`、`/internal/v1/affinity/{resolve,observe,invalidate}`。`/healthz` 与 `/readyz` 保持无版本路径。

## Target Architecture

### System context

```mermaid
flowchart LR
    Client["客户端 / SDK"] --> TLS["外部 TLS 反向代理"]
    TLS --> Caddy["Caddy 边缘入口"]
    Caddy -->|"/mcp, /api/tavily/*"| CorePool["核心池<br/>精确版本实例"]
    Caddy -->|"/api/*, /auth/*, /, /admin, /console"| Control["控制面"]
    CorePool -->|"直连或经 Xray"| Upstream["Tavily 上游"]
    Control -->|"SQL"| PG[("PostgreSQL<br/>core / observability / control")]
    Control -->|"Docker Engine API"| Docker["Docker / socket-proxy"]
    Docker --> CorePool
    Control -.->|"admin unix socket"| Caddy
    CorePool -.->|"config / usage / lease / heartbeat"| Control
    Prom["Prometheus"] -->|"/metrics"| Control
```

### Route ownership

| 路径                                                         | 归属    | 说明                                                        |
| ------------------------------------------------------------ | ------- | ----------------------------------------------------------- |
| `/mcp`, `/mcp/*`                                             | core    | MCP 转发、SSE、会话亲和；保留现有子路径拒绝行为。           |
| `/api/tavily/search`                                         | core    | Tavily HTTP 数据接口。                                      |
| `/api/tavily/extract`                                        | core    | Tavily HTTP 数据接口。                                      |
| `/api/tavily/crawl`                                          | core    | Tavily HTTP 数据接口。                                      |
| `/api/tavily/map`                                            | core    | Tavily HTTP 数据接口。                                      |
| `/api/tavily/research`                                       | core    | Tavily HTTP 数据接口。                                      |
| `/api/tavily/research/:request_id`                           | core    | Tavily Research 结果查询，属于数据面。                      |
| `/api/tavily/usage`                                          | control | 只读 token 用量视图，由控制面读取业务/观测数据。            |
| `/api/*` 其他                                                | control | 管理、用户控制台、公告、告警、充值、任务、设置、SSE、指标。 |
| `/auth/*`                                                    | control | LinuxDo OAuth 与登录回调。                                  |
| `/health`                                                    | control | 现有公开健康检查；核心使用 `/healthz`/`/readyz`。           |
| `/`, `/admin`, `/console`, `/login`, 静态资源、PWA、版本文件 | control | SPA 与站点身份。                                            |
| `/internal`, `/internal/*`                                   | edge    | 直接返回 404，不进入任何后端。                              |
| `/healthz`, `/readyz`                                        | 各自    | core 与 control 各自提供；Caddy 健康检查按上游使用。        |

### Responsibility boundary

| 能力                         | data-plane core | control plane |
| ---------------------------- | --------------- | ------------- |
| 下游 token 认证与状态判断    | 有              | 无            |
| 路由、亲和、Key 选择         | 有              | 只保存/失效   |
| 上游调用、提交前重试、SSE    | 有              | 无            |
| 配额预留与租约消费           | 有              | 权威账本      |
| 请求/计费事件生成            | 有              | 摄入与物化    |
| 请求日志、统计、告警、仪表盘 | 无              | 有            |
| 管理 API、用户控制台、SPA    | 无              | 有            |
| 充值、订单、公告             | 无              | 有            |
| PostgreSQL 访问              | 无              | 有            |
| 后台调度与维护投影           | 无              | 有            |
| 上游 Key 配额同步/对账       | 无              | 有            |
| 核心版本、实例、部署编排     | 无              | 有            |
| Docker Engine / Caddy 管理   | 无              | 有            |

### Quota scope matrix

| 场景                         | user scope | token scope | 实际执行                          |
| ---------------------------- | ---------- | ----------- | --------------------------------- |
| 归属用户的 Token（当前业务） | limited    | unlimited   | 只检查 user scope                 |
| 未绑定用户的 Token           | 不存在     | limited     | 只检查 token scope                |
| 两者都启用                   | limited    | limited     | 两个 scope 都检查，任一不足即拒绝 |
| scope 未启用                 | 视为无限制 | 视为无限制  | 不申请、不消费该 scope 的租约     |

### Request path and accounting

```mermaid
sequenceDiagram
    participant C as Client
    participant E as Caddy
    participant K as Core
    participant A as Control
    participant U as Upstream
    C->>E: POST /api/tavily/search
    E->>K: weighted route
    K->>K: snapshot auth + local lease reserve
    alt local lease insufficient
        K->>A: POST /internal/v1/quota/lease
        A-->>K: lease or 429
    end
    K->>U: upstream request
    U-->>K: response
    K->>K: append usage event to spool
    K-->>E: response
    E-->>C: response
    K->>A: POST /internal/v1/usage/batch
    A->>A: settle ledger and materialize records
```

### Fleet lifecycle

```mermaid
stateDiagram-v2
    [*] --> Registered
    Registered --> Warming: deploy exact image
    Warming --> Ready: config applied and /readyz
    Ready --> Canary: weight 10
    Canary --> Half: weight 50
    Half --> Full: weight 100
    Full --> Draining: superseded or rollback
    Draining --> Stopped: inflight zero and spool ack zero
    Stopped --> Pruned: grace and drain proof
```

### Failure and maintenance modes

| 场景                     | Core 行为                                                         | Caddy / Control                                                            |
| ------------------------ | ----------------------------------------------------------------- | -------------------------------------------------------------------------- |
| 意外断电/主机重启        | active 实例随 Docker 自动启动；有效缓存可直接 ready；spool 重放   | Caddy 恢复持久化数据路由；control 可后启动；过期缓存则数据 503             |
| 核心先启动、control 未起 | 使用未过期缓存；可独立 ready；不等待 control 推送                 | 数据路由可用；管理/API 不可用；control 起来后对账                          |
| control 意外崩溃         | 已运行实例继续服务；本地租约耗尽后 fail closed；spool 增长        | 管理/API 5xx；数据路由不受影响，直到配置过期                               |
| control 升级维护窗口     | 使用维护前签发的快照与预授予租约；租约耗尽后 fail closed          | 维护前刷新 `expires_at` 并预授予租约；窗口超过有效期或租约耗尽则数据面停止 |
| 核心崩溃                 | active 容器由重启策略拉起；spool 从 ack 重放；租约按 journal 恢复 | control 观察心跳缺口；不自动把未确认租约当成已结算                         |
| 排水/退役                | `desired_state` 禁止新请求；不因重启重新 ready                    | control 显式 stop；Caddy 权重为 0；spool 清零后才 prune                    |

### Placement compatibility

| 关注点    | 当前单机实现                     | 未来同机/跨机扩展                   | 合同约束                                                                       |
| --------- | -------------------------------- | ----------------------------------- | ------------------------------------------------------------------------------ |
| 生命周期  | 本地 Docker Engine API           | 主机 agent、远程 Docker、其他运行时 | registry 保存 `placement_id`/`host_id`/`runtime_ref`；生命周期 provider 可替换 |
| 边缘路由  | 本地 Caddy                       | 每主机 Caddy 或全局 LB              | Caddy upstream 用稳定 `data_endpoint`（DNS/静态地址），不绑定容器名或固定网络  |
| 控制通道  | control 可入站 push/status/drain | core 出站为主，control 入站可选     | `register` + 配置拉取 + 心跳响应是基线；push/status/drain 只是快路径           |
| 本地状态  | 每实例本地目录                   | 每主机本地目录                      | 不要求共享文件系统；control 不挂载/解析状态目录                                |
| 传输安全  | 私有 Docker 网络                 | 跨机私网/VPN/mTLS                   | 跨机 MUST 使用 TLS/mTLS 或受控私网；bearer token 仍必需                        |
| 配额/亲和 | 全局账本 + 每实例租约            | 不变                                | 跨机仍按 user/token scope 租约；affinity resolve/observe 不变                  |
| 时钟      | 同机                             | 多主机                              | 依赖 NTP；租约/快照使用绝对时间，控制面容忍有界偏差                            |

### Data exchange summary

| 方向           | 内容                                                                    | 语义/幂等                                       | Core 侧落点                      |
| -------------- | ----------------------------------------------------------------------- | ----------------------------------------------- | -------------------------------- |
| control → core | 完整配置快照（token 哈希/限额、Key、路由、设置、隐私、代理、retention） | revision + hash；原子切换；`expires_at` 硬过期  | 内存快照 + 加密 current/previous |
| control → core | 按 user/token scope 的租约授予/拒绝、亲和失效、排水                     | `request_id`/revision；scope 分别消费；租约 TTL | 租约 journal、亲和内存缓存       |
| core → control | register/meta、配置拉取、心跳/状态                                      | 只读/覆盖；心跳摘要 spool/租约/在途             | 无长期落盘；日志与指标           |
| core → control | 用量批次：request、lease settlement、key health、affinity observe       | `batch_id`/`event_id`；`202` 代表 PG 已提交     | usage spool                      |
| core → control | 可选正文批次                                                            | `event_id`；失败不阻塞元数据                    | 加密 body spool                  |
| core → control | 租约申请、亲和 resolve                                                  | `request_id`；150–200ms 超时；租约/策略降级     | 租约 journal、亲和缓存           |

### Core local state summary

| 层 | 数据                             | 形式/位置                          | 生命周期/上限                               |
| -- | -------------------------------- | ---------------------------------- | ------------------------------------------- |
| L0 | 请求上下文、上游连接、在途预留   | 进程内存                           | 请求/流结束；不持久化                       |
| L1 | 当前配置快照与索引               | 内存 `Arc<Snapshot>`               | 当前 revision；旧引用随在途请求释放         |
| L2 | current/previous 配置缓存        | `config/*.enc` + `meta.json`       | 原子替换；最多两份；`expires_at` 后不得服务 |
| L3 | 用量元数据事件                   | `spool/usage/*.jsonl` + ack        | 直到 `202`；24h/8 GiB；段 64 MiB；可重放    |
| L4 | 可选正文载荷                     | `spool/bodies/*.enc` + ack         | 直到正文 `202`；24h/2 GiB；可独立淘汰       |
| L5 | 租约 grant/consume/settle/expire | `leases/leases.jsonl` + checkpoint | TTL 10m；终态后 1h；64 MiB；周期 compact    |
| L6 | 亲和缓存                         | 内存 LRU                           | 正 5m/负 30s；100k；invalidate              |
| L7 | 原始限频、Key 冷却/健康          | 内存                               | 5m 窗口；5–30m 冷却；到期 GC                |
| L8 | 日志与内部指标                   | stdout/stderr + 内存               | 部署轮转；不是事实                          |
| L9 | 人工 override                    | `override.json`                    | 直到删除；高优先级告警；不改受控状态        |

完整字段与错误码见 [交换协议](./contracts/exchange-v1.md)，磁盘格式、恢复顺序与清理规则见 [Core 状态布局](./contracts/core-state.md)。

## Requirements

### REQ-CCP-001：数据面与控制面成为独立部署单元

- 系统 MUST 提供 `core` 与 `control` 两个可独立构建、发布、重启和回滚的进程/镜像；生产数据请求不得经过管理面进程。
- `edge` MUST 按路径把 `/mcp` 与 `/api/tavily/*` 数据路由送到核心池，把其余管理/站点路由送到控制面。
- `edge` MUST 在 `/api/tavily/*` 前缀之前精确匹配 `/api/tavily/usage` 并交给控制面，避免只读用量视图进入数据面。
- 核心池无可用实例时，数据路由 MUST 以 503 fail closed；控制面 MUST 继续提供管理面与静态站点。
- 控制面更新 MUST NOT 中断已建立的核心数据流；核心更新 MUST 通过边缘切流完成，不得停止整个业务入口。

### REQ-CCP-002：核心独占请求数据路径

- 核心 MUST 完成下游 token 认证、用户与 token 配额 scope 判断、路由与亲和、上游 Key 选择、上游调用、提交前重试、流式提交闸门和透传。
- 核心 MUST 在调用上游前完成配额预留，并在请求终态生成计费与调用事件。
- 核心 MUST 维护实例内 MCP/API 路由亲和缓存；缓存缺失时在有限超时内向控制面 `resolve`，失败按快照策略降级；终态成功异步 `observe`，控制面 MUST 能 `invalidate`。
- 核心 MUST 按快照中的上游 Key 状态和最近配额预算选择 Key，并把 Key 健康/配额增量写入事件；控制面 MUST 以上游 usage 和 432 对账，上游 432 是硬权威。
- 核心 MUST NOT 提供管理 API、用户控制台、SPA、充值、订单、公告、统计、告警、后台调度或 PostgreSQL 访问。
- 核心 MUST 只暴露数据路由、内部协议路由、健康/就绪和私有运行指标。

### REQ-CCP-003：控制面独占管理、记录与编排

- 控制面 MUST 提供现有 `/api/*` 管理/用户/公开接口、`/auth/*`、SPA、充值、订单、公告、日志、统计、告警和公开指标。
- 控制面 MUST 提供由摄入事件驱动的实时 SSE 更新；核心不得持有管理/用户 SSE 订阅。
- 控制面 MUST 是 PostgreSQL 中业务事实、派生观测和新的 `control` schema 的唯一写入者。
- 控制面 MUST 生成配置快照、摄入用量事件、维护权威配额账本并签发租约。
- `control` schema MUST 至少承载核心版本、实例、部署阶段、配置 revision、用量批次和租约记录；这些记录不代替 `core` 业务事实或 `observability` 派生事实。
- 控制面 MUST 拥有上游 Key 配额同步、周期对账、日志保留/GC、统计投影和所有后台任务。

### REQ-CCP-004：配置以不可变快照下发

- 快照 MUST 包含 `revision`、`protocol_version`、`config_schema_version`、能力列表、`issued_at`、`expires_at`、`refresh_after`、签名状态和完整配置对象；配置至少覆盖下游 token 哈希、用户绑定、token scope 模式与限额、user scope 限额、上游 Key、路由/亲和、上游地址与隐私、出站代理、请求限额、可信客户端 IP 和日志保留策略。
- 快照有效期 `expires_at - issued_at` 默认 30 分钟，可部署配置；`refresh_after` 默认在有效期过半时触发刷新。
- 核心 MUST 在单个请求开始前看到一份完整快照；应用 MUST 原子切换，不得出现半更新状态。
- 快照 MUST 支持条件拉取（`ETag`/`304`）和幂等 `PUT`；revision 过期或内容冲突 MUST 返回 409，schema/协议不兼容 MUST 返回 409。
- 核心 MUST 使用部署注入的实例密钥加密缓存快照；控制面短时不可用时，已加载且未过期的快照继续服务。
- `expires_at` 是硬有效期。控制面在 `refresh_after` 后应刷新；到期仍未刷新时，核心 MUST 停止接受新数据请求并让 `/readyz` 失败，已有在途请求可完成。
- 过期快照可以保留用于诊断/回滚，但 MUST NOT 用于新请求；无有效缓存或缓存已过期且控制面不可达的冷启动 MUST NOT 就绪。

### REQ-CCP-005：用量事件先落核心 spool，再由控制面幂等摄入

- 核心 MUST 为请求终态生成不可变 `usage event`，包含请求/尝试标识、实例与版本、下游 token、请求 kind、上游 Key、端点、结果、延迟、credits、Key 效果和租约结算信息。
- 非流式请求 MUST 在响应写出前、流式请求 MUST 在终态事件后把事件追加到实例私有 spool；spool MUST 有连续 `seq`、确认位点、段轮转和崩溃重放。
- spool 追加失败 MUST NOT 把已成功的上游响应改成错误；核心 MUST 计入丢弃指标并保持已预留租约不被错误返还。
- 控制面 MUST 以 `event_id`/`batch_id` 幂等摄入；只有 PostgreSQL 事务提交后才返回 `202`。批量中的单条永久错误 MUST 可定位，核心隔离后重发其余事件。
- 控制面 MUST NOT 读取、解析、搬运或重放核心 spool；已停止实例由兼容核心重启后自行重放。
- spool MUST NOT 保存上游 Key 明文、下游 token 明文或未经配置允许的正文。

### REQ-CCP-006：配额由控制面授权、核心消费租约

- 控制面 MUST 维护 user 与 token 两个 scope 的权威配额账本；每个 scope 分别覆盖 `credits`、`raw_requests` 和 `business_calls`。
- 归属用户的 Token 当前业务上 token scope MUST 为 unlimited，只执行 user scope；未绑定用户的 Token 只执行 token scope；两者都启用时 MUST 同时执行。
- 核心 MUST 在调用上游前对每个启用 scope 从本地租约预留预期额度；任一 scope 本地不足时 MUST 在有限超时内请求控制面签发该 scope 的租约。
- 控制面 MUST 在事务中检查所有启用 scope；任一 scope 不足时返回 429 或结构化拒绝，核心不得继续调用上游。
- 租约 MUST 按 scope 返回唯一 ID、授予 metric、窗口和过期时间；每个 scope 的 `granted` 不得小于 `requested`，核心不得跨 scope 或跨 metric 借用；结算后按 scope 返还未使用额度。
- 租约的 `expires_at` MUST NOT 晚于当前配置快照的 `expires_at`；配置过期后不得凭未过期租约继续接受新请求。
- 已签发租约 MUST 在控制面重启后继续有效到过期；控制面不得因重启回收有效租约，也不得把对账调整重复计入已预留额度。
- 未确认结算的过期租约 MUST 按保守方式处理，不得无证据返还额度；任何路径都不得产生无界超额消费。
- 控制面不可达且本地租约不足时，核心 MUST fail closed；不得以“控制面不可用”为理由无限放行计费请求。
- 原始请求限频可以继续使用实例内近似窗口，但不得替代任何启用 scope 的最终租约。

### REQ-CCP-007：调用记录与统计最终一致

- 核心事件 MUST 是请求事实的写入来源；控制面 MUST 负责物化请求日志、token 日志、配额桶、统计投影、告警和仪表盘。
- `event_id` MUST 是跨进程关联键；控制面物化后的行 ID 是控制面本地实现细节，不得要求核心预知或复用。
- 管理/用户查询 MUST NOT 读取核心 spool，也不得要求核心提供查询模型。
- 控制面响应 MUST 暴露足够的摄入新鲜度或延迟语义；不得把尚未摄入的事件伪装成已完成统计。
- 正文保留、脱敏、保留期和 GC MUST 继续由控制面配置与执行；核心只按快照中的策略写入允许的正文片段。
- 事件重放、重复批次和迟到事件 MUST 幂等，不得重复计费或重复累加统计。

### REQ-CCP-008：控制面编排核心版本与实例

- 控制面 MUST 登记核心版本：精确镜像 tag 或 digest、协议版本、配置 schema 范围、能力列表和构建信息；`latest` MUST NOT 作为核心版本。
- 控制面启动或升级 MUST 登记自身发布版本，并在该版本没有运行中/预热中实例时幂等部署同版本核心；镜像拉取或启动失败 MUST 保持控制面健康并让旧核心继续承载流量。
- Compose MUST 声明 PostgreSQL、socket-proxy、control、Caddy 和可选 Xray；MUST NOT 声明常驻 core service。
- 使用 Compose 部署时，新建核心容器 MUST 标记实际 Compose 项目与 `core` 服务名；MUST NOT 注册为由 Compose 收敛的实例。启动前 MUST 核对 Docker 实际标签，拒绝任何带 Compose 配置哈希或归属不符的容器。
- 整栈下线 MUST 复用启动时的 Compose 项目。该栈的全部核心（含未标记的旧实例）MUST 在停止控制面和 Caddy 前摘流、排空在途请求并确认未上报的 spool 已清零；无法证明排空时 MUST NOT 移除实例。移除 Compose 网络前 MUST 同时检查目标 fleet 的容器引用、项目标签与 Core 网络，且不得清理其他项目的核心。
- 控制面 MUST 通过当前 placement provider（单机实现为 Docker Engine API）创建、启动、停止和删除核心实例，并为每个实例挂载独立状态目录；provider 替换不得改变核心协议。
- active 核心容器 MUST 使用能在主机/ Docker daemon 重启后自动恢复的运行策略（`unless-stopped` 或等价策略）；控制面 MUST 在排水/退役前发送 drain 并由核心持久化 `desired_state`，随后显式 stop，不能让已退役实例因重启重新接流量。
- 核心启动时 MUST 先读 `desired_state`：`active` 才可 ready；`draining`/`retired` MUST 保持 not-ready 且不得接新请求。控制面启动时 MUST 对账数据库与实际 runtime 状态。
- 核心容器 MUST NOT 加入数据库网络，MUST NOT 挂载 Docker socket、Caddy 管理目录或数据库凭据。
- 自动清理 MUST 只在实例已停止、权重为零、在途为零、spool 已确认清零且经过宽限期后执行；未满足条件时保留状态目录并告警。

### REQ-CCP-009：Caddy 负责多实例平滑切流

- Caddy MUST 对数据路由使用加权上游，并在配置变化时通过管理 socket 原子加载完整配置；MUST NOT 使用内容不感知的重试。Caddy 管理面 MUST 只支持 Unix socket，不监听 TCP 管理端口。
- Caddy MUST 对 MCP/SSE 数据路由关闭响应缓冲并保持长连接刷新；配置重载不得切断已在途数据流。
- Caddy MUST 持久化已加载的数据路由，并在主机/自身重启后恢复；已配置的数据路由 MUST NOT 以 control healthy 作为启动前提。
- 外部 TLS 反向代理 MUST 保留公开 Host 并关闭响应缓冲，否则不得作为 SSE 生产入口。
- 新版本 MUST 以权重 0 加入；只有 `/readyz` 通过、配置 revision 一致、spool 已挂载后才可提升权重。
- 默认阶段 MUST 为 `0 → 10 → 50 → 100`，每阶段有最短观察时间；回滚 MUST 只通过权重调整完成。
- 排水 MUST 先把权重归零，再让 `/readyz` 返回 503；MUST 等待在途请求自然结束，长流不得被配置重载切断。
- 最后一批实例退役时 MUST 先把数据路由切到 503，不能依赖单上游池的权重 0。
- 控制面 MUST 能观察每个实例的权重、在途、spool 未确认量、配置 revision 和最后心跳。

### REQ-CCP-010：网络、认证与密钥边界

- 网络 MUST 至少分为 `edge`、`core-control`、`data`；核心只加入 `edge` 与 `core-control`，控制面加入 `edge`、`core-control`、`data`，PostgreSQL 与 socket-proxy 只加入 `data`。
- 如启用 Xray，核心 MUST 只通过专用 `egress` 网络访问 SOCKS5 入站；Xray 管理面 MUST 只在控制面可达的 `xray-control` 网络暴露。
- `/internal/v1/*` MUST 使用独立 bearer token、协议版本头和请求 ID；比较 MUST 常量时间。
- 配置快照 MUST 支持 `off`/`warn`/`enforce` 签名模式；enforce 下无效签名 MUST 拒绝应用。
- 核心缓存和快照中的上游密钥 MUST 加密；日志、错误、指标和事件 MUST NOT 包含 token/Key 明文、代理凭据或管理 Cookie。
- 管理登录、充值密钥、Passkey、OAuth secret 和数据库凭据 MUST 只存在于控制面。
- Caddy 管理 socket、Docker socket/proxy 和 PostgreSQL MUST NOT 被核心挂载或访问。
- 核心运行指标 MUST 只在内部网络可达；外部 Prometheus 的唯一抓取目标 MUST 是控制面 `/metrics`。

### REQ-CCP-011：协议与配置版本可协商

- 内部协议 MUST 使用主版本路径 `/internal/v1/...`；`protocol_version` 管线路、信封和错误格式，`config_schema_version` 管配置字段与语义，两者独立协商。
- 核心 MUST 通过 `/internal/v1/meta` 声明最高协议版本、配置 schema 范围、能力和构建信息；心跳只重复声明能力，不重复 schema 范围。
- 控制面 MUST 取双方都支持的最新 schema 渲染快照；无交集或缺少所需能力时 MUST 拒绝该实例接流量。
- 同一主版本 MUST 只做向后兼容增量；未知对象字段可忽略，未知安全/路由/认证枚举 MUST 拒绝。
- 滚动升级期间新旧核心 MUST 可同时接流量；旧版本不得收到其未声明能力对应的语义。

### REQ-CCP-012：运行指标与告警边界

- 控制面 MUST 暴露核心版本、实例状态、权重、在途、spool 未确认量、租约拒绝、配置 revision、摄入延迟和按核心版本的请求/错误/延迟指标。
- 指标标签 MUST 限制在低基数维度；MUST NOT 使用 token、Key、请求 ID、URL、SQL、正文或任意错误文本作为标签。
- spool 未确认量持续增长、租约拒绝异常、配置 revision 不一致、控制面摄入停滞或核心心跳丢失 MUST 可告警。
- 核心内部 `/metrics` 只用于调试，不作为外部抓取合同，也不得成为第二套计费事实。

### REQ-CCP-013：断电、控制面故障与维护窗口

- 主机意外断电或 Docker daemon 重启后，`active` 核心 MUST 能独立启动；只要本地配置缓存存在且未超过 `expires_at`，核心 MUST 不等待 control 即可 ready 并服务。
- 控制面意外崩溃 MUST NOT 主动停止已运行核心；核心继续使用有效配置和本地租约，spool 继续增长；本地租约耗尽或配置过期后 MUST fail closed。
- 计划中的 control 升级/维护 MUST 在窗口开始前签发覆盖窗口加安全余量的 `expires_at`；若窗口超过快照有效期，数据面 MUST 停止新请求，不得无限期使用旧配置。维护期间的请求容量同时受本地租约限制；control MUST 预授予足够租约或明确接受租约耗尽后的 fail closed。
- Caddy MUST 在 control 不可用时继续服务已持久化的数据路由；control 恢复后 MUST 对账并原子更新权重，不得要求数据面重启。
- `draining`/`retired` 核心在重启后 MUST NOT 重新 ready；control MUST 通过 `desired_state` 和显式 stop 防止自动复活。
- control 恢复后 MUST 先对账实例与实际 runtime 状态，再拉取/推送新配置；核心 MUST 重放 spool 并结算未确认租约，不得把未确认租约占成已完成。

### REQ-CCP-014：浏览器可见 API 保持兼容

- 控制面 MUST 保持现有浏览器可见路径、方法、请求/响应 DTO、SSE 事件名、Cookie、状态码和静态/PWA 路由；Caddy 的路径分流 MUST 对浏览器透明。
- 本次拆分 MUST NOT 要求修改生产前端业务代码或重新设计页面；生产 SPA 仍由 control 提供，路径与同源关系不变。
- 本地开发如需同时运行 core/control，Vite proxy 可以按路径拆分 target；这属于开发配置，不是业务 UI 改动。
- 任何无法保持兼容的 API 变化 MUST 走显式版本化/迁移，不得静默改字段或状态码。

### REQ-CCP-015：Placement 可替换，不阻断同机/跨机扩展

- 控制面 MUST 将实例的 `placement_id`、`host_id`、`runtime_ref` 和 `data_endpoint` 与核心协议解耦；Caddy/边缘 MUST 使用稳定 `data_endpoint`（DNS/静态地址），不得依赖本地容器 DNS。实例重启后地址变化时，MUST 在恢复接流量前更新 registry 和边缘配置。
- 基线控制通道 MUST 以 core 出站 `register` + 配置拉取 + 心跳响应为主；control → core 的 config push、status、drain、affinity invalidate 只是可选快路径，不能成为跨机/NAT 的正确性前提。
- 每实例状态目录 MUST 保持主机本地，不要求共享文件系统；跨机实例丢失时沿用租约保守结算和 spool 重放规则。
- 生命周期 provider MUST 可替换为本地 Docker、主机 agent、远程 Docker 或其他运行时；替换不得改变 register/config/usage/quota/affinity 协议。
- 跨机控制与数据链路 MUST 使用 TLS/mTLS 或受控私网/VPN；租约/快照使用绝对时间，部署 MUST 依赖 NTP。

## Verification

### VER-CCP-001

- Method：检查 Caddy 配置与端到端路由，分别请求 `/mcp`、`/api/tavily/search`、`/api/tavily/usage`、`/api/summary`、`/`、`/admin` 和 `/internal/v1/meta`。
- covers: `REQ-CCP-001`
- Pass condition：数据路由只进入核心，管理路由只进入控制面，`/internal/*` 返回 404；核心池为空时数据路由返回 503，控制面仍可访问。

### VER-CCP-002

- Method：在无 PostgreSQL 凭据、无 Docker socket、无 Caddy 管理目录的环境中启动核心，扫描其路由与进程依赖；覆盖亲和缓存命中、resolve 超时、observe 和 invalidate，以及上游 Key 配额/432 对账。
- covers: `REQ-CCP-002`
- Pass condition：核心可完成 mock upstream 的 MCP/HTTP 请求；不存在管理/用户/充值/SPA/调度路由；到 PostgreSQL 的连接失败且不影响请求处理；亲和缺失按快照降级且不阻塞请求；Key 健康事件可被控制面对账。

### VER-CCP-003

- Method：覆盖首次拉取、条件 `304`、控制面推送、过期 revision、schema 不兼容、缓存冷启动、控制面断开、`expires_at` 前后和恢复。
- covers: `REQ-CCP-004`
- Pass condition：快照原子切换，无半更新；不兼容返回 409；未过期缓存可继续服务；到期后停止新请求且 `/readyz` 失败，在途请求可完成；无缓存/过期缓存冷启动不就绪；恢复后 revision 收敛。

### VER-CCP-004

- Method：在请求终态后强制杀进程、重启实例、重复批次、注入单条非法事件、填满 spool 和断网。
- covers: `REQ-CCP-005`
- Pass condition：已确认事件不重复计费；未确认事件可重放；非法事件可隔离；spool 容量策略有界并计数；控制面从不读取 spool。

### VER-CCP-005

- Method：多个核心实例并发请求，覆盖 user-bound token（token unlimited）、未绑定 token、user/token 双启用、credits 边界、小时/日/月窗口、业务调用次数、租约过期、控制面重启/断开/恢复和期间对账调整。
- covers: `REQ-CCP-006`
- Pass condition：user-bound token 只消费 user scope，不因 token unlimited 生成 token 租约；未绑定 token 只消费 token scope；双启用时任一 scope 不足即拒绝；总消费不超过权威额度；拒绝返回 429；已签发租约在控制面重启后继续有效；未结算租约不会无证据返还；控制面不可达且无租约时 fail closed；恢复后账本与对账调整收敛且不重复扣减。

### VER-CCP-006

- Method：从核心事件摄入到控制面，检查请求日志、token 日志、配额桶、统计投影、告警、正文保留和重复/迟到事件。
- covers: `REQ-CCP-007`
- Pass condition：查询结果与事件一致且幂等；新鲜度可见；正文按配置保留/脱敏/删除；核心不提供查询模型。

### VER-CCP-007

- Method：部署新版本，执行 0/10/50/100 切流、长 SSE 排水、回滚、空池、控制面 SSE 更新和自动清理；分别检查干净镜像和容器继承 Compose 配置哈希的创建流程。用非默认 Compose 项目验证拆栈，覆盖仍有在途或 spool 未清零的核心、未标记且已断网的旧核心和无残留的空栈。
- covers: `REQ-CCP-008`, `REQ-CCP-009`
- Pass condition：切流期间无 5xx；长流不被切断；回滚只改权重；空池 fail closed；管理/用户 SSE 由控制面摄入事件驱动；未满足 spool 清零时拒绝清理。带 Compose 配置哈希的容器不启动。拆栈只作用于启动时指定的项目；未经确认排空时不移除核心，有残留时不删除网络。

### VER-CCP-008

- Method：网络隔离测试、错误/缺失内部 token、无效配置签名、日志/指标/事件泄露扫描。
- covers: `REQ-CCP-010`
- Pass condition：核心无法访问数据库/Docker/Caddy 管理面；未授权内部请求被拒绝；enforce 下无效签名不应用；输出中无明文秘密。

### VER-CCP-009

- Method：构造两个配置 schema 版本和不同能力集合的核心，执行混合版本部署与请求。
- covers: `REQ-CCP-011`
- Pass condition：控制面按交集渲染；无交集/缺能力返回 409；旧核心不接收未声明能力语义；滚动期间请求可继续。

### VER-CCP-010

- Method：在 mock upstream 下对比拆分前后同 cohort 的成功请求 P95、吞吐、控制面管理查询并发和后台维护并发；统计核心每请求 PostgreSQL 查询数。
- covers: `REQ-CCP-001`, `REQ-CCP-002`, `REQ-CCP-003`
- Pass condition：核心热路径 PostgreSQL 查询数为零；管理/维护负载不再改变核心延迟分布；稳定无关场景 P95 回归不超过 5%；失败样本单独报告。

### VER-CCP-011

- Method：检查迁移前后路径、数据库 schema、滚动升级、回滚和 spool 格式兼容。
- covers: `REQ-CCP-001`, `REQ-CCP-008`, `REQ-CCP-011`
- Pass condition：现有 `/mcp` 与 `/api/tavily/*` 客户端无感；业务数据不重写；旧镜像可回滚；spool v1 可被兼容核心重放。

### VER-CCP-012

- Method：抓取控制面 `/metrics`，检查核心版本/实例/权重/在途/spool/租约/摄入指标与标签。
- covers: `REQ-CCP-012`
- Pass condition：所需指标存在且标签低基数；spool 增长、租约拒绝、revision 不一致和心跳丢失可触发告警；无敏感标签。

### VER-CCP-013

- Method：模拟主机断电重启、仅启动 Caddy + 核心、有效/过期配置缓存、control 崩溃、计划维护窗口、draining/retired 实例重启和 control 恢复。
- covers: `REQ-CCP-013`
- Pass condition：active 核心在无 control 时用有效缓存独立 ready；过期缓存返回 503；control 崩溃不主动停核心，数据面在有效期/租约内继续；维护窗口超过 `expires_at` 后数据面停止；Caddy 恢复持久化数据路由；draining/retired 重启后不 ready；control 恢复后对账、重放 spool 并结算租约。

### VER-CCP-014

- Method：对比拆分前后浏览器可见的 `/api/*`、`/mcp`、`/api/tavily/*`、SSE、Cookie、静态资源和 PWA 请求/响应；构建生产 SPA 并检查业务源码 diff。
- covers: `REQ-CCP-014`
- Pass condition：路径、方法、DTO、SSE 事件名、Cookie、状态码和静态/PWA 路由一致；生产业务前端代码无改动；仅允许 Vite dev proxy 的开发配置变化；Caddy 分流对浏览器透明。

### VER-CCP-015

- Method：模拟 NAT 后的远程核心、control 不可入站、远程 `data_endpoint` 路由、主机 agent 重启、实例状态丢失和跨机 TLS/mTLS。
- covers: `REQ-CCP-015`
- Pass condition：远程核心仅靠 outbound register/pull/heartbeat 即可注册、获取配置、上报用量和接收 desired_state；control 不要求入站；Caddy/边缘按 data_endpoint 转发；状态目录无共享文件系统依赖；provider 替换不改协议；跨机链路有 TLS/mTLS 或受控私网。

## Related ADRs

- [ADR 0013: Split the data plane from the control plane](../../adr/0013-core-control-plane-split.md)

## Visual Evidence

- None

## References

- `./IMPLEMENTATION.md`
- `./HISTORY.md`
- `./contracts/README.md`
- `./contracts/external-api-v1.md`
- `./contracts/exchange-v1.md`
- `./contracts/core-state.md`
- `./contracts/quality-gates.md`
- `./contracts/fixtures/README.md`
- `../../../CONTEXT.md`
- `../../../README.md`
