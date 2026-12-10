# MCP 空 Payload Keepalive 分类 主题历史

> 这里记录主题局部生命周期、替换、兼容性与必要背景；完整 ADR 取舍保留在 `docs/adr/`。单次任务流水账不放这里，规范正文仍以 `./SPEC.md` 为准。

## Lifecycle / Compatibility

- 新增 canonical request kind `mcp:keepalive`；与既有 `mcp:unknown-payload` 保持兼容，后者继续表示非空非法 payload。
- legacy 空 body `mcp:unknown-payload` 行保留 stored kind，仅从 dashboard rollup 排除。

## Replacements / Background

- 空/whitespace root `/mcp` body 此前被归类为 `mcp:unknown-payload`；该流量是会话 keepalive，不是业务调用。新分类避免污染 dashboard 调用结果并停止计入业务调用。

## Related Changes

- None. Record PR, commit, review, and compatibility references here.

## References

- `./SPEC.md`
- `./IMPLEMENTATION.md`
