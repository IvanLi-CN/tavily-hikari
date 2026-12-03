# 外部 API 合同 v1

> 本文约束浏览器、SDK、MCP 客户端和运维脚本可见的 HTTP/SSE 行为。Core/Control 内部协议见
> [`exchange-v1.md`](./exchange-v1.md)；Core 本地状态见 [`core-state.md`](./core-state.md)。

## 1. 状态与权威

- 合同版本：`v1`。当前没有 `/api/v1` 前缀，现有路径本身视为 v1。
- 规范优先级：`SPEC.md` 的需求 > 本文 > 实现代码。三者冲突时停止合并，先修合同。
- 破坏性变更 MUST 使用新路径（例如 `/api/v2`）或新端点；不得静默删除/重命名字段、改类型或改状态码语义。
- 本文覆盖外部 HTTP/SSE；内部 `/internal/*` 不属于公开合同。

## 2. 路由与同源

| 路径前缀                                                        | 所属    | 说明                                                  |
| --------------------------------------------------------------- | ------- | ----------------------------------------------------- |
| `/mcp`, `/mcp/*`                                                | core    | MCP JSON-RPC、SSE、会话。                             |
| `/api/tavily/search`, `/extract`, `/crawl`, `/map`, `/research` | core    | Tavily HTTP 数据面。                                  |
| `/api/tavily/research/:request_id`                              | core    | Research 结果查询。                                   |
| `/api/tavily/usage`                                             | control | 只读 token 用量视图。                                 |
| `/api/*` 其他                                                   | control | 管理、用户、公开、设置、任务、日志、告警、统计、SSE。 |
| `/auth/*`                                                       | control | LinuxDo OAuth 与回调。                                |
| `/`, `/admin`, `/console`, `/login`, 静态资源、PWA              | control | SPA 和站点身份。                                      |
| `/internal`, `/internal/*`                                      | edge    | 404，不进入任何后端。                                 |

- 浏览器只访问同一 origin；公网 TLS 由外部反向代理终止，Caddy 负责项目内分流。
- 路径与同源关系 MUST 对浏览器透明；生产前端不感知 core/control 拆分。

## 3. 通用表示

- 传输：HTTPS（外部）→ HTTP（内部边缘）；JSON UTF-8；`Content-Type: application/json`。
- 字段命名：JSON `camelCase`；查询参数和内部配置保留既有 `snake_case` 形式。
- 时间：现有 DTO 使用整数 epoch 秒；不得把既有字段改成 RFC3339 字符串。新增字段必须明确单位。
- ID：字符串，客户端视为不透明；不得解析短 ID 的内部结构。
- `null` 与字段缺失：现有行为保持不变；新增字段优先显式 `null`，不得用缺失表达“未加载”。
- 未知字段：客户端 MUST 忽略；服务端 MUST NOT 因未知可选字段拒绝请求。
- 空数组与 `null` 语义分别明确；不得用 `0` 代替未知。

## 4. 认证与授权

### 数据面

- 下游 token 格式：`th-<id>-<secret>`。
- `/mcp` 接受 `Authorization: Bearer <token>` 或 query `tavilyApiKey`。
- Tavily HTTP 端点接受 `Authorization: Bearer <token>` 或请求体 `api_key`。
- 代理 MUST 在转发上游前移除下游凭据；不得回显到响应、日志或错误。
- 缺失/无效/禁用 token：`401`；配额耗尽：`429`；无可用上游 Key：`502/503`。

### 浏览器

- 管理端：ForwardAuth 头、内置管理员 Cookie 或 Passkey Cookie；用户端：LinuxDo OAuth Cookie。
- 管理与用户接口 MUST 保持现有 Cookie 名称、SameSite/Path 和同源行为；不得要求前端改登录流程。
- 公开接口（`/api/public/*`、`/api/version`、`/health`）保持匿名或现有 CORS 合同。
- `403` 表示已认证但无权限；`401` 表示未认证/凭据无效。

## 5. 错误合同

REST 端点统一使用：

```json
{ "error": "stable_code", "message": "human readable", "detail": null }
```

- `error` 是稳定机器码（`lower_snake_case`）；`message`/`detail` 是诊断文本，客户端不得依赖其内容。
- 现有端点可保留既有字段形状，但 MUST 保留 `error` 字段和 HTTP 状态语义；新增端点使用上述形状。
- 数据面本地错误使用 `{ "error": "...", "message": "..." }`；上游错误按上游状态/正文透传。
- MCP 使用 JSON-RPC error；不得套 REST 错误信封。

