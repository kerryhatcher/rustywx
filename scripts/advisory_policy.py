#!/usr/bin/env python3
"""Advisory exception policy for rustywx (issue #46).

`deny.toml` `[advisories] ignore` is the single canonical list of accepted
advisories. Every entry must be an inline table whose `reason` carries:

    owner=@handle; review-by=YYYY-MM-DDTHH:MM:SSZ; category=unmaintained; rationale=<why>

All four fields are required, in this order (`rationale` takes the rest and
needs 20 characters or more).

Subcommands (all offline except what `cargo audit` itself does):

  check   validate deny.toml: fields, UTC expiry, horizon, and that no other
          file keeps its own copy of an ignore list (drift).
  tools   verify python3 and the pinned cargo-audit / cargo-deny are installed.
  deny    `check`, then `cargo deny --locked check`, failing if cargo-deny could
          not reach the registry index (its yanked check then only warns and
          would otherwise exit 0), was killed, or printed nothing.
  audit   `check`, then run `cargo audit --json` with NO ignore flags and
          judge every finding against the policy generated from deny.toml.
          The report must prove an unfiltered scan: no severity threshold, no
          target OS or architecture filter, all informational categories
          (unmaintained, unsound, notice) enabled. Fail closed: any
          vulnerability, any warning (any category or severity) not excepted,
          any excepted ID whose advisory category differs from the declared
          one, any exception that no longer matches a finding, and any sign
          that the yanked/advisory index could not be read.

Cargo Audit 0.22.2 hides index failures in JSON mode: `auditor.rs` skips the
"couldn't update/open crates.io index" warning when `output.is_quiet()` (true
for `--json`), sets the index to `None`, and then silently skips the yanked
check, with exit 0 and nothing in the report to show it. So `audit` first runs
a terminal-mode scan with the same config, lock file and flags and requires
its diagnostics to be clean (advisory DB loaded, crates.io index updated when
fetching, no index or yanked-lookup error, exit 0 or 1). Only then does it
run the JSON scan that is judged, with `--no-fetch` so it reuses the database
and index the terminal run just refreshed. The JSON exit status and its yanked
warnings must agree with the terminal run.

Run with `python3 -I scripts/advisory_policy.py <cmd>`. `--root DIR` selects
the checkout: policy files are read from it and cargo runs inside it.
`--now` (ISO UTC) is for tests; `--report FILE` (a saved `cargo audit --json`
document) is for tests and offline replay and is accepted only by `audit`.
Extra arguments after `--` go to `cargo audit`, but only `--no-fetch` and
`--stale` are allowed (for example `-- --no-fetch --stale`); every flag that
could narrow the scan is rejected.
"""

from __future__ import annotations

import argparse
import datetime as dt
import importlib.util
import json
import os
import pathlib
import re
import signal
import subprocess
import sys
import tomllib
from dataclasses import dataclass

ROOT = pathlib.Path(__file__).resolve().parent.parent


def _sibling(name: str):
    """Load scripts/<name>.py by path: `python3 -I` keeps the script dir off sys.path."""
    spec = importlib.util.spec_from_file_location(name, pathlib.Path(__file__).resolve().parent / f"{name}.py")
    mod = importlib.util.module_from_spec(spec)
    sys.modules[name] = mod
    spec.loader.exec_module(mod)
    return mod


ci_pins = _sibling("ci_pins")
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
ALLOWED_AUDIT_ARGS = {"--no-fetch", "--stale"}  # nothing that could narrow the scan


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


