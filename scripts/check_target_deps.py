#!/usr/bin/env python3
"""Prove cargo-deny sees the dependencies each shipped target really builds (#46).

For every triple in deny.toml `[graph] targets`, resolve the default-feature
normal+build graph with `cargo tree --locked --target <t>` and assert
target-specific sentinel crates are present (and the other OS families' are
absent). Also assert the deny triples equal the `target:` entries of the build
job's `strategy.matrix.include` in `.github/workflows/release-please.yml`
(read, never edited). If that file is absent the equality is reported UNVERIFIED.

Run: python3 -I scripts/check_target_deps.py
"""

from __future__ import annotations

import pathlib
import re
import subprocess
import sys
import tomllib

ROOT = pathlib.Path(__file__).resolve().parent.parent
SENTINELS = {
    "linux": {"accesskit_unix"},
    "macos": {"objc2-core-location", "accesskit_macos"},
    "windows": {"accesskit_windows", "windows-sys"},
}
TRIPLE_RE = re.compile(r"^\s*(?:-\s+)?target:\s*([a-z0-9_]+-[a-z0-9_]+-[a-z0-9_]+(?:-[a-z0-9_]+)?)\s*(?:#.*)?$")


def family(triple: str) -> str:
    if "linux" in triple:
        return "linux"
    if "apple-darwin" in triple:
        return "macos"
    if "windows" in triple:
        return "windows"
    raise SystemExit(f"unsupported target family: {triple}")


def deny_triples(root: pathlib.Path) -> list[str]:
    doc = tomllib.loads((root / "deny.toml").read_text())
    return [t["triple"] for t in doc["graph"]["targets"]]


RELEASE_WORKFLOW = ".github/workflows/release-please.yml"
RELEASE_JOB = "build"


def _indent(line: str) -> int:
    return len(line) - len(line.lstrip(" "))


def release_triples(root: pathlib.Path) -> set[str] | None:
    """Triples of `jobs.build.strategy.matrix.include[].target` in release-please.yml.

    Returns None when the workflow file is absent (matrix unverified). A file
    that exists but yields no matrix targets raises: that is drift, not absence.
    Indentation-based on purpose (no YAML dependency under `python3 -I`); only
    entries that sit inside the build job's matrix `include` list count, so
    `target:` keys elsewhere (steps, env, comments) are ignored.
    """
    path = root / RELEASE_WORKFLOW
    if not path.is_file():
        return None
    lines = [l.rstrip() for l in path.read_text().splitlines()]

    def find(scope: list[str], key: str, indent: int | None = None) -> int | None:
        for i, l in enumerate(scope):
            if l.strip() == f"{key}:" and (indent is None or _indent(l) == indent):
                return i
        return None

    jobs = find(lines, "jobs", 0)
    if jobs is None:
        raise SystemExit(f"{RELEASE_WORKFLOW}: no top-level jobs")
    jobs_block = block_of(lines, jobs)
    job = find(jobs_block, RELEASE_JOB, 2)
    if job is None:
        raise SystemExit(f"{RELEASE_WORKFLOW}: no jobs.{RELEASE_JOB}")
    job_block = block_of(jobs_block, job)
    matrix = find(job_block, "matrix")
    if matrix is None:
        raise SystemExit(f"{RELEASE_WORKFLOW}: jobs.{RELEASE_JOB} has no strategy.matrix")
    matrix_block = block_of(job_block, matrix)
    include = find(matrix_block, "include")
    if include is None:
        raise SystemExit(f"{RELEASE_WORKFLOW}: jobs.{RELEASE_JOB}.strategy.matrix has no include list")
    found = set()
    for l in block_of(matrix_block, include):
        m = TRIPLE_RE.match(l)
        if m and not l.lstrip().startswith("#"):
            found.add(m.group(1))
    if not found:
        raise SystemExit(f"{RELEASE_WORKFLOW}: build matrix include has no target: entries")
    return found


def block_of(scope: list[str], start: int) -> list[str]:
    parent = _indent(scope[start])
    out = []
    for l in scope[start + 1:]:
        if l.strip() and not l.lstrip().startswith("#") and _indent(l) <= parent:
            break
        out.append(l)
    return out


def problems(triple: str, crates: set[str]) -> list[str]:
    fam = family(triple)
    errs = [f"{triple}: sentinel crate {c} missing" for c in sorted(SENTINELS[fam] - crates)]
    for other, names in SENTINELS.items():
        if other != fam:
            # windows-sys also appears on unix via cross-platform crates; only the
            # OS-exclusive accesskit/objc2 sentinels prove leakage.
            leaked = {n for n in names if n.startswith(("accesskit_", "objc2-core"))} & crates
            errs += [f"{triple}: {other}-only crate {c} leaked into the graph" for c in sorted(leaked)]
    return errs


def crates_for(triple: str) -> set[str]:
    out = subprocess.run(
        ["cargo", "tree", "--locked", "-e", "normal,build", "--target", triple,
         "--prefix", "none", "--format", "{p}"],
        cwd=ROOT, capture_output=True, text=True, check=True,
    ).stdout
    return {line.split()[0] for line in out.splitlines() if line.strip()}


def main() -> int:
    errors: list[str] = []
    deny = deny_triples(ROOT)
    release = release_triples(ROOT)
    if release is None:
        print(f"warning: {RELEASE_WORKFLOW} is absent: release build matrix equality UNVERIFIED "
              "(the release rehearsal / handoff is not checked here)", file=sys.stderr)
    elif set(deny) != release:
        errors.append(f"deny.toml targets {sorted(deny)} != release matrix {sorted(release)}")
    for triple in deny:
        crates = crates_for(triple)
        print(f"{triple}: {len(crates)} crates")
        errors += problems(triple, crates)
    for e in errors:
        print(f"error: {e}", file=sys.stderr)
    if errors:
        return 1
    print("target dependency coverage: ok")
    return 0


if __name__ == "__main__":
    sys.exit(main())
