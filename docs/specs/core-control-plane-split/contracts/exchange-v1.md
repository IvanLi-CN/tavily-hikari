# Core / Control 交换协议 v1

## 范围与通用合同

- 传输：内部 HTTP/1.1 或 HTTP/2，JSON UTF-8；只在 `edge`/`core-control` 网络内使用，不经 Caddy 公网入口。
- 认证：`Authorization: Bearer <CORE_CONTROL_TOKEN>`，常量时间比较。
- 通用头：`X-Hikari-Protocol-Version: 1`、`X-Hikari-Request-Id`（UUIDv7，重试保持不变）、`X-Hikari-Instance-Id`。
- 通用信封（用量/心跳）：`protocol_version`、`message_id`、`sent_at`、`type`、`instance_id`、`payload`。配置接口直接使用配置对象，不套信封。
- 错误体：`{ "protocol_version": 1, "code": "...", "message": "...", "retryable": false, "details": {} }`。固定错误码至少包括 `unauthorized`、`incompatible_version`、`unsupported_feature`、`stale_revision`、`invalid_payload`、`quota_exhausted`、`unavailable`、`not_found`、`draining`。
- 幂等键：配置使用 `revision + 内容哈希`；租约/亲和使用 `request_id`；用量使用 `event_id`/`batch_id`；正文使用 `event_id`。
- 正文上限与超时：

| 接口/消息       | 请求上限      | 超时   | 重试                                       |
| --------------- | ------------- | ------ | ------------------------------------------ |
| 配置快照        | 8 MiB         | 5 s    | 条件拉取/推送；幂等 revision               |
| 用量批次        | 4 MiB/1000 条 | 10 s   | 相同 `batch_id`/`event_id`                 |
| 正文批次        | 32 MiB        | 15 s   | 相同 `event_id`                            |
| 心跳/状态       | 64 KiB        | 5 s    | 下一次覆盖                                 |
| 租约            | 8 KiB         | 150 ms | 请求内不重试；相同 `request_id` 可安全重放 |
| 亲和 resolve    | 8 KiB         | 200 ms | 缺失/超时按快照策略降级                    |
| 亲和 invalidate | 64 KiB        | 2 s    | 相同 revision 幂等                         |
| 排水/状态查询   | 8 KiB         | 5 s    | 可重复                                     |

## 端点总表

| 方法与路径                              | 方向           | 作用                         | 幂等键                |
| --------------------------------------- | -------------- | ---------------------------- | --------------------- |
| `GET /internal/v1/meta`                 | control → core | 发现协议/schema/能力/构建    | 只读                  |
| `POST /internal/v1/register`            | core → control | 注册实例并上报 meta          | `instance_id`         |
| `GET /internal/v1/config`               | core → control | 条件拉取完整配置快照         | `If-None-Match`       |
| `PUT /internal/v1/config`               | control → core | 推送完整配置快照             | `revision + hash`     |
| `POST /internal/v1/heartbeat`           | core → control | 上报状态与 spool/租约摘要    | 下一次覆盖            |
| `GET /internal/v1/status`               | control → core | 查询在途、排水、spool 与配置 | 只读                  |
| `POST /internal/v1/drain`               | control → core | 进入排水状态                 | `request_id`          |
| `POST /internal/v1/usage/batch`         | core → control | 上报请求/计费/Key/亲和事件   | `batch_id`/`event_id` |
| `POST /internal/v1/usage/bodies`        | core → control | 上报可选正文载荷             | `event_id`            |
| `POST /internal/v1/quota/lease`         | core → control | 申请 user/token scope 额度   | `request_id`          |
| `POST /internal/v1/affinity/resolve`    | core → control | 查询跨实例亲和绑定           | `request_id`          |
| `POST /internal/v1/affinity/invalidate` | control → core | 失效本地亲和缓存             | `revision`            |

## 典型交换时序

