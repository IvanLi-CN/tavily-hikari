#!/usr/bin/env python3
from __future__ import annotations

import copy
import json
import sys
import time
import unittest
from pathlib import Path
from types import SimpleNamespace

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / ".github" / "scripts"))

from release_policy import ContractError, load_contract, validate_contract  # noqa: E402
from github_api import GitHubApiError  # noqa: E402
from release_prepare import (  # noqa: E402
    ReleaseError,
    enable_auto_merge,
    highest_final_tag,
    merge_pull_request,
    publish_required_statuses,
    wait_for_merge,
)
from release_state import (  # noqa: E402
    MemoryStateBackend,
    ReleaseStateStore,
    StateConflict,
    StateError,
    store_from_contract,
)
from release_version import (  # noqa: E402
    VersionError,
    compare_versions,
    parse_target,
    parse_version,
    resolve_target,
)

CONTRACT_PATH = ROOT / ".github" / "release-contract.json"
QUALITY_GATES_PATH = ROOT / ".github" / "quality-gates.json"


def contract() -> dict:
    return load_contract(CONTRACT_PATH)


def request(version: str = "0.91.0", source: str = "a" * 40) -> dict:
    return {
        "reservation_id": f"rel-{version}-{source[:12]}",
        "claim_key": f"tavily-hikari:{version}",
        "canonical_version": version,
        "tag": f"v{version}",
        "channel": "stable",
        "target": "minor",
        "target_kind": "symbolic",
        "source_sha": source,
        "baseline_version": "0.90.3",
        "baseline_tag": "v0.90.3",
        "policy_id": "manual-version-release-v1",
        "policy_version": 1,
        "policy_sha256": "0" * 64,
        "operator": "github:owner",
        "preparation_branch": f"release/v{version}",
    }


class SemVerTests(unittest.TestCase):
    def test_precedence(self):
        self.assertLess(compare_versions(parse_version("1.0.0-rc.1"), parse_version("1.0.0")), 0)
        self.assertGreater(compare_versions(parse_version("1.0.0-rc.10"), parse_version("1.0.0-rc.2")), 0)
        self.assertLess(compare_versions(parse_version("1.0.0-alpha"), parse_version("1.0.0-beta")), 0)
        self.assertEqual(compare_versions(parse_version("1.2.3"), parse_version("1.2.3")), 0)

    def test_symbolic_targets(self):
        self.assertEqual(resolve_target("patch", "0.90.3")["version"], "0.90.4")
        self.assertEqual(resolve_target("minor", "0.90.3")["version"], "0.91.0")
        self.assertEqual(resolve_target("major", "0.90.3")["version"], "1.0.0")

    def test_exact_targets(self):
        final = resolve_target("0.91.0", "0.90.3")
        self.assertEqual(final["channel"], "stable")
        self.assertEqual(final["target_kind"], "exact-final")
        rc = resolve_target("0.91.0-rc.1", "0.90.3")
        self.assertEqual(rc["channel"], "rc")
        self.assertEqual(rc["target_kind"], "exact-rc")

    def test_exact_target_must_advance(self):
        with self.assertRaises(VersionError):
            resolve_target("0.90.3", "0.90.3")
        with self.assertRaises(VersionError):
            resolve_target("0.90.2", "0.90.3")

    def test_invalid_targets(self):
        for value in ("", "1.2", "1.2.3.4", "v1.2.3", "1.2.3-beta.1", "1.2.3-rc.0"):
            with self.assertRaises(VersionError, msg=value):
                parse_target(value)


