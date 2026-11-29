#!/usr/bin/env python3
"""Advisory exception policy for rustywx (issue #46).

`deny.toml` `[advisories] ignore` is the single canonical list of accepted
advisories. Every entry must be an inline table whose `reason` carries:

    owner=@handle; review-by=YYYY-MM-DDTHH:MM:SSZ; category=unmaintained; <why>

Subcommands (all offline except what `cargo audit` itself does):

  check   validate deny.toml: fields, UTC expiry, horizon, and that no other
          file keeps its own copy of an ignore list (drift).
  audit   `check`, then run `cargo audit --json` with NO ignore flags and
          judge every finding against the policy generated from deny.toml.
          Fail closed: any vulnerability, any warning not excepted, any
          excepted ID whose advisory category differs from the declared one,
          and any exception that no longer matches a finding all fail.

Run with `python3 -I scripts/advisory_policy.py <cmd>`. `--now` (ISO UTC) and
`--report FILE` (a saved `cargo audit --json` document) exist for tests and
offline replay. Extra arguments after `--` go to `cargo audit`
(for example `-- --no-fetch --stale`).
"""

from __future__ import annotations

import argparse
import datetime as dt
import json
import pathlib
import re
import subprocess
import sys
import tomllib
from dataclasses import dataclass

ROOT = pathlib.Path(__file__).resolve().parent.parent
ID_RE = re.compile(r"^RUSTSEC-\d{4}-\d{4}$")
TS_RE = re.compile(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}Z$")
OWNER_RE = re.compile(r"^@[A-Za-z0-9][A-Za-z0-9-]*$")
CATEGORIES = {"unmaintained"}  # only informational categories may be excepted
MAX_HORIZON = dt.timedelta(days=120)
WARN_WINDOW = dt.timedelta(days=14)
# Files that must not keep their own advisory ignore list.
DRIFT_GLOBS = [
    "Justfile",
    ".pre-commit-config.yaml",
    ".github/workflows/*.yml",
    ".cargo/audit.toml",
    ".cargo/config.toml",
]


@dataclass(frozen=True)
class Exception_:
    id: str
    owner: str
    review_by: dt.datetime
    category: str
    reason: str


def parse_now(value: str | None) -> dt.datetime:
    if value is None:
        return dt.datetime.now(dt.timezone.utc)
    if not TS_RE.match(value):
        raise SystemExit(f"--now must look like 2026-11-29T00:00:00Z, got {value!r}")
    return dt.datetime.strptime(value, "%Y-%m-%dT%H:%M:%SZ").replace(tzinfo=dt.timezone.utc)


def field(reason: str, key: str) -> str | None:
    m = re.search(rf"(?:^|;)\s*{re.escape(key)}=([^;\s]+)", reason)
    return m.group(1) if m else None


def load_policy(deny_path: pathlib.Path) -> tuple[list[Exception_], list[str]]:
    """Return (exceptions, errors) parsed from deny.toml."""
    errors: list[str] = []
    doc = tomllib.loads(deny_path.read_text())
    adv = doc.get("advisories", {})
    if adv.get("unmaintained") != "all":
        errors.append('deny.toml [advisories] unmaintained must be "all" (explicit, fail-closed)')
    if adv.get("unsound") != "all":
        errors.append('deny.toml [advisories] unsound must be "all" (explicit, fail-closed)')
    if adv.get("yanked") != "deny":
        errors.append('deny.toml [advisories] yanked must be "deny" (explicit, fail-closed)')
    out: list[Exception_] = []
    seen: set[str] = set()
    for entry in adv.get("ignore", []):
        if not isinstance(entry, dict):
            errors.append(f"ignore entry {entry!r} must be a table with id and reason")
            continue
        adv_id = entry.get("id", "")
        reason = entry.get("reason", "")
        if not ID_RE.match(adv_id):
            errors.append(f"ignore id {adv_id!r} is not a RUSTSEC-YYYY-NNNN id")
            continue
        if adv_id in seen:
            errors.append(f"{adv_id}: duplicate ignore entry")
        seen.add(adv_id)
        owner = field(reason, "owner")
        stamp = field(reason, "review-by")
        category = field(reason, "category")
        bad = False
        if not owner or not OWNER_RE.match(owner):
            errors.append(f"{adv_id}: reason needs owner=@handle")
            bad = True
        if not stamp or not TS_RE.match(stamp):
            errors.append(f"{adv_id}: reason needs review-by=YYYY-MM-DDTHH:MM:SSZ (UTC)")
            bad = True
        if category not in CATEGORIES:
            errors.append(f"{adv_id}: category must be one of {sorted(CATEGORIES)}, got {category!r}")
            bad = True
        if len(reason.split(";", 3)[-1].strip()) < 20:
            errors.append(f"{adv_id}: reason needs a rationale after the fields")
            bad = True
        if bad:
            continue
        when = dt.datetime.strptime(stamp, "%Y-%m-%dT%H:%M:%SZ").replace(tzinfo=dt.timezone.utc)
        out.append(Exception_(adv_id, owner, when, category, reason))
    return out, errors