```mermaid
sequenceDiagram
    participant K as Core
    participant A as Control
    Note over K: 主机重启后可先用未过期缓存 ready
    Note over K,A: 启动/配置
    K->>A: POST /internal/v1/register (meta)
    A->>K: GET /internal/v1/meta
    K-->>A: protocol/schema/features/build
    A->>K: PUT /internal/v1/config (revision 42)
    K-->>A: applied_revision 42
    K->>A: POST /internal/v1/heartbeat (ready)
    Note over K,A: 请求租约与用量
    K->>A: POST /internal/v1/quota/lease
    A-->>K: granted scopes (user/token)
    K->>A: POST /internal/v1/usage/batch (request + settlement)
    A-->>K: 202 (PostgreSQL committed)
    Note over K,A: 排水
    A->>K: POST /internal/v1/drain
    K-->>A: status inflight=0, spool.unacked_events=0
```

## Control → Core

### 配置快照

`PUT /internal/v1/config` 请求体即快照；`GET` 响应相同。核心返回：

```json
{
  "protocol_version": 1,
  "instance_id": "0193...",
  "applied_revision": 42,
  "config_schema_version": 1,
  "signature_state": "valid",
  "config_source": "control"
}
```

快照顶层字段：

| 字段                    | 必需 | 说明                                                                                           |
| ----------------------- | ---- | ---------------------------------------------------------------------------------------------- |
| `protocol_version`      | 是   | 当前为 `1`。                                                                                   |
| `config_schema_version` | 是   | 核心与 control 协商后的 schema。                                                               |
| `revision`              | 是   | 单调递增；核心按它原子切换。                                                                   |
| `issued_at`             | 是   | UTC RFC3339；快照签发时间。                                                                    |
| `refresh_after`         | 是   | 建议刷新时间；核心在此之前主动拉取/接受推送。                                                  |
| `expires_at`            | 是   | 硬有效期；到期后核心不得接受新数据请求，`/readyz` 失败。                                       |
| `signature`             | 否   | `sha256=<hex>`；HMAC-SHA256(`CORE_CONFIG_SIGNING_KEY`, 原始字节)。                             |
| `features`              | 是   | 本快照依赖的核心能力列表。                                                                     |
| `lease_policy`          | 是   | 租约块大小、TTL、控制面超时、本地最大持有量。                                                  |
| `tokens[]`              | 是   | 下游 token 的哈希、启用状态、用户绑定、token scope 模式（limited/unlimited）、限额与限频参数。 |
| `accounts[]`            | 是   | 用户启用状态、user scope 限额、计费 subject、标签/阻塞 Key 基数。                              |
| `keys[]`                | 是   | 上游 Key 明文、状态、配额、同步时间、冷却、隔离、路由权重/出站代理。                           |
| `settings`              | 是   | 全局请求限频、可信客户端 IP、上游 Project ID/UA、日志保留策略。                                |
| `routing`               | 是   | MCP/API rebalance 开关与百分比、亲和 Key 数、路由策略。                                        |
| `upstream`              | 是   | MCP/HTTP 上游地址、隐私头 allowlist、匿名化周期配置。                                          |
| `forward_proxy`         | 否   | SOCKS5 端点、节点/订阅状态；启用出站代理时必需。                                               |
| `retention`             | 是   | 正文是否采集、正文保留 profile、spool 容量上限。                                               |
| `config_hash`           | 是   | 规范化 JSON 的 SHA-256，用于幂等与日志。                                                       |
| `affinity_epoch`        | 是   | 全局亲和失效代次；递增时核心清空本地亲和缓存。                                                 |

快照 MUST NOT 包含：管理密码、Passkey、OAuth client secret、充值商户密钥、数据库 DSN、Docker/Caddy 管理凭据、用户列表、订单、公告。

- `expires_at` 是硬门禁，不是提示。`refresh_after` 到期但 control 不可用时，核心可以继续服务到 `expires_at`。
- 默认 `expires_at - issued_at` 为 30 分钟；`refresh_after` 默认在有效期过半时触发刷新。
- 到达 `expires_at` 后，核心停止新数据请求，已有在途请求可完成；快照文件可保留用于诊断，但不得再次接流量。
- 计划维护窗口必须由 control 在窗口前签发新的 `expires_at` 覆盖；窗口超过有效期即数据面停止，不得无限期使用旧配置。

### 配额租约