class ReleaseContractTests(unittest.TestCase):
    def test_contract_is_valid(self):
        validate_contract(contract())

    def test_label_derivation_is_forbidden(self):
        data = copy.deepcopy(contract())
        data["target"]["forbid_label_derivation"] = False
        with self.assertRaises(ContractError):
            validate_contract(data)

    def test_transitions_must_cover_states(self):
        data = copy.deepcopy(contract())
        data["reservation"]["transitions"]["prepared"] = ["merged"]
        with self.assertRaises(ContractError):
            validate_contract(data)

    def test_legacy_tag_must_match_version(self):
        data = copy.deepcopy(contract())
        data["baseline"]["legacy_tag"] = "v9.9.9"
        with self.assertRaises(ContractError):
            validate_contract(data)

    def test_legacy_version_must_be_final_semver(self):
        data = copy.deepcopy(contract())
        data["baseline"]["legacy_version"] = "0.91.0-rc.1"
        data["baseline"]["legacy_tag"] = "v0.91.0-rc.1"
        with self.assertRaises(ContractError):
            validate_contract(data)

    def test_semantic_states_must_be_reservation_states(self):
        data = copy.deepcopy(contract())
        data["baseline"]["semantic_states"] = ["publish"]
        with self.assertRaises(ContractError):
            validate_contract(data)

    def test_boolean_schema_version_is_rejected(self):
        data = copy.deepcopy(contract())
        data["schema_version"] = True
        with self.assertRaises(ContractError):
            validate_contract(data)

    def test_preparation_witness_is_not_a_branch_required_check(self):
        data = json.loads(QUALITY_GATES_PATH.read_text(encoding="utf-8"))
        witness = data["release_gate"]["witness_check"]
        self.assertNotIn(witness, data["required_checks"])
        self.assertNotIn(witness, data["informational_checks"])
        self.assertEqual(
            set(data["release_gate"]["preparation_checks"]),
            set(data["required_checks"]),
        )


class FakeStatusApi:
    def __init__(self, statuses: list[dict] | None = None) -> None:
        self.statuses = list(statuses or [])
        self.posts: list[dict] = []

    def request_json(
        self, method: str, path: str, *, payload: dict | None = None, allow_404: bool = False
    ) -> dict:
        if method == "GET" and path.endswith("/status"):
            return {"statuses": self.statuses}
        if method == "POST" and "/statuses/" in path and payload is not None:
            self.posts.append(payload)
            return {"state": payload["state"], "context": payload["context"]}
        raise AssertionError(f"unexpected request {method} {path}")


class FakeMergeApi:
    def __init__(self, main_sha: str, merged: bool = False) -> None:
        self.main_sha = main_sha
        self.merged = merged

    def request_json(
        self, method: str, path: str, *, payload: dict | None = None, allow_404: bool = False
    ) -> dict:
        if method == "GET" and "/pulls/" in path:
            return {
                "state": "closed" if self.merged else "open",
                "merged": self.merged,
                "merge_commit_sha": "c" * 40 if self.merged else None,
                "mergeable_state": "clean",
            }
        if method == "GET" and path.endswith("/git/ref/heads/main"):
            return {"object": {"sha": self.main_sha}}
        raise AssertionError(f"unexpected request {method} {path}")


class FakeAutoMergeApi:
    def __init__(self, mutation_error: str | None = None) -> None:
        self.mutation_error = mutation_error

    def graphql(self, query: str, variables: dict | None = None) -> dict:
        if "PullRequestNode" in query:
            return {
                "repository": {
                    "pullRequest": {"id": "PR_id", "state": "open", "merged": False}
                }
            }
        if "EnableAutoMerge" in query:
            if self.mutation_error is not None:
                raise GitHubApiError(0, self.mutation_error)
            return {
                "enablePullRequestAutoMerge": {
                    "pullRequest": {"number": 1, "autoMergeRequest": {"enabledAt": "now"}}
                }
            }
        raise AssertionError(f"unexpected graphql {query}")


class FakePullMergeApi:
    def __init__(self, sha: str = "c" * 40) -> None:
        self.sha = sha
        self.payload: dict | None = None

    def request_json(
        self, method: str, path: str, *, payload: dict | None = None, allow_404: bool = False
    ) -> dict:
        if method == "PUT" and path.endswith("/pulls/1/merge"):
            self.payload = payload
            return {"merged": True, "sha": self.sha}
        raise AssertionError(f"unexpected request {method} {path}")


