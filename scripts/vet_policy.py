#!/usr/bin/env python3
"""cargo-vet exemption policy for rustywx (issue #46).

`supply-chain/config.toml` records every unaudited crate as an `[[exemptions]]`
entry. cargo-vet has no expiry field, so each exemption must carry its debt in
`notes`:

    owner=@handle; review-by=YYYY-MM-DDTHH:MM:SSZ; <rationale>

An exemption is review debt, never a review. This script fails on:

  * a missing, malformed or past (UTC) `review-by`, or one beyond the horizon
  * a missing owner or rationale, an unknown criteria, a duplicate crate/version
  * more exemptions than `supply-chain/policy.toml` `max-exemptions`
    (growth needs an owner-reviewed edit of that file)
  * any `[imports.*]` or `[[trusted.*]]` in config.toml (no unrequested
    imports or broad trust; adding either is a deliberate policy change)
  * missing target-specific crates (Linux/macOS/Windows sentinels), which would
    mean the vet graph is not the real multi-target locked graph

Subcommands:
  check   the policy above (offline, no cargo-vet needed)
  tools   verify the pinned cargo-vet is installed
  run     tools, check, then `cargo vet --locked`; fails closed if it is killed,
          prints nothing or does not report success

Run with `python3 -I scripts/vet_policy.py <cmd>`. `--now` (ISO UTC) exists
for tests.
"""

from __future__ import annotations

import argparse
import datetime as dt
import importlib.util
import pathlib
import re
import signal
import subprocess
import sys
import tomllib

ROOT = pathlib.Path(__file__).resolve().parent.parent
STORE = "supply-chain"
VET_VERSION = "0.10.4"  # keep in step with .github/actions/install-cargo-vet
TS_RE = re.compile(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}Z$")
OWNER_RE = re.compile(r"^@[A-Za-z0-9][A-Za-z0-9-]*$")
CRITERIA = {"safe-to-deploy", "safe-to-run"}
MAX_HORIZON = dt.timedelta(days=190)
WARN_WINDOW = dt.timedelta(days=30)


def sentinels() -> dict[str, set[str]]:
    """Reuse the target sentinels of check_target_deps.py, one source of truth."""
    spec = importlib.util.spec_from_file_location("check_target_deps", ROOT / "scripts" / "check_target_deps.py")
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod.SENTINELS


def parse_now(value: str | None) -> dt.datetime:
    if value is None:
        return dt.datetime.now(dt.timezone.utc)
    if not TS_RE.match(value):
        raise SystemExit(f"--now must look like 2026-11-29T00:00:00Z, got {value!r}")
    return dt.datetime.strptime(value, "%Y-%m-%dT%H:%M:%SZ").replace(tzinfo=dt.timezone.utc)


def field(notes: str, key: str) -> str | None:
    m = re.search(rf"(?:^|;)\s*{re.escape(key)}=([^;\s]+)", notes)
    return m.group(1) if m else None


