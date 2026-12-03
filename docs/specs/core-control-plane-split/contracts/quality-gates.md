# 开发质量门禁

> 目标不是“多跑一些测试”，而是让契约、实现、验证和发布使用同一组事实。API 合同是合并门禁，
> 不是事后说明。

## 1. 合同优先流程

每项会影响外部行为或 core/control 交互的改动，按以下顺序：

1. **Spec/ADR**：先确认长期边界；不可逆或存在真实取舍的决定写 ADR。
2. **API 合同**：更新 [`external-api-v1.md`](./external-api-v1.md)、[`exchange-v1.md`](./exchange-v1.md) 或 [`core-state.md`](./core-state.md)。
3. **Fixtures/矩阵**：为新增消息、错误、分页、SSE 或配置字段提供最小 fixture/兼容矩阵。
4. **实现**：先加失败测试，再实现；禁止先改 DTO 再补合同。
5. **验证**：按本文件门禁执行；在 PR 中附命令、结果和残余风险。
6. **发布**：Caddy/Compose/迁移/回滚检查通过后才进入发布。

合同冲突优先级：`SPEC.md` 需求 > 合同文档 > 实现。冲突是阻断项，不是“以后补文档”。

## 2. 门禁总表

| 门禁         | 何时必须                                    | 通过条件                                                                        | 证据               |
| ------------ | ------------------------------------------- | ------------------------------------------------------------------------------- | ------------------ |
| G0 设计      | 新协议、字段、路由、存储层、部署行为        | Spec/ADR/合同已更新；无未决问题                                                 | 文档链接、diff     |
| G1 静态      | 每次提交                                    | `cargo fmt --check`、`cargo clippy --locked -j 2 -- -D warnings`、Markdown 格式 | 命令输出           |
| G2 合同      | 每次 API/协议/DTO 改动                      | 合同 fixtures/路由/字段/SSE 校验通过；无未声明破坏性变更                        | contract test 输出 |
| G3 单元/集成 | 每次后端改动                                | 受影响模块测试 + 调用方测试；mock upstream/DB                                   | 测试名/命令        |
| G4 故障      | 触及启动、配置、租约、spool、Caddy、control | 断电/control down/过期/重放/切流场景通过                                        | 故障测试报告       |
| G5 性能      | 触及请求路径、DB、锁、调度器                | 核心热路径 0 PG 查询；P95 回归 ≤5%                                              | 配对基准           |
| G6 安全      | 触及认证、网络、密钥、配置                  | 隔离/签名/脱敏/凭据扫描通过                                                     | 安全测试输出       |
| G7 前端      | 触及 API/SSE/静态/PWA                       | `web` 构建/测试通过；业务源码 diff 为空                                         | 构建日志、diff     |
| G8 发布      | 进入 PR/发布                                | Caddy/Compose/迁移/回滚/冒烟检查通过                                            | 检查清单           |

## 3. 合同验证

### 内部 core/control

- `exchange-v1.md` 的每个消息至少有一个 golden fixture：
  - `register`、`heartbeat`、`heartbeat response`、`config snapshot`、`usage batch`、`lease request/response`、`affinity resolve`、`error`。
- Fixture 必须覆盖：
  - `user`/`token` scope 的 limited/unlimited/absent；
  - `expires_at` 前/后、`refresh_after`、`affinity_epoch`；
  - usage 乱序、重复 `event_id`、单条 422、202 后重放。
- 控制面实现和 core 实现 MUST 使用同一组 fixture；任一字段重命名/类型变化都使 G2 失败。
- 协议主版本变更必须新增 `/internal/v2`；配置 schema 变更必须更新 `config_schema_min/max`。

### 外部 API

- 路由目录、认证方式、错误信封、分页 cursor、SSE 事件名纳入合同测试。
- 拆分前后对同一请求做响应快照对比；允许新增字段，不允许删除/改名/改类型。
- `web` 的 API 类型/解析器与合同 fixtures 对齐；生产业务源码不得因拆分被要求修改。
- 数据面 `/mcp`、`/api/tavily/*` 的透传状态/正文/SSE 行为与拆分前一致。

## 4. 测试矩阵

| 层级 | 覆盖                                                     | 最低要求                                |
| ---- | -------------------------------------------------------- | --------------------------------------- |
| 单元 | 解析、路由、限额、租约、spool、加密、错误分类            | 每个新分支/边界有测试；不测 wiring/echo |
| 合同 | 内部消息、外部路由/DTO/SSE                               | fixture 校验 + 前后快照                 |
| 集成 | core↔mock upstream、control↔PG、Caddy 路由               | 成功/失败/重试/流式                     |
| 故障 | 断电、control down、配置过期、spool 损坏、租约耗尽、切流 | 每个场景一条可重复用例                  |
| 性能 | 热路径、管理查询、调度器隔离                             | 配对基准；核心 0 PG 查询                |
| 安全 | 网络隔离、认证、签名、脱敏                               | 负向测试 + 日志扫描                     |
| 前端 | 构建、测试、PWA、SSE 重连                                | `bun test`、`bun run build`             |
| 发布 | Caddy/Compose/迁移/回滚                                  | 配置校验 + 冒烟 + 回滚演练              |

