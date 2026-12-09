#!/usr/bin/env python3
"""Resolve failed manual-release context and emit an identity-aware notification summary."""
from __future__ import annotations

import json
import os
import re
import sys
from dataclasses import dataclass
from pathlib import Path
from typing import Sequence

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

from github_api import API_ACCEPT, GitHubApi, GitHubApiError  # noqa: E402

RELEASE_WORKFLOW_NAMES = {"Release", "Release Recovery"}
RELEASE_WORKFLOW_NAME = "Release"
RELEASE_RECOVERY_WORKFLOW_NAME = "Release Recovery"
SHA_RE = re.compile(r"\b[0-9a-f]{40}\b")
DOCKER_JOB_PATTERNS = [
    re.compile(r"^Build and smoke image \("),
    re.compile(r"^Publish multi-arch manifest \(ghcr\)$"),
]
DOCKER_CONTEXT_PATTERNS = [
    ("auth-docker-io", re.compile(r"auth\.docker\.io", re.IGNORECASE)),
    ("registry-1-docker-io", re.compile(r"registry-1\.docker\.io", re.IGNORECASE)),
    ("moby-buildkit", re.compile(r"moby/buildkit", re.IGNORECASE)),
    ("buildx", re.compile(r"\bbuildx\b", re.IGNORECASE)),
    ("docker-oauth-token", re.compile(r"failed to fetch oauth token", re.IGNORECASE)),
]
TRANSIENT_PATTERNS = [
    ("await-headers-timeout", re.compile(r"Client\.Timeout exceeded while awaiting headers")),
    ("gateway-timeout", re.compile(r"\b504 Gateway Timeout\b")),
    ("tls-timeout", re.compile(r"TLS handshake timeout", re.IGNORECASE)),
    ("io-timeout", re.compile(r"\bi/o timeout\b", re.IGNORECASE)),
    ("request-canceled", re.compile(r"request canceled", re.IGNORECASE)),
    ("connection-reset", re.compile(r"connection reset by peer", re.IGNORECASE)),
    ("temporary-dns", re.compile(r"temporary failure in name resolution", re.IGNORECASE)),
    ("context-deadline", re.compile(r"context deadline exceeded", re.IGNORECASE)),
]
IDENTITY_PATTERNS = {
    "reservation_id": re.compile(r"\bRELEASE_RESERVATION_ID=([A-Za-z0-9._:-]+)"),
    "version": re.compile(r"\bRELEASE_VERSION=([0-9]+\.[0-9]+\.[0-9]+(?:-rc\.[1-9][0-9]*)?)"),
    "tag": re.compile(r"\bRELEASE_TAG=(v[0-9]+\.[0-9]+\.[0-9]+(?:-rc\.[1-9][0-9]*)?)"),
    "channel": re.compile(r"\bRELEASE_CHANNEL=(stable|rc)"),
    "source_sha": re.compile(r"\bRELEASE_SOURCE_SHA=([0-9a-f]{40})"),
    "merge_sha": re.compile(r"\bRELEASE_MERGE_SHA=([0-9a-f]{40})"),
    "target_sha": re.compile(r"\bRELEASE_TARGET_SHA=([0-9a-f]{40})"),
}
IDENTITY_JOB_NAMES = {
    "Prepare manual release",
    "Publish manual release",
    "Recover manual release",
    "Resolve release identity",
    "Freeze release inputs",
    "GitHub Release",
    "Discard release identity",
}


@dataclass(frozen=True)
class JobLog:
    job_id: int
    name: str
    conclusion: str
    log: str


@dataclass(frozen=True)
class FailureClassification:
    transient_docker_failure: bool
    reason: str
    failed_job_names: tuple[str, ...]


def pattern_hits(text: str, patterns: Sequence[tuple[str, re.Pattern[str]]]) -> list[str]:
    return [label for label, pattern in patterns if pattern.search(text)]


def is_docker_job_name(name: str) -> bool:
    return any(pattern.search(normalize_job_name(name)) for pattern in DOCKER_JOB_PATTERNS)


def normalize_job_name(name: str) -> str:
    return name.rsplit(" / ", 1)[-1].strip()


