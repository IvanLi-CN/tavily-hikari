#!/usr/bin/env python3
"""Durable manual-release reservation store backed by a release-state branch."""
from __future__ import annotations

import argparse
import base64
import json
import sys
from dataclasses import dataclass
from datetime import datetime, timezone
from pathlib import Path
from typing import Any, Callable, Protocol

from github_api import GitHubApi, GitHubApiError
from release_version import compare_versions, parse_version

STATE_SCHEMA_VERSION = 1
DEFAULT_STATE_PATH = Path(".github/release-contract.json")


class StateError(RuntimeError):
    """Raised when the release-state record is invalid or conflicts."""


class StateConflict(StateError):
    """Raised when a compare-and-swap write loses to another writer."""


def utc_now() -> str:
    return datetime.now(timezone.utc).isoformat().replace("+00:00", "Z")


def empty_state() -> dict[str, Any]:
    return {"schema_version": STATE_SCHEMA_VERSION, "revision": 0, "reservations": []}


def validate_state(state: Any) -> dict[str, Any]:
    if not isinstance(state, dict):
        raise StateError("release state must be a JSON object")
    if state.get("schema_version") != STATE_SCHEMA_VERSION:
        raise StateError(f"release state schema_version must be {STATE_SCHEMA_VERSION}")
    revision = state.get("revision")
    if not isinstance(revision, int) or isinstance(revision, bool) or revision < 0:
        raise StateError("release state revision must be a non-negative integer")
    reservations = state.get("reservations")
    if not isinstance(reservations, list):
        raise StateError("release state reservations must be a list")
    for reservation in reservations:
        if not isinstance(reservation, dict):
            raise StateError("release state reservations must contain objects")
        for key in ("reservation_id", "claim_key", "canonical_version", "tag", "channel", "state"):
            if not isinstance(reservation.get(key), str) or not reservation[key]:
                raise StateError(f"reservation is missing {key!r}")
    return state


class StateBackend(Protocol):
    def read(self) -> tuple[dict[str, Any], str | None]: ...

    def write(self, state: dict[str, Any], expected_token: str | None) -> str: ...


class MemoryStateBackend:
    """Test backend with the same compare-and-swap semantics as the GitHub backend."""

    def __init__(self, state: dict[str, Any] | None = None, token: str = "rev-0") -> None:
        self._state = validate_state(state) if state is not None else empty_state()
        self._token = token
        self.writes = 0

    def read(self) -> tuple[dict[str, Any], str | None]:
        return json.loads(json.dumps(self._state)), self._token

    def write(self, state: dict[str, Any], expected_token: str | None) -> str:
        if expected_token != self._token:
            raise StateConflict(
                f"release-state moved: expected {expected_token!r}, found {self._token!r}"
            )
        self._state = validate_state(json.loads(json.dumps(state)))
        self.writes += 1
        self._token = f"rev-{self.writes}"
        return self._token


