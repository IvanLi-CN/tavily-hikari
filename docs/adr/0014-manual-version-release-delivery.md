---
status: accepted
---

# Manual version release delivery

The repository previously released after merge from a PR intent label. That made the label, PR
metadata, and merge order part of the version decision, and it left no durable claim, exact merge
identity, or same-identity recovery boundary. The release target must be an explicit owner choice,
and every later stage must be able to prove that it is operating on the same identity.

## Decision

- The only release input is `workflow_dispatch.target`: `patch`, `minor`, `major`, `X.Y.Z`, or
  `X.Y.Z-rc.N`. No label, diff, PR count, merge order, `Cargo.toml`, or workflow artifact may
  select or replace the target.
- `.github/release-contract.json` is the version policy source of truth. It declares the target
  grammar, SemVer/tag mapping, trusted baseline, reservation storage, state machine, preparation
  checks, publication mapping, recovery, and owner prerequisites.
- The trusted final baseline is the highest `published`/`completed` final reservation in the
  durable `release-state` branch, bootstrapped once from the reviewed `legacy_tag`. A
  `Cargo.toml` fallback is not permitted.
- A durable reservation is written through a Git Data API compare-and-swap update before any tag,
  Release, image, or binary side effect. One non-terminal identity is allowed; collisions and
  burned versions fail closed.
- A `VERSION`-only preparation PR is created with a signed GitHub commit. The controller dispatches
  the required checks to the exact preparation head, publishes an idempotent informational
  `Release Preparation Witness`, and enables protected auto-merge. The witness is not a
  branch-protection required check, so normal PRs are unaffected. The release workflow never writes
  `main` directly.
- After merge, the controller verifies the exact merge SHA, main CI, and tag identity, freezes the
  source archive and input manifest, builds each artifact once, and records digests. Stable
  publishes `latest` and `vX.Y.Z`; rc publishes only `vX.Y.Z-rc.N` and a prerelease GitHub Release.
- VERSION-only preparation PRs skip `pull_request` workflows. If auto-merge does not produce a
  `push` main CI run, the controller dispatches `CI Pipeline` on `main`; the pipeline accepts the
  `workflow_dispatch` run for the merge SHA.
- `Release Recovery` accepts only `reservation_id` and completes the same identity. `Release Cancel` can discard only identities that have not produced artifacts; the version is burned.
- Production deployment remains owner-side. The release manifest and immutable OCI digests are the
  deployment inputs; deployment must not rebuild or retag artifacts.

## Consequences

- Release intent is auditable and reproducible without per-PR release records.
- A failed preparation or publication can be retried without re-resolving the baseline or moving
  the tag.
- The repository now depends on the `release-state` branch, auto-merge, signed-commit support, and
  the declared branch-protection checks. Missing owner-side configuration fails closed.
- The old PR label gate and release-intent script are removed; release labels no longer affect
  version selection.

## Alternatives rejected

- Keep merge-after label bumps: rejected because the label becomes the version source and the
  release identity is not reserved before side effects.
- Let the workflow write `VERSION` directly to `main`: rejected because it bypasses PR review,
  signed commits, and exact-head merge protection.
- Recompute the version on every retry: rejected because it can assign a successor and break
  same-identity recovery.
- Treat GitHub Release existence as publication success: rejected because artifact digests and
  provenance must be verified independently.