def classify_failed_jobs(failed_jobs: Sequence[JobLog]) -> FailureClassification:
    names = tuple(job.name for job in failed_jobs)
    docker_jobs = [job for job in failed_jobs if is_docker_job_name(job.name)]
    if not docker_jobs:
        return FailureClassification(False, "no_docker_job_failed", names)

    transient_hits: list[str] = []
    docker_context: list[str] = []
    for job in docker_jobs:
        transient_hits.extend(pattern_hits(job.log, TRANSIENT_PATTERNS))
        docker_context.extend(pattern_hits(job.log, DOCKER_CONTEXT_PATTERNS))
    transient_hits = sorted(set(transient_hits))
    docker_context = sorted(set(docker_context))
    if transient_hits and docker_context:
        return FailureClassification(
            True,
            "transient_docker_failure:" + ",".join(transient_hits),
            names,
        )
    if transient_hits:
        return FailureClassification(
            False,
            "transient_pattern_without_docker_context:" + ",".join(transient_hits),
            names,
        )
    return FailureClassification(False, "docker_failure_not_classified_transient", names)


def extract_identity(logs: Sequence[str]) -> dict[str, str]:
    joined = "\n".join(logs)
    identity: dict[str, str] = {}
    for key, pattern in IDENTITY_PATTERNS.items():
        match = pattern.search(joined)
        identity[key] = match.group(1) if match else ""
    if not identity.get("target_sha") and identity.get("merge_sha"):
        identity["target_sha"] = identity["merge_sha"]
    return identity


def pick_ref_label(run_event: str, head_branch: str) -> str:
    if head_branch:
        return f"branch: {head_branch}"
    return f"event: {run_event}" if run_event else "ref: <unknown>"


def join_details(*parts: str) -> str:
    return "; ".join(part.strip() for part in parts if part and part.strip())


def recovery_command(identity: dict[str, str]) -> str:
    reservation_id = identity.get("reservation_id", "")
    if not reservation_id:
        return ""
    return (
        "gh workflow run release-recovery.yml "
        f"-f reservation_id={reservation_id}"
    )


def cancel_command(identity: dict[str, str]) -> str:
    reservation_id = identity.get("reservation_id", "")
    if not reservation_id:
        return ""
    return (
        "gh workflow run release-cancel.yml "
        f"-f reservation_id={reservation_id} "
        "-f reason=<reason>"
    )


def compose_extra_details(
    identity: dict[str, str],
    classification: FailureClassification,
    *,
    rerun_triggered: bool,
    rerun_error: str,
    inspection_error: str = "",
) -> str:
    details: list[str] = []
    if identity.get("reservation_id"):
        details.append(f"reservation {identity['reservation_id']}")
    if identity.get("version"):
        details.append(f"version {identity['version']}")
    if identity.get("tag"):
        details.append(f"tag {identity['tag']}")
    if identity.get("channel"):
        details.append(f"channel {identity['channel']}")
    if identity.get("merge_sha"):
        details.append(f"merge {identity['merge_sha']}")
    command = recovery_command(identity)
    if command:
        details.append(f"recovery: {command}")
    cancel = cancel_command(identity)
    if cancel:
        details.append(f"cancel: {cancel}")
    if classification.failed_job_names:
        details.append("failed jobs: " + ", ".join(classification.failed_job_names))
    if rerun_triggered:
        details.append(
            "previous attempt matched a transient Docker failure and one automatic failed-jobs rerun "
            "was triggered; this first-attempt alert is suppressed"
        )
    elif rerun_error:
        details.append(
            "transient Docker failure matched but the automatic failed-jobs rerun request failed "
            f"({rerun_error})"
        )
    if not identity.get("reservation_id"):
        details.append("reservation identity was not present in failed job logs")
    if inspection_error:
        details.append(f"failed to inspect some workflow jobs: {inspection_error}")
    return join_details(*details)


