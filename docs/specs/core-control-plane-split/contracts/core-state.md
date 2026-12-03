# Core 本地状态布局与生命周期

## 目标

Core 必须在不访问 PostgreSQL 的前提下完成请求、配额预留和事件落盘；同时让控制面保持唯一长期事实来源。本文定义 Core 的本地状态层次、磁盘格式、恢复顺序和默认生命周期。所有数值都是可配置默认值，不是新的业务真值。

## 目录布局

每个实例独占状态目录，控制面不挂载、不解析：

```text
/var/lib/hikari-core/<instance-id>/
├── instance.json                 # 实例身份、格式版本、核心版本、desired_state
├── config/
│   ├── current.enc               # 当前加密配置快照
│   ├── previous.enc              # 上一份加密快照
│   └── meta.json                 # revision/schema/hash/时间，无密钥
├── spool/
│   ├── usage/
│   │   ├── segment-000001.jsonl  # 元数据事件，明文但无秘密
│   │   └── ack.json              # 处理位点与丢弃区间
│   └── bodies/
│       ├── segment-000001.enc    # 可选正文载荷，加密
│       └── ack.json
├── leases/
│   ├── leases.jsonl              # 租约 grant/consume/settle/expire
│   └── checkpoint.json           # 打开租约快照与处理位点
├── override.json                 # 可选人工 override，非受控状态
└── logs/                         # 仅本地排障；可由部署轮转，不是事实
```

- 目录权限 `0700`；`CORE_STATE_KEY` 为 32 字节随机密钥，来自实例环境，不进入配置快照和日志。
- `config/*.enc` 与 `bodies/*.enc` 使用 AES-256-GCM；AAD 至少包含 `instance_id`、状态类型、格式版本。
- 元数据 spool 与租约 journal 不保存 token/Key 明文，因此可以是明文 JSONL；正文 spool 必须加密。

## 状态分层

| 层 | 内容                                                             | 形式/位置                            | 权威方       | 生命周期/清理                                                                   | 丢失影响                                               |
| -- | ---------------------------------------------------------------- | ------------------------------------ | ------------ | ------------------------------------------------------------------------------- | ------------------------------------------------------ |
| L0 | 单次请求上下文、上游连接、提交闸门、缓冲区、在途租约预留         | 进程内存                             | core         | 请求/流结束、取消或超时；不持久化                                               | 请求失败；已预留租约仍按过期规则处理                   |
| L1 | 当前配置快照：token 哈希、Key、限额、路由、设置、隐私、代理      | 内存 `Arc<Snapshot>` + 索引          | control      | 当前 revision 且未超过 `expires_at`；旧 `Arc` 保留到引用它的在途请求结束        | 不能启动新请求；已有请求可完成                         |
| L2 | 配置缓存：current + previous 快照                                | `config/current.enc`、`previous.enc` | control      | 原子替换；最多两份；硬 `expires_at`；签名/schema/实例校验失败则拒绝             | 冷启动无有效或已过期缓存则不就绪；运行中继续用内存快照 |
| L3 | 用量元数据事件：request/lease/key/affinity                       | `spool/usage/*.jsonl` + `ack.json`   | core 生产    | 直到 control `202`；默认 24h/8 GiB；段 64 MiB；已确认段删除；容量压力按策略淘汰 | 未确认事件重启重放；容量淘汰计入 `dropped_total`       |
| L4 | 可选请求/响应正文                                                | `spool/bodies/*.enc` + `ack.json`    | core 生产    | 直到 body batch `202`；默认 24h/2 GiB；可独立淘汰；失败不阻塞元数据             | 元数据保留 hash/大小与 `body_state`；正文缺失可解释    |
| L5 | 配额租约：grant/consume/settle/expire                            | `leases/leases.jsonl` + checkpoint   | control 账本 | 租约 TTL 默认 10m；终态后保留 1h；journal 上限 64 MiB；周期 compact             | 未加载租约不能继续消费；未确认租约按保守规则处理       |
| L6 | 亲和缓存：MCP session、API route、HTTP project、Research request | 进程内存 LRU                         | control      | 正缓存 5m、负缓存 30s；最多 100k 项；invalidate/ epoch 递增立即删除             | miss 时向 control resolve；超时按快照策略降级          |
| L7 | 限频窗口、Key 冷却、Key 健康临时状态                             | 进程内存                             | core 实例    | 原始请求限频 5m 滑动窗口；Key 冷却 5–30m 或 `Retry-After`；到期 GC              | 重启后清空；不影响长期账本，只影响短期选路             |
| L8 | 结构化日志、内部运行指标                                         | stdout/stderr + 进程内存             | 部署观测     | 由部署轮转；不是业务事实                                                        | 不影响请求；不得用于计费或审计                         |
| L9 | 人工 override                                                    | `override.json`                      | 运维         | 直到显式删除；高优先级告警；不使实例变成“已受控”                                | 删除后回退到 cache/control；enforce 下仍受签名约束     |

