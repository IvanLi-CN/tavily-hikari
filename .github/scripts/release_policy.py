#!/usr/bin/env python3
"""Validate the repo-local manual release policy contract."""
from __future__ import annotations

import argparse
import json
import re
import sys
from pathlib import Path
from typing import Any

from release_version import VersionError, parse_version

REQUIRED_TRANSITIONS = {
    "claimed": {"prepared", "discarded"},
    "prepared": {"merged", "discarded"},
    "merged": {"frozen", "discarded"},
    "frozen": {"published"},
    "published": {"completed"},
    "completed": set(),
    "discarded": set(),
}


class ContractError(ValueError):
    """Raised when the release contract is incomplete or inconsistent."""


def _require(mapping: dict[str, Any], key: str, expected_type: type) -> Any:
    value = mapping.get(key)
    if not isinstance(value, expected_type):
        raise ContractError(f"expected {key!r} to be {expected_type.__name__}")
    return value


def _require_non_empty_string(mapping: dict[str, Any], key: str) -> str:
    value = _require(mapping, key, str)
    if not value.strip():
        raise ContractError(f"expected {key!r} to be a non-empty string")
    return value


def _require_string_list(mapping: dict[str, Any], key: str, *, allow_empty: bool = False) -> list[str]:
    value = _require(mapping, key, list)
    if not allow_empty and not value:
        raise ContractError(f"expected {key!r} to be a non-empty list")
    for item in value:
        if not isinstance(item, str) or not item.strip():
            raise ContractError(f"expected {key!r} to contain non-empty strings")
    if len(set(value)) != len(value):
        raise ContractError(f"expected {key!r} to contain unique values")
    return value


def _require_bool(mapping: dict[str, Any], key: str, expected: bool | None = None) -> bool:
    value = _require(mapping, key, bool)
    if expected is not None and value is not expected:
        raise ContractError(f"expected {key!r} to be {expected}")
    return value


def _require_int(mapping: dict[str, Any], key: str) -> int:
    value = _require(mapping, key, int)
    if isinstance(value, bool) or value < 0:
        raise ContractError(f"expected {key!r} to be a non-negative integer")
    return value


def _validate_transitions(transitions: dict[str, Any], states: list[str], terminal: list[str]) -> None:
    if set(transitions) != set(states):
        raise ContractError("reservation.transitions must define every state exactly once")
    for state in states:
        targets = transitions[state]
        if not isinstance(targets, list) or any(not isinstance(item, str) for item in targets):
            raise ContractError(f"reservation.transitions[{state!r}] must be a string list")
        unknown = sorted(set(targets) - set(states))
        if unknown:
            raise ContractError(f"reservation.transitions[{state!r}] contains unknown states: {unknown}")
        if state in terminal and targets:
            raise ContractError(f"terminal state {state!r} must not transition")
        if state not in terminal and not targets:
            raise ContractError(f"non-terminal state {state!r} must transition")
    for state, expected in REQUIRED_TRANSITIONS.items():
        if state not in transitions:
            continue
        missing = expected - set(transitions[state])
        if missing:
            raise ContractError(
                f"reservation.transitions[{state!r}] is missing required targets: {sorted(missing)}"
            )