def compose_notification_summary(
    *,
    repository: str,
    workflow_name: str,
    run_id: str,
    run_attempt: str,
    run_url: str,
    actor: str,
    ref_label: str,
    head_sha: str,
    identity: dict[str, str],
    extra_details: str,
) -> str:
    lines = [
        f"🚨 {workflow_name} failure · {repository}",
        f"project: {repository}",
        "status: failed",
        "result: failure",
        f"workflow: {workflow_name}",
        f"ref: {ref_label}",
        f"attempt: {run_attempt}",
        f"actor: {actor}",
        f"target_sha: {identity.get('target_sha') or head_sha}",
        f"source_sha: {identity.get('source_sha') or head_sha}",
        f"reservation_id: {identity.get('reservation_id') or '<unknown>'}",
        f"version: {identity.get('version') or '<unknown>'}",
        f"tag: {identity.get('tag') or '<unknown>'}",
        f"channel: {identity.get('channel') or '<unknown>'}",
        f"merge_sha: {identity.get('merge_sha') or '<unknown>'}",
        f"run_url: {run_url}",
        f"run_id: {run_id}",
    ]
    command = recovery_command(identity)
    if command:
        lines.append(f"recovery: {command}")
    cancel = cancel_command(identity)
    if cancel:
        lines.append(f"cancel: {cancel}")
    if extra_details:
        lines.append(f"note: {extra_details}")
    return "\n".join(lines)


def list_jobs(
    api: GitHubApi,
    repository: str,
    run_id: str,
    run_attempt: int | None = None,
) -> list[dict]:
    path = f"/repos/{repository}/actions/runs/{run_id}"
    if run_attempt is not None:
        path += f"/attempts/{run_attempt}"
    path += "/jobs?per_page=100"
    response = api.request_json("GET", path)
    if not isinstance(response, dict):
        raise RuntimeError(f"unexpected jobs response: {response!r}")
    jobs = response.get("jobs")
    if not isinstance(jobs, list):
        raise RuntimeError("jobs response has no jobs list")
    return [job for job in jobs if isinstance(job, dict)]


def inspect_jobs(api: GitHubApi, repository: str, jobs: Sequence[dict]) -> list[JobLog]:
    output: list[JobLog] = []
    for job in jobs:
        if job.get("conclusion") != "failure":
            continue
        job_id = job.get("id")
        name = job.get("name")
        if not isinstance(job_id, int) or not isinstance(name, str):
            continue
        try:
            log = api.request_text(
                "GET",
                f"/repos/{repository}/actions/jobs/{job_id}/logs",
                accept=API_ACCEPT,
            ) or ""
        except GitHubApiError:
            log = ""
        output.append(JobLog(job_id=job_id, name=name, conclusion="failure", log=log))
    return output


def inspect_identity_logs(
    api: GitHubApi, repository: str, jobs: Sequence[dict]
) -> list[str]:
    logs: list[str] = []
    for job in jobs:
        if job.get("conclusion") == "skipped":
            continue
        name = job.get("name")
        if not isinstance(name, str) or normalize_job_name(name) not in IDENTITY_JOB_NAMES:
            continue
        job_id = job.get("id")
        if not isinstance(job_id, int):
            continue
        try:
            log = api.request_text(
                "GET",
                f"/repos/{repository}/actions/jobs/{job_id}/logs",
                accept=API_ACCEPT,
            ) or ""
        except GitHubApiError:
            log = ""
        logs.append(log)
    return logs


def trigger_failed_jobs_rerun(api: GitHubApi, repository: str, run_id: str) -> None:
    api.request_text(
        "POST",
        f"/repos/{repository}/actions/runs/{run_id}/rerun-failed-jobs",
        payload={},
    )


def write_output(key: str, value: str, output_path: str) -> None:
    if output_path:
        with open(output_path, "a", encoding="utf-8") as handle:
            handle.write(f"{key}={value}\n")


def write_multiline_output(key: str, value: str, output_path: str) -> None:
    if not output_path:
        return
    with open(output_path, "a", encoding="utf-8") as handle:
        handle.write(f"{key}<<EOF\n{value}\nEOF\n")