class GitHubStateBackend:
    def __init__(
        self,
        api: GitHubApi,
        repo: str,
        branch: str,
        path: str = "state.json",
    ) -> None:
        self.api = api
        self.repo = repo
        self.branch = branch
        self.path = path

    def _ref_path(self) -> str:
        return f"/repos/{self.repo}/git/ref/heads/{self.branch}"

    def _read_head(self) -> str | None:
        ref = self.api.request_json("GET", self._ref_path(), allow_404=True)
        if ref is None:
            return None
        try:
            return ref["object"]["sha"]
        except (KeyError, TypeError) as exc:
            raise StateError(f"invalid git ref response for {self.branch}: {ref!r}") from exc

    def read(self) -> tuple[dict[str, Any], str | None]:
        head = self._read_head()
        if head is None:
            return empty_state(), None
        contents = self.api.request_json(
            "GET",
            f"/repos/{self.repo}/contents/{self.path}?ref={self.branch}",
            allow_404=True,
        )
        if contents is None:
            raise StateError(f"release-state branch exists but {self.path!r} is missing")
        try:
            encoded = contents["content"]
            decoded = base64.b64decode(encoded.encode("ascii"))
            state = json.loads(decoded.decode("utf-8"))
        except (KeyError, TypeError, ValueError, json.JSONDecodeError) as exc:
            raise StateError(f"cannot decode release state {self.path!r}: {exc}") from exc
        return validate_state(state), head

    def _create_blob(self, state: dict[str, Any]) -> str:
        content = json.dumps(state, indent=2, sort_keys=True) + "\n"
        response = self.api.request_json(
            "POST",
            f"/repos/{self.repo}/git/blobs",
            payload={
                "content": base64.b64encode(content.encode("utf-8")).decode("ascii"),
                "encoding": "base64",
            },
        )
        try:
            return response["sha"]
        except (KeyError, TypeError) as exc:
            raise StateError("GitHub did not return a blob sha") from exc

    def _create_tree(self, blob_sha: str, base_tree: str | None) -> str:
        payload: dict[str, Any] = {
            "tree": [
                {
                    "path": self.path,
                    "mode": "100644",
                    "type": "blob",
                    "sha": blob_sha,
                }
            ]
        }
        if base_tree:
            payload["base_tree"] = base_tree
        response = self.api.request_json(
            "POST",
            f"/repos/{self.repo}/git/trees",
            payload=payload,
        )
        try:
            return response["sha"]
        except (KeyError, TypeError) as exc:
            raise StateError("GitHub did not return a tree sha") from exc

    def _create_commit(
        self,
        tree_sha: str,
        parents: list[str],
        message: str,
    ) -> str:
        response = self.api.request_json(
            "POST",
            f"/repos/{self.repo}/git/commits",
            payload={"message": message, "tree": tree_sha, "parents": parents},
        )
        try:
            return response["sha"]
        except (KeyError, TypeError) as exc:
            raise StateError("GitHub did not return a commit sha") from exc

    def write(self, state: dict[str, Any], expected_token: str | None) -> str:
        validate_state(state)
        blob_sha = self._create_blob(state)
        revision = state["revision"]
        message = f"chore(release-state): revision {revision}"

        if expected_token is None:
            current = self._read_head()
            if current is not None:
                raise StateConflict(
                    f"release-state branch {self.branch!r} already exists at {current}"
                )
            tree_sha = self._create_tree(blob_sha, None)
            commit_sha = self._create_commit(tree_sha, [], message)
            try:
                self.api.request_json(
                    "POST",
                    f"/repos/{self.repo}/git/refs",
                    payload={"ref": f"refs/heads/{self.branch}", "sha": commit_sha},
                )
            except GitHubApiError as exc:
                if exc.status in (409, 422):
                    raise StateConflict(f"release-state branch was created concurrently: {exc}") from exc
                raise
            return commit_sha

        current = self._read_head()
        if current != expected_token:
            raise StateConflict(
                f"release-state moved: expected {expected_token}, found {current}"
            )
        parent = self.api.request_json(
            "GET", f"/repos/{self.repo}/git/commits/{expected_token}"
        )
        try:
            base_tree = parent["tree"]["sha"]
        except (KeyError, TypeError) as exc:
            raise StateError("cannot read release-state parent tree") from exc
        tree_sha = self._create_tree(blob_sha, base_tree)
        commit_sha = self._create_commit(tree_sha, [expected_token], message)
        try:
            self.api.request_json(
                "PATCH",
                f"/repos/{self.repo}/git/refs/heads/{self.branch}",
                payload={"sha": commit_sha, "force": False},
            )
        except GitHubApiError as exc:
            if exc.status in (409, 422):
                raise StateConflict(
                    f"release-state ref update lost the compare-and-swap: {exc}"
                ) from exc
            raise
        return commit_sha


