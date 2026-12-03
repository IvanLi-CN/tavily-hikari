#!/usr/bin/env python3
"""Structural checks for the core/control contract fixtures.

This is intentionally dependency-free. It verifies the fixture *shape* that the
contract documents promise; it is not a replacement for typed golden tests in
the implementation.
"""

from __future__ import annotations

import json
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
FIXTURES = ROOT / "docs/specs/core-control-plane-split/contracts/fixtures"

errors: list[str] = []


def load(name: str) -> dict:
    path = FIXTURES / name
    try:
        return json.loads(path.read_text())
    except Exception as exc:  # noqa: BLE001 - report and continue
        errors.append(f"{name}: invalid JSON: {exc}")
        return {}


def need(obj: dict, keys: list[str], where: str) -> None:
    for key in keys:
        if key not in obj:
            errors.append(f"{where}: missing key {key!r}")


def check_register() -> None:
    doc = load("register.v1.json")
    need(doc, ["protocol_version", "instance_id", "version", "build",
               "config_schema_min", "config_schema_max", "features"], "register")
    if not isinstance(doc.get("features"), list):
        errors.append("register: features must be an array")


def check_heartbeat() -> None:
    doc = load("heartbeat.v1.json")
    need(doc, ["protocol_version", "message_id", "sent_at", "type",
               "instance_id", "payload"], "heartbeat")
    payload = doc.get("payload") or {}
    need(payload, ["desired_state", "state", "config_revision", "config_source",
                   "config_expires_at", "config_refresh_at", "inflight", "spool",
                   "leases", "last_error"], "heartbeat.payload")
    if payload.get("type") is not None:
        errors.append("heartbeat: type belongs to the envelope, not payload")
    spool = payload.get("spool") or {}
    need(spool, ["attached", "bytes", "unacked_events", "last_ack_seq",
                 "dropped_total"], "heartbeat.payload.spool")


def check_heartbeat_response() -> None:
    doc = load("heartbeat-response.v1.json")
    need(doc, ["protocol_version", "desired_state", "config_revision",
               "affinity_epoch", "retry_after_secs"], "heartbeat-response")


def check_config_snapshot() -> None:
    doc = load("config-snapshot.v1.json")
    need(doc, ["protocol_version", "config_schema_version", "revision",
               "issued_at", "refresh_after", "expires_at", "features",
               "lease_policy", "tokens", "accounts", "keys", "settings",
               "routing", "upstream", "retention", "affinity_epoch",
               "config_hash"], "config-snapshot")
    for key in ("features", "tokens", "accounts", "keys"):
        if not isinstance(doc.get(key), list):
            errors.append(f"config-snapshot: {key} must be an array")
    if not doc.get("expires_at"):
        errors.append("config-snapshot: expires_at is required")
    for token in doc.get("tokens") or []:
        need(token, ["id", "secret_sha256", "enabled", "scope_mode"], "config-snapshot.tokens[]")
        if token.get("scope_mode") not in {"limited", "unlimited", "absent"}:
            errors.append(f"config-snapshot.tokens[]: invalid scope_mode {token.get('scope_mode')!r}")
    for account in doc.get("accounts") or []:
        need(account, ["id", "enabled", "scope_mode"], "config-snapshot.accounts[]")
        if account.get("scope_mode") not in {"limited", "unlimited", "absent"}:
            errors.append(f"config-snapshot.accounts[]: invalid scope_mode {account.get('scope_mode')!r}")


def check_lease_request() -> None:
    doc = load("quota-lease-request.v1.json")
    need(doc, ["protocol_version", "request_id", "instance_id",
               "snapshot_revision", "window", "subjects", "request_kind",
               "reason"], "lease-request")
    subjects = doc.get("subjects") or {}
    need(subjects, ["user", "token"], "lease-request.subjects")
    for scope, subject in subjects.items():
        if subject is None:
            continue
        mode = subject.get("mode")
        if mode not in {"limited", "unlimited", "absent"}:
            errors.append(f"lease-request.subjects.{scope}: invalid mode {mode!r}")
        if mode == "limited":
            need(subject, ["id", "requested"], f"lease-request.subjects.{scope}")
            need(subject.get("requested") or [],
                 ["credits", "raw_requests", "business_calls"],
                 f"lease-request.subjects.{scope}.requested")


def check_lease_response() -> None:
    doc = load("quota-lease-response.v1.json")
    need(doc, ["protocol_version", "request_id", "decision", "leases",
               "snapshot_revision", "denied_scope", "reason",
               "retry_after_secs"], "lease-response")
    if doc.get("decision") not in {"granted", "denied", "stale_snapshot", "unavailable"}:
        errors.append(f"lease-response: invalid decision {doc.get('decision')!r}")
    for lease in doc.get("leases") or []:
        need(lease, ["scope", "subject_id", "lease_id", "granted", "expires_at"],
             "lease-response.leases[]")
        if lease.get("scope") not in {"user", "token"}:
            errors.append(f"lease-response.leases[]: invalid scope {lease.get('scope')!r}")
        need(lease.get("granted") or [], ["credits", "raw_requests", "business_calls"],
             "lease-response.leases[].granted")


def check_usage_batch() -> None:
    doc = load("usage-batch.v1.json")
    need(doc, ["protocol_version", "message_id", "sent_at", "type",
               "instance_id", "payload"], "usage-batch")
    payload = doc.get("payload") or {}
    need(payload, ["batch_id", "core_version", "events"], "usage-batch.payload")
    events = payload.get("events")
    if not isinstance(events, list) or not events:
        errors.append("usage-batch.payload.events must be a non-empty array")
        return
    allowed = {"request_event", "lease_settlement", "key_health", "affinity_observe"}
    for event in events:
        kind = event.get("kind")
        if kind not in allowed:
            errors.append(f"usage-batch.events[]: invalid kind {kind!r}")
            continue
        need(event, ["event_id", "kind"], "usage-batch.events[]")
        if kind == "request_event":
            need(event, ["quota_leases", "endpoint", "request_kind", "outcome"],
                 "usage-batch.events[request_event]")
        if kind == "lease_settlement":
            need(event, ["lease_id", "scope", "subject_id", "consumed", "released"],
                 "usage-batch.events[lease_settlement]")
            need(event.get("consumed") or [],
                 ["credits", "raw_requests", "business_calls"],
                 "usage-batch.events[lease_settlement].consumed")


def check_error() -> None:
    doc = load("error.v1.json")
    need(doc, ["protocol_version", "code", "message", "retryable", "details"], "error")


def main() -> int:
    for check in (
        check_register,
        check_heartbeat,
        check_heartbeat_response,
        check_config_snapshot,
        check_lease_request,
        check_lease_response,
        check_usage_batch,
        check_error,
    ):
        check()
    if errors:
        print("contract fixture checks failed:", file=sys.stderr)
        for error in errors:
            print(f"- {error}", file=sys.stderr)
        return 1
    print("contract fixture checks: ok")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
