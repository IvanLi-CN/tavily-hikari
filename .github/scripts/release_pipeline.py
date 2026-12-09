#!/usr/bin/env python3
"""Release pipeline identity checks and durable state transitions."""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import sys
import time
from pathlib import Path
from typing import Any

from github_api import GitHubApi, GitHubApiError
from release_policy import load_contract, validate_contract
from release_prepare import (
    Context,
    ReleaseError,
    find_ci_run_for_commit,
    get_check_runs,
    get_commit,
    get_json,
    get_tag_commit,
    is_ancestor_of_main,
    log,
    repo_path,
)
from release_state import (
    GitHubStateBackend,
    ReleaseStateStore,
    StateConflict,
    StateError,
    store_from_contract,
)

REPO_ROOT = Path(__file__).resolve().parents[2]
CONTRACT_PATH = REPO_ROOT / ".github" / "release-contract.json"
CI_POLL_SECONDS = 20
CI_TIMEOUT_SECONDS = 3600


def build_context() -> Context:
    repo = os.environ.get("GITHUB_REPOSITORY", "")
    if "/" not in repo:
        raise ReleaseError("missing GITHUB_REPOSITORY")
    owner, name = repo.split("/", 1)
    token = os.environ.get("GITHUB_TOKEN", "")
    if not token:
        raise ReleaseError("missing GITHUB_TOKEN")
    contract_bytes = CONTRACT_PATH.read_bytes()
    contract = load_contract(CONTRACT_PATH)
    validate_contract(contract)
    api = GitHubApi(token=token)
    backend = GitHubStateBackend(
        api,
        repo,
        contract["reservation"]["branch"],
        contract["reservation"]["state_file"],
    )
    store = store_from_contract(contract, backend)
    return Context(
        api=api,
        repo=repo,
        owner=owner,
        name=name,
        contract=contract,
        contract_sha256=hashlib.sha256(contract_bytes).hexdigest(),
        target="",
        source_sha="",
        actor=os.environ.get("GITHUB_ACTOR", "unknown"),
        run_id=os.environ.get("GITHUB_RUN_ID", "0"),
        run_attempt=os.environ.get("GITHUB_RUN_ATTEMPT", "1"),
        server_url=os.environ.get("GITHUB_SERVER_URL", "https://github.com"),
        store=store,
    )


def get_reservation(ctx: Context, reservation_id: str) -> dict[str, Any]:
    reservation = ctx.store.get(reservation_id)
    if reservation["state"] == "discarded":
        raise ReleaseError(f"reservation {reservation_id} is discarded; version is burned")
    return reservation


def current_actor(ctx: Context) -> str:
    return f"github:{ctx.actor}"


def find_main_ci_run(ctx: Context, sha: str) -> dict[str, Any] | None:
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
            ):
                matches.append(run)
    if not matches:
        return None
    return max(
        matches,
        key=lambda run: (run.get("run_number") or 0, run.get("created_at") or ""),
    )


def wait_for_main_ci(ctx: Context, reservation: dict[str, Any]) -> None:
    merge_sha = reservation.get("merge_sha")
    if not isinstance(merge_sha, str) or not merge_sha:
        raise ReleaseError("reservation has no merge SHA")
    deadline = time.time() + CI_TIMEOUT_SECONDS
    while time.time() < deadline:
        run = find_main_ci_run(ctx, merge_sha)
        if run is not None:
            conclusion = run.get("conclusion")
            if conclusion == "success":
                return
            if conclusion is not None and conclusion != "success":
                if reservation["state"] == "merged":
                    ctx.store.transition(
                        reservation["reservation_id"],
                        "merged",
                        "discarded",
                        {"discard_reason": f"main CI {conclusion} for {merge_sha}"},
                        actor=current_actor(ctx),
                    )
                raise ReleaseError(
                    f"main CI Pipeline failed for merge commit {merge_sha}: {conclusion}"
                )
        time.sleep(CI_POLL_SECONDS)
    raise ReleaseError(f"timed out waiting for main CI Pipeline on {merge_sha}")


