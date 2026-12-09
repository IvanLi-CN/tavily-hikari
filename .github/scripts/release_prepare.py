#!/usr/bin/env python3
"""Manual release controller: target -> reservation -> version-only PR -> merge identity.

This script implements the preparation half of the manual release contract. It never
derives a release target from labels, PRs, diffs, or CI state.
"""
from __future__ import annotations

import base64
import hashlib
import json
import os
import re
import sys
import time
from dataclasses import dataclass
from pathlib import Path
from typing import Any
from urllib.parse import quote

from github_api import GitHubApi, GitHubApiError
from release_policy import load_contract, validate_contract
from release_state import (
    GitHubStateBackend,
    ReleaseStateStore,
    StateConflict,
    StateError,
    store_from_contract,
)
from release_version import (
    VersionError,
    compare_versions,
    parse_version,
    resolve_target,
)

REPO_ROOT = Path(__file__).resolve().parents[2]
CONTRACT_PATH = REPO_ROOT / ".github" / "release-contract.json"
CHECK_POLL_SECONDS = 20
MERGE_POLL_SECONDS = 20
WORKFLOW_DISPATCH_WAIT_SECONDS = 600
CHECKS_TIMEOUT_SECONDS = 3600
MERGE_TIMEOUT_SECONDS = 1800
PREPARATION_WORKFLOW_FILES = {
    "CI Pipeline": "ci.yml",
    "Quality Gates": "quality-gates.yml",
    "Docs Pages": "docs-pages.yml",
}


@dataclass
class Context:
    api: GitHubApi
    repo: str
    owner: str
    name: str
    contract: dict[str, Any]
    contract_sha256: str
    target: str
    source_sha: str
    actor: str
    run_id: str
    run_attempt: str
    server_url: str
    store: ReleaseStateStore


class ReleaseError(RuntimeError):
    pass


def log(message: str) -> None:
    print(f"[release-prepare] {message}", flush=True)


def repo_path(ctx: Context, suffix: str) -> str:
    return f"/repos/{ctx.repo}{suffix}"


def get_json(ctx: Context, path: str, *, allow_404: bool = False) -> Any:
    return ctx.api.request_json("GET", path, allow_404=allow_404)


def post_json(ctx: Context, path: str, payload: dict[str, Any]) -> Any:
    return ctx.api.request_json("POST", path, payload=payload)


def patch_json(ctx: Context, path: str, payload: dict[str, Any]) -> Any:
    return ctx.api.request_json("PATCH", path, payload=payload)


def get_ref(ctx: Context, ref: str) -> dict[str, Any] | None:
    return get_json(ctx, repo_path(ctx, f"/git/ref/{ref}"), allow_404=True)


def get_commit(ctx: Context, sha: str) -> dict[str, Any]:
    response = get_json(ctx, repo_path(ctx, f"/git/commits/{sha}"))
    if not isinstance(response, dict):
        raise ReleaseError(f"cannot read commit {sha}")
    return response


def get_branch_head(ctx: Context, branch: str) -> str | None:
    ref = get_ref(ctx, f"heads/{quote(branch, safe='/')}")
    if ref is None:
        return None
    try:
        return ref["object"]["sha"]
    except (KeyError, TypeError) as exc:
        raise ReleaseError(f"invalid branch ref for {branch}") from exc


def get_tag_commit(ctx: Context, tag: str) -> str | None:
    ref = get_ref(ctx, f"tags/{quote(tag, safe='/')}")
    if ref is None:
        return None
    obj = ref.get("object") if isinstance(ref, dict) else None
    if not isinstance(obj, dict):
        raise ReleaseError(f"invalid tag ref for {tag}")
    if obj.get("type") == "commit":
        return obj.get("sha")
    if obj.get("type") == "tag":
        tag_object = get_json(ctx, repo_path(ctx, f"/git/tags/{obj['sha']}"))
        if not isinstance(tag_object, dict):
            raise ReleaseError(f"cannot peel tag {tag}")
        target = tag_object.get("object")
        if not isinstance(target, dict) or target.get("type") != "commit":
            raise ReleaseError(f"tag {tag} does not point to a commit")
        return target.get("sha")
    raise ReleaseError(f"tag {tag} points to unsupported object type {obj.get('type')!r}")


def is_ancestor_of_main(ctx: Context, sha: str) -> bool:
    response = get_json(ctx, repo_path(ctx, f"/compare/{sha}...main"))
    if not isinstance(response, dict):
        return False
    return response.get("status") in {"ahead", "identical"}


def get_pull(ctx: Context, number: int) -> dict[str, Any]:
    response = get_json(ctx, repo_path(ctx, f"/pulls/{number}"))
    if not isinstance(response, dict):
        raise ReleaseError(f"cannot read pull request {number}")
    return response


def get_commit_pulls(ctx: Context, sha: str) -> list[dict[str, Any]]:
    response = get_json(ctx, repo_path(ctx, f"/commits/{sha}/pulls?per_page=100"))
    if not isinstance(response, list):
        raise ReleaseError(f"cannot read pull requests for commit {sha}")
    return [item for item in response if isinstance(item, dict)]


