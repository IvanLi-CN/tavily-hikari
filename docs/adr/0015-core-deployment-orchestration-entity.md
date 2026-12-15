---
status: accepted
---

# 核心部署是有 ID 的编排实体

把一次平滑切流建模为有 ID、有状态机、可续可回滚的编排记录。

## Decision

`control.core_deployments` 保存来源/目标版本、状态机状态、`stage`、`stage_not_before`、
`target_weights`、`next_weights`、`weight_history`、`reason` 与错误文本，部署记录保留最近
100 条；实例行新增 `deployment_id` 关联。`stage` 与 `stage_not_before` 是阶段时间线的
唯一来源：没有它们只能从权重变化里反推“下一阶段是什么、还要等多久”。

## Considered Options

- **不建表，用权重审计日志推导部署**：日志没有 `next_weights`、没有阶段边界，推导出的“部署”在两次相邻操作之间任意切割，无法表达进行中的部署。
- **建表但只存终态摘要**：仍无法提供部署进度摘要所需的阶段权重时间线与阻塞原因。
- **采用（选定）**：`core_deployments` 保存来源/目标版本、状态机状态、`target_weights`、`next_weights`、`weight_history` 与错误文本，部署记录保留最近 100 条；实例行新增 `deployment_id` 关联。

## Consequences

- `weight: i32` 从单纯的 Caddy 权重升级为部署编排的输出，权重变更必须可归因到部署或显式手工操作。
- 非终态部署唯一：存在进行中部署时拒绝新的部署；手工权重写入与部署推进共用同一 fleet gate 串行化，避免写入交错导致的不可判定性。
- 阶段权重与最短停留时间做成配置，而不是硬编码；否则平滑程度无法按环境调整。
- 权重推进没有人工闸门：发起部署即代表操作者已决定切到该版本，控制面按阶段推进到底；中止走回滚。参考实现提供的 `auto_advance` 开关被有意舍弃，因为一个“发起后停住”的部署会把决策成本转嫁给值班者。
