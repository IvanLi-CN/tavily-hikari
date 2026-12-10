# MCP 空 Payload Keepalive 分类

## Context and Scope

- Context: MCP 客户端在会话建立后可能以空 body 或纯 whitespace 的 `POST /mcp` 作为 keepalive。该流量不是业务调用，但此前会被分类为 `mcp:unknown-payload`，污染 dashboard 调用结果并进入业务调用计数。
- In scope: root `/mcp` 的空/whitespace body 分类、计费口径、dashboard rollup 排除，以及已存在的空 body `mcp:unknown-payload` 行的 dashboard 排除。
- Out of scope: 非空非法 payload 的 `mcp:unknown-payload` 语义；历史请求日志行的 stored request kind 重写；历史业务调用回滚；MCP 协议与客户端行为。

## Terms and Interfaces

- `mcp:keepalive`: 空或纯 whitespace body 的 root `/mcp` 请求 kind；label 为 `MCP | keepalive`。
- Interface: `classify_token_request_kind`、`observability.request_logs.request_kind_key`、`observability.dashboard_request_rollup_buckets`、root `/mcp` HTTP 入口。

## Requirements

### REQ-MCP-KEEPALIVE-001

- The system MUST classify an empty or whitespace-only body on the root `/mcp` path as `mcp:keepalive`.
- Inputs: `path = "/mcp"`；body 为空、纯 ASCII whitespace 或未捕获。
- Outputs: request kind key `mcp:keepalive`、label `MCP | keepalive`。

### REQ-MCP-KEEPALIVE-002

- The keepalive MUST NOT be billable: 不得创建 business-call reservation，`counts_business_quota` 必须为 false，且不得进入 `api_key_usage_buckets` 的业务调用计数。
- Inputs: root `/mcp` 的空/whitespace body。
- Outputs: 请求日志 `counts_business_quota = 0`；dashboard 与 usage 聚合不增加业务调用。

### REQ-MCP-KEEPALIVE-003

- The keepalive MUST be excluded from dashboard request rollups and traffic trend series，包括 total、outcome、type 与 credit 计数；请求日志行仍保留用于审计。
- 既有的空 body `mcp:unknown-payload` 行（`request_body IS NULL`、`request_body_bytes = 0`、`body_cleaned_reason IS NULL`）MUST 通过同一规则从 dashboard rollup repair 与完整性校验中排除。
- Inputs: `mcp:keepalive` 行；legacy 空 body unknown-payload 行。
- Outputs: dashboard rollup 不包含这些行；legacy 行不需要重写 request log。

### REQ-MCP-KEEPALIVE-004

- 非空的非法 root `/mcp` payload MUST 继续分类为 `mcp:unknown-payload`，并按既有 outcome 口径进入 dashboard。
- 请求日志保留历史 stored kind；管理员请求日志明细仍可读取。
- Inputs: 非空且无法解析或无法识别的 `/mcp` body。
- Outputs: `mcp:unknown-payload`；dashboard 仍按 unknown 统计。

## Verification

### VER-MCP-KEEPALIVE-001

- Method: `src/analysis.rs` 的分类器单元测试。
- covers: `REQ-MCP-KEEPALIVE-001`
- Pass condition: 空、whitespace、未捕获 body 均为 `mcp:keepalive`；非空非法 body 为 `mcp:unknown-payload`。

### VER-MCP-KEEPALIVE-002

- Method: `src/server/tests/mcp_billing_and_sessions.rs` 的空 body MCP 请求测试。
- covers: `REQ-MCP-KEEPALIVE-002`
- Pass condition: 请求日志 `counts_business_quota = 0`、`business_credits IS NULL`，且空 body 不触达 upstream。

### VER-MCP-KEEPALIVE-003

- Method: `src/tests/dashboard_rollup_integrity.rs` 的 keepalive 排除单元测试；生产部署后的 dashboard rollup 重审。
- covers: `REQ-MCP-KEEPALIVE-003`
- Pass condition: `mcp:keepalive` 与 legacy 空 body unknown-payload 均被识别为 rollup 排除项；非空 body 或已清理 body 不被误排除。

### VER-MCP-KEEPALIVE-004

- Method: 分类器单元测试与管理员请求日志读取。
- covers: `REQ-MCP-KEEPALIVE-004`
- Pass condition: 非空非法 payload 保持 `mcp:unknown-payload`；请求日志明细可读。

## Related ADRs

None

## Visual Evidence

- None

## References

- `./IMPLEMENTATION.md`
- `./HISTORY.md`