def ensure_tag(ctx: Context, reservation: dict[str, Any]) -> str:
    merge_sha = reservation.get("merge_sha")
    if not isinstance(merge_sha, str) or not merge_sha:
        raise ReleaseError("reservation has no merge SHA")
    tag = reservation["tag"]
    existing = get_tag_commit(ctx, tag)
    if existing is not None:
        if existing != merge_sha:
            raise ReleaseError(
                f"tag {tag} points to {existing}, expected {merge_sha}; refusing to rewrite it"
            )
        return tag

    now = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
    tag_object = ctx.api.request_json(
        "POST",
        repo_path(ctx, "/git/tags"),
        payload={
            "tag": tag,
            "message": f"Manual release {tag}",
            "object": merge_sha,
            "type": "commit",
            "tagger": {
                "name": "github-actions[bot]",
                "email": "41898282+github-actions[bot]@users.noreply.github.com",
                "date": now,
            },
        },
    )
    if not isinstance(tag_object, dict) or not isinstance(tag_object.get("sha"), str):
        raise ReleaseError(f"GitHub did not return a tag object for {tag}")
    try:
        ctx.api.request_json(
            "POST",
            repo_path(ctx, "/git/refs"),
            payload={"ref": f"refs/tags/{tag}", "sha": tag_object["sha"]},
        )
    except GitHubApiError as exc:
        if exc.status in (409, 422):
            existing = get_tag_commit(ctx, tag)
            if existing == merge_sha:
                return tag
            raise ReleaseError(
                f"tag {tag} was created concurrently with a different target: {existing}"
            ) from exc
        raise
    return tag


def resolve(ctx: Context, reservation_id: str) -> dict[str, Any]:
    reservation = get_reservation(ctx, reservation_id)
    print(f"RELEASE_RESERVATION_ID={reservation['reservation_id']}", file=sys.stderr)
    print(f"RELEASE_VERSION={reservation['canonical_version']}", file=sys.stderr)
    print(f"RELEASE_TAG={reservation['tag']}", file=sys.stderr)
    print(f"RELEASE_CHANNEL={reservation['channel']}", file=sys.stderr)
    print(f"RELEASE_SOURCE_SHA={reservation['source_sha']}", file=sys.stderr)
    if reservation.get("merge_sha"):
        print(f"RELEASE_MERGE_SHA={reservation['merge_sha']}", file=sys.stderr)
    if reservation["state"] == "completed":
        return {
            "reservation_id": reservation_id,
            "state": "completed",
            "version": reservation["canonical_version"],
            "tag": reservation["tag"],
            "merge_sha": reservation.get("merge_sha", ""),
            "channel": reservation["channel"],
            "already_completed": "true",
            "needs_freeze": "false",
            "needs_build": "false",
            "needs_release": "false",
        }
    if reservation["state"] not in {"merged", "frozen", "published"}:
        raise ReleaseError(
            f"reservation {reservation_id} is {reservation['state']}, not merged/frozen/published"
        )
    merge_sha = reservation.get("merge_sha")
    if not isinstance(merge_sha, str) or not merge_sha:
        raise ReleaseError("reservation has no merge SHA")
    commit = get_commit(ctx, merge_sha)
    verification = commit.get("verification") if isinstance(commit, dict) else None
    if not isinstance(verification, dict) or verification.get("verified") is not True:
        raise ReleaseError(f"merge commit {merge_sha} is not signature-verified")
    if not is_ancestor_of_main(ctx, merge_sha):
        raise ReleaseError(f"merge commit {merge_sha} is not on main")

    if reservation["state"] in {"merged", "frozen"}:
        wait_for_main_ci(ctx, reservation)
    ensure_tag(ctx, reservation)

    state = reservation["state"]
    return {
        "reservation_id": reservation_id,
        "state": state,
        "version": reservation["canonical_version"],
        "tag": reservation["tag"],
        "merge_sha": merge_sha,
        "channel": reservation["channel"],
        "already_completed": "false",
        "needs_freeze": "true" if state == "merged" else "false",
        "needs_build": "true" if state in {"merged", "frozen"} else "false",
        "needs_release": "true" if state in {"merged", "frozen", "published"} else "false",
    }


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def freeze(ctx: Context, reservation_id: str, manifest: Path, source_archive: Path) -> dict[str, Any]:
    reservation = get_reservation(ctx, reservation_id)
    if reservation["state"] not in {"merged", "frozen"}:
        raise ReleaseError(f"cannot freeze reservation in state {reservation['state']!r}")
    manifest_digest = sha256_file(manifest)
    source_digest = sha256_file(source_archive)
    if reservation["state"] == "frozen":
        if reservation.get("frozen_manifest_digest") != manifest_digest:
            raise ReleaseError("frozen manifest digest does not match the reservation")
        if reservation.get("source_archive_digest") != source_digest:
            raise ReleaseError("source archive digest does not match the reservation")
        return reservation
    return ctx.store.transition(
        reservation_id,
        "merged",
        "frozen",
        {
            "frozen_manifest_digest": manifest_digest,
            "source_archive_digest": source_digest,
        },
        actor=current_actor(ctx),
    )


def publish(
    ctx: Context,
    reservation_id: str,
    release_url: str,
    artifacts: list[dict[str, Any]],
) -> dict[str, Any]:
    reservation = get_reservation(ctx, reservation_id)
    if reservation["state"] == "published":
        return reservation
    if reservation["state"] != "frozen":
        raise ReleaseError(f"cannot publish reservation in state {reservation['state']!r}")
    if not artifacts:
        raise ReleaseError("publish requires at least one artifact digest")
    return ctx.store.transition(
        reservation_id,
        "frozen",
        "published",
        {
            "release_url": release_url,
            "artifacts": artifacts,
        },
        actor=current_actor(ctx),
    )


