# Manual version release delivery

## 背景 / 问题陈述

仓库此前使用 PR intent label 在合并后决定是否发版与 bump 级别。该模式把 label、PR metadata 与
merge 顺序带进了版本决定，无法满足 target-only manual release 的单一 owner intent、trusted
baseline、durable reservation、exact merge identity 与 same-identity recovery 要求。

本 Spec 把发版改为显式手动 target：

- owner 只在一个 `target` 字段里选择 `patch`、`minor`、`major`、`X.Y.Z` 或 `X.Y.Z-rc.N`。
- 版本由 repo-local policy 从 durable release-state baseline 解析。
- 任何 tag、Release、镜像或二进制副作用之前，先写 durable reservation。
- 版本只通过 `VERSION`-only preparation PR 进入 `main`，经分支保护、signed commits、required
  checks 与 informational `Release Preparation Witness` 后合并。
- 合并后冻结 source inputs，每个 artifact 只构建一次并记录 digest；Release 与部署消费同一
  identity。

## 目标 / 非目标

### Goals

- 单一 `target` 输入；不从 label、PR 数量、diff、merge 顺序、`Cargo.toml` 或 workflow
  artifact 推导 target。
- 以 `release-state` 分支作为 durable trusted baseline 与 reservation 记录。
- 在准备、Release、Deploy 边界重新读取权威事实；身份不一致时 fail closed。
- 支持 stable 与 rc 两种发布形态；rc 不推进 final baseline，也不更新 `latest`。
- 支持 same-identity recovery 与显式 cancel/burn。
- 把 release policy、状态机、失败出口、owner prerequisites 与验证命令写成可审查的当前真相。

### Non-goals

- 不改变业务 API、数据库 schema、MCP、计费或认证语义。
- 不由 workflow 直接写 `main`；版本只通过正常 PR merge 进入 `main`。
- 不引入 PR label release、release queue、release train、历史 backfill 或多 PR aggregate。
- 不在本 Spec 内配置生产部署凭据、域名、证书或 provider 资源；这些是 owner-side prerequisites。

## 版本与 target 契约

- `target` 只接受：`patch`、`minor`、`major`、`X.Y.Z`、`X.Y.Z-rc.N`。
- symbolic target 从 trusted final baseline 解析：
  - `patch` -> `X.Y.(Z+1)`
  - `minor` -> `X.(Y+1).0`
  - `major` -> `(X+1).0.0`
- exact final / rc target 必须大于 trusted final baseline；rc 的 base 必须形成大于 baseline 的
  SemVer。
- stable channel 发布 `vX.Y.Z`；rc channel 发布 `vX.Y.Z-rc.N`。
- `VERSION` 是 preparation PR 唯一修改的文件；`Cargo.toml` 不是 release baseline。
- `.github/release-contract.json` 是 policy source of truth；`release_policy.py` 负责 schema 与
  一致性校验。

## Trusted baseline

- baseline 来自 `release-state` 分支中 `published` / `completed` 的 final reservation。
- 首次迁移使用 `.github/release-contract.json` 的 `legacy_version` / `legacy_tag`，并验证该 tag
  的 peeled commit 在 `main` 可达。
- baseline tag 必须指向对应 reservation 的 `merge_sha`；普通发布不得回退到 `Cargo.toml`、merge
  顺序、最后一个 artifact 或“下一个 pending”。
- 语义 baseline 只取已发布的 final 版本；版本占用检查覆盖所有 reservation 状态，包括
  `discarded`。已烧毁版本不得重新占用。

## Reservation 与状态机

`release-state` 分支的 `state.json` 保存全部 reservation。写入使用 Git Data API 的
compare-and-swap ref 更新；并发写入冲突时重读并重新判断。

| 状态        | 含义                                                  | 允许出口                 |
| ----------- | ----------------------------------------------------- | ------------------------ |
| `claimed`   | identity 已占用，尚未创建 preparation PR              | `prepared` / `discarded` |
| `prepared`  | `VERSION`-only PR 已创建并绑定 head                   | `merged` / `discarded`   |
| `merged`    | preparation PR 已合并，merge SHA 已确认               | `frozen` / `discarded`   |
| `frozen`    | source archive 与 input manifest 已冻结               | `published`              |
| `published` | tag、GitHub Release、二进制与 OCI digest 已发布并验证 | `completed`              |
| `completed` | 终态                                                  | -                        |
| `discarded` | 终态；版本永久烧毁                                    | -                        |

