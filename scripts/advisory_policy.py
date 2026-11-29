#!/usr/bin/env python3
"""Advisory exception policy for rustywx (issue #46).

`deny.toml` `[advisories] ignore` is the single canonical list of accepted
advisories. Every entry must be an inline table whose `reason` carries:

    owner=@handle; review-by=YYYY-MM-DDTHH:MM:SSZ; category=unmaintained; <why>

Subcommands (all offline except what `cargo audit` itself does):

  check   validate deny.toml: fields, UTC expiry, horizon, and that no other
          file keeps its own copy of an ignore list (drift).
  tools   verify python3 and the pinned cargo-audit / cargo-deny are installed.
  deny    `check`, then `cargo deny --locked check`, failing if cargo-deny could
          not reach the registry index (its yanked check then only warns and
          would otherwise exit 0), was killed, or printed nothing.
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
import signal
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
    "justfile",
    ".pre-commit-config.yaml",
    ".pre-commit-config.yml",
    ".github/workflows/*.yml",
    ".github/workflows/*.yaml",
    ".github/actions/**/action.yml",
    ".github/actions/**/action.yaml",
    ".cargo/audit.toml",
    ".cargo/config.toml",
    ".cargo/config",
]
# Any of these in a file outside deny.toml is a second ignore list: a RUSTSEC id
# in any case, a `--ignore` flag, a YAML `ignore:` key (with-inputs, flow or
# block), a TOML `ignore =` key, or an ignore env var.
DRIFT_PATTERNS = [
    (re.compile(r"rustsec-\d{4}-\d{4}", re.I), "mentions a RUSTSEC id"),
    (re.compile(r"(?<![\w-])--ignore(?![\w-])"), "passes an --ignore flag"),
    (re.compile(r"^\s*(?:-\s+)?[\"']?ignore[\"']?\s*[:=]", re.M | re.I), "defines an ignore key"),
    (re.compile(r"CARGO_AUDIT\w*IGNORE|AUDIT_IGNORE", re.I), "sets an ignore environment variable"),
]
TOOLS = {"audit": ("cargo-audit", "0.22.2"), "deny": ("cargo-deny", "0.20.2")}  # keep in step with CI pins
EXPECTED_WARNING_KINDS = {"unmaintained", "unsound", "notice", "yanked"}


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
    seen: set[pathlib.Path] = set()
    for pattern in DRIFT_GLOBS:
        for path in sorted(root.glob(pattern)):
            if path in seen or not path.is_file():
                continue
            seen.add(path)
            text = path.read_text()
            for rx, what in DRIFT_PATTERNS:
                if rx.search(text):
                    errors.append(f"{path.relative_to(root)}: {what}; deny.toml is the only ignore list")
    return errors


def _is_int(v: object) -> bool:
    return isinstance(v, int) and not isinstance(v, bool)


def validate_report(report: object) -> list[str]:
    """Strictly check the shape of a `cargo audit --json` document (0.22.x).

    A missing or malformed section is an error, never an empty result: a
    truncated or schema-drifted report must not read as "no findings".
    """
    if not isinstance(report, dict):
        return ["report is not a JSON object"]
    errs: list[str] = []
    db = report.get("database")
    if not isinstance(db, dict) or not _is_int(db.get("advisory-count")) or db["advisory-count"] <= 0:
        errs.append("report.database.advisory-count must be a positive integer (empty advisory database?)")
    lock = report.get("lockfile")
    if not isinstance(lock, dict) or not _is_int(lock.get("dependency-count")) or lock["dependency-count"] <= 0:
        errs.append("report.lockfile.dependency-count must be a positive integer (Cargo.lock not scanned?)")
    settings = report.get("settings")
    if not isinstance(settings, dict):
        errs.append("report.settings missing")
    elif settings.get("ignore") != []:
        errs.append(f"report.settings.ignore must be [] (no ignore flags), got {settings.get('ignore')!r}")
    vulns = report.get("vulnerabilities")
    if not isinstance(vulns, dict) or not isinstance(vulns.get("found"), bool) \
            or not _is_int(vulns.get("count")) or not isinstance(vulns.get("list"), list):
        errs.append("report.vulnerabilities needs bool found, int count, list list")
    else:
        if vulns["found"] != bool(vulns["list"]) or vulns["count"] != len(vulns["list"]):
            errs.append("report.vulnerabilities found/count disagree with list")
        for v in vulns["list"]:
            if not _entry_ok(v, need_advisory=True):
                errs.append(f"malformed vulnerability entry: {str(v)[:80]}")
    warns = report.get("warnings")
    if not isinstance(warns, dict):
        errs.append("report.warnings must be an object")
    else:
        for kind, items in warns.items():
            if kind not in EXPECTED_WARNING_KINDS:
                errs.append(f"report.warnings has unknown kind {kind!r}")
            if not isinstance(items, list):
                errs.append(f"report.warnings.{kind} must be a list")
                continue
            for w in items:
                if not _entry_ok(w, need_advisory=kind != "yanked") or w.get("kind") != kind:
                    errs.append(f"malformed {kind} warning: {str(w)[:80]}")
    return errs


def _entry_ok(entry: object, need_advisory: bool) -> bool:
    if not isinstance(entry, dict):
        return False
    pkg = entry.get("package")
    if not isinstance(pkg, dict) or not isinstance(pkg.get("name"), str) or not isinstance(pkg.get("version"), str):
        return False
    adv = entry.get("advisory")
    if adv is None:
        return not need_advisory
    return isinstance(adv, dict) and isinstance(adv.get("id"), str) and bool(ID_RE.match(adv["id"]))


def status_errors(report: dict, returncode: int) -> list[str]:
    """cargo audit exits 0 with no vulnerabilities and 1 with any; nothing else is a verdict."""
    if returncode < 0:
        try:
            name = signal.Signals(-returncode).name
        except ValueError:
            name = str(-returncode)
        return [f"cargo audit was killed by {name}; its report cannot be trusted"]
    found = bool(report["vulnerabilities"]["list"])
    if returncode not in (0, 1):
        return [f"cargo audit exited {returncode} (fetch/IO failure), not a scan verdict"]
    if returncode != (1 if found else 0):
        return [f"cargo audit exit status {returncode} disagrees with its report (vulnerabilities found={found})"]
    return []


def evaluate(policy: list[Exception_], report: dict) -> list[str]:
    """Judge a validated `cargo audit --json` document against the policy."""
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


def run_cargo_audit(extra: list[str]) -> tuple[object, int]:
    """Run cargo audit; return (parsed JSON, exit status). Fail closed on anything else."""
    try:
        proc = subprocess.run(
            ["cargo", "audit", "--json", *extra], cwd=ROOT, capture_output=True, text=True, check=False
        )
    except FileNotFoundError:
        raise SystemExit("cargo or cargo-audit is not installed (need cargo-audit 0.22.2); see docs/supply-chain.md")
    if not proc.stdout.strip():
        sys.stderr.write(proc.stderr)
        raise SystemExit(f"cargo audit exited {proc.returncode} with an empty report")
    try:
        return json.loads(proc.stdout), proc.returncode
    except json.JSONDecodeError:
        sys.stderr.write(proc.stderr)
        raise SystemExit(f"cargo audit exited {proc.returncode} with a report that is not JSON")


DENY_UNVERIFIED = (
    "unable to check for yanked crates",
    "index-failure",
    "failed to load index cache",
    "failed to fetch",
)


def deny_errors(returncode: int, output: str) -> list[str]:
    """Judge a finished `cargo deny --locked check`; success needs a clean, complete run."""
    if returncode < 0:
        try:
            name = signal.Signals(-returncode).name
        except ValueError:
            name = str(-returncode)
        return [f"cargo deny was killed by {name}"]
    errs = [f"cargo deny could not complete a check ({m!r}); yanked crates were NOT verified"
            for m in DENY_UNVERIFIED if m in output]
    if returncode != 0:
        errs.append(f"cargo deny exited {returncode}")
    if not output.strip():
        errs.append("cargo deny printed nothing; refusing to treat that as success")
    return errs


def run_cargo_deny(extra: list[str]) -> list[str]:
    try:
        proc = subprocess.run(
            ["cargo", "deny", "--locked", "check", *extra], cwd=ROOT, capture_output=True, text=True, check=False
        )
    except FileNotFoundError:
        return ["cargo or cargo-deny is not installed (need cargo-deny 0.20.2); see docs/supply-chain.md"]
    sys.stdout.write(proc.stdout)
    sys.stderr.write(proc.stderr)
    return deny_errors(proc.returncode, proc.stdout + proc.stderr)


def version_errors(sub: str, output: str) -> list[str]:
    name, want = TOOLS[sub]
    if want not in output.split():
        return [f"{name} {want} is required (CI pins it); `cargo {sub} --version` printed {output.strip()!r}"]
    return []


def tool_errors(subs: list[str]) -> list[str]:
    errs: list[str] = []
    if sys.version_info < (3, 11):
        errs.append("python3 >= 3.11 is required (tomllib)")
    for sub in subs:
        try:
            proc = subprocess.run(["cargo", sub, "--version"], cwd=ROOT, capture_output=True, text=True, check=False)
        except FileNotFoundError:
            errs.append("cargo is not installed")
            continue
        if proc.returncode != 0:
            errs.append(f"cargo-{sub} is not installed (`cargo {sub} --version` exited {proc.returncode})")
        else:
            errs += version_errors(sub, proc.stdout)
    return errs


def report(kind: str, items: list[str]) -> None:
    for item in items:
        print(f"{kind}: {item}", file=sys.stderr)


def main(argv: list[str] | None = None) -> int:
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("cmd", choices=["check", "audit", "deny", "tools"])
    p.add_argument("--root", type=pathlib.Path, default=ROOT)
    p.add_argument("--now")
    p.add_argument("--report", type=pathlib.Path, help="saved cargo audit --json document (skips running cargo)")
    p.add_argument("extra", nargs="*", help="after --, arguments for cargo audit")
    args = p.parse_args(argv)
    now = parse_now(args.now)

    if args.cmd == "tools":
        errs = tool_errors(["audit", "deny"])
        report("error", errs)
        print("tools: ok" if not errs else "tools: FAIL")
        return 1 if errs else 0

    policy, errors = load_policy(args.root / "deny.toml")
    exp_errors, warnings = check_expiry(policy, now)
    errors += exp_errors + check_drift(args.root)
    if not errors and args.cmd in ("audit", "deny") and not args.report:
        errors += tool_errors([args.cmd])
    report("warning", warnings)
    if args.cmd == "audit" and not errors:
        if args.report:
            doc, rc = json.loads(args.report.read_text()), None
        else:
            doc, rc = run_cargo_audit(args.extra)
        errors += validate_report(doc)
        if not errors and rc is not None:
            errors += status_errors(doc, rc)
        out = args.root / "target" / "advisory-policy"
        out.mkdir(parents=True, exist_ok=True)
        (out / "policy.json").write_text(
            json.dumps(
                [dict(id=e.id, owner=e.owner, review_by=e.review_by.isoformat(), category=e.category) for e in policy],
                indent=2,
            )
        )
        if not errors:
            errors += evaluate(policy, doc)
    if args.cmd == "deny" and not errors:
        errors += run_cargo_deny(args.extra)
    report("error", errors)
    if errors:
        print(f"advisory policy: FAIL ({len(errors)} problem(s))", file=sys.stderr)
        return 1
    print(f"advisory policy: ok ({len(policy)} exceptions, {args.cmd})")
    return 0


if __name__ == "__main__":
    sys.exit(main())
