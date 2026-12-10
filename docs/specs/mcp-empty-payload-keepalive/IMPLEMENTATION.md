# MCP 空 Payload Keepalive 分类 实现状态

> 当前有效规范仍以 `./SPEC.md` 为准；这里记录实现覆盖、交付进度与 rollout 相关事实，避免这些细节散落到 PR / Git 历史里。

## Current Status

- Implementation: 已实现（待审查）
- Lifecycle: active
- Catalog note: `mcp:keepalive` 为空/whitespace root `/mcp` body 的 canonical kind。

## Implementation Coverage

- Requirement coverage:
  - `REQ-MCP-KEEPALIVE-001`: `src/analysis.rs` 的 `build_mcp_keepalive_kind`、`classify_mcp_request_kind` 与 canonical kind/label/predicate。
  - `REQ-MCP-KEEPALIVE-002`: `request_log_counts_business_quota`、`token_request_kind_billing_group`、`src/server/proxy/proxy_handlers_and_views.rs` 的空 body 分支。
  - `REQ-MCP-KEEPALIVE-003`: `request_log_is_dashboard_keepalive`、`dashboard_rollup_counts_for_request` 与 PG rollup repair 源扫描。
  - `REQ-MCP-KEEPALIVE-004`: 非空非法 body 仍走 `mcp:unknown-payload`。
- Verification commands:
  - `cargo test --lib analysis::tests::empty_mcp_payload_is_a_non_billable_keepalive`
  - `cargo test --lib server::tests::mcp_billing_and_sessions::mcp_empty_payload_is_a_non_billable_keepalive`
  - `cargo test --lib tests::dashboard_rollup_integrity::dashboard_keepalive_detection_excludes_empty_mcp_rows`
- Rollout facts: 新请求立即使用 `mcp:keepalive`；legacy 空 body unknown-payload 行由 dashboard rollup repair 的源扫描排除，不需要重写请求日志。

## Coverage / rollout summary

- 新请求分类、非计费与 dashboard rollup 排除已覆盖；legacy 行通过 source scan 排除。

## Remaining Gaps

- 历史空 body 请求日志的 stored `request_kind_key` 仍为 `mcp:unknown-payload`；历史业务调用计数不回溯。
- 管理员日志明细仍显示 legacy stored kind。

## Related Changes

- None. Record PR, commit, review, and compatibility references here.

## References

- `./SPEC.md`
- `./HISTORY.md`