- 同一 claim key 的重复 dispatch 只在 source、target、policy、operator 完全一致时复用。
- 同一时间只允许一个非终态 identity；不同 source 或不同 target 争抢同一 key 必须冲突。
- 版本 collision、tag 被其他 SHA 占用、publication target 已属于另一 identity 时必须停止，不能
  静默分配 successor。
- `frozen` 不能 discard；只能 same-identity recovery。`published` 不能 discard；只能验证并
  complete。

## Preparation PR 与 witness

- 控制器用 GitHub `createCommitOnBranch` 创建 signed `VERSION`-only commit，`expectedHeadOid`
  固定为 dispatch source SHA。
- 控制器创建 PR 到 `main`，dispatch `CI Pipeline`、`Quality Gates`、`Docs Pages` 到精确
  preparation head。
- preparation PR 只改 `VERSION`；`pull_request` workflows 通过 `paths-ignore: [VERSION]` 跳过，
  required checks 由 controller 的 `workflow_dispatch` run 提供，避免 bot-created PR 的 approval
  状态阻塞 auto-merge。
- 只有 SHA、workflow、branch、repository 全部匹配且 completed successful 的 checks 才被接受。
- 所有 required checks 成功后，控制器先把它们的 exact contexts 以 commit status 发布到
  preparation head，使 `GITHUB_TOKEN`-created PR 的 required-check rollup 可见；status 只在对应
  check run 已成功时发布，失败仍 fail closed。
- 随后通过 Checks API 发布幂等 informational
  `Release Preparation Witness`；witness 只作为控制器侧 attestation，不进入 branch protection 的
  required checks，不阻塞普通 PR，也不绕过审批、不隐藏失败 check、不放宽分支保护。
- 如果 auto-merge 因 PR 已 clean 无法启用，控制器以 exact head SHA 调用受保护的 merge API；
  这仍经过 branch protection，不绕过 checks。
- 合并前确认 `main` 未移动到其他 source；合并后确认 exact merge SHA、signed commit 与 `main`
  可达性。
- 如果 preparation PR 被关闭未合并，reservation 进入 `discarded`，版本烧毁。

## 冻结、构建与发布

- `resolve` 验证 reservation、merge commit、tag identity 与 main CI；main CI 终态失败且无产物时
  转入 `discarded`。
- auto-merge 未产生 `push` main CI 时，preparation controller 在合并后显式 dispatch
  `CI Pipeline` 到 `main`；`resolve` 接受同一 merge SHA 的 `push` 或 controller dispatch 的
  `workflow_dispatch` run。
- `freeze` 从 merge SHA 生成 `release-source.tar.gz` 与 `release-inputs.json`，记录 source
  archive digest、lockfile digest、commit range、policy 与 reservation。
- 所有 build job 只消费 `release-inputs` artifact；`web/dist` 只构建一次并复用给 Docker 与
  binary job。
- 每个 artifact 只构建一次并记录 digest；`docker-manifest` 导出多架构 manifest digest。
- `github-release` 生成 `release-manifest.json`，上传二进制、source archive、manifest，验证
  GitHub Release assets 后把 reservation 从 `frozen` 推进到 `published`，再验证并推进到
  `completed`。
- stable 更新 `latest`；rc 只发布精确版本 tag，不更新 `latest`，GitHub Release 为 prerelease。

## Recovery 与 cancel

- `Release Recovery` 只接受 `reservation_id`，不接受 target；它从 reservation 读取同一
  version、tag、merge SHA、channel 与 digest。
- recovery 只补齐缺失步骤，不重新计算 baseline、不改 tag 指向、不创建 successor。
- `Release Cancel` 只允许 `claimed` / `prepared` / `merged` 且尚未产生产物时 discard；版本永久
  烧毁。`frozen` / `published` 只能 recovery。
- 失败通知必须包含 reservation、version、tag、channel、source/merge SHA、run URL、attempt 与
  recovery/cancel 命令；transport 仍由既有 Oidrune OIDC 路径提供。

