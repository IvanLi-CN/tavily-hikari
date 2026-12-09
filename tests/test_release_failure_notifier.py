#!/usr/bin/env python3
from __future__ import annotations

import importlib.util
import os
from pathlib import Path
import sys
import tempfile
import unittest
from unittest import mock


def load_module():
    script_path = (
        Path(__file__).resolve().parents[1]
        / ".github"
        / "scripts"
        / "release_failure_notifier.py"
    )
    spec = importlib.util.spec_from_file_location("release_failure_notifier", script_path)
    module = importlib.util.module_from_spec(spec)
    assert spec.loader is not None
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


MODULE = load_module()
SHA = "a" * 40
MERGE = "b" * 40


def job(*, name: str, log: str, job_id: int = 1) -> "MODULE.JobLog":
    return MODULE.JobLog(job_id=job_id, name=name, conclusion="failure", log=log)


IDENTITY_LOG = "\n".join(
    [
        "RELEASE_RESERVATION_ID=rel-0.91.0-aaaaaaaaaaaa",
        "RELEASE_VERSION=0.91.0",
        "RELEASE_TAG=v0.91.0",
        "RELEASE_CHANNEL=stable",
        f"RELEASE_SOURCE_SHA={SHA}",
        f"RELEASE_MERGE_SHA={MERGE}",
    ]
)


class FailureClassificationTests(unittest.TestCase):
    def test_transient_docker_failure_is_classified(self):
        result = MODULE.classify_failed_jobs(
            [
                job(
                    name="Build and smoke image (amd64)",
                    log="auth.docker.io\nTLS handshake timeout\nClient.Timeout exceeded while awaiting headers",
                )
            ]
        )
        self.assertTrue(result.transient_docker_failure)
        self.assertIn("transient_docker_failure", result.reason)

    def test_non_transient_docker_failure_is_not_classified(self):
        result = MODULE.classify_failed_jobs(
            [
                job(
                    name="Build and smoke image (amd64)",
                    log="auth.docker.io\nRUN cargo test failed",
                )
            ]
        )
        self.assertFalse(result.transient_docker_failure)
        self.assertIn("docker_failure_not_classified_transient", result.reason)

    def test_non_docker_failure_is_not_rerun(self):
        result = MODULE.classify_failed_jobs(
            [job(name="Prepare manual release", log="release validation failed")]
        )
        self.assertFalse(result.transient_docker_failure)
        self.assertEqual(result.reason, "no_docker_job_failed")

    def test_reusable_workflow_docker_job_name_is_classified(self):
        result = MODULE.classify_failed_jobs(
            [
                job(
                    name="publish / Build and smoke image (amd64)",
                    log="auth.docker.io\nTLS handshake timeout\nClient.Timeout exceeded while awaiting headers",
                )
            ]
        )
        self.assertTrue(result.transient_docker_failure)

    def test_identity_markers_are_extracted(self):
        identity = MODULE.extract_identity([IDENTITY_LOG])
        self.assertEqual(identity["reservation_id"], "rel-0.91.0-aaaaaaaaaaaa")
        self.assertEqual(identity["version"], "0.91.0")
        self.assertEqual(identity["tag"], "v0.91.0")
        self.assertEqual(identity["channel"], "stable")
        self.assertEqual(identity["source_sha"], SHA)
        self.assertEqual(identity["merge_sha"], MERGE)
        self.assertEqual(identity["target_sha"], MERGE)

    def test_summary_contains_identity_and_recovery_command(self):
        identity = MODULE.extract_identity([IDENTITY_LOG])
        summary = MODULE.compose_notification_summary(
            repository="owner/repo",
            workflow_name="Release",
            run_id="123",
            run_attempt="1",
            run_url="https://example.test/run/123",
            actor="owner",
            ref_label="branch: main",
            head_sha=SHA,
            identity=identity,
            extra_details="",
        )
        for expected in (
            "owner/repo",
            "Release",
            "rel-0.91.0-aaaaaaaaaaaa",
            "0.91.0",
            "v0.91.0",
            MERGE,
            "gh workflow run release-recovery.yml",
            "gh workflow run release-cancel.yml",
            "gh workflow run release-recovery.yml -f reservation_id=rel-0.91.0-aaaaaaaaaaaa",
            "gh workflow run release-cancel.yml -f reservation_id=rel-0.91.0-aaaaaaaaaaaa",
        ):
            self.assertIn(expected, summary)