class ReleaseStateStore:
    def __init__(
        self,
        backend: StateBackend,
        *,
        states: list[str],
        terminal_states: list[str],
        transitions: dict[str, list[str]],
        semantic_states: list[str],
        legacy_version: str,
        legacy_tag: str,
        clock: Callable[[], str] = utc_now,
        max_attempts: int = 8,
    ) -> None:
        self.backend = backend
        self.states = states
        self.terminal_states = set(terminal_states)
        self.transitions = transitions
        self.semantic_states = set(semantic_states)
        self.legacy_version = legacy_version
        self.legacy_tag = legacy_tag
        self.clock = clock
        self.max_attempts = max_attempts

    def read(self) -> tuple[dict[str, Any], str | None]:
        state, token = self.backend.read()
        return validate_state(state), token

    def _write(self, state: dict[str, Any], token: str | None) -> str:
        state = validate_state(state)
        state["revision"] = int(state["revision"]) + 1
        return self.backend.write(state, token)

    def _reservation(self, state: dict[str, Any], reservation_id: str) -> dict[str, Any]:
        for reservation in state["reservations"]:
            if reservation.get("reservation_id") == reservation_id:
                return reservation
        raise StateError(f"unknown reservation_id: {reservation_id}")

    def get(self, reservation_id: str) -> dict[str, Any]:
        state, _ = self.read()
        return self._reservation(state, reservation_id)

    def active(self) -> dict[str, Any] | None:
        state, _ = self.read()
        for reservation in state["reservations"]:
            if reservation["state"] not in self.terminal_states:
                return reservation
        return None

    def claim(self, request: dict[str, Any]) -> dict[str, Any]:
        for _ in range(self.max_attempts):
            state, token = self.read()
            existing = next(
                (
                    item
                    for item in state["reservations"]
                    if item.get("claim_key") == request["claim_key"]
                ),
                None,
            )
            if existing is not None:
                if existing.get("state") == "discarded":
                    raise StateConflict(
                        "claim key belongs to a discarded reservation; the version is burned: "
                        f"{existing.get('reservation_id')}"
                    )
                identity_keys = (
                    "source_sha",
                    "target",
                    "policy_id",
                    "policy_version",
                    "policy_sha256",
                    "operator",
                )
                if all(existing.get(key) == request.get(key) for key in identity_keys):
                    return existing
                raise StateConflict(
                    "claim key already belongs to a different release identity: "
                    f"{existing.get('reservation_id')}"
                )

            for item in state["reservations"]:
                if item["state"] not in self.terminal_states:
                    raise StateConflict(
                        "another release identity is still active: "
                        f"{item['reservation_id']} ({item['state']})"
                    )

            for item in state["reservations"]:
                if item.get("canonical_version") == request["canonical_version"]:
                    raise StateConflict(
                        "version is already occupied or burned: "
                        f"{request['canonical_version']} ({item['reservation_id']})"
                    )

            now = self.clock()
            reservation = {
                **request,
                "state": "claimed",
                "created_at": now,
                "updated_at": now,
                "preparation_pr": None,
                "preparation_head_sha": None,
                "witness_check_run_id": None,
                "merge_sha": None,
                "merge_commit_verified": None,
                "frozen_manifest_digest": None,
                "source_archive_digest": None,
                "artifacts": [],
                "release_url": None,
                "history": [{"at": now, "event": "claimed", "actor": request["operator"]}],
            }
            state["reservations"].append(reservation)
            try:
                self._write(state, token)
                return reservation
            except StateConflict:
                continue
        raise StateConflict("could not claim release reservation after repeated conflicts")

    def transition(
        self,
        reservation_id: str,
        expected_state: str,
        new_state: str,
        updates: dict[str, Any] | None = None,
        *,
        actor: str,
    ) -> dict[str, Any]:
        if new_state not in self.states:
            raise StateError(f"unknown release state: {new_state}")
        for _ in range(self.max_attempts):
            state, token = self.read()
            reservation = self._reservation(state, reservation_id)
            current = reservation["state"]
            if current != expected_state:
                raise StateConflict(
                    f"reservation {reservation_id} is in {current}, expected {expected_state}"
                )
            allowed = self.transitions.get(current, [])
            if new_state not in allowed:
                raise StateError(
                    f"invalid transition for {reservation_id}: {current} -> {new_state}"
                )
            if new_state == "discarded" and reservation.get("artifacts"):
                raise StateError(
                    f"cannot discard {reservation_id}: artifacts already exist"
                )
            now = self.clock()
            reservation.update(updates or {})
            reservation["state"] = new_state
            reservation["updated_at"] = now
            reservation.setdefault("history", []).append(
                {"at": now, "event": new_state, "actor": actor}
            )
            try:
                self._write(state, token)
                return reservation
            except StateConflict:
                continue
        raise StateConflict(
            f"could not transition {reservation_id} after repeated conflicts"
        )

    def baseline(self) -> dict[str, Any]:
        state, _ = self.read()
        semantic = [
            item["canonical_version"]
            for item in state["reservations"]
            if item["state"] in self.semantic_states and item.get("channel") == "stable"
        ]
        semantic_version = self.legacy_version
        semantic_tag = self.legacy_tag
        if semantic:
            candidate = max(
                semantic,
                key=lambda value: (
                    parse_version(value).major,
                    parse_version(value).minor,
                    parse_version(value).patch,
                ),
            )
            if compare_versions(parse_version(candidate), parse_version(self.legacy_version)) > 0:
                semantic_version = candidate
                semantic_tag = f"v{candidate}"
        occupancy = [item["canonical_version"] for item in state["reservations"]]
        occupancy.sort(
            key=lambda value: (
                parse_version(value).major,
                parse_version(value).minor,
                parse_version(value).patch,
                parse_version(value).prerelease,
            )
        )
        return {
            "semantic_version": semantic_version,
            "semantic_tag": semantic_tag,
            "occupancy_versions": list(dict.fromkeys(occupancy)),
        }


def store_from_contract(
    contract: dict[str, Any],
    backend: StateBackend,
    *,
    clock: Callable[[], str] = utc_now,
) -> ReleaseStateStore:
    baseline = contract["baseline"]
    reservation = contract["reservation"]
    return ReleaseStateStore(
        backend,
        states=reservation["states"],
        terminal_states=reservation["terminal_states"],
        transitions=reservation["transitions"],
        semantic_states=baseline["semantic_states"],
        legacy_version=baseline["legacy_version"],
        legacy_tag=baseline["legacy_tag"],
        clock=clock,
    )


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--contract", default=".github/release-contract.json")
    parser.add_argument("--repo", default="")
    parser.add_argument("--token", default="")
    parser.add_argument("command", choices=["show", "baseline", "active"])
    return parser.parse_args()


def main() -> int:
    args = parse_args()
    contract = json.loads(Path(args.contract).read_text(encoding="utf-8"))
    repo = args.repo or __import__("os").environ.get("GITHUB_REPOSITORY", "")
    if not repo:
        print("[release-state] missing --repo or GITHUB_REPOSITORY", file=sys.stderr)
        return 2
    backend = GitHubStateBackend(
        GitHubApi(token=args.token or None),
        repo,
        contract["reservation"]["branch"],
        contract["reservation"]["state_file"],
    )
    store = store_from_contract(contract, backend)
    if args.command == "show":
        state, token = store.read()
        print(json.dumps({"state": state, "token": token}, indent=2, sort_keys=True))
    elif args.command == "baseline":
        print(json.dumps(store.baseline(), indent=2, sort_keys=True))
    else:
        active = store.active()
        print(json.dumps(active, indent=2, sort_keys=True) if active else "null")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