def check_expiry(policy: list[Exception_], now: dt.datetime) -> tuple[list[str], list[str]]:
    errors, warnings = [], []
    for e in policy:
        if now >= e.review_by:
            errors.append(f"{e.id}: review-by {e.review_by:%Y-%m-%dT%H:%M:%SZ} has passed; re-review and renew or remove")
        elif e.review_by - now > MAX_HORIZON:
            errors.append(f"{e.id}: review-by is more than {MAX_HORIZON.days} days away")
        elif e.review_by - now <= WARN_WINDOW:
            warnings.append(f"{e.id}: review-by {e.review_by:%Y-%m-%dT%H:%M:%SZ} is within {WARN_WINDOW.days} days")
    return errors, warnings


def check_drift(root: pathlib.Path) -> list[str]:
    errors = []
    for pattern in DRIFT_GLOBS:
        for path in sorted(root.glob(pattern)):
            text = path.read_text()
            if "RUSTSEC-" in text:
                errors.append(f"{path.relative_to(root)}: mentions a RUSTSEC id; deny.toml is the only ignore list")
            if path.name in ("audit.toml", "config.toml") and re.search(r"^\s*ignore\s*=", text, re.M):
                errors.append(f"{path.relative_to(root)}: defines an advisory ignore list")
    return errors


def evaluate(policy: list[Exception_], report: dict) -> list[str]:
    """Judge a `cargo audit --json` document against the policy."""
    errors: list[str] = []
    vulns = report.get("vulnerabilities", {})
    for v in vulns.get("list", []):
        errors.append(f"vulnerability {v['advisory']['id']} in {v['package']['name']} {v['package']['version']}")
    by_id = {e.id: e for e in policy}
    matched: set[str] = set()
    for kind, items in report.get("warnings", {}).items():
        for w in items:
            pkg = f"{w['package']['name']} {w['package']['version']}"
            adv = w.get("advisory")
            adv_id = adv["id"] if adv else None
            exc = by_id.get(adv_id) if adv_id else None
            if exc is None:
                errors.append(f"{kind} warning {adv_id or '(yanked/no advisory)'} in {pkg} has no exception")
            elif exc.category != w.get("kind", kind):
                errors.append(
                    f"{adv_id} in {pkg}: advisory is now {w.get('kind', kind)!r} but the exception covers {exc.category!r}"
                )
            else:
                matched.add(adv_id)
    for e in policy:
        if e.id in vulns_ids(vulns):
            errors.append(f"{e.id}: now a vulnerability; the exception cannot cover it")
        elif e.id not in matched:
            errors.append(f"{e.id}: exception matches no finding (fixed or stale); remove it from deny.toml")
    return errors


def vulns_ids(vulns: dict) -> set[str]:
    return {v["advisory"]["id"] for v in vulns.get("list", [])}


def run_cargo_audit(extra: list[str]) -> dict:
    proc = subprocess.run(
        ["cargo", "audit", "--json", *extra], cwd=ROOT, capture_output=True, text=True, check=False
    )
    try:
        return json.loads(proc.stdout)
    except json.JSONDecodeError:
        sys.stderr.write(proc.stderr)
        raise SystemExit("cargo audit produced no JSON report")


def report(kind: str, items: list[str]) -> None:
    for item in items:
        print(f"{kind}: {item}", file=sys.stderr)


def main(argv: list[str] | None = None) -> int:
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("cmd", choices=["check", "audit"])
    p.add_argument("--root", type=pathlib.Path, default=ROOT)
    p.add_argument("--now")
    p.add_argument("--report", type=pathlib.Path, help="saved cargo audit --json document (skips running cargo)")
    p.add_argument("extra", nargs="*", help="after --, arguments for cargo audit")
    args = p.parse_args(argv)
    now = parse_now(args.now)

    policy, errors = load_policy(args.root / "deny.toml")
    exp_errors, warnings = check_expiry(policy, now)
    errors += exp_errors + check_drift(args.root)
    report("warning", warnings)
    if args.cmd == "audit" and not errors:
        doc = json.loads(args.report.read_text()) if args.report else run_cargo_audit(args.extra)
        out = args.root / "target" / "advisory-policy"
        out.mkdir(parents=True, exist_ok=True)
        (out / "policy.json").write_text(
            json.dumps(
                [dict(id=e.id, owner=e.owner, review_by=e.review_by.isoformat(), category=e.category) for e in policy],
                indent=2,
            )
        )
        errors += evaluate(policy, doc)
    report("error", errors)
    if errors:
        print(f"advisory policy: FAIL ({len(errors)} problem(s))", file=sys.stderr)
        return 1
    print(f"advisory policy: ok ({len(policy)} exceptions, {args.cmd})")
    return 0


if __name__ == "__main__":
    sys.exit(main())
