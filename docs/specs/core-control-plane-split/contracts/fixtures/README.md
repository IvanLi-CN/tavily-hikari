# 合同 Fixtures

这些文件是 v1 合同的最小规范样例。字段变更必须同步更新 fixture 和对应合同文档；不得使用真实
token、上游 Key、Cookie、DSN 或生产数据。

| 文件                           | 对应接口                        |
| ------------------------------ | ------------------------------- |
| `register.v1.json`             | `POST /internal/v1/register`    |
| `heartbeat.v1.json`            | `POST /internal/v1/heartbeat`   |
| `heartbeat-response.v1.json`   | 心跳响应                        |
| `config-snapshot.v1.json`      | 配置快照（最小顶层形状）        |
| `quota-lease-request.v1.json`  | `POST /internal/v1/quota/lease` |
| `quota-lease-response.v1.json` | 租约响应                        |
| `usage-batch.v1.json`          | `POST /internal/v1/usage/batch` |
| `error.v1.json`                | 内部/外部 REST 错误信封         |

`bun run contracts:check`（或 `python3 scripts/check-contracts.py`）校验当前 fixture 的顶层形状，
并纳入 `quality-gates.md` 的 G2 门禁。实现阶段还需补 JSON Schema/typed golden tests；顶层形状检查
不等于完整字段类型校验。