## 磁盘格式

### 配置缓存

`meta.json`：

```json
{
  "format_version": 1,
  "instance_id": "0193...",
  "revision": 42,
  "config_schema_version": 1,
  "config_hash": "sha256:...",
  "issued_at": "2026-12-03T00:00:00Z",
  "refresh_after": "2026-12-03T00:15:00Z",
  "expires_at": "2026-12-03T00:30:00Z",
  "written_at": "2026-12-03T00:00:01Z",
  "signature_state": "valid"
}
```

`current.enc` / `previous.enc` 使用：

```text
envelope = { format_version, key_id, nonce, ciphertext, aad }
plaintext = 完整 config snapshot 原始 UTF-8 JSON 字节
```

- 写入顺序：临时文件 → `fsync` → `rename` → 目录 `fsync`。
- `previous.enc` 只在新快照通过校验后替换；旧文件保留到在途请求释放或最多 10 分钟。
- 控制面签名不在核心重新序列化后校验；必须对收到的原始字节校验。
- `expires_at` 是硬门禁：到期后 current/previous 都不得用于新请求；文件可保留用于诊断，但 `/readyz` 必须失败。
- 默认 `expires_at - issued_at` 为 30 分钟，`refresh_after` 在有效期过半时触发刷新；二者都由 control 签发，部署可调。

### 用量元数据 spool

每条记录：

```json
{
  "v": 1,
  "seq": 1001,
  "kind": "request_event",
  "event_id": "0193...",
  "recorded_at": "2026-12-03T00:00:00Z",
  "crc32": "....",
  "event": {}
}
```

- `seq` 在实例生命周期内单调递增；跨重启从 `processed_seq` 之后继续。
- 段文件按 `segment_bytes`（默认 64 MiB）或时间轮转；只追加。
- `ack.json`：

```json
{
  "format_version": 1,
  "processed_seq": 1000,
  "last_ack_seq": 1000,
  "dropped_ranges": [[501, 510]],
  "dropped_total": 10
}
```

- 收到 control `202` 后才推进 `last_ack_seq`；连续确认后推进 `processed_seq`。
- 段内最大 `seq <= processed_seq` 时整段删除；跨段批次最多多保留一个包含处理位点的段。
- 启动时从 `processed_seq` 之后重放；段尾损坏只截断未确认尾段并计数。
- 容量达到 `max_bytes`/`max_age_hours` 时优先删除已确认段；没有可删段时淘汰最旧未确认段并增加 `dropped_total`。

### 正文 spool

- 记录与元数据共享 `event_id`；正文记录独立加密、独立 ack。
- 正文上传成功（`202`）后删除对应段；正文失败不影响元数据结算。
- 正文采集受配置 `retention.body_enabled` 控制；禁用时不创建正文 spool。
- 正文超过单条上限、序列化失败或磁盘不足时，元数据记录 `body_state=dropped` 与固定原因。

### 租约 journal

记录示例：

