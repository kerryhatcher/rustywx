#!/usr/bin/env python3
"""cargo-vet exemption policy for rustywx (issue #46).

`supply-chain/config.toml` records every unaudited crate as an `[[exemptions]]`
entry. cargo-vet has no expiry field, so each exemption must carry its debt in
`notes`:

    owner=@handle; review-by=YYYY-MM-DDTHH:MM:SSZ; rationale=<why, 20+ characters>

All three fields are required, in this order.

An exemption is review debt, never a review. This script fails on:

  * a missing, malformed or past (UTC) `review-by`, or one beyond the horizon
  * a missing owner or rationale field, an unknown or malformed criteria
    (a string or a list of strings is accepted, as cargo-vet does), a
    duplicate crate/version, or any entry that is not a table
  * more exemptions than `supply-chain/policy.toml` `max-exemptions`
    (growth needs an owner-reviewed edit of that file)
  * any `[imports.*]` or `[[trusted.*]]` in config.toml, any `[[trusted.*]]`
    or `[[wildcard-audits.*]]` in audits.toml (trust lives there in cargo-vet);
    no unrequested imports or broad trust, adding any is a deliberate policy
    change
  * missing target-specific crates (Linux/macOS/Windows sentinels) in
    Cargo.lock, which would mean the vet graph is not the real multi-target
    locked graph. Judged on the lockfile, independent of the exemptions, so a
    real audit replacing an exemption never trips it.
  * CI install pins (cargo-vet version and checksum, shell/TLS hygiene of the
    installer) that drift from this script

Subcommands:
  check   the policy above (offline, no cargo-vet needed)
  tools   verify the pinned cargo-vet is installed
  run     tools, check, then `cargo vet --locked`; fails closed if it is killed,
          prints nothing or does not report success

Run with `python3 -I scripts/vet_policy.py <cmd>`. `--root DIR` selects the
checkout (policy files, Cargo.lock and cargo-vet all use it). `--now` (ISO UTC)
exists for tests.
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


def _sibling(name: str):
    """Load scripts/<name>.py by path: `python3 -I` keeps the script dir off sys.path."""
    spec = importlib.util.spec_from_file_location(name, pathlib.Path(__file__).resolve().parent / f"{name}.py")
    mod = importlib.util.module_from_spec(spec)
    sys.modules[name] = mod
    spec.loader.exec_module(mod)
    return mod


ci_pins = _sibling("ci_pins")
STORE = "supply-chain"
VET_VERSION = "0.10.4"  # keep in step with .github/actions/install-cargo-vet
TS_RE = re.compile(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}Z$")
OWNER_RE = re.compile(r"^@[A-Za-z0-9][A-Za-z0-9-]*$")
CRITERIA = {"safe-to-deploy", "safe-to-run"}
MAX_HORIZON = dt.timedelta(days=190)
WARN_WINDOW = dt.timedelta(days=30)


def sentinels() -> dict[str, set[str]]:
    """Reuse the target sentinels of check_target_deps.py, one source of truth."""
    return _sibling("check_target_deps").SENTINELS


def parse_now(value: str | None) -> dt.datetime:
    if value is None:
        return dt.datetime.now(dt.timezone.utc)
    if not TS_RE.match(value):
        raise SystemExit(f"--now must look like 2026-11-29T00:00:00Z, got {value!r}")
    return dt.datetime.strptime(value, "%Y-%m-%dT%H:%M:%SZ").replace(tzinfo=dt.timezone.utc)


def normalize_criteria(value: object) -> tuple[list[str], str | None]:
    """cargo-vet accepts criteria as a string or a list of strings; return (names, error)."""
    if isinstance(value, str):
        names = [value]
    elif isinstance(value, list) and value and all(isinstance(v, str) for v in value):
        names = list(value)
    else:
        return [], f"criteria must be a string or a non-empty list of strings, got {value!r}"
    bad = sorted({n for n in names if n not in CRITERIA})
    if bad:
        return names, f"criteria must be from {sorted(CRITERIA)}, got {bad}"
    return names, None


def lock_names(root: pathlib.Path) -> tuple[set[str], str | None]:
    try:
        lock = tomllib.loads((root / "Cargo.lock").read_text(encoding="utf-8"))
    except (OSError, tomllib.TOMLDecodeError) as exc:
        return set(), f"cannot read Cargo.lock for the graph sentinels: {exc}"
    pkgs = lock.get("package")
    if not isinstance(pkgs, list):
        return set(), "Cargo.lock has no [[package]] list"
    return {p["name"] for p in pkgs if isinstance(p, dict) and isinstance(p.get("name"), str)}, None


def read_toml(path: pathlib.Path) -> tuple[dict, str | None]:
    try:
        return tomllib.loads(path.read_text(encoding="utf-8")), None
    except (OSError, UnicodeDecodeError, tomllib.TOMLDecodeError) as exc:
        return {}, f"cannot read {STORE}/{path.name}: {exc}"


def check(root: pathlib.Path, now: dt.datetime) -> tuple[list[str], list[str], int]:
    """Return (errors, warnings, exemption count)."""
    errors: list[str] = []
    warnings: list[str] = []
    store = root / STORE
    cfg, err_cfg = read_toml(store / "config.toml")
    pol, err_pol = read_toml(store / "policy.toml")
    aud, err_aud = read_toml(store / "audits.toml")
    if err_cfg or err_pol or err_aud:
        return [e for e in (err_cfg, err_pol, err_aud) if e], warnings, 0

    for key in ("imports", "trusted"):
        if cfg.get(key):
            errors.append(f"{STORE}/config.toml has [{key}.*]: imports and trust are not allowed by this policy")
    for key in ("trusted", "wildcard-audits"):
        if aud.get(key):
            errors.append(f"{STORE}/audits.toml has [{key}.*]: broad trust is not allowed by this policy")
    ceiling = pol.get("max-exemptions")
    if not isinstance(ceiling, int) or isinstance(ceiling, bool) or ceiling < 0:
        errors.append(f"{STORE}/policy.toml needs an integer max-exemptions")
        ceiling = 0

    count = 0
    soonest: dt.datetime | None = None
    expired: list[str] = []
    far: list[str] = []
    seen: set[tuple[str, str]] = set()
    exemptions = cfg.get("exemptions", {})
    if not isinstance(exemptions, dict):
        return errors + ["config.toml exemptions must be [[exemptions.<crate>]] tables"], warnings, 0
    for crate, entries in sorted(exemptions.items()):
        if not isinstance(entries, list):
            errors.append(f"{crate}: exemptions must be an array of tables ([[exemptions.{crate}]])")
            continue
        for e in entries:
            count += 1
            if not isinstance(e, dict):
                errors.append(f"{crate}: exemption entry must be a table, got {type(e).__name__}")
                continue
            version = e.get("version", "")
            tag = f"{crate} {version}"
            if not isinstance(version, str) or not version:
                errors.append(f"{crate}: exemption needs a string version")
                continue
            if (crate, version) in seen:
                errors.append(f"{tag}: duplicate exemption")
            seen.add((crate, version))
            _, cerr = normalize_criteria(e.get("criteria"))
            if cerr:
                errors.append(f"{tag}: {cerr}")
            fields, ferr = ci_pins.parse_fields(e.get("notes"), ("owner", "review-by", "rationale"))
            if ferr:
                errors.append(f"{tag}: notes {ferr}")
            owner, stamp = fields.get("owner"), fields.get("review-by")
            if owner is not None and not OWNER_RE.match(owner):
                errors.append(f"{tag}: notes need owner=@handle")
            if stamp is None:
                continue
            if not TS_RE.match(stamp):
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
    locked, lock_err = lock_names(root)
    if lock_err:
        errors.append(lock_err)
    else:
        for family, wanted in sentinels().items():
            for crate in sorted(wanted - locked):
                errors.append(f"{family} sentinel crate {crate} is not in Cargo.lock: the vet graph is missing a shipped target")
    try:
        errors += ci_pins.installer_errors(root, VET_VERSION)
    except ci_pins.PinError as exc:
        errors.append(str(exc))
    return errors, warnings, count


def tool_errors(root: pathlib.Path = ROOT) -> list[str]:
    errs: list[str] = []
    if sys.version_info < (3, 11):
        errs.append("python3 >= 3.11 is required (tomllib)")
    try:
        ci_pins._yaml()
    except ci_pins.PinError as exc:
        errs.append(str(exc))
    try:
        proc = subprocess.run(["cargo", "vet", "--version"], cwd=root, capture_output=True, text=True, check=False)
    except FileNotFoundError:
        return errs + ["cargo is not installed"]
    if proc.returncode != 0:
        errs.append(f"cargo-vet is not installed (`cargo vet --version` exited {proc.returncode})")
    elif VET_VERSION not in proc.stdout.split():
        errs.append(f"cargo-vet {VET_VERSION} is required (CI pins it); got {proc.stdout.strip()!r}")
    return errs


def run_vet(root: pathlib.Path, extra: list[str]) -> list[str]:
    if any(arg != "--frozen" for arg in extra):
        return ["cargo vet only accepts --frozen through this wrapper"]
    proc = subprocess.run(["cargo", "vet", "--locked", "--manifest-path", str(root / "Cargo.toml"), *extra], cwd=root, capture_output=True, text=True, check=False)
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
    p.add_argument("extra", nargs="*", help="after --, optionally pass --frozen to cargo vet")
    args = p.parse_args(argv)
    root = args.root.resolve()
    if args.extra and args.cmd != "run":
        p.error(f"`{args.cmd}` takes no extra arguments")

    if args.cmd == "tools":
        errs = tool_errors(root)
        for e in errs:
            print(f"error: {e}", file=sys.stderr)
        print("tools: ok" if not errs else "tools: FAIL")
        return 1 if errs else 0

    errors, warnings, count = check(root, parse_now(args.now))
    if args.cmd == "run" and not errors:
        errors += tool_errors(root)
    for w in warnings:
        print(f"warning: {w}", file=sys.stderr)
    if args.cmd == "run" and not errors:
        errors += run_vet(root, args.extra)
    for e in errors:
        print(f"error: {e}", file=sys.stderr)
    if errors:
        print(f"vet policy: FAIL ({len(errors)} problem(s))", file=sys.stderr)
        return 1
    print(f"vet policy: ok ({count} exemptions, {args.cmd})")
    return 0


if __name__ == "__main__":
    sys.exit(main())
