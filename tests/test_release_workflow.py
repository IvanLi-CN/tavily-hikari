#!/usr/bin/env python3
from __future__ import annotations

from pathlib import Path
import re
import unittest


RELEASE_PATH = Path(__file__).resolve().parents[1] / ".github" / "workflows" / "release.yml"
RELEASE_PREPARE_PATH = (
    Path(__file__).resolve().parents[1] / ".github" / "scripts" / "release_prepare.py"
)
PIPELINE_SCRIPT_PATH = (
    Path(__file__).resolve().parents[1] / ".github" / "scripts" / "release_pipeline.py"
)
PIPELINE_PATH = (
    Path(__file__).resolve().parents[1] / ".github" / "workflows" / "release-pipeline.yml"
)
RECOVERY_PATH = (
    Path(__file__).resolve().parents[1] / ".github" / "workflows" / "release-recovery.yml"
)
CANCEL_PATH = Path(__file__).resolve().parents[1] / ".github" / "workflows" / "release-cancel.yml"
DOCKERFILE_PATH = Path(__file__).resolve().parents[1] / "Dockerfile"
S2PG_SMOKE_PATH = (
    Path(__file__).resolve().parents[1] / ".github" / "scripts" / "release-s2pg-smoke.sh"
)


def job_block(source: str, job: str) -> str:
    match = re.search(
        rf"^  {re.escape(job)}:\n(?P<block>.*?)(?=^  [a-z0-9-]+:\n|\Z)",
        source,
        re.M | re.S,
    )
    assert match is not None, job
    return match.group("block")


def step_block(source: str, step: str) -> str:
    marker = f"      - name: {step}\n"
    start = source.index(marker) + len(marker)
    next_step = source.find("\n      - name: ", start)
    return source[start:] if next_step == -1 else source[start:next_step]


def dockerfile_stage(source: str, stage: str) -> str:
    marker = f" AS {stage}\n"
    start = source.index(marker) + len(marker)
    next_stage = source.find("\nFROM ", start)
    return source[start:] if next_stage == -1 else source[start:next_stage]


class ManualReleaseWorkflowContractTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.release = RELEASE_PATH.read_text(encoding="utf-8")
        cls.pipeline = PIPELINE_PATH.read_text(encoding="utf-8")
        cls.recovery = RECOVERY_PATH.read_text(encoding="utf-8")

    def test_release_is_target_only_manual_dispatch(self):
        self.assertIn("  workflow_dispatch:\n", self.release)
        self.assertIn("      target:\n", self.release)
        self.assertIn("      required: true\n", self.release)
        self.assertIn("python3 .github/scripts/release_prepare.py", self.release)
        for forbidden in (
            "head_sha",
            "release-intent",
            "type:patch",
            "channel:stable",
            "label-gate",
            "workflow_run:",
        ):
            self.assertNotIn(forbidden, self.release)

    def test_release_calls_shared_pipeline_with_reservation_identity(self):
        self.assertIn("uses: ./.github/workflows/release-pipeline.yml", self.release)
        self.assertIn("reservation_id: ${{ needs.prepare.outputs.reservation_id }}", self.release)
        self.assertIn("secrets: inherit", self.release)

    def test_preparation_dispatches_workflows_before_waiting(self):
        source = RELEASE_PREPARE_PATH.read_text(encoding="utf-8")
        self.assertIn(
            "existing_ids = dispatch_preparation_workflows(ctx, branch, workflow_names)",
            source,
        )
        self.assertIn("wait_for_dispatched_runs(\n            ctx,\n            branch,", source)

    def test_pr_workflows_skip_version_only_preparation(self):
        root = Path(__file__).resolve().parents[1]
        for name in ("ci.yml", "quality-gates.yml", "docs-pages.yml"):
            source = (root / ".github" / "workflows" / name).read_text(encoding="utf-8")
            self.assertIn("paths-ignore:", source, name)
            self.assertIn("- VERSION", source, name)

    def test_preparation_dispatches_main_ci_after_merge(self):
        source = RELEASE_PREPARE_PATH.read_text(encoding="utf-8")
        self.assertIn('dispatch_workflow(ctx, "ci.yml", "main")', source)
        self.assertIn('run.get("event") in {"push", "workflow_dispatch"}', source)

    def test_pipeline_accepts_controller_dispatched_main_ci(self):
        source = PIPELINE_SCRIPT_PATH.read_text(encoding="utf-8")
        self.assertIn('run.get("event") in {"push", "workflow_dispatch"}', source)

    def test_recovery_workflow_only_accepts_reservation_id(self):
        self.assertIn("  workflow_dispatch:\n", self.recovery)
        self.assertIn("      reservation_id:\n", self.recovery)
        self.assertIn("uses: ./.github/workflows/release-pipeline.yml", self.recovery)
        for forbidden in ("target:", "head_sha", "type:patch", "channel:stable"):
            self.assertNotIn(forbidden, self.recovery)

    def test_pipeline_is_workflow_call_with_manual_identity_jobs(self):
        self.assertIn("  workflow_call:\n", self.pipeline)
        self.assertIn("      reservation_id:\n", self.pipeline)
        for job in (
            "resolve",
            "freeze",
            "web-assets",
            "docker-native",
            "binary-native",
            "binary-portable",
            "docker-manifest",
            "github-release",
        ):
            self.assertTrue(job_block(self.pipeline, job))

    def test_release_identity_jobs_have_contents_write(self):
        for job in ("resolve", "freeze"):
            self.assertIn(
                "permissions:\n      contents: write",
                job_block(self.pipeline, job),
                job,
            )
        self.assertIn(
            "permissions:\n      contents: write",
            job_block(self.release, "publish"),
        )
        self.assertIn(
            "permissions:\n      contents: write",
            job_block(self.recovery, "recover"),
        )

    def test_pipeline_builds_from_frozen_inputs(self):
        for job in ("web-assets", "docker-native", "binary-native", "binary-portable"):
            block = job_block(self.pipeline, job)
            self.assertIn("name: release-inputs", block, job)
            self.assertIn("release-source.tar.gz", block, job)
            self.assertIn("source_archive_sha256", block, job)

    def test_portable_capability_is_detected_from_the_pipeline_contract(self):
        self.assertIn("portable_release_contract=v1", self.pipeline)
        freeze = job_block(self.pipeline, "freeze")
        self.assertIn("release-pipeline.yml", freeze)

    def test_pipeline_records_release_manifest_and_state_transitions(self):
        block = job_block(self.pipeline, "github-release")
        for expected in (
            "release-manifest.json",
            "release-source.tar.gz",
            "release-artifacts.json",
            "release-assets.json",
            "Assert release assets are complete",
            "release_pipeline.py publish",
            "release_pipeline.py complete",
            "gh release view",
            "prerelease: ${{ env.RELEASE_CHANNEL == 'rc' }}",
            "scripts/install-tvly-hikari.sh",
            "scripts/tvly-hikari",
            '"${cli_assets[@]}"',
        ):
            self.assertIn(expected, block)

    def test_release_job_does_not_write_source_pr_comments(self):
        block = job_block(self.pipeline, "github-release")
        self.assertIn("      contents: write\n", block)
        self.assertNotIn("pull-requests: write", block)
        self.assertNotIn("issues: write", block)
        for obsolete in ("Upsert PR release comment", "issues.createComment", "issues.updateComment"):
            self.assertNotIn(obsolete, block)

    def test_published_recovery_skips_rebuild_and_only_completes(self):
        block = job_block(self.pipeline, "github-release")
        for step in (
            "Download frozen release inputs",
            "Build release manifest and notes",
            "Create/Update GitHub Release",
            "Upload release assets",
            "Publish release state",
        ):
            self.assertIn(
                "if: ${{ needs.freeze.outputs.inputs_ready == 'true' }}",
                step_block(block, step),
                step,
            )
        self.assertNotIn(
            "if: ${{ needs.freeze.outputs.inputs_ready == 'true' }}",
            step_block(block, "Checkout release source"),
        )
        self.assertIn("needs.resolve.outputs.state == 'published'", block)
        self.assertIn("needs.freeze.result == 'skipped'", block)
        self.assertNotIn(
            "needs.freeze.outputs.inputs_ready == 'true'",
            step_block(block, "Complete release state"),
        )

    def test_release_workflows_add_no_tolerated_failure(self):
        cancel = CANCEL_PATH.read_text(encoding="utf-8")
        for source in (self.release, self.pipeline, self.recovery, cancel):
            self.assertNotIn("continue-on-error", source)

    def test_cancel_inputs_are_passed_through_environment(self):
        cancel = CANCEL_PATH.read_text(encoding="utf-8")
        self.assertIn("RESERVATION_ID: ${{ inputs.reservation_id }}", cancel)
        self.assertIn("REASON: ${{ inputs.reason }}", cancel)
        self.assertNotIn('--reason "${{ inputs.reason }}"', cancel)

    def test_preparation_summary_passes_target_through_environment(self):
        self.assertIn("TARGET: ${{ inputs.target }}", self.release)
        self.assertNotIn('echo "- target: ${{ inputs.target }}"', self.release)


class MigratorImageContractTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.workflow = PIPELINE_PATH.read_text(encoding="utf-8")
        cls.dockerfile = DOCKERFILE_PATH.read_text(encoding="utf-8")
        cls.smoke = S2PG_SMOKE_PATH.read_text(encoding="utf-8")

    def test_dockerfile_builds_the_migrator_without_the_release_version(self):
        builder = dockerfile_stage(self.dockerfile, "migrator-builder")
        self.assertIn("--bin s2pg", builder)
        self.assertNotIn("APP_EFFECTIVE_VERSION", builder)

        migrate = dockerfile_stage(self.dockerfile, "migrate")
        self.assertIn(
            "from=migrator-payload-normalizer,source=/payload/bin/s2pg",
            migrate,
        )
        self.assertNotIn("APP_EFFECTIVE_VERSION", migrate)
        self.assertNotIn("org.opencontainers.image.version", migrate)
        self.assertNotIn("from=app-builder", migrate)
        self.assertNotIn("from=payload-normalizer", migrate)
        self.assertNotIn("libsqlite3-0", migrate)
        self.assertNotIn("libsqlite3-dev", migrate)
        self.assertNotIn("pkg-config", migrate)
        self.assertIn("ca-certificates", migrate)

        stages = re.findall(r"^FROM \S+ AS (\w[\w.-]*)", self.dockerfile, re.M)
        self.assertEqual(stages[-1], "runtime")
        self.assertIn("migrate", stages)

    def test_docker_native_builds_and_smokes_both_images(self):
        block = job_block(self.workflow, "docker-native")
        self.assertIn(
            "    services:\n      postgres:\n        image: mirror.gcr.io/library/postgres:18",
            block,
        )
        self.assertIn("LOCAL_MIGRATOR_IMAGE=tavily-hikari-s2pg-release-smoke", block)
        self.assertEqual(block.count("          target: migrate\n"), 2)
        for step in (
            "Build local migrator image for s2pg smoke",
            "s2pg migrator smoke gate",
            "Build and push migrator image by digest",
            "Export migrator image digest",
            "Upload migrator image digest",
        ):
            self.assertIn(f"      - name: {step}\n", block)
        self.assertIn("./.github/scripts/release-s2pg-smoke.sh", block)
        self.assertIn("name: release-digest-s2pg-${{ matrix.arch }}", block)
        self.assertIn("name: release-digest-${{ matrix.arch }}", block)
        self.assertIn(
            "DIGEST_FILE=${RUNNER_TEMP}/release-digests/${{ matrix.arch }}.txt",
            block,
        )
        self.assertIn(
            "MIGRATOR_DIGEST_FILE=${RUNNER_TEMP}/release-digests/s2pg-${{ matrix.arch }}.txt",
            block,
        )

    def test_docker_manifest_groups_digests_per_image(self):
        block = job_block(self.workflow, "docker-manifest")
        self.assertIn("expected 4 digests (2 images x 2 architectures)", block)
        self.assertIn(
            'create_manifest "server" "${REGISTRY}/${IMAGE_NAME_LOWER}" "" "${SERVER_TAGS}"',
            block,
        )
        self.assertIn(
            'create_manifest "s2pg" "${REGISTRY}/${MIGRATOR_IMAGE_LOWER}" "s2pg-" "${MIGRATOR_TAGS}"',
            block,
        )
        self.assertIn('validate_platforms "server" "${SERVER_TAGS}"', block)
        self.assertIn('validate_platforms "s2pg" "${MIGRATOR_TAGS}"', block)
        self.assertIn("for arch in amd64 arm64; do", block)
        self.assertIn("release-manifest-digests.json", block)

        server_meta = step_block(block, "Extract metadata (tags, labels)")
        self.assertIn(
            "type=raw,value=latest,enable=${{ needs.resolve.outputs.channel == 'stable' }}",
            server_meta,
        )
        self.assertIn("type=raw,value=v${{ env.APP_EFFECTIVE_VERSION }}", server_meta)

        migrator_meta = step_block(block, "Extract migrator metadata (version tag only)")
        self.assertIn("type=raw,value=v${{ env.APP_EFFECTIVE_VERSION }}", migrator_meta)
        self.assertNotIn("latest", migrator_meta)

        digest_step = step_block(block, "Export multi-arch manifest digests")
        self.assertIn("grep -E ':v[0-9]+\\.[0-9]+\\.[0-9]+", digest_step)

    def test_migrator_smoke_keeps_the_server_smoke_coverage(self):
        self.assertIn("set -Eeuo pipefail", self.smoke)
        self.assertIn(
            "snapshot --sqlite /work/fixture/sample.db --out /work/snapshot/sample.snapshot.db",
            self.smoke,
        )
        self.assertEqual(self.smoke.count("--sqlite /work/"), 1)
        self.assertIn("snapshot --sqlite <db-path> --out <snapshot-path>", self.smoke)
        self.assertEqual(
            self.smoke.count("--snapshot /work/snapshot/sample.snapshot.db"),
            4,
        )
        self.assertIn('--database-url "${PG_URL}"', self.smoke)
        self.assertIn("--report /work/reports/verification.json", self.smoke)
        self.assertNotIn("--pg-url", self.smoke)
        self.assertIn("EXPECTED_BASELINE_TABLES", self.smoke)
        self.assertIn("core.meta", self.smoke)
        self.assertIn("core.auth_token_quota", self.smoke)
        self.assertIn("refused the non-empty target", self.smoke)
        self.assertIn(
            "UPDATE core.meta SET value = 'tampered-by-release-smoke'", self.smoke
        )
        self.assertIn("verify rejected the mutated target", self.smoke)


if __name__ == "__main__":
    unittest.main()