def load_policy(deny_path: pathlib.Path) -> tuple[list[Exception_], list[str]]:
    """Return (exceptions, errors) parsed from deny.toml."""
    errors: list[str] = []
    try:
        doc = tomllib.loads(deny_path.read_text(encoding="utf-8"))
    except (OSError, UnicodeDecodeError, tomllib.TOMLDecodeError) as exc:
        return [], [f"cannot read {deny_path.name}: {exc}"]
    adv = doc.get("advisories", {})
    if not isinstance(adv, dict) or not isinstance(adv.get("ignore", []), list):
        return [], ["deny.toml [advisories] must be a table with an ignore list"]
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
        if not isinstance(adv_id, str) or not ID_RE.match(adv_id):
            errors.append(f"ignore id {adv_id!r} is not a RUSTSEC-YYYY-NNNN id")
            continue
        if adv_id in seen:
            errors.append(f"{adv_id}: duplicate ignore entry")
        seen.add(adv_id)
        fields, err = ci_pins.parse_fields(reason, ("owner", "review-by", "category", "rationale"))
        if err:
            errors.append(f"{adv_id}: reason {err}")
            continue
        owner, stamp, category = fields["owner"], fields["review-by"], fields["category"]
        bad = False
        if not OWNER_RE.match(owner):
            errors.append(f"{adv_id}: reason needs owner=@handle")
            bad = True
        if not TS_RE.match(stamp):
            errors.append(f"{adv_id}: reason needs review-by=YYYY-MM-DDTHH:MM:SSZ (UTC)")
            bad = True
        if category not in CATEGORIES:
            errors.append(f"{adv_id}: category must be one of {sorted(CATEGORIES)}, got {category!r}")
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


def pin_errors(root: pathlib.Path) -> list[str]:
    """CI `install-action` pins of cargo-audit/cargo-deny must equal TOOLS (parsed YAML)."""
    try:
        return ci_pins.tool_pin_errors(root, {name: ver for name, ver in TOOLS.values()})
    except ci_pins.PinError as exc:
        return [str(exc)]


def workflow_ignore_errors(path: pathlib.Path) -> list[str]:
    try:
        pending = [ci_pins.load(path)]
    except ci_pins.PinError as exc:
        return [str(exc)]
    seen = set()
    while pending:
        node = pending.pop()
        if id(node) in seen:
            continue
        seen.add(id(node))
        if isinstance(node, dict):
            inputs = node.get("with")
            if isinstance(inputs, dict) and any(isinstance(k, str) and k.lower() == "ignore" for k in inputs):
                return ["defines an action ignore input; deny.toml is the only ignore list"]
            pending.extend(node.values())
        elif isinstance(node, list):
            pending.extend(node)
    return []


def check_drift(root: pathlib.Path) -> list[str]:
    errors = []
    seen: set[pathlib.Path] = set()
    for pattern in DRIFT_GLOBS:
        for path in sorted(root.glob(pattern)):
            if path in seen or not path.is_file():
                continue
            seen.add(path)
            if path.suffix in (".yml", ".yaml"):
                errors.extend(f"{path.relative_to(root)}: {e}" for e in workflow_ignore_errors(path))
            text = path.read_text(encoding="utf-8")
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
    else:
        # An unfiltered scan: nothing ignored, no severity floor, no OS/arch
        # filter, every informational category on (cargo-audit 0.22 defaults).
        for key, want in (("ignore", []), ("severity", None), ("target_os", []), ("target_arch", [])):
            if settings.get(key) != want:
                errs.append(f"report.settings.{key} must be {want!r} (unfiltered scan), got {settings.get(key)!r}")
        info = settings.get("informational_warnings")
        if not isinstance(info, list) or not all(isinstance(item, str) for item in info) \
                or {"unmaintained", "unsound", "notice"} - set(info):
            errs.append(f"report.settings.informational_warnings must include unmaintained, unsound and notice, got {info!r}")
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


def index_errors(tool: str, output: str) -> list[str]:
    """Signs that a tool could not read the advisory or yanked index: silently omitted data."""
    low = output.lower()
    return [f"{tool} could not complete a check ({m!r}); yanked crates were NOT verified"
            for m in DENY_UNVERIFIED if m in low]


def audit_arg_errors(extra: list[str]) -> list[str]:
    return [f"cargo audit argument {a!r} is not allowed (only {sorted(ALLOWED_AUDIT_ARGS)}): it could narrow the scan"
            for a in extra if a not in ALLOWED_AUDIT_ARGS]


def check_audit_config(root: pathlib.Path) -> None:
    config = root / ".cargo" / "audit.toml"
    try:
        settings = tomllib.loads(config.read_text(encoding="utf-8"))
    except (OSError, ValueError) as exc:
        raise SystemExit(f"cannot read the project Cargo Audit config {config}: {exc}") from None
    if settings != {"yanked": {"enabled": True}} or settings["yanked"]["enabled"] is not True:
        raise SystemExit("the project Cargo Audit config must explicitly enable yanked checks without overrides")