def get_check_runs(ctx: Context, sha: str) -> list[dict[str, Any]]:
    response = get_json(
        ctx,
        repo_path(ctx, f"/commits/{sha}/check-runs?per_page=100&filter=latest"),
    )
    if not isinstance(response, dict):
        raise ReleaseError(f"cannot read check runs for {sha}")
    runs = response.get("check_runs")
    if not isinstance(runs, list):
        raise ReleaseError(f"invalid check run response for {sha}")
    return [item for item in runs if isinstance(item, dict)]


def find_ci_run_for_commit(ctx: Context, sha: str) -> dict[str, Any] | None:
    matches: list[dict[str, Any]] = []
    seen_suites: set[int] = set()
    for check in get_check_runs(ctx, sha):
        suite = check.get("check_suite")
        if not isinstance(suite, dict):
            continue
        suite_id = suite.get("id")
        if not isinstance(suite_id, int) or suite_id in seen_suites:
            continue
        seen_suites.add(suite_id)
        runs = get_json(
            ctx,
            repo_path(ctx, f"/actions/runs?check_suite_id={suite_id}&per_page=100"),
        )
        if not isinstance(runs, dict):
            continue
        for run in runs.get("workflow_runs", []):
            if not isinstance(run, dict):
                continue
            if (
                run.get("name") == "CI Pipeline"
                and run.get("head_sha") == sha
                and run.get("event") in {"push", "workflow_dispatch"}
                and run.get("conclusion") == "success"
            ):
                matches.append(run)
    if not matches:
        return None
    return max(
        matches,
        key=lambda run: (run.get("run_number") or 0, run.get("created_at") or ""),
    )


def verify_source(ctx: Context) -> dict[str, Any]:
    if not ctx.source_sha:
        raise ReleaseError("missing source SHA")
    commit = get_commit(ctx, ctx.source_sha)
    verification = commit.get("verification") if isinstance(commit, dict) else None
    if not isinstance(verification, dict) or verification.get("verified") is not True:
        raise ReleaseError(f"source commit {ctx.source_sha} is not signature-verified")
    if not is_ancestor_of_main(ctx, ctx.source_sha):
        raise ReleaseError(f"source commit {ctx.source_sha} is not on main")

    pulls = get_commit_pulls(ctx, ctx.source_sha)
    merged = [
        pull
        for pull in pulls
        if pull.get("merged_at")
        and isinstance(pull.get("base"), dict)
        and pull["base"].get("ref") == "main"
    ]
    if len(merged) != 1:
        raise ReleaseError(
            f"source commit {ctx.source_sha} must map to exactly one merged PR to main; "
            f"found {len(merged)}"
        )
    pull = merged[0]
    if pull.get("merge_commit_sha") not in (None, ctx.source_sha):
        raise ReleaseError(
            f"source commit {ctx.source_sha} does not match PR merge commit "
            f"{pull.get('merge_commit_sha')}"
        )
    if find_ci_run_for_commit(ctx, ctx.source_sha) is None:
        raise ReleaseError(f"source commit {ctx.source_sha} has no successful main CI Pipeline run")
    return pull


def validate_tag_for_version(ctx: Context, version: str, merge_sha: str) -> str:
    tag = f"v{version}"
    tag_commit = get_tag_commit(ctx, tag)
    if tag_commit is None:
        raise ReleaseError(f"required tag {tag} is missing")
    if tag_commit != merge_sha:
        raise ReleaseError(
            f"tag {tag} points to {tag_commit}, expected {merge_sha}; refusing to reuse it"
        )
    return tag


def validate_baseline(ctx: Context, state: dict[str, Any]) -> dict[str, Any]:
    baseline = ctx.store.baseline()
    semantic_version = baseline["semantic_version"]
    semantic_tag = baseline["semantic_tag"]
    try:
        parsed_baseline = parse_version(semantic_version)
    except VersionError as exc:
        raise ReleaseError(f"trusted baseline {semantic_version!r} is not valid SemVer") from exc
    if parsed_baseline.prerelease:
        raise ReleaseError(f"trusted baseline {semantic_version} must be a final version")
    highest = highest_final_tag(ctx)
    if highest is not None and compare_versions(parsed_baseline, highest[0]) < 0:
        raise ReleaseError(
            f"trusted baseline {semantic_version} is behind existing final tag {highest[1]}; "
            "update the release-state baseline before dispatching"
        )
    tag_commit = get_tag_commit(ctx, semantic_tag)
    if tag_commit is None:
        raise ReleaseError(f"trusted baseline tag {semantic_tag} is missing")
    if not is_ancestor_of_main(ctx, tag_commit):
        raise ReleaseError(f"trusted baseline tag {semantic_tag} is not on main")

    matching = [
        item
        for item in state["reservations"]
        if item.get("canonical_version") == semantic_version
        and item.get("state") in ctx.store.semantic_states
    ]
    if matching:
        reservation = matching[0]
        merge_sha = reservation.get("merge_sha")
        if not merge_sha:
            raise ReleaseError(
                f"release-state baseline {semantic_version} has no merge SHA"
            )
        if tag_commit != merge_sha:
            raise ReleaseError(
                f"release-state baseline {semantic_version} tag points to {tag_commit}, "
                f"expected {merge_sha}"
            )
    return baseline