class PreparationStatusTests(unittest.TestCase):
    def test_publishes_required_status_contexts(self):
        api = FakeStatusApi()
        ctx = SimpleNamespace(api=api, repo="owner/repo")
        checks = {
            "A": {"html_url": "https://example.test/a"},
            "B": {"html_url": "https://example.test/b"},
        }
        publish_required_statuses(ctx, "a" * 40, ["A", "B"], checks)
        self.assertEqual([payload["context"] for payload in api.posts], ["A", "B"])
        self.assertTrue(all(payload["state"] == "success" for payload in api.posts))
        self.assertEqual(api.posts[0]["target_url"], "https://example.test/a")

    def test_existing_success_is_idempotent(self):
        api = FakeStatusApi([{"context": "A", "state": "success"}])
        ctx = SimpleNamespace(api=api, repo="owner/repo")
        checks = {
            "A": {"html_url": "https://example.test/a"},
            "B": {"html_url": "https://example.test/b"},
        }
        publish_required_statuses(ctx, "a" * 40, ["A", "B"], checks)
        self.assertEqual([payload["context"] for payload in api.posts], ["B"])

    def test_existing_failure_fails_closed(self):
        api = FakeStatusApi([{"context": "A", "state": "failure"}])
        ctx = SimpleNamespace(api=api, repo="owner/repo")
        checks = {"A": {"html_url": "https://example.test/a"}}
        with self.assertRaises(ReleaseError):
            publish_required_statuses(ctx, "a" * 40, ["A"], checks)

    def test_wait_for_merge_fails_when_main_moves(self):
        api = FakeMergeApi("b" * 40)
        ctx = SimpleNamespace(api=api, repo="owner/repo")
        with self.assertRaises(ReleaseError) as raised:
            wait_for_merge(ctx, 707, time.time() + 10, "a" * 40)
        self.assertIn("main moved", str(raised.exception))

    def test_wait_for_merge_accepts_pr_merge_moving_main(self):
        api = FakeMergeApi("b" * 40, merged=True)
        ctx = SimpleNamespace(api=api, repo="owner/repo")
        pull = wait_for_merge(ctx, 1, time.time() + 10, "a" * 40)
        self.assertTrue(pull["merged"])

    def test_auto_merge_clean_status_falls_back(self):
        api = FakeAutoMergeApi("Pull request is in clean status")
        ctx = SimpleNamespace(
            api=api,
            owner="owner",
            name="repo",
            repo="owner/repo",
            contract={"preparation": {"merge_method": "MERGE"}},
        )
        self.assertFalse(enable_auto_merge(ctx, 1))

    def test_auto_merge_already_enabled_is_idempotent(self):
        api = FakeAutoMergeApi("auto-merge is already enabled")
        ctx = SimpleNamespace(
            api=api,
            owner="owner",
            name="repo",
            repo="owner/repo",
            contract={"preparation": {"merge_method": "MERGE"}},
        )
        self.assertTrue(enable_auto_merge(ctx, 1))

    def test_explicit_merge_uses_exact_head(self):
        api = FakePullMergeApi()
        ctx = SimpleNamespace(
            api=api,
            repo="owner/repo",
            contract={"preparation": {"merge_method": "MERGE"}},
        )
        result = merge_pull_request(ctx, 1, "a" * 40)
        self.assertTrue(result["merged"])
        self.assertEqual(result["merge_commit_sha"], "c" * 40)
        self.assertEqual(api.payload, {"sha": "a" * 40, "merge_method": "merge"})