def main() -> int:
    token = os.environ.get("GH_TOKEN", "") or os.environ.get("GITHUB_TOKEN", "")
    repository = os.environ.get("REPOSITORY", "")
    workflow_name = os.environ.get("WORKFLOW_NAME", "")
    run_id = os.environ.get("RUN_ID", "")
    run_attempt = os.environ.get("RUN_ATTEMPT", "1")
    run_event = os.environ.get("RUN_EVENT", "")
    head_branch = os.environ.get("HEAD_BRANCH", "")
    head_sha = os.environ.get("HEAD_SHA", "")
    run_url = os.environ.get("RUN_URL", "")
    actor = os.environ.get("TRIGGERING_ACTOR", "")
    output_path = os.environ.get("GITHUB_OUTPUT", "")
    summary_path = os.environ.get("GITHUB_STEP_SUMMARY", "")

    if not token or not repository or not run_id:
        print("[release-notifier] missing token, repository, or run id", file=sys.stderr)
        return 2
    if workflow_name not in RELEASE_WORKFLOW_NAMES:
        print(f"[release-notifier] unsupported workflow: {workflow_name}", file=sys.stderr)
        return 2

    api = GitHubApi(token=token)
    attempt = int(run_attempt) if run_attempt.isdigit() else 1
    inspection_error = ""
    try:
        jobs = list_jobs(api, repository, run_id, attempt)
        failed_jobs = inspect_jobs(api, repository, jobs)
        identity_logs = inspect_identity_logs(api, repository, jobs)
    except (GitHubApiError, RuntimeError) as exc:
        inspection_error = f"{type(exc).__name__}: {exc}"
        print(f"[release-notifier] cannot inspect failed jobs: {exc}", file=sys.stderr)
        failed_jobs = []
        identity_logs = []

    identity = extract_identity([job.log for job in failed_jobs] + identity_logs)
    classification = classify_failed_jobs(failed_jobs)
    rerun_eligible = attempt == 1 and classification.transient_docker_failure
    rerun_triggered = False
    rerun_error = ""
    if rerun_eligible:
        try:
            trigger_failed_jobs_rerun(api, repository, run_id)
            rerun_triggered = True
        except GitHubApiError as exc:
            rerun_error = f"{type(exc).__name__}: {exc}"

    extra_details = compose_extra_details(
        identity,
        classification,
        rerun_triggered=rerun_triggered,
        rerun_error=rerun_error,
        inspection_error=inspection_error,
    )
    summary = compose_notification_summary(
        repository=repository,
        workflow_name=workflow_name,
        run_id=run_id,
        run_attempt=run_attempt,
        run_url=run_url,
        actor=actor,
        ref_label=pick_ref_label(run_event, head_branch),
        head_sha=head_sha,
        identity=identity,
        extra_details=extra_details,
    )
    alert_suppressed = rerun_triggered

    write_output("reservation_id", identity.get("reservation_id", ""), output_path)
    write_output("version", identity.get("version", ""), output_path)
    write_output("tag", identity.get("tag", ""), output_path)
    write_output("channel", identity.get("channel", ""), output_path)
    write_output("source_sha", identity.get("source_sha", ""), output_path)
    write_output("merge_sha", identity.get("merge_sha", ""), output_path)
    write_output("recovery_command", recovery_command(identity), output_path)
    write_output("rerun_eligible", str(rerun_eligible).lower(), output_path)
    write_output("rerun_triggered", str(rerun_triggered).lower(), output_path)
    write_output("rerun_error", rerun_error, output_path)
    write_output("alert_suppressed", str(alert_suppressed).lower(), output_path)
    write_multiline_output("extra_details", extra_details, output_path)
    write_multiline_output("summary", summary, output_path)

    if summary_path:
        with open(summary_path, "a", encoding="utf-8") as handle:
            handle.write("### Notification summary\n")
            handle.write(summary)
            handle.write("\n\n")
            handle.write(f"- workflow_name: {workflow_name}\n")
            handle.write(f"- reservation_id: {identity.get('reservation_id') or '<unknown>'}\n")
            handle.write(f"- version: {identity.get('version') or '<unknown>'}\n")
            handle.write(f"- tag: {identity.get('tag') or '<unknown>'}\n")
            handle.write(f"- channel: {identity.get('channel') or '<unknown>'}\n")
            handle.write(f"- rerun_eligible: {str(rerun_eligible).lower()}\n")
            handle.write(f"- rerun_triggered: {str(rerun_triggered).lower()}\n")
            handle.write(f"- alert_suppressed: {str(alert_suppressed).lower()}\n")
            if rerun_error:
                handle.write(f"- rerun_error: {rerun_error}\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
