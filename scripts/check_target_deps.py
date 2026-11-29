#!/usr/bin/env python3
"""Prove cargo-deny sees the dependencies each shipped target really builds (#46).

For every triple in deny.toml `[graph] targets`, resolve the default-feature
normal+build graph with `cargo tree --locked --target <t>` and assert
target-specific sentinel crates are present (and the other OS families' are
absent). Also assert the deny triples equal the triples of the release build
matrix, read (never edited) from `.github/workflows/release*.yml`.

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
TRIPLE_RE = re.compile(r"^\s*(?:-\s*)?target:\s*([a-z0-9_]+-[a-z0-9_]+-[a-z0-9_]+(?:-[a-z0-9_]+)?)\s*$", re.M)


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


def release_triples(root: pathlib.Path) -> set[str]:
    out: set[str] = set()
    for path in sorted((root / ".github" / "workflows").glob("release*.yml")):
        out |= set(TRIPLE_RE.findall(path.read_text()))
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
    if set(deny) != release:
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