def highest_final_tag(ctx: Context) -> tuple[Any, str] | None:
    tags = get_json(ctx, repo_path(ctx, "/tags?per_page=100"))
    if not isinstance(tags, list):
        return None
    highest: tuple[Any, str] | None = None
    for item in tags:
        if not isinstance(item, dict):
            continue
        name = item.get("name")
        if not isinstance(name, str) or not name.startswith("v"):
            continue
        try:
            version = parse_version(name[1:])
        except VersionError:
            continue
        if version.prerelease:
            continue
        if highest is None or compare_versions(version, highest[0]) > 0:
            highest = (version, name)
    return highest


def check_occupancy(
    ctx: Context,
    state: dict[str, Any],
    request: dict[str, Any],
    baseline: dict[str, Any],
) -> None:
    version = request["canonical_version"]
    tag = request["tag"]
    tag_commit = get_tag_commit(ctx, tag)
    existing = next(
        (
            item
            for item in state["reservations"]
            if item.get("canonical_version") == version
        ),
        None,
    )
    if existing is not None:
        identity_keys = (
            "claim_key",
            "source_sha",
            "target",
            "policy_id",
            "policy_version",
            "policy_sha256",
            "operator",
        )
        if not all(existing.get(key) == request.get(key) for key in identity_keys):
            raise ReleaseError(
                f"version {version} belongs to a different release identity: "
                f"{existing.get('reservation_id')}"
            )
        if tag_commit is not None:
            merge_sha = existing.get("merge_sha")
            if not merge_sha or tag_commit != merge_sha:
                raise ReleaseError(
                    f"tag {tag} exists but does not match reservation merge SHA {merge_sha}"
                )
        return
    if version in baseline["occupancy_versions"]:
        raise ReleaseError(
            f"version {version} is already occupied or burned; choose an explicit higher target"
        )
    if tag_commit is not None:
        raise ReleaseError(f"tag {tag} already exists; refusing to reuse or overwrite it")


def branch_has_version(ctx: Context, branch: str, version: str) -> bool:
    contents = get_json(
        ctx,
        repo_path(ctx, f"/contents/VERSION?ref={quote(branch, safe='')}"),
        allow_404=True,
    )
    if not isinstance(contents, dict):
        return False
    try:
        decoded = base64.b64decode(contents["content"]).decode("utf-8").strip()
    except (KeyError, ValueError) as exc:
        raise ReleaseError(f"cannot decode VERSION on {branch}") from exc
    return decoded == version


def verify_version_only_commit(
    ctx: Context, base_sha: str, head_sha: str, version: str
) -> None:
    if base_sha == head_sha:
        raise ReleaseError("preparation commit must advance the source commit")
    comparison = get_json(
        ctx,
        repo_path(ctx, f"/compare/{base_sha}...{head_sha}"),
    )
    if not isinstance(comparison, dict):
        raise ReleaseError(f"cannot compare {base_sha}...{head_sha}")
    if comparison.get("status") != "ahead" or comparison.get("behind_by") != 0:
        raise ReleaseError(
            f"preparation commit {head_sha} is not a direct descendant of {base_sha}"
        )
    files = comparison.get("files")
    if not isinstance(files, list) or len(files) != 1:
        raise ReleaseError(
            f"preparation commit {head_sha} must change exactly one file, found "
            f"{len(files) if isinstance(files, list) else 'unknown'}"
        )
    changed = files[0]
    if not isinstance(changed, dict) or changed.get("filename") != "VERSION":
        raise ReleaseError(f"preparation commit {head_sha} must only change VERSION")
    if changed.get("status") not in {"added", "modified"}:
        raise ReleaseError(
            f"preparation commit {head_sha} has unexpected VERSION status "
            f"{changed.get('status')!r}"
        )
    if not branch_has_version(ctx, head_sha, version):
        raise ReleaseError(f"preparation commit {head_sha} does not contain VERSION={version}")


def ensure_branch_and_commit(ctx: Context, branch: str, version: str) -> str:
    head = get_branch_head(ctx, branch)
    if head is None:
        post_json(
            ctx,
            repo_path(ctx, "/git/refs"),
            {"ref": f"refs/heads/{branch}", "sha": ctx.source_sha},
        )
        head = ctx.source_sha

    if head != ctx.source_sha:
        commit = get_commit(ctx, head)
        parents = commit.get("parents") if isinstance(commit, dict) else None
        parent_shas = [
            item.get("sha") for item in parents if isinstance(item, dict)
        ] if isinstance(parents, list) else []
        if parent_shas != [ctx.source_sha]:
            raise ReleaseError(
                f"preparation branch {branch} exists at {head} but is not the expected "
                f"version-only child of {ctx.source_sha}"
            )
        verify_version_only_commit(ctx, ctx.source_sha, head, version)
        return head

    mutation = """
    mutation PrepareRelease($input: CreateCommitOnBranchInput!) {
      createCommitOnBranch(input: $input) {
        commit { oid url }
      }
    }
    """
    variables = {
        "input": {
            "branch": {
                "repositoryNameWithOwner": ctx.repo,
                "branchName": branch,
            },
            "message": {
                "headline": f"chore(release): prepare {version}",
                "body": (
                    f"Manual release preparation for {version}.\n\n"
                    f"Reservation: {ctx.run_id}/{ctx.run_attempt}\n"
                    f"Source: {ctx.source_sha}\n"
                ),
            },
            "fileChanges": {
                "additions": [
                    {
                        "path": "VERSION",
                        "contents": base64.b64encode(
                            f"{version}\n".encode("utf-8")
                        ).decode("ascii"),
                    }
                ]
            },
            "expectedHeadOid": ctx.source_sha,
        }
    }
    data = ctx.api.graphql(mutation, variables)
    commit = data.get("createCommitOnBranch", {}).get("commit", {})
    oid = commit.get("oid")
    if not isinstance(oid, str) or not oid:
        raise ReleaseError("createCommitOnBranch did not return a commit oid")
    if not branch_has_version(ctx, branch, version):
        raise ReleaseError(f"prepared commit {oid} does not contain VERSION={version}")
    return oid