def complete(
    ctx: Context,
    reservation_id: str,
    release_url: str,
    assets: list[str],
) -> dict[str, Any]:
    reservation = get_reservation(ctx, reservation_id)
    if reservation["state"] == "completed":
        return reservation
    if reservation["state"] != "published":
        raise ReleaseError(f"cannot complete reservation in state {reservation['state']!r}")
    expected = {
        artifact["name"]
        for artifact in reservation.get("artifacts", [])
        if isinstance(artifact, dict)
        and isinstance(artifact.get("name"), str)
        and artifact.get("surface") == "github-release"
    }
    expected.update(
        {
            ctx.contract["artifacts"]["manifest"],
            ctx.contract["artifacts"]["source_archive"],
        }
    )
    missing = sorted(expected - set(assets))
    if missing:
        raise ReleaseError("GitHub Release is missing assets: " + ", ".join(missing))
    return ctx.store.transition(
        reservation_id,
        "published",
        "completed",
        {"release_url": release_url, "verified_assets": sorted(assets)},
        actor=current_actor(ctx),
    )


def discard(ctx: Context, reservation_id: str, reason: str) -> dict[str, Any]:
    reservation = ctx.store.get(reservation_id)
    if reservation["state"] in {"completed", "published", "frozen"}:
        raise ReleaseError(
            f"cannot discard reservation in state {reservation['state']!r}; "
            "use same-identity recovery for frozen or published releases"
        )
    if reservation["state"] == "discarded":
        return reservation
    tag_commit = get_tag_commit(ctx, reservation["tag"])
    if tag_commit is not None:
        raise ReleaseError(
            f"tag {reservation['tag']} already exists; use same-identity recovery instead of discard"
        )
    if not reason.strip():
        raise ReleaseError("discard requires a non-empty reason")
    return ctx.store.transition(
        reservation_id,
        reservation["state"],
        "discarded",
        {"discard_reason": reason},
        actor=current_actor(ctx),
    )


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    subparsers = parser.add_subparsers(dest="command", required=True)

    show = subparsers.add_parser("show")
    show.add_argument("--reservation-id", required=True)

    resolve_parser = subparsers.add_parser("resolve")
    resolve_parser.add_argument("--reservation-id", required=True)

    freeze_parser = subparsers.add_parser("freeze")
    freeze_parser.add_argument("--reservation-id", required=True)
    freeze_parser.add_argument("--manifest", required=True)
    freeze_parser.add_argument("--source-archive", required=True)

    publish_parser = subparsers.add_parser("publish")
    publish_parser.add_argument("--reservation-id", required=True)
    publish_parser.add_argument("--release-url", required=True)
    publish_parser.add_argument("--artifacts", required=True, help="JSON file or inline JSON")

    complete_parser = subparsers.add_parser("complete")
    complete_parser.add_argument("--reservation-id", required=True)
    complete_parser.add_argument("--release-url", required=True)
    complete_parser.add_argument("--assets", required=True, help="JSON file or inline JSON list")

    discard_parser = subparsers.add_parser("discard")
    discard_parser.add_argument("--reservation-id", required=True)
    discard_parser.add_argument("--reason", required=True)

    return parser.parse_args()


def load_json_arg(value: str) -> Any:
    path = Path(value)
    if path.exists():
        return json.loads(path.read_text(encoding="utf-8"))
    return json.loads(value)


def main() -> int:
    args = parse_args()
    try:
        ctx = build_context()
        if args.command == "show":
            result = get_reservation(ctx, args.reservation_id)
        elif args.command == "resolve":
            result = resolve(ctx, args.reservation_id)
        elif args.command == "freeze":
            result = freeze(
                ctx,
                args.reservation_id,
                Path(args.manifest),
                Path(args.source_archive),
            )
        elif args.command == "publish":
            result = publish(
                ctx,
                args.reservation_id,
                args.release_url,
                load_json_arg(args.artifacts),
            )
        elif args.command == "complete":
            result = complete(
                ctx,
                args.reservation_id,
                args.release_url,
                load_json_arg(args.assets),
            )
        elif args.command == "discard":
            result = discard(ctx, args.reservation_id, args.reason)
        else:
            raise ReleaseError(f"unknown command: {args.command}")
    except (ReleaseError, StateConflict, StateError, GitHubApiError) as exc:
        print(f"[release-pipeline] {exc}", file=sys.stderr)
        return 1
    print(json.dumps(result, indent=2, sort_keys=True))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
