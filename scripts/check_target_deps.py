#!/usr/bin/env python3
"""Prove cargo-deny sees the dependencies each shipped target really builds (#46).

For every triple in deny.toml `[graph] targets`, resolve the default-feature
normal+build graph with `cargo tree --locked --target <t>` and assert
target-specific sentinel crates are present (and the other OS families' are
absent). Also assert the deny triples equal the `target:` entries of the build
job's `strategy.matrix.include` in `.github/workflows/release-please.yml`
(read, never edited). If that file is absent the equality is reported UNVERIFIED.

Run: python3 -I scripts/check_target_deps.py [--root DIR]
"""

from __future__ import annotations

import argparse
import importlib.util
import pathlib
import subprocess
import sys
import tomllib

ROOT = pathlib.Path(__file__).resolve().parent.parent


def _sibling(name: str):
    """Load scripts/<name>.py by path: `python3 -I` keeps the script dir off sys.path."""
    spec = importlib.util.spec_from_file_location(name, pathlib.Path(__file__).resolve().parent / f"{name}.py")
    mod = importlib.util.module_from_spec(spec)
    sys.modules[name] = mod
    spec.loader.exec_module(mod)
    return mod


ci_pins = _sibling("ci_pins")
RELEASE_WORKFLOW = ci_pins.RELEASE_WORKFLOW
SENTINELS = {
    "linux": {"accesskit_unix"},
    "macos": {"objc2-core-location", "accesskit_macos"},
    "windows": {"accesskit_windows", "windows-sys"},
}


def family(triple: str) -> str:
    if "linux" in triple:
        return "linux"
    if "apple-darwin" in triple:
        return "macos"
    if "windows" in triple:
        return "windows"
    raise SystemExit(f"unsupported target family: {triple}")


def deny_triples(root: pathlib.Path) -> list[str]:
    doc = tomllib.loads((root / "deny.toml").read_text(encoding="utf-8"))
    return [t["triple"] for t in doc["graph"]["targets"]]


def release_triples(root: pathlib.Path) -> set[str] | None:
    """Triples of `jobs.build.strategy.matrix.include[].target` in release-please.yml.

    Returns None when the workflow file is absent (matrix unverified). A file
    that exists but has no usable matrix raises SystemExit: that is drift, not
    absence. The YAML is parsed (PyYAML, pinned), so `target:` keys in steps,
    env, comments or other jobs cannot be mistaken for the matrix.
    """
    try:
        return ci_pins.release_triples(root)
    except ci_pins.PinError as exc:
        raise SystemExit(str(exc)) from None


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


def crates_for(root: pathlib.Path, triple: str) -> set[str]:
    out = subprocess.run(
        ["cargo", "tree", "--locked", "-e", "normal,build", "--target", triple,
         "--prefix", "none", "--format", "{p}"],
        cwd=root, capture_output=True, text=True, check=True,
    ).stdout
    return {line.split()[0] for line in out.splitlines() if line.strip()}


def main(argv: list[str] | None = None) -> int:
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--root", type=pathlib.Path, default=ROOT)
    root = p.parse_args(argv).root.resolve()
    errors: list[str] = []
    deny = deny_triples(root)
    release = release_triples(root)
    if release is None:
        print(f"warning: {RELEASE_WORKFLOW} is absent: release build matrix equality UNVERIFIED "
              "(the release rehearsal / handoff is not checked here)", file=sys.stderr)
    elif set(deny) != release:
        errors.append(f"deny.toml targets {sorted(deny)} != release matrix {sorted(release)}")
    for triple in deny:
        crates = crates_for(root, triple)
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
