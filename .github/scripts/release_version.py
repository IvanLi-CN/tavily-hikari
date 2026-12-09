#!/usr/bin/env python3
"""Resolve a manual release target into a canonical SemVer and channel.

The owner supplies exactly one target field:
  - patch | minor | major
  - an exact final version such as 1.2.3
  - an exact rc version such as 1.2.3-rc.1

This script never derives a target from labels, commits, PRs, or diffs.
"""
from __future__ import annotations

import argparse
import json
import re
import sys
from dataclasses import dataclass
from pathlib import Path
from typing import Any

SEMVER_RE = re.compile(
    r"^(?P<major>0|[1-9]\d*)\.(?P<minor>0|[1-9]\d*)\.(?P<patch>0|[1-9]\d*)"
    r"(?:-(?P<prerelease>[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?$"
)
RC_RE = re.compile(
    r"^(?P<major>0|[1-9]\d*)\.(?P<minor>0|[1-9]\d*)\.(?P<patch>0|[1-9]\d*)"
    r"-rc\.(?P<number>[1-9]\d*)$"
)
SYMBOLIC_TARGETS = {"patch", "minor", "major"}


class VersionError(ValueError):
    """Raised when a target or version violates the release contract."""


@dataclass(frozen=True)
class Version:
    major: int
    minor: int
    patch: int
    prerelease: tuple[str, ...] = ()

    def __str__(self) -> str:
        base = f"{self.major}.{self.minor}.{self.patch}"
        if self.prerelease:
            return f"{base}-{'.'.join(self.prerelease)}"
        return base


@dataclass(frozen=True)
class Target:
    kind: str
    symbolic: str = ""
    version: Version | None = None


def _validate_prerelease(identifier: str) -> None:
    if not identifier:
        raise VersionError("empty prerelease identifier")
    if identifier.isdigit() and len(identifier) > 1 and identifier.startswith("0"):
        raise VersionError(f"numeric prerelease identifier has a leading zero: {identifier}")


def parse_version(value: str) -> Version:
    match = SEMVER_RE.fullmatch(value.strip())
    if match is None:
        raise VersionError(f"invalid SemVer: {value!r}")
    prerelease_text = match.group("prerelease")
    prerelease: tuple[str, ...] = ()
    if prerelease_text:
        prerelease = tuple(prerelease_text.split("."))
        for identifier in prerelease:
            _validate_prerelease(identifier)
    return Version(
        major=int(match.group("major")),
        minor=int(match.group("minor")),
        patch=int(match.group("patch")),
        prerelease=prerelease,
    )


def compare_versions(left: Version, right: Version) -> int:
    left_core = (left.major, left.minor, left.patch)
    right_core = (right.major, right.minor, right.patch)
    if left_core != right_core:
        return 1 if left_core > right_core else -1

    if not left.prerelease and not right.prerelease:
        return 0
    if not left.prerelease:
        return 1
    if not right.prerelease:
        return -1

    for left_id, right_id in zip(left.prerelease, right.prerelease):
        if left_id == right_id:
            continue
        left_numeric = left_id.isdigit()
        right_numeric = right_id.isdigit()
        if left_numeric and right_numeric:
            return 1 if int(left_id) > int(right_id) else -1
        if left_numeric != right_numeric:
            return -1 if left_numeric else 1
        return 1 if left_id > right_id else -1

    if len(left.prerelease) == len(right.prerelease):
        return 0
    return 1 if len(left.prerelease) > len(right.prerelease) else -1


def parse_target(raw: str) -> Target:
    value = raw.strip()
    if value in SYMBOLIC_TARGETS:
        return Target(kind="symbolic", symbolic=value)

    rc_match = RC_RE.fullmatch(value)
    if rc_match is not None:
        return Target(
            kind="exact-rc",
            version=Version(
                major=int(rc_match.group("major")),
                minor=int(rc_match.group("minor")),
                patch=int(rc_match.group("patch")),
                prerelease=("rc", rc_match.group("number")),
            ),
        )

    if SEMVER_RE.fullmatch(value) and "-" not in value:
        return Target(kind="exact-final", version=parse_version(value))

    raise VersionError(
        "target must be one of patch, minor, major, X.Y.Z, or X.Y.Z-rc.N; "
        f"got {raw!r}"
    )


def _next_symbolic(baseline: Version, symbolic: str) -> Version:
    if baseline.prerelease:
        raise VersionError("trusted baseline must be a final version")
    if symbolic == "major":
        return Version(baseline.major + 1, 0, 0)
    if symbolic == "minor":
        return Version(baseline.major, baseline.minor + 1, 0)
    if symbolic == "patch":
        return Version(baseline.major, baseline.minor, baseline.patch + 1)
    raise VersionError(f"unsupported symbolic target: {symbolic!r}")


def resolve_target(target_raw: str, baseline_raw: str) -> dict[str, Any]:
    baseline = parse_version(baseline_raw)
    if baseline.prerelease:
        raise VersionError("trusted baseline must be a final version")
    target = parse_target(target_raw)

    if target.kind == "symbolic":
        version = _next_symbolic(baseline, target.symbolic)
        target_kind = "symbolic"
        symbolic = target.symbolic
    else:
        assert target.version is not None
        version = target.version
        target_kind = target.kind
        symbolic = ""
        if compare_versions(version, baseline) <= 0:
            raise VersionError(
                f"target {version} must be greater than trusted baseline {baseline}"
            )

    channel = "rc" if version.prerelease else "stable"
    if channel == "rc" and version.prerelease[:1] != ("rc",):
        raise VersionError("prerelease channel must be rc.N")

    return {
        "target": target_raw.strip(),
        "target_kind": target_kind,
        "symbolic": symbolic,
        "baseline": str(baseline),
        "version": str(version),
        "tag": f"v{version}",
        "channel": channel,
        "prerelease": bool(version.prerelease),
        "claim_key": f"tavily-hikari:{version}",
    }


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--target", required=True, help="patch|minor|major|X.Y.Z|X.Y.Z-rc.N")
    parser.add_argument("--baseline", required=True, help="Trusted final SemVer baseline")
    parser.add_argument("--output", help="Write JSON to this path instead of stdout")
    return parser.parse_args()


def main() -> int:
    args = parse_args()
    try:
        result = resolve_target(args.target, args.baseline)
    except VersionError as exc:
        print(f"[release-version] {exc}", file=sys.stderr)
        return 2

    payload = json.dumps(result, indent=2, sort_keys=True) + "\n"
    if args.output:
        Path(args.output).write_text(payload, encoding="utf-8")
    else:
        sys.stdout.write(payload)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