def ensure_pull_request(ctx: Context, branch: str, version: str, head_sha: str) -> dict[str, Any]:
    pulls = get_json(
        ctx,
        repo_path(
            ctx,
            f"/pulls?head={quote(ctx.owner + ':' + branch, safe='')}&state=all&per_page=100",
        ),
    )
    if not isinstance(pulls, list):
        raise ReleaseError("cannot list preparation pull requests")
    branch_pulls = [
        item
        for item in pulls
        if isinstance(item, dict)
        and item.get("head", {}).get("ref") == branch
    ]
    for pull in branch_pulls:
        if pull.get("base", {}).get("ref") != "main":
            raise ReleaseError("preparation PR does not target main")
        if pull.get("head", {}).get("sha") != head_sha:
            raise ReleaseError(
                f"preparation PR head {pull.get('head', {}).get('sha')} does not match {head_sha}"
            )
        if pull.get("merged") is True:
            return pull
    open_pulls = [item for item in branch_pulls if item.get("state") == "open"]
    if open_pulls:
        pull = open_pulls[0]
        if pull.get("base", {}).get("ref") != "main":
            raise ReleaseError("preparation PR does not target main")
        if pull.get("head", {}).get("sha") != head_sha:
            raise ReleaseError(
                f"preparation PR head {pull.get('head', {}).get('sha')} does not match {head_sha}"
            )
        return pull

    if branch_pulls:
        raise ReleaseError(
            f"preparation PR for {branch} is closed without merge; discard the reservation"
        )

    body = "\n".join(
        [
            f"Manual release preparation for `{version}`.",
            "",
            f"- Source SHA: `{ctx.source_sha}`",
            f"- Target: `{ctx.target}`",
            f"- Policy: `{ctx.contract['policy_id']} v{ctx.contract['policy_version']}`",
            f"- Reservation: `{ctx.run_id}/{ctx.run_attempt}`",
            "",
            "This PR only changes `VERSION`. The release controller dispatches the required",
            "checks, publishes the preparation witness, and enables protected auto-merge.",
        ]
    )
    response = post_json(
        ctx,
        repo_path(ctx, "/pulls"),
        {
            "title": f"chore(release): prepare {version}",
            "head": branch,
            "base": "main",
            "body": body,
            "draft": False,
        },
    )
    if not isinstance(response, dict):
        raise ReleaseError("GitHub did not return the created pull request")
    return response


def dispatch_workflow(ctx: Context, workflow_file: str, ref: str) -> None:
    try:
        ctx.api.request_text(
            "POST",
            repo_path(ctx, f"/actions/workflows/{workflow_file}/dispatches"),
            payload={"ref": ref},
        )
    except GitHubApiError as exc:
        raise ReleaseError(f"cannot dispatch {workflow_file} on {ref}: {exc}") from exc


def workflow_runs_for_branch(ctx: Context, branch: str) -> list[dict[str, Any]]:
    response = get_json(
        ctx,
        repo_path(
            ctx,
            f"/actions/runs?branch={quote(branch, safe='')}&event=workflow_dispatch&per_page=100",
        ),
    )
    if not isinstance(response, dict):
        return []
    runs = response.get("workflow_runs")
    return [item for item in runs if isinstance(item, dict)] if isinstance(runs, list) else []


def dispatch_run_ids(
    ctx: Context, branch: str, workflow_names: list[str]
) -> dict[str, set[int]]:
    existing = {name: set() for name in workflow_names}
    for run in workflow_runs_for_branch(ctx, branch):
        name = run.get("name")
        run_id = run.get("id")
        if name in existing and isinstance(run_id, int):
            existing[name].add(run_id)
    return existing


def dispatch_preparation_workflows(
    ctx: Context, branch: str, workflow_names: list[str]
) -> dict[str, set[int]]:
    existing = dispatch_run_ids(ctx, branch, workflow_names)
    for name in workflow_names:
        workflow_file = PREPARATION_WORKFLOW_FILES.get(name)
        if workflow_file is None:
            raise ReleaseError(f"no workflow file mapping for preparation workflow {name!r}")
        dispatch_workflow(ctx, workflow_file, branch)
    return existing