def run_cargo_audit(root: pathlib.Path, extra: list[str]) -> tuple[object, int, str]:
    """Run cargo audit in `root`; return (parsed JSON, exit status, stderr). Fail closed on anything else."""
    check_audit_config(root)
    try:
        proc = subprocess.run(
            ["cargo", "audit", "--json", "--file", str(root / "Cargo.lock"), *json_args(extra)],
            cwd=root, capture_output=True, text=True, check=False,
        )
    except FileNotFoundError:
        raise SystemExit("cargo or cargo-audit is not installed (need cargo-audit 0.22.2); see docs/supply-chain.md")
    if not proc.stdout.strip():
        sys.stderr.write(proc.stderr)
        raise SystemExit(f"cargo audit exited {proc.returncode} with an empty report")
    try:
        return json.loads(proc.stdout), proc.returncode, proc.stderr
    except json.JSONDecodeError:
        sys.stderr.write(proc.stderr)
        raise SystemExit(f"cargo audit exited {proc.returncode} with a report that is not JSON")


ANSI_RE = re.compile(r"\x1b\[[0-9;?]*[A-Za-z]")
LOADED_RE = re.compile(r"\bloaded\s+[1-9]\d*\s+security advisories\b")
TERMINAL_YANKED_RE = re.compile(r"^Warning:\s+yanked\s*$", re.M)


def terminal_args(extra: list[str]) -> list[str]:
    """Same flags as the JSON scan, minus `--json`: the diagnostics quiet mode drops."""
    return list(extra)


def json_args(extra: list[str]) -> list[str]:
    """JSON scan flags: reuse the database and index the terminal scan refreshed (no second fetch)."""
    return [*extra, *([] if "--no-fetch" in extra else ["--no-fetch"])]


def terminal_errors(returncode: int, stdout: str, stderr: str, extra: list[str]) -> list[str]:
    """Judge a finished terminal-mode `cargo audit`: the only run that reports index failures."""
    if returncode < 0:
        try:
            name = signal.Signals(-returncode).name
        except ValueError:
            name = str(-returncode)
        return [f"terminal-mode cargo audit was killed by {name}; yanked crates were NOT verified"]
    errs: list[str] = []
    if returncode not in (0, 1):
        errs.append(f"terminal-mode cargo audit exited {returncode} (fetch/IO failure), not a scan verdict")
    text = ANSI_RE.sub("", stdout + "\n" + stderr)
    low = text.lower()
    errs += index_errors("cargo audit (terminal mode)", text)
    if not LOADED_RE.search(low):
        errs.append("terminal-mode cargo audit never reported loading the advisory database")
    if "--no-fetch" not in extra and "updating crates.io index" not in low:
        errs.append("terminal-mode cargo audit never reported updating the crates.io index; "
                    "yanked crates were NOT verified")
    return errs


def run_terminal_audit(root: pathlib.Path, extra: list[str]) -> tuple[int, str, str]:
    """Run cargo audit in terminal mode with the JSON run's config and lock; return (status, stdout, stderr)."""
    check_audit_config(root)
    try:
        proc = subprocess.run(
            ["cargo", "audit", "--file", str(root / "Cargo.lock"), *terminal_args(extra)],
            cwd=root, capture_output=True, text=True, check=False,
            env={**os.environ, "NO_COLOR": "1", "CLICOLOR": "0", "TERM": "dumb"},
        )
    except FileNotFoundError:
        raise SystemExit("cargo or cargo-audit is not installed (need cargo-audit 0.22.2); see docs/supply-chain.md")
    return proc.returncode, proc.stdout, proc.stderr


def cross_check_errors(doc: dict, json_rc: int | None, term_rc: int, term_stdout: str) -> list[str]:
    """The judged JSON scan must agree with the terminal scan that proved index coverage."""
    errs: list[str] = []
    if json_rc is not None and json_rc != term_rc:
        errs.append(f"JSON cargo audit exited {json_rc} but terminal mode exited {term_rc}")
    json_yanked = len(doc.get("warnings", {}).get("yanked", []))
    term_yanked = len(TERMINAL_YANKED_RE.findall(ANSI_RE.sub("", term_stdout)))
    if json_yanked != term_yanked:
        errs.append(f"JSON report lists {json_yanked} yanked crate(s) but terminal mode printed {term_yanked}")
    return errs