## Deploy 边界

- 本仓库的 automated release unit 结束于 `completed`：tag、GitHub Release、二进制与 OCI
  digest 已发布并验证。
- 生产部署由 owner 侧执行，必须使用 `release-manifest.json` 与不可变 OCI digest；不得为部署
  重新构建、重打 tag 或使用 `latest` 替代精确 digest。
- `.github/quality-gates.json` 的 `deploy_gate` 明确声明 owner-side external target；在 owner
  提供 deploy target、credentials、environment approval 与 smoke test 之前，不把部署写成自动
  gate。

## Owner prerequisites

- `v*` tag namespace 受 deletion 保护；release workflow 负责创建 tag，遇到任何已存在的 tag 时
  fail closed，不移动或覆盖 tag。
- `release-state` 分支允许 GitHub Actions 写入，并由 maintainer 审计。
- `main` 分支保护要求 `.github/quality-gates.json` 声明的 checks、signed commits、PR-only、
  strict up-to-date、禁 force-push 与禁删除。
- 迁移顺序：先把 GitHub `main` branch protection 的 required checks 从旧
  `Release intent label gate` 同步到 `.github/quality-gates.json` 的 required checks；
  `Release Preparation Witness` 保持 informational，不加入 required checks。合并本变更后再按最终
  声明复核。
- 允许仓库 auto-merge，并允许 `GITHUB_TOKEN` 创建 branch/commit/PR/check run。
- 生产部署目标、凭据、environment approval 与 smoke test 由 owner 另行准备。
- 通知 transport 继续使用已选定的 Oidrune OIDC reusable workflow；不新增 secret 或渠道。

## GitHub settings

- `main` branch protection：required checks 与 `.github/quality-gates.json` 的
  `required_checks` 一致，strict、signed commits、PR-only、admins enforced、禁 force-push、禁
  deletion；`Release Preparation Witness` 是 informational controller check，不在 required checks
  中。
- repository ruleset `Release tag immutability (v*)`：对 `refs/tags/v*` 禁止 deletion；当前没有
  常驻 bypass actor；release workflow 只创建 tag，遇到已存在 tag 时 fail closed，不移动或覆盖
  tag；异常删除修复需先编辑 ruleset。
- repository ruleset `Release state branch protection`：对 `refs/heads/release-state` 禁止
  deletion、non-fast-forward 与 merge commit；当前没有常驻 bypass actor，修复前需先编辑
  ruleset；Actions 的 fast-forward CAS 写入正常通过。
- repository settings：auto-merge 已启用；GitHub Actions 可以创建 PR 与 check run。

## 验证

```bash
python3 .github/scripts/release_policy.py
python3 .github/scripts/check_quality_gates.py
python3 -m unittest \
  tests/test_manual_release.py \
  tests/test_release_workflow.py \
  tests/test_release_failure_notifier.py \
  tests/test_notify_release_workflow.py
python3 - <<'PY'
import yaml
for path in (
    ".github/workflows/release.yml",
    ".github/workflows/release-pipeline.yml",
    ".github/workflows/release-recovery.yml",
    ".github/workflows/release-cancel.yml",
    ".github/workflows/notify-release-failure.yml",
    ".github/workflows/ci.yml",
):
    yaml.safe_load(open(path))
    print("ok", path)
PY
```

owner-side 远端对齐：

```bash
python3 .github/scripts/check_quality_gates.py \
  --emit-branch-protection-payload > /tmp/tavily-hikari-branch-protection.json
python3 .github/scripts/check_quality_gates.py \
  --github-live IvanLi-CN/tavily-hikari --github-branch main
```

## 相关文件

- `.github/release-contract.json`
- `.github/scripts/release_version.py`
- `.github/scripts/release_policy.py`
- `.github/scripts/release_state.py`
- `.github/scripts/release_prepare.py`
- `.github/scripts/release_pipeline.py`
- `.github/workflows/release.yml`
- `.github/workflows/release-pipeline.yml`
- `.github/workflows/release-recovery.yml`
- `.github/workflows/release-cancel.yml`
- `.github/quality-gates.json`
- `docs/adr/0014-manual-version-release-delivery.md`