def wait_for_dispatched_runs(
    ctx: Context,
    branch: str,
    head_sha: str,
    workflow_names: list[str],
    existing_ids: dict[str, set[int]],
    deadline: float,
) -> None:
    pending = set(workflow_names)
    while time.time() < deadline:
        runs = workflow_runs_for_branch(ctx, branch)
        for run in runs:
            if run.get("head_sha") != head_sha:
                continue
            name = run.get("name")
            if name not in pending:
                continue
            run_id = run.get("id")
            if not isinstance(run_id, int) or run_id in existing_ids.get(name, set()):
                continue
            conclusion = run.get("conclusion")
            if run.get("status") == "completed" and conclusion not in (None, "success"):
                raise ReleaseError(
                    f"dispatched workflow {name!r} failed for {head_sha}: {conclusion}"
                )
            pending.remove(name)
        if not pending:
            return
        time.sleep(CHECK_POLL_SECONDS)
    raise ReleaseError(
        "timed out waiting for dispatched workflows: " + ", ".join(sorted(pending))
    )


def wait_for_required_checks(
    ctx: Context,
    head_sha: str,
    required: list[str],
    deadline: float,
) -> dict[str, dict[str, Any]]:
    pending = set(required)
    successful: dict[str, dict[str, Any]] = {}
    while time.time() < deadline:
        checks = get_check_runs(ctx, head_sha)
        by_name: dict[str, list[dict[str, Any]]] = {}
        for check in checks:
            name = check.get("name")
            if isinstance(name, str):
                by_name.setdefault(name, []).append(check)
        for name in list(pending):
            candidates = by_name.get(name, [])
            if not candidates:
                continue
            failed = [
                item for item in candidates if item.get("conclusion") not in (None, "success")
            ]
            if failed:
                raise ReleaseError(
                    f"required check {name!r} failed for {head_sha}: "
                    f"{failed[0].get('conclusion')}"
                )
            success_candidates = [
                item
                for item in candidates
                if item.get("status") == "completed" and item.get("conclusion") == "success"
            ]
            if success_candidates:
                successful[name] = max(
                    success_candidates,
                    key=lambda item: (item.get("completed_at") or "", item.get("id") or 0),
                )
                pending.remove(name)
        if not pending:
            return successful
        time.sleep(CHECK_POLL_SECONDS)
    raise ReleaseError(
        "timed out waiting for required checks: " + ", ".join(sorted(pending))
    )


def publish_required_statuses(
    ctx: Context,
    head_sha: str,
    required: list[str],
    checks: dict[str, dict[str, Any]],
) -> None:
    """Publish status contexts so a GITHUB_TOKEN-created PR gets a visible rollup.

    GitHub does not expose workflow_dispatch check runs in the required-check rollup of
    a pull request created by the built-in GITHUB_TOKEN. The dispatched check runs are
    still the evidence; publish their exact required contexts as commit statuses only
    after they succeeded. Branch protection still evaluates the contexts, so this is a
    visibility bridge, not a bypass.
    """
    missing = sorted(set(required) - set(checks))
    if missing:
        raise ReleaseError("missing successful required checks: " + ", ".join(missing))

    response = get_json(ctx, repo_path(ctx, f"/commits/{head_sha}/status"))
    existing = response.get("statuses", []) if isinstance(response, dict) else []
    latest: dict[str, dict[str, Any]] = {}
    for status in existing:
        if not isinstance(status, dict):
            continue
        context = status.get("context")
        if isinstance(context, str) and context not in latest:
            latest[context] = status

    published = 0
    for name in required:
        current = latest.get(name)
        if current is not None:
            state = current.get("state")
            if state == "success":
                continue
            if state in {"failure", "error"}:
                raise ReleaseError(
                    f"existing status context {name!r} is {state}; refusing to overwrite it"
                )

        check = checks.get(name)
        if not isinstance(check, dict):
            raise ReleaseError(f"missing successful check run for {name!r}")
        target_url = check.get("html_url") or check.get("details_url")
        if not isinstance(target_url, str) or not target_url:
            target_url = f"https://github.com/{ctx.repo}/commit/{head_sha}/checks"
        payload = {
            "state": "success",
            "context": name,
            "description": "Verified by dispatched release preparation workflow",
            "target_url": target_url,
        }
        created = post_json(ctx, repo_path(ctx, f"/statuses/{head_sha}"), payload)
        if (
            not isinstance(created, dict)
            or created.get("state") != "success"
            or created.get("context") != name
        ):
            raise ReleaseError(f"GitHub did not publish status context {name!r}")
        published += 1
    log(f"published {published} required status context(s) on {head_sha}")


def create_witness(ctx: Context, head_sha: str, reservation: dict[str, Any]) -> int:
    name = ctx.contract["preparation"]["witness_check"]
    for check in get_check_runs(ctx, head_sha):
        if check.get("name") == name and check.get("status") == "completed":
            if check.get("conclusion") == "success":
                return int(check.get("id", 0))
            raise ReleaseError(f"existing witness check {name!r} is not successful")
    summary = json.dumps(
        {
            "reservation_id": reservation["reservation_id"],
            "version": reservation["canonical_version"],
            "source_sha": reservation["source_sha"],
            "target": reservation["target"],
            "policy": reservation["policy_id"],
        },
        indent=2,
        sort_keys=True,
    )
    response = post_json(
        ctx,
        repo_path(ctx, "/check-runs"),
        {
            "name": name,
            "head_sha": head_sha,
            "status": "completed",
            "conclusion": "success",
            "external_id": reservation["reservation_id"],
            "output": {
                "title": f"Release preparation verified for {reservation['canonical_version']}",
                "summary": summary,
            },
        },
    )
    if not isinstance(response, dict) or not isinstance(response.get("id"), int):
        raise ReleaseError("GitHub did not return a witness check run id")
    return int(response["id"])