| 状态  | 含义                                               |
| ----- | -------------------------------------------------- |
| `400` | 请求体/参数无效。                                  |
| `401` | 缺少或无效凭据。                                   |
| `403` | 已认证但无权限。                                   |
| `404` | 资源/路由不存在。                                  |
| `409` | 冲突、revision 过期、状态不允许。                  |
| `422` | 语义校验失败（字段可定位）。                       |
| `429` | 配额/限频耗尽；应带 `Retry-After`。                |
| `500` | 本地内部错误。                                     |
| `502` | 上游不可用/协议错误。                              |
| `503` | 服务未就绪、核心池为空、维护；应带 `Retry-After`。 |

## 6. 分页、过滤与排序

- `page` 从 1 开始；`per_page` 有服务端上限；响应保留 `total`/分页字段。
- cursor 分页的 `cursor` 是**不透明字符串**；客户端只能原样回传，不得解析或构造。
- 排序和过滤参数保持现有名称/默认值；新增过滤条件必须可选。
- 客户端不得假设跨页稳定排序，除非响应显式给出稳定 cursor/排序键。

## 7. SSE

SSE 端点保持现有路径：

- `/api/public/events`
- `/api/events`
- `/api/user/dashboard/events`
- `/api/user/tokens/:id/events`
- `/api/user/rankings/events`
- `/api/tokens/:id/events`
- 其他现有 `sse_*` 路由

事件名：

| `event`    | 语义                                     |
| ---------- | ---------------------------------------- |
| `snapshot` | 完整快照；客户端替换当前状态。           |
| `metrics`  | 完整指标快照；客户端替换当前指标。       |
| `degraded` | 当前快照不可用/降级；`data` 可为空对象。 |
| `ping`     | 保活/无变化；`data` 通常为 `{}`。        |

- `data` 是 JSON；客户端 MUST 忽略未知事件名和未知字段。
- 当前不保证 `Last-Event-ID` 重放；断线重连后客户端 MUST 重新拉取对应快照接口。
- 服务端 keep-alive 约 15 秒；客户端应有重连退避，不得把 `ping` 当业务更新。
- 事件名、快照字段和 `ping` 语义属于 v1 合同；新增事件可接受，删除/改名属于破坏性变更。

## 8. 端点目录

### 公开与系统

| 方法 | 路径                                   | 认证             | 说明                             |
| ---- | -------------------------------------- | ---------------- | -------------------------------- |
| GET  | `/health`                              | 匿名             | 健康检查；上游严格就绪影响状态。 |
| GET  | `/api/version`                         | 匿名             | 版本/构建信息。                  |
| GET  | `/api/profile`                         | 现有 Cookie/匿名 | 当前身份。                       |
| GET  | `/api/public/events`                   | 匿名             | 公开 SSE。                       |
| GET  | `/api/public/logs`                     | 匿名             | 公开日志摘要。                   |
| GET  | `/api/public/metrics`                  | 匿名             | 公开聚合指标。                   |
| GET  | `/api/public/metrics/v1/tavily-hikari` | 匿名/CORS        | Public metrics v1。              |
| GET  | `/api/token/metrics`                   | 下游 token       | token 指标。                     |
| GET  | `/api/events`                          | 管理员           | 管理 SSE。                       |
| GET  | `/api/dashboard/overview`              | 管理员           | 仪表盘总览。                     |
| GET  | `/api/summary`, `/api/summary/windows` | 管理员           | 摘要/窗口摘要。                  |
| GET  | `/api/analysis/pressure`               | 管理员           | 压力分析。                       |
| GET  | `/api/settings`                        | 管理员           | 设置视图。                       |

### 认证

| 方法            | 路径                                      | 说明                  |
| --------------- | ----------------------------------------- | --------------------- |
| GET             | `/auth/linuxdo`, `/auth/linuxdo/callback` | LinuxDo OAuth。       |
| POST            | `/auth/linuxdo/finalize`                  | 登录收尾。            |
| POST            | `/api/user/logout`                        | 用户退出。            |
| POST            | `/api/admin/login`, `/api/admin/logout`   | 内置管理员登录/退出。 |
| GET/POST/DELETE | `/api/admin/passkeys*`                    | Passkey 管理/登录。   |
| GET/POST        | `/api/admin/totp*`                        | TOTP。                |
| GET/PATCH       | `/api/admin/registration`                 | 注册开关。            |

### 用户控制台

| 方法     | 路径                                                                     | 说明                                  |
| -------- | ------------------------------------------------------------------------ | ------------------------------------- |
| GET      | `/api/user/token`, `/api/user/dashboard`, `/api/user/dashboard/overview` | token/总览。                          |
| GET      | `/api/user/dashboard/events`                                             | 用户 SSE。                            |
| GET      | `/api/user/billing/summary`                                              | 计费摘要。                            |
| GET      | `/api/user/announcements`                                                | 公告。                                |
| GET/POST | `/api/user/recharge/config`, `/quote`, `/orders`                         | 充值配置/报价/订单。                  |
| GET/POST | `/api/user/tokens*`                                                      | 用户 token 列表/详情/轮换/日志/事件。 |
| GET      | `/api/linuxdo-credit/notify`                                             | 支付回调。                            |
| GET      | `/api/tavily/usage`                                                      | 只读用量视图（control）。             |