```json
{"v":1,"seq":1,"kind":"grant","lease_id":"0193...","scope":"user","subject_id":"usr_...","granted":{"credits":100,"raw_requests":50,"business_calls":50},"window_start":1769904000,"window_end":1772323200,"expires_at":1769904600}
{"v":1,"seq":2,"kind":"consume","lease_id":"0193...","scope":"user","consumed":{"credits":2,"raw_requests":1,"business_calls":1},"request_id":"0193..."}
{"v":1,"seq":3,"kind":"settle","lease_id":"0193...","scope":"user","consumed":{"credits":2,"raw_requests":1,"business_calls":1},"released":{"credits":0,"raw_requests":0,"business_calls":0}}
{"v":1,"seq":4,"kind":"expire","lease_id":"0193..."}
```

- `checkpoint.json` 保存打开租约集合、`processed_seq` 和最后 compact 时间。
- 每个 scope 拥有独立 `lease_id`；user/token 双启用时，一个 bundle 可同时持有两条租约，journal 分别记录。
- 每 5 分钟或 journal 超过 32 MiB 时 compact；终态租约保留 1 小时后删除。
- journal 超过硬上限时停止申请新租约并告警；不得静默丢弃打开租约。
- 启动时加载 checkpoint + tail；损坏尾段截断，无法确认的打开租约按保守规则处理。

## 生命周期默认值

| 数据             | 默认保留/上限                                 | 清理方式                                 |
| ---------------- | --------------------------------------------- | ---------------------------------------- |
| 配置 current     | 到下一次 revision，且不超过 `expires_at`      | 原子替换；到期停止新请求                 |
| 配置 previous    | 在途引用结束或 10 分钟，且不超过 `expires_at` | 原子删除；到期不得服务                   |
| 用量元数据 spool | 24 小时 / 8 GiB；段 64 MiB                    | control `202` 后删除；容量压力淘汰并计数 |
| 正文 spool       | 24 小时 / 2 GiB；正文默认关闭                 | body `202` 后删除；可独立淘汰            |
| 租约 journal     | 租约 TTL 10 分钟；终态后 1 小时；64 MiB       | 周期 compact；过期删除                   |
| 亲和缓存         | 正 5 分钟 / 负 30 秒；100k 项                 | TTL + LRU + invalidate                   |
| 原始请求限频     | 5 分钟滑动窗口                                | 内存 GC                                  |
| Key 冷却         | 5–30 分钟或 `Retry-After`                     | 到期 GC                                  |
| 在途请求         | 请求/流生命周期                               | 完成、取消或超时                         |
| 本地日志         | 部署轮转策略                                  | 外部日志轮转                             |
| 人工 override    | 直到删除                                      | 运维显式删除                             |

## Control 侧对应生命周期

| 数据                  | 默认保留/上限                           | 说明                                |
| --------------------- | --------------------------------------- | ----------------------------------- |
| 配置 revision         | 最近 7 天或 100 个 revision             | 回滚与审计；超出后只保留当前/上一份 |
| 用量事件幂等键        | 7 天                                    | 大于 spool 最长 24h，覆盖重放窗口   |
| 租约记录              | 过期后 30 天                            | 计费审计；未结算租约按保守规则关闭  |
| 核心实例/部署         | 实例 prune 后 90 天；部署完成后 90 天   | 发布与回滚审计                      |
| 心跳/状态             | 数据库只保留最新值；历史进入 Prometheus | 不在业务库堆叠高频心跳              |
| 请求/token 日志、正文 | 现有 retention profile                  | 由控制面 GC 与 body 清理执行        |

## 启动、排水与故障

### 启动顺序

1. 读取 `instance.json`，校验状态格式版本、实例身份与 `desired_state`；`draining`/`retired` 必须保持 not-ready。
2. 读取配置缓存并校验签名/schema/实例/`expires_at`；没有有效或已过期的缓存时进入 `starting`，向 control 拉取；control 不可达则不得 ready。
3. 打开租约 journal 并加载打开租约；损坏时按保守规则处理并告警。
4. 打开 usage spool 并挂载事件观察者；spool 打开失败必须启动失败。
5. 开始 register/心跳、配置拉取和 spool 重放；register 失败不阻止用有效缓存 ready。
6. 配置有效、spool 已挂载且 `desired_state=active` 后 `/readyz=200`；不要求 control 在线。