def get_pull_node_id(ctx: Context, number: int) -> str:
    query = """
    query PullRequestNode($owner: String!, $name: String!, $number: Int!) {
      repository(owner: $owner, name: $name) {
        pullRequest(number: $number) { id state merged }
      }
    }
    """
    data = ctx.api.graphql(
        query,
        {"owner": ctx.owner, "name": ctx.name, "number": number},
    )
    pull = data.get("repository", {}).get("pullRequest", {})
    node_id = pull.get("id")
    if not isinstance(node_id, str) or not node_id:
        raise ReleaseError(f"cannot resolve pull request node id for #{number}")
    return node_id


def enable_auto_merge(ctx: Context, number: int) -> bool:
    node_id = get_pull_node_id(ctx, number)
    mutation = """
    mutation EnableAutoMerge($input: EnablePullRequestAutoMergeInput!) {
      enablePullRequestAutoMerge(input: $input) {
        pullRequest { number autoMergeRequest { enabledAt } }
      }
    }
    """
    try:
        ctx.api.graphql(
            mutation,
            {
                "input": {
                    "pullRequestId": node_id,
                    "mergeMethod": ctx.contract["preparation"]["merge_method"],
                }
            },
        )
        return True
    except GitHubApiError as exc:
        message = exc.message.lower()
        if "already enabled" in message:
            return True
        if "clean status" in message:
            return False
        raise ReleaseError(f"cannot enable auto-merge for #{number}: {exc}") from exc


def merge_pull_request(ctx: Context, number: int, head_sha: str) -> dict[str, Any]:
    response = ctx.api.request_json(
        "PUT",
        repo_path(ctx, f"/pulls/{number}/merge"),
        payload={
            "sha": head_sha,
            "merge_method": ctx.contract["preparation"]["merge_method"].lower(),
        },
    )
    if (
        not isinstance(response, dict)
        or response.get("merged") is not True
        or not isinstance(response.get("sha"), str)
    ):
        raise ReleaseError(f"cannot merge preparation PR #{number}: {response}")
    return {
        "merged": True,
        "merge_commit_sha": response["sha"],
        "state": "closed",
        "base": {"ref": "main"},
    }


def wait_for_merge(
    ctx: Context, number: int, deadline: float, expected_main_sha: str
) -> dict[str, Any]:
    while time.time() < deadline:
        pull = get_pull(ctx, number)
        if pull.get("merged") is True:
            return pull
        main_head = get_branch_head(ctx, "main")
        if main_head != expected_main_sha:
            raise ReleaseError(
                f"main moved from {expected_main_sha} to {main_head} while waiting for "
                f"preparation PR #{number}; discard the reservation and dispatch a new target"
            )
        if pull.get("state") == "closed":
            raise ReleaseError(f"preparation PR #{number} was closed without merge")
        mergeable_state = pull.get("mergeable_state")
        if mergeable_state == "dirty":
            raise ReleaseError(f"preparation PR #{number} has merge conflicts")
        time.sleep(MERGE_POLL_SECONDS)
    raise ReleaseError(f"timed out waiting for preparation PR #{number} to merge")


def ensure_prepared(ctx: Context, reservation: dict[str, Any]) -> dict[str, Any]:
    if reservation["state"] != "claimed":
        return reservation
    branch = reservation["preparation_branch"]
    version = reservation["canonical_version"]
    head_sha = ensure_branch_and_commit(ctx, branch, version)
    commit = get_commit(ctx, head_sha)
    verification = commit.get("verification") if isinstance(commit, dict) else None
    if not isinstance(verification, dict) or verification.get("verified") is not True:
        raise ReleaseError(f"preparation commit {head_sha} is not signature-verified")
    pull = ensure_pull_request(ctx, branch, version, head_sha)
    number = pull.get("number")
    if not isinstance(number, int):
        raise ReleaseError("preparation PR has no number")
    log(f"prepared {version} on {branch} (PR #{number}, head {head_sha})")
    return ctx.store.transition(
        reservation["reservation_id"],
        "claimed",
        "prepared",
        {
            "preparation_pr": number,
            "preparation_head_sha": head_sha,
        },
        actor=reservation["operator"],
    )


