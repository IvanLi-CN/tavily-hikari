# Tavily Hikari

本项目通过代理服务处理 Tavily 请求，并以业务持久化保存事实、以独立运行时观测面支持长期诊断。这里的术语区分公开业务汇总、内部观测数据和外部观测平台，避免把它们当成同一类接口。

## Observability

**Runtime metric**:
由服务真实运行事件聚合产生的 Counter、Gauge 或 Histogram，用于描述服务健康、延迟、等待和资源趋势。
_Avoid_: 业务报表、日志全文、请求明细

**Exporter**:
把服务内部有界运行时指标提供给观测采集系统读取的只读接口。
_Avoid_: Public metrics API、日志导出器

**Operational dashboard**:
面向长期运行和故障诊断的观测展示，回答服务是否健康以及慢点、等待和重试位于哪里。
_Avoid_: 业务 dashboard、Public metrics API

**Source event**:
触发运行时指标更新的真实生命周期事件，例如请求完成、upstream 重试或 SQLite 等待结束。
_Avoid_: 业务数据库回填、定时随机样本

**Metric label**:
指标序列中用于固定分类的低基数字段；它只能使用显式允许的稳定枚举，不能携带请求或身份标识。
_Avoid_: 用户标签、请求标签

## Interfaces

**Public metrics API**:
现有面向公开展示的聚合 JSON 接口，只返回批准的业务汇总字段，不承担 Prometheus 抓取职责。
_Avoid_: Exporter、内部 metrics endpoint

**Observability backend**:
负责抓取、保存、查询或展示运行时指标的外部系统，例如 Prometheus、Grafana 或可选的 trace backend。
_Avoid_: 业务数据库、服务 exporter

**Freshness**:
观测数据距离最近一次成功采集或生成的时间状态，用于区分正常、stale、低样本和未知结果。
_Avoid_: HTTP health、业务数据更新时间

**Dashboard provisioning**:
由仓库文件声明并由 Grafana 自动加载 datasource、dashboard 和 alert rule 的配置方式。
_Avoid_: 手工 UI 配置、一次性导入

**Scrape credential**:
Prometheus 读取 exporter 时使用的只读认证材料，与应用侧或 tracing 凭据分离。
_Avoid_: public API token、Grafana 登录凭据

## Storage

**Core database**:
承载业务真值的存储，包括键、令牌、配额、账本、会话与任务；本词条指数据库，不指数据面核心进程。
_Avoid_: 主库、业务库、primary database

**Observability database**:
承载派生观测数据的存储，包括请求日志、统计桶、完整性台账与告警投影。
_Avoid_: 日志库、sidecar、observability SQLite sidecar

**Cutover window**:
从停止旧服务到新服务通过健康检查的时间段。
_Avoid_: 迁移期、停机窗口之外的过渡期

**Migration snapshot**:
从旧存储导出的一致性副本，包含尚未 checkpoint 的已提交数据。
_Avoid_: 备份、dump

**Verification report**:
迁移工具输出的机器可读一致性证据，覆盖行数、主键集合与列聚合三类比对。
_Avoid_: 校验日志、diff 报告

## Control plane and fleet

**Kernel console**:
系统设置下管理核心版本、实例与部署的控制台区域，中文界面标签为“内核”。
_Avoid_: 核心管理台、Cores 页

**Data-plane core**:
只承接客户端业务流量、按配置快照认证与转发、把用量事件写入本地 spool 的进程。
_Avoid_: 内核（指进程时）、kernel、业务库

**Control plane**:
提供管理面、配置快照签发、配额账本、用量摄入与核心实例编排的进程。
_Avoid_: 主服务、backend

**Core version**:
已登记、可用于部署的核心制品身份，由精确版本号、镜像、镜像 digest、协议范围与配置 Schema 范围标识。
_Avoid_: 内核版本、latest 版本

**Core instance**:
由控制面创建并运行的一个核心容器，持有独立状态目录、权重、配置 revision 与 spool 观测。
_Avoid_: 核、副本、pod

**Core deployment**:
把一个 **Core version** 以分阶段权重引入流量的有 ID 编排记录，不是产品发布，也不是实例本身。
_Avoid_: 发布、上线、升级任务

**Active version**:
当前至少有一个 **Core instance** 持有正权重的 **Core version**。
_Avoid_: 当前版本、主版本、online version

**Spool drain proof**:
排水开始后观测到 spool 未确认事件为零的证据；排水前的清零不构成证明。没有排水开始时间的存量实例以最后观测到的未确认计数为证据，否则它们将永远无法清理。
_Avoid_: 清零确认、已排空