`POST /internal/v1/quota/lease` 请求：

```json
{
  "protocol_version": 1,
  "request_id": "0193...",
  "instance_id": "0193...",
  "snapshot_revision": 42,
  "window": { "month_start": 1769904000, "month_end": 1772323200 },
  "subjects": {
    "user": {
      "id": "usr_...",
      "mode": "limited",
      "requested": { "credits": 2, "raw_requests": 1, "business_calls": 1 }
    },
    "token": { "id": "abcd", "mode": "unlimited" }
  },
  "request_kind": "api:search",
  "reason": "preflight"
}
```

响应：

```json
{
  "protocol_version": 1,
  "request_id": "0193...",
  "decision": "granted",
  "leases": [
    {
      "scope": "user",
      "subject_id": "usr_...",
      "lease_id": "0193...",
      "granted": { "credits": 100, "raw_requests": 50, "business_calls": 50 },
      "expires_at": 1769904600
    }
  ],
  "snapshot_revision": 42,
  "denied_scope": null,
  "reason": null,
  "retry_after_secs": 0
}
```

- `decision`：`granted`、`denied`、`stale_snapshot`、`unavailable`。
- `subjects.user` 与 `subjects.token` 是两个独立 scope；`mode` 只允许 `limited`、`unlimited`、`absent`。归属用户的 token 当前业务上使用 `unlimited`，核心不申请 token 租约；未绑定用户的 token 使用 `user: absent` 且 `token: limited`。
- 控制面在一个事务内检查所有启用 scope；对每个 `limited` scope 的每个 metric 授予 `min(available, requested_block)`；任一 scope/metric 不足即 `denied`，并在 `denied_scope` 返回固定 scope 名。
- `credits` 是所有启用的 hour/day/month credits 窗口的最小可用值；`raw_requests` 是原始请求限频窗口；`business_calls` 是 1h 业务调用窗口。
- 每个 `leased` scope 的 `granted` 三个 metric 都不得小于 `requested`；核心只消费该 scope 租约内的 metric，不得跨 scope 或跨 metric 借用。
- `stale_snapshot` 要求核心先拉取新快照；不得用旧快照继续申请。
- `unavailable` 表示控制面暂时不可用；核心只能使用已有本地租约，耗尽后 fail closed。
- 租约 TTL 默认 10 分钟，且每个租约的 `expires_at` 不得晚于配置快照的 `expires_at`；已签发租约在控制面重启后继续有效到该时间。
- 计划维护期间不发放新租约；control 必须在停机前预授予足够租约，或明确接受本地租约耗尽后的 fail closed。配置未过期不代表配额一定可用。

### 亲和失效与排水

`POST /internal/v1/affinity/invalidate`：

```json
{
  "protocol_version": 1,
  "revision": 77,
  "bindings": [
    { "kind": "mcp_session", "subject_hash": "sha256:..." },
    { "kind": "api_route", "subject_hash": "sha256:..." }
  ]
}
```

- 核心删除匹配的本地缓存；下一次请求按 miss 处理。
- `kind` 至少支持 `mcp_session`、`api_route`、`http_project`、`research_request`。
- 失效只影响缓存，不改变控制面权威绑定。

`POST /internal/v1/drain`：

```json
{ "protocol_version": 1, "request_id": "0193...", "deadline_at": 1769904600, "reason": "deploy" }
```

`reason` 只允许 `deploy`、`retire`、`maintenance`。核心收到后持久化 `desired_state=draining|retired`，让 `/readyz` 失败、停止接收新请求，等待在途归零并 flush spool；返回当前 `inflight`、`spool.unacked_events` 和 `state`。

## Core → Control

### 元信息

`GET /internal/v1/meta` 由核心提供：

```json
{
  "protocol_version": 1,
  "config_schema_min": 1,
  "config_schema_max": 1,
  "features": ["mcp", "http_tavily", "stream_usage", "affinity", "forward_proxy", "body_retention"],
  "version": "0.3.0",
  "build": { "commit": "abc123", "built_at": "2026-12-03T00:00:00Z" }
}
```