class ReleaseStateTests(unittest.TestCase):
    def make_store(self) -> ReleaseStateStore:
        return store_from_contract(
            contract(),
            MemoryStateBackend(),
            clock=lambda: "2026-12-09T00:00:00Z",
        )

    def test_claim_is_idempotent_for_same_identity(self):
        store = self.make_store()
        first = store.claim(request())
        second = store.claim(request())
        self.assertEqual(first["reservation_id"], second["reservation_id"])
        state, _ = store.read()
        self.assertEqual(len(state["reservations"]), 1)

    def test_second_active_identity_is_rejected(self):
        store = self.make_store()
        store.claim(request())
        with self.assertRaises(StateConflict):
            store.claim(request(version="0.91.1", source="b" * 40))

    def test_same_version_from_other_source_conflicts(self):
        store = self.make_store()
        store.claim(request())
        with self.assertRaises(StateConflict):
            store.claim(request(source="b" * 40))

    def test_transition_and_baseline(self):
        store = self.make_store()
        claimed = store.claim(request())
        prepared = store.transition(
            claimed["reservation_id"], "claimed", "prepared", actor="github:owner"
        )
        self.assertEqual(prepared["state"], "prepared")
        merged = store.transition(
            claimed["reservation_id"],
            "prepared",
            "merged",
            {"merge_sha": "c" * 40},
            actor="github:owner",
        )
        self.assertEqual(merged["state"], "merged")
        frozen = store.transition(
            claimed["reservation_id"],
            "merged",
            "frozen",
            {"frozen_manifest_digest": "d" * 64},
            actor="github:owner",
        )
        self.assertEqual(frozen["state"], "frozen")
        published = store.transition(
            claimed["reservation_id"],
            "frozen",
            "published",
            {"release_url": "https://example.test/release"},
            actor="github:owner",
        )
        self.assertEqual(published["state"], "published")
        completed = store.transition(
            claimed["reservation_id"],
            "published",
            "completed",
            actor="github:owner",
        )
        self.assertEqual(completed["state"], "completed")
        baseline = store.baseline()
        self.assertEqual(baseline["semantic_version"], "0.91.0")
        self.assertIn("0.91.0", baseline["occupancy_versions"])

    def test_baseline_ignores_rc_and_picks_the_highest_final(self):
        store = self.make_store()

        def publish(version: str, channel: str) -> None:
            reservation = store.claim(
                {
                    **request(version=version, source="b" * 40),
                    "channel": channel,
                }
            )
            for current, new, updates in (
                ("claimed", "prepared", None),
                ("prepared", "merged", {"merge_sha": "c" * 40}),
                ("merged", "frozen", {"frozen_manifest_digest": "d" * 64}),
                ("frozen", "published", {"release_url": f"https://example.test/{version}"}),
                ("published", "completed", None),
            ):
                store.transition(
                    reservation["reservation_id"],
                    current,
                    new,
                    updates,
                    actor="github:owner",
                )

        publish("0.91.5-rc.1", "rc")
        self.assertEqual(store.baseline()["semantic_version"], "0.91.0")

        publish("0.92.0", "stable")
        publish("0.93.0", "stable")
        baseline = store.baseline()
        self.assertEqual(baseline["semantic_version"], "0.93.0")
        self.assertEqual(baseline["semantic_tag"], "v0.93.0")
        self.assertIn("0.91.5-rc.1", baseline["occupancy_versions"])

    def test_invalid_transition_is_rejected(self):
        store = self.make_store()
        claimed = store.claim(request())
        with self.assertRaises(StateError):
            store.transition(claimed["reservation_id"], "claimed", "merged", actor="github:owner")

    def test_discarded_version_cannot_be_reclaimed(self):
        store = self.make_store()
        claimed = store.claim(request())
        store.transition(
            claimed["reservation_id"],
            "claimed",
            "discarded",
            {"discard_reason": "test"},
            actor="github:owner",
        )
        with self.assertRaises(StateConflict):
            store.claim(request())

    def test_frozen_identity_cannot_be_discarded(self):
        store = self.make_store()
        claimed = store.claim(request())
        store.transition(claimed["reservation_id"], "claimed", "prepared", actor="github:owner")
        store.transition(
            claimed["reservation_id"],
            "prepared",
            "merged",
            {"merge_sha": "c" * 40},
            actor="github:owner",
        )
        store.transition(
            claimed["reservation_id"],
            "merged",
            "frozen",
            {"frozen_manifest_digest": "d" * 64},
            actor="github:owner",
        )
        with self.assertRaises(StateError):
            store.transition(
                claimed["reservation_id"],
                "frozen",
                "discarded",
                {"discard_reason": "test"},
                actor="github:owner",
            )

    def test_merged_identity_can_be_discarded_before_artifacts(self):
        store = self.make_store()
        claimed = store.claim(request())
        store.transition(claimed["reservation_id"], "claimed", "prepared", actor="github:owner")
        store.transition(
            claimed["reservation_id"],
            "prepared",
            "merged",
            {"merge_sha": "c" * 40},
            actor="github:owner",
        )
        discarded = store.transition(
            claimed["reservation_id"],
            "merged",
            "discarded",
            {"discard_reason": "main CI failed"},
            actor="github:owner",
        )
        self.assertEqual(discarded["state"], "discarded")


class BaselineTagTests(unittest.TestCase):
    def test_highest_final_tag_ignores_rc_and_invalid_tags(self):
        class FakeApi:
            def request_json(self, method, path, **kwargs):
                self.path = path
                return [
                    {"name": "v0.90.3"},
                    {"name": "v0.91.0"},
                    {"name": "v0.92.0-rc.1"},
                    {"name": "not-a-release-tag"},
                ]

        api = FakeApi()
        ctx = SimpleNamespace(api=api, repo="owner/repo")
        highest = highest_final_tag(ctx)
        self.assertIsNotNone(highest)
        self.assertEqual(highest[1], "v0.91.0")
        self.assertIn("/tags?per_page=100", api.path)


if __name__ == "__main__":
    unittest.main()
