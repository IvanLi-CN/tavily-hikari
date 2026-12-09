---
title: Dispatch-only manual release with GITHUB_TOKEN
module: tavily-hikari
problem_type: github_actions_release_automation
component: manual-release-controller
tags:
  - release
  - github-actions
  - auto-merge
  - branch-protection
  - tags
status: active
related_specs:
  - docs/specs/manual-version-release-delivery/SPEC.md
---

# Dispatch-only manual release with GITHUB_TOKEN

## Context

Manual release uses one `workflow_dispatch` target. The controller reserves a release identity, creates a
`VERSION`-only preparation PR with the built-in `GITHUB_TOKEN`, dispatches `CI Pipeline`, `Quality Gates`, and
`Docs Pages` on the exact preparation head, and relies on protected auto-merge. The tag namespace and the
durable `release-state` branch are protected without a standing bypass actor.

This is the path to use when the owner must be able to dispatch once and let the workflow publish without
creating a tag, running CI, or merging the PR by hand.

## Symptoms

- The preparation PR has no required-check rollup or reports "no checks", even though the dispatched workflows
  completed successfully on its head SHA.
- Auto-merge stays enabled but never merges; branch protection reports missing required contexts.
- `enablePullRequestAutoMerge` returns `422 Pull request is in clean status` after the required status contexts
  are published.
- After the preparation PR merges, the controller fails with `main moved ... while waiting for preparation PR`
  even though the move is the PR's own merge commit.
- `POST /git/refs` for the release tag returns `403` under an `update`/`deletion` tag ruleset. The repository is
  user-owned, so the GitHub Actions integration cannot be added as a ruleset bypass actor.
- `release-state` writes succeed only when the branch ruleset has an unnecessary admin bypass.

## Root cause

- A pull request created by `GITHUB_TOKEN` does not expose `workflow_dispatch` check runs in its required-check
  rollup. The check runs exist on the head SHA, but branch protection does not see the required contexts.
- Commit statuses and check runs use different rollup paths. Publishing the exact required contexts as commit
  statuses makes the PR visible to branch protection; doing that before arming auto-merge makes the PR clean, and
  GitHub refuses to enable auto-merge on a clean PR.
- Checking `main` before reading the preparation PR treats the PR's own merge commit as an unrelated main move.
  Only a main move while the PR is still open is a conflict.
- A user-owned repository cannot grant the GitHub Actions integration a tag-ruleset bypass. The `update` rule
  therefore blocks the workflow's tag creation. A PAT or manual tag works around it, but breaks the dispatch-only
  contract.
- The `release-state` ruleset only needs deletion, non-fast-forward, and linear-history protection. Fast-forward
  API commits from `GITHUB_TOKEN` do not require a bypass.

## Resolution

### Preparation checks and status bridge

1. Dispatch `CI Pipeline`, `Quality Gates`, and `Docs Pages` on the exact preparation head.
2. Accept only runs whose repository, workflow, branch, SHA, and completed-success conclusion all match the
   reserved preparation identity.
3. Verify every required check run is completed successfully. Keep the successful check run per context for the
   status target.
4. Create the informational witness check run.
5. Confirm `main` still equals the dispatch source while the PR is open.
6. Arm auto-merge while the PR is still blocked by missing required contexts.
7. Publish the exact required contexts as commit statuses on the preparation head:
   - `POST /repos/{owner}/{repo}/statuses/{head_sha}` with `state=success` and the exact required context name.
   - Read `GET /repos/{owner}/{repo}/commits/{head_sha}/status` first; skip an existing success, fail closed on
     an existing failure or error, and republish a pending context as success only after the check run is green.
   - Use the check run URL as `target_url`; do not invent a success status without a matching successful check.
8. Wait for the protected merge. Read the PR before checking `main`: return immediately when `merged=true`; only
   compare `main` with the dispatch source while the PR is still open.
9. If auto-merge reports a clean PR, call `PUT /repos/{owner}/{repo}/pulls/{number}/merge` with the exact head SHA
   and `merge_method=merge`. Branch protection still evaluates the status contexts; this is a protected merge, not
   a bypass.

The release prepare job needs `statuses: write` in addition to `contents: write`, `checks: write`, and
`pull-requests: write`. The status bridge is a visibility bridge; it must never publish success before the
corresponding check run succeeds.

### Tags and durable state

- Set the `v*` tag ruleset to deletion-only with no standing bypass actor. The controller creates the annotated tag
  through the Git Data API and fails closed if any tag with that name already exists; it never updates or
  overwrites a tag. The ruleset prevents deletion; the controller enforces tag identity.
- If update protection at the ruleset level is mandatory, the workflow needs a token or GitHub App that can be a
  bypass actor. The built-in `GITHUB_TOKEN` cannot be that actor on a user-owned repository.
- Keep the `release-state` ruleset at deletion, non-fast-forward, and linear-history protection without a bypass.
  The state backend's fast-forward API commits pass normally.

## Guardrails / Reuse notes

- Do not add a PAT or manual tag to work around the tag ruleset unless the owner explicitly chooses that tradeoff.
- Do not publish status contexts before arming auto-merge; the clean-PR response is expected and must have the
  protected exact-head merge fallback.
- Do not compare `main` before reading whether the preparation PR is merged. The PR's own merge is the expected
  main move.
- The status bridge works when branch protection accepts the GitHub Actions app's statuses. If required checks are
  pinned to a different app, use a check-run bridge from that app or align the required-check app identity.
- Keep the check-run evidence and the status publication in the same controller step; a later retry must be
  idempotent by context and must fail closed on an existing failure.
- Treat the tag ruleset as deletion protection plus controller-enforced immutability. Document that boundary
  explicitly instead of claiming ruleset-level update protection that the workflow cannot satisfy.

## References

- `.github/scripts/release_prepare.py` — `wait_for_required_checks`, `publish_required_statuses`,
  `enable_auto_merge`, `merge_pull_request`, `wait_for_merge`.
- `.github/workflows/release.yml` — release prepare permissions and `statuses: write`.
- `.github/release-contract.json` — preparation checks, witness, and owner prerequisites.
- `docs/specs/manual-version-release-delivery/SPEC.md` — preparation, status bridge, merge, tag, and state policy.
- Dispatch-only verification: <https://github.com/IvanLi-CN/tavily-hikari/actions/runs/48300932549>.