### 主机重启与 control 后启动

- `active` 容器使用 `unless-stopped` 或等价策略，主机/Docker daemon 重启后自动拉起；核心先于 control 启动时使用未过期缓存独立 ready。
- Caddy 使用持久化配置恢复已存在的数据路由；不需要 control healthy 才转发到已启动核心。
- control 起来后对账实际 runtime 与数据库；不重启已健康核心，除非配置/revision 需要更新。
- `draining`/`retired` 实例即使被 Docker 拉起也必须保持 not-ready；control 通过显式 stop/remove 收尾。

### 跨机 placement

- 状态目录始终是实例所在主机的本地目录；不要求 NFS/共享盘，control 不挂载或解析。
- 跨机实例通过 outbound `register` + 配置拉取 + 心跳响应工作；不要求 control 主动入站到核心。
- 主机 agent/本地 Docker/systemd 负责 active 实例重启；provider 可以替换，状态格式和协议不变。
- 主机整体丢失时，该实例的 spool/租约 journal 一并丢失；control 只能按租约过期保守结算，并从镜像重建新实例，不得假装恢复未确认事件。

### 排水

- 收到 drain 或 SIGTERM：先原子写 `desired_state=draining|retired` 并 `fsync`，再让 `/readyz` 失败、停止接收新请求。
- 等待在途请求归零；长流按 deadline 等待，不强行切断。
- flush usage/body spool 并 `fsync`；推进已确认位点。
- 上报最终 `inflight=0`、`spool.unacked_events`、`last_ack_seq`，然后退出。
- 停止后保留状态目录，直到 control 确认 spool 清零并完成 prune。

### 控制面不可用

- 已加载且未超过 `expires_at` 的配置继续服务；不能拉取新 revision；到达 `expires_at` 后停止新请求并让 `/readyz` 失败。
- 已签发租约继续使用到 `expires_at`；耗尽后 fail closed。
- usage/body spool 继续追加；超过容量按策略淘汰并计数。
- 亲和缓存继续命中；miss 时 resolve 超时，按快照策略 fresh 分配。
- Key 冷却/限频继续按本地状态工作；上游 429/432 仍可更新本地冷却。
- 恢复后按 `processed_seq` 重放，按 revision 拉取/接收新快照。

### 计划维护

- control 在维护窗口前 MUST 重新签发 `expires_at` 覆盖窗口加安全余量的快照。
- 维护窗口超过配置有效期时，数据面 MUST 停止新请求；不得用旧快照无限期服务。
- 维护期间不发放新租约；核心只能使用已有租约。若业务要求覆盖完整窗口，control 必须在停机前预授予足够额度的租约，且这些租约同样不得超过配置 `expires_at`。

### 崩溃恢复

- L0 丢失：请求失败；已消费租约保留在 journal，未结算租约按保守规则处理。
- L1 重建：从 L2 缓存或 control 重新加载。
- L3/L4 从 ack 之后重放；重复由 `event_id` 吸收。
- L5 从 checkpoint + tail 重建；无法确认的租约不得重新授予或静默丢弃。
- L6/L7 清空；下一次请求按 miss/新窗口处理。

## 权威与禁止项

- 控制面权威：user/token 两个 scope 的限额、上游 Key 库存与配额、路由/亲和绑定、配置 revision 与有效期、日志/统计/告警、租约账本。
- Core 权威：本实例观察到的请求终态、上游尝试结果、租约本地消费、在途/排水状态。
- Core 缓存永远不能覆盖更高 revision 的控制面事实；租约只在 TTL 内有效；事件以 `event_id` 幂等。
- Core 不得持久化：管理密码、Passkey、OAuth/recharge secret、数据库 DSN、Docker/Caddy 凭据、用户列表、订单、公告、长期日志/统计、下游 token 明文、上游 Key 明文（spool 中只允许 key id）。
- 控制面不得挂载核心状态目录，不得解析/重放 spool，不得把 spool 当共享队列。