### 数据面

| 方法 | 路径                                                            | 认证       | 说明                               |
| ---- | --------------------------------------------------------------- | ---------- | ---------------------------------- |
| ANY  | `/mcp`, `/mcp/*`                                                | 下游 token | MCP 转发/SSE；子路径拒绝行为保持。 |
| POST | `/api/tavily/search`, `/extract`, `/crawl`, `/map`, `/research` | 下游 token | Tavily HTTP 数据面。               |
| GET  | `/api/tavily/research/:request_id`                              | 下游 token | Research 结果。                    |

### 管理与运营

| 方法                  | 路径组                      | 说明                                                        |
| --------------------- | --------------------------- | ----------------------------------------------------------- |
| GET/POST/DELETE/PATCH | `/api/keys*`                | 上游 Key 列表、导入、批量、状态、密钥、日志、指标、sticky。 |
| GET/POST/DELETE/PATCH | `/api/tokens*`              | 下游 token 列表、批量、状态、密钥、日志、事件、排行榜。     |
| GET/POST/DELETE/PATCH | `/api/users*`               | 用户列表/详情、usage series、token、tags、broken keys。     |
| GET/POST/DELETE/PATCH | `/api/user-tags*`           | 用户标签。                                                  |
| GET                   | `/api/logs*`                | 请求日志列表/游标/目录/详情。                               |
| GET                   | `/api/alerts/*`             | 告警目录/事件/分组。                                        |
| GET/POST/PATCH        | `/api/announcements*`       | 公告。                                                      |
| GET/POST/PATCH        | `/api/settings*`            | 系统/ForwardProxy/客户端 IP/隐私状态。                      |
| GET/POST              | `/api/jobs*`                | 任务列表/手动触发。                                         |
| GET/POST              | `/api/admin/recharges*`     | 充值订单/退款。                                             |
| GET                   | `/api/stats/forward-proxy*` | ForwardProxy 统计。                                         |
| GET                   | `/api/users/rankings*`      | 排行榜/SSE。                                                |

### 静态与 PWA

| 路径                                                   | 说明                      |
| ------------------------------------------------------ | ------------------------- |
| `/`, `/index.html`, `/admin*`, `/console*`, `/login*`  | SPA shells。              |
| `/assets`, `/assets/*`                                 | 构建资源。                |
| `/version.json`                                        | 前端版本。                |
| `/manifest.webmanifest`, `/manifest-admin.webmanifest` | PWA 清单。                |
| `/sw-public.js`, `/sw-admin.js`, `/pwa/*`              | Service Worker/PWA 资源。 |
| `/favicon.svg`                                         | 图标。                    |

## 9. 数据面语义

- `/mcp` 保持 MCP JSON-RPC、SSE、session header、工具调用和现有拒绝语义；core 不得改变上游协议。
- Tavily HTTP 端点保持请求体、`api_key` 注入、上游 URL/状态/响应透传；本地只做认证、限额、Key 选择、计费和日志。
- 流式响应一旦提交，不得因本地计费/日志失败改成错误；本地失败只记录审计/指标。
- 数据面 503 表示核心池为空/未就绪；客户端应重试，不得把它当业务 200。
- 上游 429/5xx 语义按上游透传；本地 429 只在配额/限频耗尽时产生。

## 10. 兼容性与变更流程

- 允许：新增可选字段、新增端点、新增 SSE 事件、新增过滤条件、保持旧字段语义不变。
- 禁止：删除/重命名字段、改字段类型、改状态码语义、改 cursor 格式、改 SSE 事件名、改变认证 Cookie 名称。
- 枚举：新增值视为潜在破坏性；必须在合同里标注，并确保前端对未知值有显示回退。
- 任何破坏性变更：新增 v2 路径/端点，保留 v1 至少一个发布周期；提供迁移说明。
- 前端合同测试：`web` 的 DTO 类型/解析器必须与合同 fixtures 对齐；生产前端业务代码不得因拆分被要求修改。
- 变更 PR 必须说明：API 影响（none/additive/breaking）、合同文件更新、fixtures、测试、回滚。

## 11. 验收

- 路由/认证/错误/分页/SSE 的合同测试。
- 拆分前后同一浏览器请求的响应快照对比。
- `web` 构建和测试通过；业务源码 diff 为空（允许 Vite dev proxy 配置变化）。
- 核心池为空时数据面 503、control 仍可用；Caddy 分流对浏览器透明。