def ensure_merged(ctx: Context, reservation: dict[str, Any]) -> dict[str, Any]:
    if reservation["state"] in {"merged", "frozen", "published", "completed"}:
        return reservation
    if reservation["state"] == "prepared":
        number = reservation.get("preparation_pr")
        head_sha = reservation.get("preparation_head_sha")
        if not isinstance(number, int) or not isinstance(head_sha, str):
            raise ReleaseError("prepared reservation is missing PR or head SHA")

        pull = get_pull(ctx, number)
        if pull.get("merged") is True:
            merge_sha = pull.get("merge_commit_sha")
            if not isinstance(merge_sha, str) or not merge_sha:
                raise ReleaseError(f"merged PR #{number} has no merge commit SHA")
            merge_commit = get_commit(ctx, merge_sha)
            verification = (
                merge_commit.get("verification") if isinstance(merge_commit, dict) else None
            )
            if not isinstance(verification, dict) or verification.get("verified") is not True:
                raise ReleaseError(f"merge commit {merge_sha} is not signature-verified")
            if not is_ancestor_of_main(ctx, merge_sha):
                raise ReleaseError(f"merge commit {merge_sha} is not on main")
            if not branch_has_version(ctx, merge_sha, reservation["canonical_version"]):
                raise ReleaseError(
                    f"merge commit {merge_sha} does not contain "
                    f"VERSION={reservation['canonical_version']}"
                )
            verify_version_only_commit(
                ctx,
                reservation["source_sha"],
                merge_sha,
                reservation["canonical_version"],
            )
            return ctx.store.transition(
                reservation["reservation_id"],
                "prepared",
                "merged",
                {"merge_sha": merge_sha, "merge_commit_verified": True},
                actor=reservation["operator"],
            )
        if pull.get("state") == "closed":
            ctx.store.transition(
                reservation["reservation_id"],
                "prepared",
                "discarded",
                {"discard_reason": f"preparation PR #{number} closed without merge"},
                actor=reservation["operator"],
            )
            raise ReleaseError(f"preparation PR #{number} was closed without merge")

        branch = reservation["preparation_branch"]
        workflow_names = ctx.contract["preparation"]["dispatched_workflows"]
        existing_ids = dispatch_preparation_workflows(ctx, branch, workflow_names)
        deadline = time.time() + CHECKS_TIMEOUT_SECONDS
        wait_for_dispatched_runs(
            ctx,
            branch,
            head_sha,
            workflow_names,
            existing_ids,
            time.time() + WORKFLOW_DISPATCH_WAIT_SECONDS,
        )
        required_checks = ctx.contract["preparation"]["required_checks"]
        checks = wait_for_required_checks(ctx, head_sha, required_checks, deadline)
        witness_id = create_witness(ctx, head_sha, reservation)

        main_head = get_branch_head(ctx, "main")
        if main_head != ctx.source_sha:
            raise ReleaseError(
                f"main moved from {ctx.source_sha} to {main_head} during preparation; "
                "discard the reservation and dispatch a new target"
            )

        auto_merge_enabled = enable_auto_merge(ctx, number)
        publish_required_statuses(ctx, head_sha, required_checks, checks)
        if auto_merge_enabled:
            pull = wait_for_merge(
                ctx, number, time.time() + MERGE_TIMEOUT_SECONDS, ctx.source_sha
            )
        else:
            pull = merge_pull_request(ctx, number, head_sha)
        merge_sha = pull.get("merge_commit_sha")
        if not isinstance(merge_sha, str) or not merge_sha:
            raise ReleaseError(f"merged PR #{number} has no merge commit SHA")
        merge_commit = get_commit(ctx, merge_sha)
        verification = merge_commit.get("verification") if isinstance(merge_commit, dict) else None
        if not isinstance(verification, dict) or verification.get("verified") is not True:
            raise ReleaseError(f"merge commit {merge_sha} is not signature-verified")
        if not is_ancestor_of_main(ctx, merge_sha):
            raise ReleaseError(f"merge commit {merge_sha} is not on main")
        if not branch_has_version(ctx, merge_sha, reservation["canonical_version"]):
            raise ReleaseError(
                f"merge commit {merge_sha} does not contain "
                f"VERSION={reservation['canonical_version']}"
            )
        verify_version_only_commit(
            ctx,
            reservation["source_sha"],
            merge_sha,
            reservation["canonical_version"],
        )
        if pull.get("base", {}).get("ref") != "main":
            raise ReleaseError(f"preparation PR #{number} did not merge into main")
        log(f"merged preparation PR #{number} as {merge_sha}")
        if find_ci_run_for_commit(ctx, merge_sha) is None:
            dispatch_workflow(ctx, "ci.yml", "main")
        return ctx.store.transition(
            reservation["reservation_id"],
            "prepared",
            "merged",
            {
                "merge_sha": merge_sha,
                "merge_commit_verified": True,
                "witness_check_run_id": witness_id,
            },
            actor=reservation["operator"],
        )
    raise ReleaseError(f"cannot prepare reservation in state {reservation['state']!r}")


def write_outputs(values: dict[str, Any]) -> None:
    output_path = os.environ.get("GITHUB_OUTPUT")
    if not output_path:
        print(json.dumps(values, indent=2, sort_keys=True))
        return
    with open(output_path, "a", encoding="utf-8") as handle:
        for key, value in values.items():
            handle.write(f"{key}={'' if value is None else value}\n")