DENY_UNVERIFIED = (
    "unable to check for yanked crates",
    "couldn't open crates.io index",
    "couldn't check if the package is yanked",
    "index-failure",
    "failed to load index cache",
    "failed to fetch",
    "failed to update",
    "couldn't update",
)


def deny_errors(returncode: int, output: str) -> list[str]:
    """Judge a finished `cargo deny --locked check`; success needs a clean, complete run."""
    if returncode < 0:
        try:
            name = signal.Signals(-returncode).name
        except ValueError:
            name = str(-returncode)
        return [f"cargo deny was killed by {name}"]
    errs = index_errors("cargo deny", output)
    if returncode != 0:
        errs.append(f"cargo deny exited {returncode}")
    if not output.strip():
        errs.append("cargo deny printed nothing; refusing to treat that as success")
    return errs


def run_cargo_deny(root: pathlib.Path) -> list[str]:
    try:
        proc = subprocess.run(
            ["cargo", "deny", "--locked", "--manifest-path", str(root / "Cargo.toml"),
             "--config", str(root / "deny.toml"), "check"],
            cwd=root, capture_output=True, text=True, check=False,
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


def tool_errors(subs: list[str], root: pathlib.Path = ROOT) -> list[str]:
    errs: list[str] = []
    if sys.version_info < (3, 11):
        errs.append("python3 >= 3.11 is required (tomllib)")
    try:
        ci_pins._yaml()
    except ci_pins.PinError as exc:
        errs.append(str(exc))
    for sub in subs:
        try:
            proc = subprocess.run(["cargo", sub, "--version"], cwd=root, capture_output=True, text=True, check=False)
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
    root = args.root.resolve()

    if args.report and args.cmd != "audit":
        p.error("--report is only meaningful for `audit`")
    if args.extra and args.cmd != "audit":
        p.error(f"`{args.cmd}` takes no extra arguments (they could narrow the check)")

    if args.cmd == "tools":
        errs = tool_errors(["audit", "deny"], root)
        report("error", errs)
        print("tools: ok" if not errs else "tools: FAIL")
        return 1 if errs else 0

    policy, errors = load_policy(root / "deny.toml")
    exp_errors, warnings = check_expiry(policy, now)
    errors += exp_errors + check_drift(root) + pin_errors(root)
    if args.cmd == "audit":
        errors += audit_arg_errors(args.extra)
    if not errors and args.cmd in ("audit", "deny") and not args.report:
        errors += tool_errors([args.cmd], root)
    report("warning", warnings)
    if args.cmd == "audit" and not errors:
        stderr = ""
        doc, rc, term_rc, term_out = None, None, 0, ""
        if args.report:
            try:
                doc, rc = json.loads(args.report.read_text(encoding="utf-8")), None
            except (OSError, ValueError) as exc:
                doc, rc = None, None
                errors.append(f"cannot read --report {args.report}: {exc}")
        else:
            term_rc, term_out, term_err = run_terminal_audit(root, args.extra)
            sys.stderr.write(term_err)
            errors += terminal_errors(term_rc, term_out, term_err, args.extra)
            if not errors:
                doc, rc, stderr = run_cargo_audit(root, args.extra)
        errors += index_errors("cargo audit", stderr)
        errors += validate_report(doc) if doc is not None else []
        if not errors and rc is not None:
            errors += status_errors(doc, rc)
            errors += cross_check_errors(doc, rc, term_rc, term_out)
        out = root / "target" / "advisory-policy"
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
        errors += run_cargo_deny(root)
    report("error", errors)
    if errors:
        print(f"advisory policy: FAIL ({len(errors)} problem(s))", file=sys.stderr)
        return 1
    print(f"advisory policy: ok ({len(policy)} exceptions, {args.cmd})")
    return 0


if __name__ == "__main__":
    sys.exit(main())