`POST /internal/v1/register` 由核心在启动/恢复时调用，供 NAT 后的跨机实例注册；控制面也保留 `GET meta` 作为快路径：

```json
{
  "protocol_version": 1,
  "instance_id": "0193...",
  "version": "0.3.0",
  "build": { "commit": "abc123", "built_at": "2026-12-03T00:00:00Z" },
  "config_schema_min": 1,
  "config_schema_max": 1,
  "features": ["mcp", "http_tavily", "stream_usage", "affinity", "forward_proxy", "body_retention"]
}
```

响应至少包含 `desired_state`、`config_revision`、`affinity_epoch` 和 `retry_after_secs`；以 `instance_id` 幂等。

### 心跳与状态

`POST /internal/v1/heartbeat`：

```json
{
  "protocol_version": 1,
  "message_id": "0193...",
  "sent_at": "2026-12-03T00:00:00Z",
  "type": "heartbeat",
  "instance_id": "0193...",
  "payload": {
    "desired_state": "active",
    "state": "ready",
    "version": "0.3.0",
    "config_revision": 42,
    "config_source": "control",
    "config_expires_at": "2026-12-03T00:30:00Z",
    "config_refresh_at": "2026-12-03T00:15:00Z",
    "inflight": 3,
    "spool": {
      "attached": true,
      "bytes": 123456,
      "unacked_events": 12,
      "oldest_unacked_at": "2026-12-03T00:00:00Z",
      "last_ack_seq": 998,
      "dropped_total": 0
    },
    "leases": { "open": 4, "expiring_soon": 1, "denied_total": 2 },
    "last_error": null
  }
}
```

`GET /internal/v1/status` 返回同结构，另带 `active_streams`、`drain_deadline`、`started_at`、`uptime_secs`。

`POST /internal/v1/heartbeat` 的响应是跨机/NAT 的基线控制通道：

```json
{
  "protocol_version": 1,
  "desired_state": "active",
  "drain_deadline": null,
  "config_revision": 43,
  "affinity_epoch": 7,
  "retry_after_secs": 5
}
```

核心 MUST 应用心跳响应中的 `desired_state`/`drain_deadline`/`config_revision`/`affinity_epoch`。因此 control → core 的 `PUT config`、`GET status`、`POST drain`、`POST affinity/invalidate` 都是可选快路径；跨机或 NAT 环境下，仅靠 core 出站 `register` + 配置拉取 + 心跳响应即可正确运行。`affinity_epoch` 递增表示清空本地亲和缓存，per-binding invalidate 只用于快速删除。

### 用量批次

`POST /internal/v1/usage/batch`：

```json
{
  "protocol_version": 1,
  "message_id": "0193...",
  "sent_at": "2026-12-03T00:00:00Z",
  "type": "usage_batch",
  "instance_id": "0193...",
  "payload": {
    "batch_id": "0193...",
    "core_version": "0.3.0",
    "events": []
  }
}
```

事件类型：

| `kind`             | 作用                             | 主要字段                                                                                                            |
| ------------------ | -------------------------------- | ------------------------------------------------------------------------------------------------------------------- |
| `request_event`    | 一次下游请求的终态与所有上游尝试 | `event_id`、`request_id`、`token_id`、`account_id`、`quota_leases[]`、端点、kind、结果、延迟、credits、`attempts[]` |
| `lease_settlement` | 单个 scope 租约实际消费/返还     | `lease_id`、`scope`、`subject_id`、`consumed`、`released`（同 `granted` 三维度）、`reason`                          |
| `key_health`       | 上游 Key 健康、冷却、隔离变化    | `key_id`、`scope`、`outcome`、`cooldown_until`、`retry_after_secs`、`source_request_id`                             |
| `affinity_observe` | 成功终态后的亲和观察             | `kind`、`subject_hash`、`key_id`、`observed_at`、`source_request_id`                                                |

`request_event` 至少包含：