## 5. 必需命令

按仓库 [`docs/agents/testing.md`](../../../agents/testing.md) 选择 focused/shard/full/release；下面是最小静态与合同门禁：

```bash
cargo fmt --check
cargo clippy --locked -j 2 -- -D warnings
cargo test <focused-test-target>
bunx --bun dprint check
bun run contracts:check
bash /Users/ivan/.agents/skills/topic-spec/scripts/spec_drift_check.sh \
  --spec-path docs/specs/core-control-plane-split/SPEC.md
```

前端相关改动：

```bash
cd web
bun test
bun run build
```

部署相关改动：

```bash
yq -e '.' docker-compose.yml
python3 -m json.tool <caddy-config>.json >/dev/null
docker compose --env-file <env> -f <compose> config --quiet
```

> `spec_drift_check.sh` 依赖 bash 4+；macOS 自带 bash 3.2 会报 regex 错误。CI/质量门禁使用 bash 5+，
> 本地无法运行时至少执行结构检查并在 PR 记录该限制。`bun run contracts:check` 校验当前 fixtures
> 的顶层形状；实现阶段还需补 JSON Schema/typed golden tests，不能把 fixture 形状检查当成完整类型校验。

## 6. 故障验收清单

每个涉及 core/control 生命周期的 PR 至少覆盖：

- [ ] 主机断电/重启：active core 自动启动；有效缓存独立 ready；过期缓存 503。
- [ ] core 先启动、control 后启动：core 不等待 control；register/pull 在 control 起来后收敛。
- [ ] control 崩溃：已运行 core 继续；租约耗尽/配置过期 fail closed；spool 增长。
- [ ] control 维护窗口：`expires_at` 覆盖窗口；预授予租约或明确 fail closed。
- [ ] core 崩溃：spool 从 ack 重放；租约 journal 恢复；未确认租约保守处理。
- [ ] spool 满/损坏：有界淘汰/截断；指标计数；不阻塞已成功响应。
- [ ] 多实例切流：0/10/50/100；长 SSE 不被切断；回滚只改权重。
- [ ] 空核心池：数据路由 503；control/SPA 仍可用。
- [ ] 退役/排水：`desired_state` 持久化；重启不 ready；spool 清零后才 prune。

## 7. 性能与安全门禁

### 性能

- 核心请求热路径 PostgreSQL 查询数 MUST 为 0。
- 管理查询/后台维护并发不得改变核心成功请求 P95；稳定无关场景回归 ≤5%。
- 基准使用 mock/sandbox upstream，固定配置、同 cohort、预热；不得用混合版本错误率或单次样本下结论。
- 关注核心指标：inflight、spool unacked、lease deny、config apply latency；控制面指标：ingest lag、fleet 状态、5xx。

### 安全

- `/internal/*` 公网 404；core 不能访问 PG/Docker/Caddy 管理面。
- 内部 token 常量时间比较；配置签名 `off/warn/enforce` 行为有测试。
- 日志/指标/事件/错误不得包含 token/Key 明文、Cookie、DSN、代理凭据。
- 跨机链路必须 TLS/mTLS 或受控私网；不得把 bearer token 当唯一跨公网认证。

## 8. PR 检查清单

- [ ] 关联 Spec/ADR；说明 API 影响：`none` / `additive` / `breaking`。
- [ ] 更新对应合同：外部 API、exchange、core state。
- [ ] 新增/更新 fixtures 与合同测试。
- [ ] 受影响模块 + 调用方测试通过；未跑完整套件时说明原因。
- [ ] 故障场景（至少一个相关项）已验证或明确未验证。
- [ ] 前端业务代码 diff 为空；如改 dev proxy，注明仅开发配置。
- [ ] 迁移/回滚/部署配置已检查；无秘密入库。
- [ ] 记录残余风险和未验证项，不用“应该没问题”代替证据。

## 9. 完成定义（DoD）

一项改动只有同时满足以下条件才算完成：

1. 需求和合同已更新，且没有未决冲突。
2. 实现和合同 fixtures 一致；破坏性变更已版本化。
3. 受影响单元/集成/合同测试通过。
4. 相关故障/性能/安全门禁通过，或有明确批准的残余风险。
5. 前端兼容性成立；生产业务源码不需要因拆分而改。
6. 发布/回滚步骤可执行；观测指标能回答“是否成功”。

## 10. 责任边界

- 数据面 owner：core 路由、上游、spool、租约消费、启动/排水。
- 控制面 owner：API/UI、PG、摄入、账本、调度、编排。
- 协议 owner：`exchange-v1.md` 和共享类型；任何字段变更必须双端评审。
- 发布 owner：Caddy/Compose/镜像/回滚；故障演练记录由发布 owner 归档。