class NotifierMainTests(unittest.TestCase):
    class FakeApi:
        def __init__(self, *, log: str, rerun_error: Exception | None = None) -> None:
            self.log = log
            self.rerun_error = rerun_error
            self.rerun_calls: list[str] = []

        def request_json(self, method: str, path: str, **kwargs):
            return {
                "jobs": [
                    {
                        "id": 1,
                        "name": "Build and smoke image (amd64)",
                        "conclusion": "failure",
                    }
                ]
            }

        def request_text(self, method: str, path: str, **kwargs):
            if method == "POST":
                self.rerun_calls.append(path)
                if self.rerun_error is not None:
                    raise self.rerun_error
                return ""
            return self.log

    class MultiJobApi(FakeApi):
        def __init__(self) -> None:
            super().__init__(log="")
            self.requested: list[str] = []

        def request_json(self, method: str, path: str, **kwargs):
            return {
                "jobs": [
                    {
                        "id": 1,
                        "name": "Prepare manual release",
                        "conclusion": "success",
                    },
                    {
                        "id": 2,
                        "name": "publish / Build and smoke image (amd64)",
                        "conclusion": "failure",
                    },
                    {
                        "id": 3,
                        "name": "publish / Resolve release identity",
                        "conclusion": "skipped",
                    },
                ]
            }

        def request_text(self, method: str, path: str, **kwargs):
            self.requested.append(path)
            if method == "POST":
                return ""
            if path.endswith("/jobs/1/logs"):
                return IDENTITY_LOG
            if path.endswith("/jobs/2/logs"):
                return (
                    "auth.docker.io\nTLS handshake timeout\n"
                    "Client.Timeout exceeded while awaiting headers\n"
                )
            if path.endswith("/jobs/3/logs"):
                raise MODULE.GitHubApiError(404, "no logs for skipped job")
            return ""

    def run_main(
        self,
        fake: "NotifierMainTests.FakeApi",
        *,
        attempt: str = "1",
        summary_path: str = "",
    ):
        output = tempfile.NamedTemporaryFile(delete=False)
        output.close()
        env = {
            "GH_TOKEN": "test-token",
            "REPOSITORY": "owner/repo",
            "WORKFLOW_NAME": "Release",
            "RUN_ID": "123",
            "RUN_ATTEMPT": attempt,
            "RUN_EVENT": "workflow_dispatch",
            "HEAD_BRANCH": "main",
            "HEAD_SHA": SHA,
            "RUN_URL": "https://example.test/run/123",
            "TRIGGERING_ACTOR": "owner",
            "GITHUB_OUTPUT": output.name,
            "GITHUB_STEP_SUMMARY": summary_path,
        }
        with mock.patch.dict(os.environ, env, clear=False), mock.patch.object(
            MODULE, "GitHubApi", return_value=fake
        ):
            code = MODULE.main()
        outputs = {}
        for line in Path(output.name).read_text(encoding="utf-8").splitlines():
            if "=" in line and "<<" not in line:
                key, value = line.split("=", 1)
                outputs[key] = value
        Path(output.name).unlink(missing_ok=True)
        return code, outputs

    def test_transient_docker_failure_triggers_one_rerun_and_suppresses_alert(self):
        fake = self.FakeApi(
            log="auth.docker.io\nTLS handshake timeout\nClient.Timeout exceeded while awaiting headers\n"
            + IDENTITY_LOG
        )
        code, outputs = self.run_main(fake)
        self.assertEqual(code, 0)
        self.assertEqual(outputs["rerun_triggered"], "true")
        self.assertEqual(outputs["alert_suppressed"], "true")
        self.assertEqual(outputs["reservation_id"], "rel-0.91.0-aaaaaaaaaaaa")
        self.assertEqual(len(fake.rerun_calls), 1)

    def test_non_transient_failure_does_not_suppress_alert(self):
        fake = self.FakeApi(log="auth.docker.io\nRUN cargo test failed\n" + IDENTITY_LOG)
        code, outputs = self.run_main(fake)
        self.assertEqual(code, 0)
        self.assertEqual(outputs["rerun_triggered"], "false")
        self.assertEqual(outputs["alert_suppressed"], "false")
        self.assertEqual(fake.rerun_calls, [])

    def test_second_attempt_never_triggers_another_rerun(self):
        fake = self.FakeApi(
            log="auth.docker.io\nTLS handshake timeout\nClient.Timeout exceeded while awaiting headers\n"
            + IDENTITY_LOG
        )
        code, outputs = self.run_main(fake, attempt="2")
        self.assertEqual(code, 0)
        self.assertEqual(outputs["rerun_triggered"], "false")
        self.assertEqual(fake.rerun_calls, [])

    def test_prefixed_identity_and_docker_jobs_are_normalized(self):
        fake = self.MultiJobApi()
        code, outputs = self.run_main(fake)
        self.assertEqual(code, 0)
        self.assertEqual(outputs["reservation_id"], "rel-0.91.0-aaaaaaaaaaaa")
        self.assertEqual(outputs["rerun_triggered"], "true")
        self.assertFalse(any(path.endswith("/jobs/3/logs") for path in fake.requested))

    def test_inspection_failure_emits_degraded_alert(self):
        class BrokenApi(self.FakeApi):
            def request_json(self, method: str, path: str, **kwargs):
                raise MODULE.GitHubApiError(500, "jobs unavailable")

        summary = tempfile.NamedTemporaryFile(delete=False)
        summary.close()
        code, outputs = self.run_main(BrokenApi(log=""), summary_path=summary.name)
        self.assertEqual(code, 0)
        self.assertEqual(outputs["alert_suppressed"], "false")
        text = Path(summary.name).read_text(encoding="utf-8")
        Path(summary.name).unlink(missing_ok=True)
        self.assertIn("failed to inspect some workflow jobs", text)

    def test_rerun_failure_keeps_the_alert(self):
        fake = self.FakeApi(
            log="auth.docker.io\nTLS handshake timeout\nClient.Timeout exceeded while awaiting headers\n",
            rerun_error=MODULE.GitHubApiError(403, "Resource not accessible by integration"),
        )
        code, outputs = self.run_main(fake)
        self.assertEqual(code, 0)
        self.assertEqual(outputs["rerun_triggered"], "false")
        self.assertEqual(outputs["alert_suppressed"], "false")
        self.assertIn("GitHubApiError", outputs["rerun_error"])

    def test_unsupported_workflow_is_rejected(self):
        fake = self.FakeApi(log=IDENTITY_LOG)
        env = {
            "GH_TOKEN": "test-token",
            "REPOSITORY": "owner/repo",
            "WORKFLOW_NAME": "CI Pipeline",
            "RUN_ID": "123",
        }
        with mock.patch.dict(os.environ, env, clear=False), mock.patch.object(
            MODULE, "GitHubApi", return_value=fake
        ):
            code = MODULE.main()
        self.assertEqual(code, 2)


if __name__ == "__main__":
    unittest.main()