def main() -> int:
    target = os.environ.get("TARGET", "").strip()
    if not target:
        print("[release-prepare] TARGET is required", file=sys.stderr)
        return 2
    repo = os.environ.get("GITHUB_REPOSITORY", "")
    if "/" not in repo:
        print("[release-prepare] missing GITHUB_REPOSITORY", file=sys.stderr)
        return 2
    owner, name = repo.split("/", 1)
    token = os.environ.get("GITHUB_TOKEN", "")
    if not token:
        print("[release-prepare] missing GITHUB_TOKEN", file=sys.stderr)
        return 2

    contract_bytes = CONTRACT_PATH.read_bytes()
    contract = load_contract(CONTRACT_PATH)
    try:
        validate_contract(contract)
    except Exception as exc:
        print(f"[release-prepare] invalid release contract: {exc}", file=sys.stderr)
        return 2

    api = GitHubApi(token=token)
    backend = GitHubStateBackend(
        api,
        repo,
        contract["reservation"]["branch"],
        contract["reservation"]["state_file"],
    )
    store = store_from_contract(contract, backend)
    ctx = Context(
        api=api,
        repo=repo,
        owner=owner,
        name=name,
        contract=contract,
        contract_sha256=hashlib.sha256(contract_bytes).hexdigest(),
        target=target,
        source_sha=os.environ.get("GITHUB_SHA", ""),
        actor=os.environ.get("GITHUB_ACTOR", "unknown"),
        run_id=os.environ.get("GITHUB_RUN_ID", "0"),
        run_attempt=os.environ.get("GITHUB_RUN_ATTEMPT", "1"),
        server_url=os.environ.get("GITHUB_SERVER_URL", "https://github.com"),
        store=store,
    )

    try:
        state, _ = store.read()
        verify_source(ctx)
        baseline = validate_baseline(ctx, state)
        actor_key = f"github:{ctx.actor}"
        existing_for_source = next(
            (
                item
                for item in state["reservations"]
                if item.get("source_sha") == ctx.source_sha
                and item.get("target") == target
                and item.get("policy_id") == contract["policy_id"]
                and item.get("policy_version") == contract["policy_version"]
                and item.get("policy_sha256") == ctx.contract_sha256
                and item.get("operator") == actor_key
            ),
            None,
        )
        if existing_for_source is not None:
            resolved = {
                "version": existing_for_source["canonical_version"],
                "tag": existing_for_source["tag"],
                "channel": existing_for_source["channel"],
                "target": existing_for_source["target"],
                "target_kind": existing_for_source.get("target_kind", ""),
                "baseline": existing_for_source.get("baseline_version", ""),
                "claim_key": existing_for_source["claim_key"],
            }
        else:
            resolved = resolve_target(target, baseline["semantic_version"])

        reservation_id = (
            existing_for_source["reservation_id"]
            if existing_for_source is not None
            else f"rel-{resolved['version']}-{ctx.source_sha[:12]}"
        )
        request = {
            "reservation_id": reservation_id,
            "claim_key": resolved["claim_key"],
            "canonical_version": resolved["version"],
            "tag": resolved["tag"],
            "channel": resolved["channel"],
            "target": resolved["target"],
            "target_kind": resolved["target_kind"],
            "source_sha": ctx.source_sha,
            "baseline_version": resolved["baseline"],
            "baseline_tag": (
                existing_for_source.get("baseline_tag", "")
                if existing_for_source is not None
                else f"v{resolved['baseline']}"
            ),
            "policy_id": contract["policy_id"],
            "policy_version": contract["policy_version"],
            "policy_sha256": ctx.contract_sha256,
            "operator": actor_key,
            "preparation_branch": (
                existing_for_source.get("preparation_branch", "")
                if existing_for_source is not None
                else f"{contract['preparation']['branch_prefix']}{resolved['tag']}"
            ),
        }
        check_occupancy(ctx, state, request, baseline)
        reservation = store.claim(request)
        log(
            f"reservation {reservation['reservation_id']} state={reservation['state']} "
            f"version={reservation['canonical_version']}"
        )
        log(f"RELEASE_RESERVATION_ID={reservation['reservation_id']}")
        log(f"RELEASE_VERSION={reservation['canonical_version']}")
        log(f"RELEASE_TAG={reservation['tag']}")
        log(f"RELEASE_CHANNEL={reservation['channel']}")
        log(f"RELEASE_SOURCE_SHA={reservation['source_sha']}")

        if reservation["state"] == "discarded":
            raise ReleaseError(
                f"reservation {reservation['reservation_id']} is discarded; version is burned"
            )
        if reservation["state"] == "completed":
            write_outputs(
                {
                    "reservation_id": reservation["reservation_id"],
                    "version": reservation["canonical_version"],
                    "tag": reservation["tag"],
                    "channel": reservation["channel"],
                    "merge_sha": reservation.get("merge_sha", ""),
                    "state": reservation["state"],
                    "should_publish": "false",
                }
            )
            return 0

        reservation = ensure_prepared(ctx, reservation)
        reservation = ensure_merged(ctx, reservation)
        if reservation.get("merge_sha"):
            log(f"RELEASE_MERGE_SHA={reservation['merge_sha']}")
        if reservation["state"] not in {"merged", "frozen", "published", "completed"}:
            raise ReleaseError(
                f"release did not reach a publishable state: {reservation['state']}"
            )

        write_outputs(
            {
                "reservation_id": reservation["reservation_id"],
                "version": reservation["canonical_version"],
                "tag": reservation["tag"],
                "channel": reservation["channel"],
                "merge_sha": reservation.get("merge_sha", ""),
                "state": reservation["state"],
                "should_publish": "true",
            }
        )
        return 0
    except (ReleaseError, StateConflict, StateError, VersionError, GitHubApiError) as exc:
        print(f"[release-prepare] {exc}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