- 标识/归属：`event_id`、`request_id`、`instance_id`、`core_version`、`token_id`、`account_id`、`quota_leases[]`（每项含 `scope`、`subject_id`、`lease_id`）。
- 请求：`method`、`path`、`endpoint`、`request_kind`、`gateway_mode`、`experiment_variant`、`proxy_session_id`、`routing_subject_hash`。
- 观测派生字段（可选，旧核心可省略）：`upstream_operation` 与 `counts_business_quota`。控制面物化请求日志时用它们恢复上游操作筛选与业务额度计数；缺失时按 `path`/`request_kind` 推导。
- 结果：`outcome`、`http_status`、`tavily_status`、`failure_kind`、`credits`、`latency_ms`、`ttfb_ms`、`request_bytes`、`response_bytes`。
- 分类：`key_effect_*`、`binding_effect_*`、`selection_effect_*`、`fallback_reason`、`operational_class`。
- 客户端：`remote_addr`、`client_ip`、`client_ip_source`、`client_ip_trusted`、`ip_headers[]`、`forwarded_headers[]`、`dropped_headers[]`。
- 尝试：`attempts[]`，每项含 `attempt_index`、`key_id`、`status`、`tavily_status`、`outcome`、`failure_kind`、`latency_ms`、`key_effect_*`、`binding_effect_*`、`selection_effect_*`。
- 正文引用：`request_body_sha256`、`response_body_sha256`、`request_body_bytes`、`response_body_bytes`、`body_state`（`captured`/`redacted`/`dropped`/`disabled`）、`body_dropped_reason`。

控制面以 `event_id` 幂等；`request_event` 物化为一条 token 日志和 `attempts[]` 对应的请求日志。控制面行 ID 不要求核心预知。

### 正文批次

`POST /internal/v1/usage/bodies`（仅当 retention 启用）：

```json
{
  "protocol_version": 1,
  "message_id": "0193...",
  "type": "body_batch",
  "instance_id": "0193...",
  "payload": {
    "batch_id": "0193...",
    "items": [
      {
        "event_id": "0193...",
        "request_body": "base64...",
        "response_body": "base64...",
        "request_body_sha256": "sha256:...",
        "response_body_sha256": "sha256:...",
        "request_body_bytes": 123,
        "response_body_bytes": 456
      }
    ]
  }
}
```

- 正文与元数据分开传输；正文失败不得阻塞 `request_event` 的摄入。
- 控制面按 `event_id` 幂等，按现有 retention profile 清理。
- 正文 spool 在核心侧加密；传输在内部网络，控制面收到后按现有脱敏/保留规则存储。

### 亲和 resolve

`POST /internal/v1/affinity/resolve`：

```json
{
  "protocol_version": 1,
  "request_id": "0193...",
  "instance_id": "0193...",
  "snapshot_revision": 42,
  "token_id": "abcd",
  "account_id": "usr_...",
  "binding": { "kind": "mcp_session", "subject_hash": "sha256:..." }
}
```

响应：

```json
{
  "protocol_version": 1,
  "request_id": "0193...",
  "found": true,
  "key_id": "key_...",
  "binding_revision": 77,
  "expires_at": 1769904600,
  "reason": null
}
```

- 核心缓存缺失才同步调用；超时/失败按快照策略 fresh 分配，不阻塞请求。
- 成功终态用 `affinity_observe` 事件异步回写；控制面 `affinity/invalidate` 使缓存失效。

## 语义与顺序

- 配置快照是完整对象，不支持字段级 patch；核心只应用 revision 更高或内容哈希相同的快照。
- 用量是至少一次投递；控制面 `202` 代表 PostgreSQL 已提交，不是内存接受。重复事件由唯一键吸收。
- 用量事件可乱序到达；`lease_settlement` 可以先于对应 `request_event` 摄入，控制面必须按 `lease_id`/`event_id` 幂等处理，不得要求同一批次或固定顺序。
- 租约 `granted` 后，核心可在 TTL 内使用；结算事件只减少实际消费，剩余额度按租约规则返还或过期。
- 亲和 resolve 是唯一允许在数据请求内同步访问控制面的路径；必须有 200ms 超时和降级策略。
- 控制面不得把核心 spool 当共享队列；只通过心跳/状态读取摘要。
- 任何内部响应都不得包含 token/Key 明文、管理 Cookie、充值/OAuth secret、数据库 DSN。