def check(root: pathlib.Path, now: dt.datetime) -> tuple[list[str], list[str], int]:
    """Return (errors, warnings, exemption count)."""
    errors: list[str] = []
    warnings: list[str] = []
    store = root / STORE
    try:
        cfg = tomllib.loads((store / "config.toml").read_text())
        pol = tomllib.loads((store / "policy.toml").read_text())
    except (OSError, tomllib.TOMLDecodeError) as exc:
        return [f"cannot read {STORE}/config.toml or policy.toml: {exc}"], warnings, 0

    for key in ("imports", "trusted"):
        if cfg.get(key):
            errors.append(f"{STORE}/config.toml has [{key}.*]: imports and trust are not allowed by this policy")
    ceiling = pol.get("max-exemptions")
    if not isinstance(ceiling, int) or isinstance(ceiling, bool) or ceiling < 0:
        errors.append(f"{STORE}/policy.toml needs an integer max-exemptions")
        ceiling = 0

    count = 0
    soonest: dt.datetime | None = None
    expired: list[str] = []
    far: list[str] = []
    seen: set[tuple[str, str]] = set()
    names: set[str] = set()
    exemptions = cfg.get("exemptions", {})
    if not isinstance(exemptions, dict):
        return errors + ["config.toml exemptions must be [[exemptions.<crate>]] tables"], warnings, 0
    for crate, entries in sorted(exemptions.items()):
        names.add(crate)
        for e in entries if isinstance(entries, list) else []:
            count += 1
            version = e.get("version", "")
            tag = f"{crate} {version}"
            if (crate, version) in seen:
                errors.append(f"{tag}: duplicate exemption")
            seen.add((crate, version))
            if e.get("criteria") not in CRITERIA:
                errors.append(f"{tag}: criteria must be one of {sorted(CRITERIA)}, got {e.get('criteria')!r}")
            notes = e.get("notes", "")
            owner, stamp = field(notes, "owner"), field(notes, "review-by")
            if not owner or not OWNER_RE.match(owner):
                errors.append(f"{tag}: notes need owner=@handle")
            parts = notes.split(";", 2)
            field_names = {part.strip().partition("=")[0] for part in parts[:2]}
            if len(parts) < 3 or field_names != {"owner", "review-by"} or len(parts[2].strip()) < 20:
                errors.append(f"{tag}: notes need a rationale after owner and review-by")
            if not stamp or not TS_RE.match(stamp):
                errors.append(f"{tag}: notes need review-by=YYYY-MM-DDTHH:MM:SSZ (UTC)")
                continue
            when = dt.datetime.strptime(stamp, "%Y-%m-%dT%H:%M:%SZ").replace(tzinfo=dt.timezone.utc)
            soonest = when if soonest is None or when < soonest else soonest
            if when <= now:
                expired.append(f"{tag} ({stamp})")
            elif when - now > MAX_HORIZON:
                far.append(f"{tag} ({stamp})")
    if expired:
        errors.append(f"{len(expired)} exemption(s) past review-by; review or renew each with a new rationale: " + ", ".join(expired[:5]) + (", ..." if len(expired) > 5 else ""))
    if far:
        errors.append(f"{len(far)} exemption(s) with review-by more than {MAX_HORIZON.days} days ahead: " + ", ".join(far[:5]) + (", ..." if len(far) > 5 else ""))
    if count > ceiling:
        errors.append(f"{count} exemptions exceed max-exemptions {ceiling} in {STORE}/policy.toml")
    if soonest is not None and now < soonest <= now + WARN_WINDOW:
        warnings.append(f"exemptions expire at {soonest:%Y-%m-%dT%H:%M:%SZ}, within {WARN_WINDOW.days} days")
    for family, wanted in sentinels().items():
        for crate in sorted(wanted - names):
            errors.append(f"{family} sentinel crate {crate} has no exemption: the vet graph is missing a shipped target")
    return errors, warnings, count


def tool_errors() -> list[str]:
    errs: list[str] = []
    if sys.version_info < (3, 11):
        errs.append("python3 >= 3.11 is required (tomllib)")
    try:
        proc = subprocess.run(["cargo", "vet", "--version"], cwd=ROOT, capture_output=True, text=True, check=False)
    except FileNotFoundError:
        return errs + ["cargo is not installed"]
    if proc.returncode != 0:
        errs.append(f"cargo-vet is not installed (`cargo vet --version` exited {proc.returncode})")
    elif VET_VERSION not in proc.stdout.split():
        errs.append(f"cargo-vet {VET_VERSION} is required (CI pins it); got {proc.stdout.strip()!r}")
    return errs


def run_vet(extra: list[str]) -> list[str]:
    proc = subprocess.run(["cargo", "vet", "--locked", *extra], cwd=ROOT, capture_output=True, text=True, check=False)
    out = proc.stdout + proc.stderr
    sys.stdout.write(out)
    if proc.returncode < 0:
        sig = signal.Signals(-proc.returncode).name
        return [f"cargo vet was killed by {sig}"]
    if proc.returncode != 0:
        return [f"cargo vet exited {proc.returncode}"]
    if not out.strip():
        return ["cargo vet printed nothing; not treating that as success"]
    if "Vetting Succeeded" not in out:
        return ["cargo vet exited 0 but did not report 'Vetting Succeeded'"]
    return []


def main(argv: list[str] | None = None) -> int:
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("cmd", choices=["check", "tools", "run"])
    p.add_argument("--root", type=pathlib.Path, default=ROOT)
    p.add_argument("--now")
    p.add_argument("extra", nargs="*", help="after --, arguments for cargo vet")
    args = p.parse_args(argv)

    if args.cmd == "tools":
        errs = tool_errors()
        for e in errs:
            print(f"error: {e}", file=sys.stderr)
        print("tools: ok" if not errs else "tools: FAIL")
        return 1 if errs else 0

    errors, warnings, count = check(args.root, parse_now(args.now))
    if args.cmd == "run" and not errors:
        errors += tool_errors()
    for w in warnings:
        print(f"warning: {w}", file=sys.stderr)
    if args.cmd == "run" and not errors:
        errors += run_vet(args.extra)
    for e in errors:
        print(f"error: {e}", file=sys.stderr)
    if errors:
        print(f"vet policy: FAIL ({len(errors)} problem(s))", file=sys.stderr)
        return 1
    print(f"vet policy: ok ({count} exemptions, {args.cmd})")
    return 0


if __name__ == "__main__":
    sys.exit(main())