def validate_contract(contract: dict[str, Any]) -> None:
    schema_version = contract.get("schema_version")
    if isinstance(schema_version, bool) or schema_version != 1:
        raise ContractError("schema_version must equal 1")

    _require_non_empty_string(contract, "policy_id")
    _require_int(contract, "policy_version")
    _require_non_empty_string(contract, "release_unit")

    target = _require(contract, "target", dict)
    if _require_non_empty_string(target, "field") != "target":
        raise ContractError("target.field must be 'target'")
    grammar = _require_string_list(target, "grammar")
    for required in ("patch", "minor", "major", "exact-final", "exact-rc"):
        if required not in grammar:
            raise ContractError(f"target.grammar is missing {required!r}")
    for pattern_key in ("exact_final_pattern", "exact_rc_pattern"):
        pattern = _require_non_empty_string(target, pattern_key)
        try:
            re.compile(pattern)
        except re.error as exc:
            raise ContractError(f"target.{pattern_key} is not a valid regex: {exc}") from exc
    _require_bool(target, "forbid_label_derivation", True)
    _require_bool(target, "owner_target_authoritative", True)

    version = _require(contract, "version", dict)
    if _require_non_empty_string(version, "scheme") != "semver":
        raise ContractError("version.scheme must be 'semver'")
    if _require_non_empty_string(version, "tag_prefix") != "v":
        raise ContractError("version.tag_prefix must be 'v'")
    if _require_non_empty_string(version, "prerelease_channel") != "rc":
        raise ContractError("version.prerelease_channel must be 'rc'")
    _require_bool(version, "channel_from_target", True)

    baseline = _require(contract, "baseline", dict)
    if _require_non_empty_string(baseline, "source") != "release-state":
        raise ContractError("baseline.source must be 'release-state'")
    legacy_version = _require_non_empty_string(baseline, "legacy_version")
    legacy_tag = _require_non_empty_string(baseline, "legacy_tag")
    if legacy_tag != f"v{legacy_version}":
        raise ContractError("baseline.legacy_tag must equal 'v' + baseline.legacy_version")
    try:
        parsed_legacy = parse_version(legacy_version)
    except VersionError as exc:
        raise ContractError("baseline.legacy_version must be a final SemVer") from exc
    if parsed_legacy.prerelease:
        raise ContractError("baseline.legacy_version must be a final SemVer")
    if _require_non_empty_string(baseline, "bootstrap") != "legacy-tag-only":
        raise ContractError("baseline.bootstrap must be 'legacy-tag-only'")
    semantic_states = _require_string_list(baseline, "semantic_states")
    occupancy_states = _require_string_list(baseline, "occupancy_states")

    reservation = _require(contract, "reservation", dict)
    if _require_non_empty_string(reservation, "storage") != "release-state-branch":
        raise ContractError("reservation.storage must be 'release-state-branch'")
    _require_non_empty_string(reservation, "branch")
    _require_non_empty_string(reservation, "state_file")
    _require_non_empty_string(reservation, "claim_key")
    _require_bool(reservation, "single_active_identity", True)
    states = _require_string_list(reservation, "states")
    terminal_states = _require_string_list(reservation, "terminal_states")
    unknown_terminal = sorted(set(terminal_states) - set(states))
    if unknown_terminal:
        raise ContractError(f"reservation.terminal_states contains unknown states: {unknown_terminal}")
    if set(occupancy_states) != set(states):
        raise ContractError("baseline.occupancy_states must match reservation.states")
    unknown_semantic = sorted(set(semantic_states) - set(states))
    if unknown_semantic:
        raise ContractError(
            f"baseline.semantic_states contains unknown states: {unknown_semantic}"
        )
    transitions = _require(reservation, "transitions", dict)
    _validate_transitions(transitions, states, terminal_states)

    preparation = _require(contract, "preparation", dict)
    if _require_non_empty_string(preparation, "version_file") != "VERSION":
        raise ContractError("preparation.version_file must be 'VERSION'")
    _require_non_empty_string(preparation, "branch_prefix")
    if _require_non_empty_string(preparation, "pr_base") != "main":
        raise ContractError("preparation.pr_base must be 'main'")
    merge_method = _require_non_empty_string(preparation, "merge_method")
    if merge_method not in {"MERGE", "SQUASH", "REBASE"}:
        raise ContractError("preparation.merge_method must be MERGE, SQUASH, or REBASE")
    _require_bool(preparation, "auto_merge", True)
    _require_non_empty_string(preparation, "witness_check")
    _require_string_list(preparation, "required_checks")
    _require_string_list(preparation, "dispatched_workflows")

    publication = _require(contract, "publication", dict)
    stable = _require(publication, "stable", dict)
    rc = _require(publication, "rc", dict)
    for channel, mapping in (("stable", stable), ("rc", rc)):
        if _require_non_empty_string(mapping, "github_release") not in {"final", "prerelease"}:
            raise ContractError(f"publication.{channel}.github_release must be final or prerelease")
        _require_string_list(mapping, "image_tags")
        _require_bool(mapping, "prerelease")
    if "latest" not in stable["image_tags"]:
        raise ContractError("publication.stable.image_tags must include 'latest'")
    if "latest" in rc["image_tags"]:
        raise ContractError("publication.rc.image_tags must not include 'latest'")
    if stable["prerelease"] is not False or rc["prerelease"] is not True:
        raise ContractError("publication prerelease flags must be stable=false and rc=true")

    artifacts = _require(contract, "artifacts", dict)
    _require_non_empty_string(artifacts, "manifest")
    _require_non_empty_string(artifacts, "source_archive")
    retention = _require_int(artifacts, "retention_days")
    if retention <= 0:
        raise ContractError("artifacts.retention_days must be positive")

    deploy = _require(contract, "deploy", dict)
    _require_non_empty_string(deploy, "mode")
    _require_non_empty_string(deploy, "target")
    _require_non_empty_string(deploy, "status")
    _require_non_empty_string(deploy, "artifact_manifest")
    _require_string_list(deploy, "required_artifacts")

    concurrency = _require(contract, "concurrency", dict)
    _require_non_empty_string(concurrency, "group")
    _require_bool(concurrency, "cancel_in_progress", False)

    recovery = _require(contract, "recovery", dict)
    _require_non_empty_string(recovery, "workflow")
    _require_bool(recovery, "same_identity_only", True)
    _require_bool(recovery, "tag_identity_first", True)

    _require_string_list(contract, "owner_prerequisites")


def load_contract(path: Path) -> dict[str, Any]:
    try:
        contract = json.loads(path.read_text(encoding="utf-8"))
    except FileNotFoundError as exc:
        raise ContractError(f"missing contract file: {path}") from exc
    except json.JSONDecodeError as exc:
        raise ContractError(f"{path}: invalid JSON: {exc}") from exc
    if not isinstance(contract, dict):
        raise ContractError("release contract must be a JSON object")
    return contract


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--contract",
        default=".github/release-contract.json",
        help="Path to the release contract JSON",
    )
    return parser.parse_args()


def main() -> int:
    args = parse_args()
    try:
        contract = load_contract(Path(args.contract))
        validate_contract(contract)
    except ContractError as exc:
        print(f"[release-policy] {exc}", file=sys.stderr)
        return 1
    print(
        f"[release-policy] {contract['policy_id']} v{contract['policy_version']} "
        f"valid for {contract['release_unit']}"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
