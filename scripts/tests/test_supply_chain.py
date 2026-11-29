"""Tests for scripts/advisory_policy.py, check_target_deps.py and vet_policy.py.

Run: python3 -I -m unittest discover -s scripts/tests   (just supply-chain-test)
"""

import datetime as dt
import importlib.util
import pathlib
import json
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

SCRIPTS = pathlib.Path(__file__).resolve().parent.parent


def load(name):
    spec = importlib.util.spec_from_file_location(name, SCRIPTS / f"{name}.py")
    mod = importlib.util.module_from_spec(spec)
    sys.modules[name] = mod
    spec.loader.exec_module(mod)
    return mod


load("ci_pins")
ap = load("advisory_policy")
td = load("check_target_deps")
vp = load("vet_policy")
NOW = dt.datetime(2026, 11, 29, tzinfo=dt.timezone.utc)
GOOD = "owner=@kerryhatcher; review-by=2027-02-28T00:00:00Z; category=unmaintained; rationale=long enough to pass."


def deny(entries, header='unmaintained = "all"\nunsound = "all"\nyanked = "deny"\n'):
    body = "\n".join(f'{{ id = "{i}", reason = "{r}" }},' for i, r in entries)
    return f"[advisories]\n{header}ignore = [\n{body}\n]\n"


def load_text(text):
    with tempfile.TemporaryDirectory() as d:
        p = pathlib.Path(d) / "deny.toml"
        p.write_text(text)
        return ap.load_policy(p)


def finding(adv_id, kind="unmaintained", name="x"):
    return {"kind": kind, "package": {"name": name, "version": "1.0.0"}, "advisory": {"id": adv_id}}


class PolicyTests(unittest.TestCase):
    def test_valid_entry_parses(self):
        pol, errs = load_text(deny([("RUSTSEC-2026-0001", GOOD)]))
        self.assertEqual(errs, [])
        self.assertEqual(pol[0].owner, "@kerryhatcher")
        self.assertEqual(pol[0].review_by.tzinfo, dt.timezone.utc)

    def test_missing_fields_fail(self):
        for reason in ["just prose that is long enough", GOOD.replace("owner=@kerryhatcher; ", ""),
                       GOOD.replace("; rationale=long enough to pass.", ""),  # no rationale field
                       GOOD.replace("rationale=long enough to pass.", "rationale=short"),
                       GOOD.replace("owner=@kerryhatcher; review-by=2027-02-28T00:00:00Z", "review-by=2027-02-28T00:00:00Z; owner=@kerryhatcher"),
                       GOOD.replace("2027-02-28T00:00:00Z", "2027-02-28"),
                       GOOD.replace("category=unmaintained", "category=vulnerability")]:
            _, errs = load_text(deny([("RUSTSEC-2026-0001", reason)]))
            self.assertTrue(errs, reason)

    def test_non_fail_closed_header_fails(self):
        _, errs = load_text(deny([("RUSTSEC-2026-0001", GOOD)], header=""))
        self.assertEqual(len(errs), 3)

    def test_expiry_boundary_is_utc_instant(self):
        pol, _ = load_text(deny([("RUSTSEC-2026-0001", GOOD)]))
        at = pol[0].review_by
        self.assertTrue(ap.check_expiry(pol, at)[0])
        self.assertTrue(ap.check_expiry(pol, at + dt.timedelta(days=1))[0])
        self.assertFalse(ap.check_expiry(pol, at - dt.timedelta(seconds=1))[0])
        self.assertTrue(ap.check_expiry(pol, at - dt.timedelta(days=1))[1])  # warns inside 14 days
        self.assertFalse(ap.check_expiry(pol, at - dt.timedelta(days=30))[1])

    def test_far_future_review_by_fails(self):
        pol, _ = load_text(deny([("RUSTSEC-2026-0001", GOOD.replace("2027-02-28", "2030-01-01"))]))
        self.assertTrue(ap.check_expiry(pol, NOW)[0])

    def test_drift_detected(self):
        with tempfile.TemporaryDirectory() as d:
            root = pathlib.Path(d)
            (root / "Justfile").write_text("cargo audit --ignore RUSTSEC-2026-0001\n")
            (root / ".cargo").mkdir()
            (root / ".cargo" / "audit.toml").write_text("[advisories]\nignore = []\n")
            self.assertEqual(len(ap.check_drift(root)), 3)  # Justfile: id + flag; audit.toml: key
            (root / "Justfile").write_text("cargo audit\n")
            (root / ".cargo" / "audit.toml").unlink()
            self.assertEqual(ap.check_drift(root), [])

    def test_drift_yaml_variants(self):
        variants = {
            "a.yml": "      - uses: rustsec/audit-check@v2\n        with:\n          ignore: RUSTSEC-2026-0192,RUSTSEC-2026-0370\n",
            "b.yaml": "        with:\n          ignore: [rustsec-2026-0192]\n",
            "c.yml": "      - run: cargo audit --ignore \"x\"\n",
            "d.yml": "        with:\n          \"ignore\":\n            - foo\n",
            "e.yml": "    env:\n      CARGO_AUDIT_IGNORE: foo\n",
            "f.yml": "      - run: |\n          cargo audit \\\n            --ignore foo\n",
            "g.yml": "  - ignore: foo\n",
            "h.yaml": '- uses: example/audit@v1\n  with: { "ignore": "${{ vars.ADVISORY_IDS }}" }\n',
        }
        for name, text in variants.items():
            with tempfile.TemporaryDirectory() as d:
                root = pathlib.Path(d)
                (root / ".github" / "workflows").mkdir(parents=True)
                (root / ".github" / "workflows" / name).write_text(text)
                self.assertTrue(ap.check_drift(root), name)
        with tempfile.TemporaryDirectory() as d:
            root = pathlib.Path(d)
            (root / ".github" / "workflows").mkdir(parents=True)
            (root / ".github" / "workflows" / "ok.yml").write_text(
                "      - run: cargo audit --json\n      - run: echo ignore-nothing\n      - run: cargo deny --locked check\n")
            self.assertEqual(ap.check_drift(root), [])

    def test_evaluate_clean_and_fail_closed(self):
        pol, _ = load_text(deny([("RUSTSEC-2026-0001", GOOD)]))
        ok = {"vulnerabilities": {"list": []}, "warnings": {"unmaintained": [finding("RUSTSEC-2026-0001")]}}
        self.assertEqual(ap.evaluate(pol, ok), [])
        unlisted = {"vulnerabilities": {"list": []},
                    "warnings": {"unmaintained": [finding("RUSTSEC-2026-0001"), finding("RUSTSEC-2026-0002")]}}
        self.assertEqual(len(ap.evaluate(pol, unlisted)), 1)
        category_changed = {"vulnerabilities": {"list": []},
                            "warnings": {"unsound": [finding("RUSTSEC-2026-0001", kind="unsound")]}}
        self.assertTrue(any("now 'unsound'" in e for e in ap.evaluate(pol, category_changed)))
        became_vuln = {"vulnerabilities": {"list": [{"advisory": {"id": "RUSTSEC-2026-0001"},
                                                     "package": {"name": "x", "version": "1"}}]},
                       "warnings": {}}
        self.assertTrue(any("now a vulnerability" in e for e in ap.evaluate(pol, became_vuln)))
        stale = {"vulnerabilities": {"list": []}, "warnings": {}}
        self.assertTrue(any("matches no finding" in e for e in ap.evaluate(pol, stale)))
        yanked = {"vulnerabilities": {"list": []},
                  "warnings": {"unmaintained": [finding("RUSTSEC-2026-0001")],
                               "yanked": [{"kind": "yanked", "package": {"name": "y", "version": "1"}, "advisory": None}]}}
        self.assertEqual(len(ap.evaluate(pol, yanked)), 1)

    def test_repository_policy_is_valid_today(self):
        pol, errs = ap.load_policy(ap.ROOT / "deny.toml")
        self.assertEqual(errs, [])
        self.assertEqual(ap.check_expiry(pol, NOW)[0], [])
        self.assertEqual(ap.check_drift(ap.ROOT), [])


def good_report(**over):
    doc = {
        "database": {"advisory-count": 10, "last-commit": None, "last-updated": None},
        "lockfile": {"dependency-count": 5},
        "settings": {"ignore": [], "severity": None, "target_os": [], "target_arch": [],
                     "informational_warnings": ["unmaintained", "unsound", "notice"]},
        "vulnerabilities": {"found": False, "count": 0, "list": []},
        "warnings": {"unmaintained": [finding("RUSTSEC-2026-0001")]},
    }
    doc.update(over)
    return doc


class ReportTests(unittest.TestCase):
    def test_good_report_is_valid(self):
        self.assertEqual(ap.validate_report(good_report()), [])
        self.assertEqual(ap.validate_report(good_report(warnings={})), [])

    def test_schema_violations_fail_closed(self):
        bad = [
            [], None, {},
            good_report(database={"advisory-count": 0}),
            good_report(database=None),
            good_report(lockfile={"dependency-count": 0}),
            good_report(lockfile={"dependency-count": True}),
            good_report(settings={"ignore": ["RUSTSEC-2026-0001"]}),
            good_report(settings=dict(good_report()["settings"], severity="high")),
            good_report(settings=dict(good_report()["settings"], target_os=["linux"])),
            good_report(settings=dict(good_report()["settings"], target_arch=["x86_64"])),
            good_report(settings=dict(good_report()["settings"], informational_warnings=["unmaintained"])),
            good_report(settings=dict(good_report()["settings"], informational_warnings=None)),
            good_report(settings=None),
            good_report(vulnerabilities={"found": True, "count": 0, "list": []}),
            good_report(vulnerabilities={"found": False, "count": 1, "list": []}),
            good_report(vulnerabilities={"found": False}),
            good_report(vulnerabilities={"found": True, "count": 1, "list": [{"package": {"name": "x", "version": "1"}}]}),
            good_report(warnings=[]),
            good_report(warnings={"mystery": []}),
            good_report(warnings={"unmaintained": {}}),
            good_report(warnings={"unmaintained": [finding("not-an-id")]}),
            good_report(warnings={"unmaintained": [dict(finding("RUSTSEC-2026-0001"), kind="unsound")]}),
            good_report(warnings={"unmaintained": [{"kind": "unmaintained", "advisory": None,
                                                    "package": {"name": "x", "version": "1"}}]}),
        ]
        for doc in bad:
            self.assertTrue(ap.validate_report(doc), doc)
        missing = good_report()
        del missing["warnings"]
        self.assertTrue(ap.validate_report(missing))

    def test_yanked_without_advisory_is_valid_shape(self):
        y = {"kind": "yanked", "advisory": None, "package": {"name": "y", "version": "1"}}
        self.assertEqual(ap.validate_report(good_report(warnings={"yanked": [y]})), [])

    def test_status_matches_report(self):
        clean = good_report()
        vuln = good_report(vulnerabilities={"found": True, "count": 1, "list": [
            {"advisory": {"id": "RUSTSEC-2026-0009"}, "package": {"name": "x", "version": "1"}}]})
        self.assertEqual(ap.status_errors(clean, 0), [])
        self.assertEqual(ap.status_errors(vuln, 1), [])
        self.assertTrue(ap.status_errors(clean, 1))   # failure with a clean-looking report
        self.assertTrue(ap.status_errors(vuln, 0))    # success with a vulnerability report
        self.assertTrue(ap.status_errors(clean, 2))   # IO/fetch failure
        self.assertTrue(ap.status_errors(clean, 101))

    def test_sigterm_is_not_a_verdict(self):
        errs = ap.status_errors(good_report(), -15)
        self.assertEqual(len(errs), 1)
        self.assertIn("SIGTERM", errs[0])
        self.assertIn("SIGKILL", ap.status_errors(good_report(), -9)[0])


def completed(stdout="", rc=0, stderr=""):
    return subprocess.CompletedProcess(["cargo"], rc, stdout=stdout, stderr=stderr)


class RunAuditTests(unittest.TestCase):
    def run_with(self, result):
        with mock.patch.object(ap.subprocess, "run", side_effect=result if isinstance(result, Exception) else None,
                               return_value=None if isinstance(result, Exception) else result):
            return ap.run_cargo_audit(ap.ROOT, [])

    def test_valid_payload_and_status_returned(self):
        doc, rc, err = self.run_with(completed(json.dumps(good_report()), 0, "note"))
        self.assertEqual((ap.validate_report(doc), rc, err), ([], 0, "note"))

    def test_empty_missing_and_garbage_payloads_exit(self):
        for result in (completed("", 0), completed("  \n", 1), completed("", -15),
                       completed("Fetching advisory database", 0), completed("{", 0), FileNotFoundError()):
            with self.assertRaises(SystemExit, msg=repr(result)):
                self.run_with(result)

    def test_sigterm_with_valid_payload_still_fails(self):
        doc, rc, _ = self.run_with(completed(json.dumps(good_report()), -15))
        self.assertTrue(ap.status_errors(doc, rc))

    def test_non_object_payloads_fail_validation(self):
        for text in ("[]", "null", "42", '"x"'):
            doc, _, _ = self.run_with(completed(text, 0))
            self.assertTrue(ap.validate_report(doc), text)


class DenyTests(unittest.TestCase):
    OK = "advisories ok, bans ok, licenses ok, sources ok\n"

    def test_clean_run_passes(self):
        self.assertEqual(ap.deny_errors(0, self.OK), [])

    def test_failed_yanked_lookup_is_not_success(self):
        out = "warning[index-failure]: unable to check for yanked crates\n" + self.OK
        errs = ap.deny_errors(0, out)
        self.assertTrue(errs)
        self.assertTrue(any("NOT verified" in e for e in errs))

    def test_failure_signal_and_empty_output(self):
        self.assertTrue(ap.deny_errors(1, self.OK))
        self.assertIn("SIGTERM", ap.deny_errors(-15, "")[0])
        self.assertTrue(ap.deny_errors(0, ""))
        self.assertTrue(ap.deny_errors(0, "error: failed to load index cache"))

    def test_missing_tool_fails(self):
        with mock.patch.object(ap.subprocess, "run", side_effect=FileNotFoundError()):
            self.assertTrue(ap.run_cargo_deny(ap.ROOT))
            self.assertTrue(ap.tool_errors(["audit"]))


class AuditInvocationTests(unittest.TestCase):
    def test_only_non_narrowing_args_allowed(self):
        self.assertEqual(ap.audit_arg_errors(["--no-fetch", "--stale"]), [])
        for bad in ("--ignore", "--severity-threshold", "--target-os", "--target-arch", "-D", "--deny", "--db", "--file"):
            self.assertTrue(ap.audit_arg_errors([bad]), bad)

    def test_index_failure_in_audit_stderr_fails(self):
        self.assertEqual(ap.index_errors("cargo audit", "Fetching advisory database\n"), [])
        for diagnostic in (
            "Unable to check for yanked crates",
            "Couldn't open crates.io index",
            "Couldn't check if the package is yanked",
        ):
            with self.subTest(diagnostic):
                self.assertTrue(ap.index_errors("cargo audit", f"warning: {diagnostic}: boom"))

    def test_disabled_yanked_config_rejected_before_audit(self):
        with tempfile.TemporaryDirectory() as d, mock.patch.object(ap.subprocess, "run") as run:
            root = pathlib.Path(d)
            (root / ".cargo").mkdir()
            (root / ".cargo" / "audit.toml").write_text("[yanked]\nenabled = false\n", encoding="utf-8")
            with self.assertRaisesRegex(SystemExit, "enable yanked checks"):
                ap.run_cargo_audit(root, [])
            run.assert_not_called()

    def test_vet_filter_rejected_before_launch(self):
        with mock.patch.object(vp.subprocess, "run") as run:
            errors = vp.run_vet(vp.ROOT, ["--filter-graph=exclude(eq(name(accesskit_windows)))"])
            self.assertTrue(errors)
            run.assert_not_called()

    def test_run_uses_selected_root(self):
        with tempfile.TemporaryDirectory() as d, mock.patch.object(
                ap.subprocess, "run", return_value=completed(json.dumps(good_report()), 0)) as run:
            root = pathlib.Path(d)
            (root / ".cargo").mkdir()
            (root / ".cargo" / "audit.toml").write_text("[yanked]\nenabled = true\n", encoding="utf-8")
            ap.run_cargo_audit(root, ["--no-fetch"])
            self.assertEqual(run.call_args.kwargs["cwd"], root)
            self.assertIn(str(root / "Cargo.lock"), run.call_args.args[0])
        with tempfile.TemporaryDirectory() as d, mock.patch.object(
                ap.subprocess, "run", return_value=completed(DenyTests.OK, 0)) as run:
            root = pathlib.Path(d)
            ap.run_cargo_deny(root)
            self.assertEqual(run.call_args.kwargs["cwd"], root)
            argv = run.call_args.args[0]
            self.assertIn(str(root / "Cargo.toml"), argv)
            self.assertIn(str(root / "deny.toml"), argv)

    def test_report_only_for_audit_and_no_stray_args(self):
        for cmd in ("check", "deny", "tools"):
            with self.assertRaises(SystemExit) as cm, mock.patch.object(sys, "stderr"):
                ap.main([cmd, "--report", "x.json"])
            self.assertEqual(cm.exception.code, 2, cmd)
        with self.assertRaises(SystemExit) as cm, mock.patch.object(sys, "stderr"):
            ap.main(["deny", "--", "licenses"])
        self.assertEqual(cm.exception.code, 2)

    def test_main_audit_rejects_narrowing_args_before_running(self):
        with mock.patch.object(ap.subprocess, "run") as run, mock.patch.object(sys, "stderr"):
            self.assertEqual(ap.main(["audit", "--", "--ignore", "RUSTSEC-2026-0001"]), 1)
        run.assert_not_called()

    def test_unreadable_report_is_a_controlled_error(self):
        with mock.patch.object(sys, "stderr"):
            self.assertEqual(ap.main(["audit", "--report", "/nonexistent/report.json"]), 1)


TERM_OK = ("    Fetching advisory database from `https://github.com/RustSec/advisory-db.git`\n"
           "      Loaded 1571 security advisories (from /x/advisory-db)\n"
           "    Updating crates.io index\n"
           "    Scanning Cargo.lock for vulnerabilities (394 crate dependencies)\n")
TERM_NOFETCH = "      Loaded 1571 security advisories (from /x/advisory-db)\n    Scanning Cargo.lock for vulnerabilities\n"
YANKED = {"kind": "yanked", "advisory": None, "package": {"name": "y", "version": "1"}}


class TerminalFirstAuditTests(unittest.TestCase):
    """Cargo Audit 0.22.2 --json is quiet: index failures vanish. Terminal mode must prove coverage first."""

    def test_clean_terminal_runs_pass(self):
        self.assertEqual(ap.terminal_errors(0, "", TERM_OK, []), [])
        self.assertEqual(ap.terminal_errors(1, "", TERM_OK, []), [])
        self.assertEqual(ap.terminal_errors(0, "", TERM_NOFETCH, ["--no-fetch", "--stale"]), [])
        self.assertEqual(ap.terminal_errors(0, "", "\x1b[32;1m    Updating\x1b[0m crates.io index\n"
                                            "\x1b[32;1m      Loaded\x1b[0m 3 security advisories\n", []), [])

    def test_missing_index_diagnostics_fail(self):
        for bad in ("warning: couldn't update crates.io index: network down\n",
                    "warning: couldn't open crates.io index: no cache\n",
                    "error: couldn't check if the package is yanked: boom\n"):
            with self.subTest(bad):
                self.assertTrue(ap.terminal_errors(0, "", TERM_OK + bad, []))
                self.assertTrue(ap.terminal_errors(0, "", TERM_NOFETCH + bad, ["--no-fetch"]))

    def test_missing_positive_evidence_fails(self):
        self.assertTrue(ap.terminal_errors(0, "", TERM_NOFETCH, []))  # fetching, but no "Updating crates.io index"
        self.assertTrue(ap.terminal_errors(0, "", "    Updating crates.io index\n", []))  # no DB load line
        self.assertTrue(ap.terminal_errors(0, "", "Loaded 0 security advisories\nUpdating crates.io index\n", []))
        self.assertTrue(ap.terminal_errors(0, "", "", ["--no-fetch"]))

    def test_bad_status_fails(self):
        self.assertTrue(ap.terminal_errors(2, "", TERM_OK, []))
        self.assertIn("SIGKILL", ap.terminal_errors(-9, "", TERM_OK, [])[0])

    def test_json_scan_reuses_database_without_second_fetch(self):
        self.assertEqual(ap.json_args([]), ["--no-fetch"])
        self.assertEqual(ap.json_args(["--no-fetch", "--stale"]), ["--no-fetch", "--stale"])
        self.assertEqual(ap.json_args(["--stale"]), ["--stale", "--no-fetch"])
        self.assertEqual(ap.terminal_args(["--stale"]), ["--stale"])

    def test_cross_check(self):
        with_yanked = good_report(warnings={"yanked": [YANKED]})
        term = "Crate:     y\nVersion:   1\nWarning:   yanked\n"
        self.assertEqual(ap.cross_check_errors(good_report(), 0, 0, ""), [])
        self.assertEqual(ap.cross_check_errors(with_yanked, 0, 0, term), [])
        self.assertTrue(ap.cross_check_errors(good_report(), 0, 1, ""))  # exit status disagrees
        self.assertTrue(ap.cross_check_errors(good_report(), 0, 0, term))  # terminal saw a yanked crate JSON lacks
        self.assertTrue(ap.cross_check_errors(with_yanked, 0, 0, ""))  # JSON has one terminal never printed

    def audit_main(self, term, js, extra=()):
        calls = []

        def fake(argv, **kw):
            calls.append(argv)
            return js if "--json" in argv else term

        with tempfile.TemporaryDirectory() as d:
            root = pathlib.Path(d)
            (root / "deny.toml").write_text((ap.ROOT / "deny.toml").read_text())
            (root / ".cargo").mkdir()
            (root / ".cargo" / "audit.toml").write_text("[yanked]\nenabled = true\n")
            (root / "Cargo.lock").write_text("")
            with mock.patch.object(ap.subprocess, "run", side_effect=fake), \
                    mock.patch.object(ap, "tool_errors", return_value=[]), \
                    mock.patch.object(ap, "pin_errors", return_value=[]), \
                    mock.patch.object(ap, "check_drift", return_value=[]), \
                    mock.patch.object(ap, "evaluate", return_value=[]), \
                    mock.patch.object(sys, "stderr") as err, mock.patch.object(sys, "stdout"):
                rc = ap.main(["audit", "--root", str(root), "--now", "2026-11-29T00:00:00Z", *extra])
            return rc, calls, "".join(c.args[0] for c in err.write.call_args_list)

    def test_good_path_runs_terminal_then_json_with_no_fetch(self):
        rc, calls, _ = self.audit_main(completed("", 0, TERM_OK), completed(json.dumps(good_report()), 0))
        self.assertEqual(rc, 0)
        self.assertEqual(len(calls), 2)
        self.assertNotIn("--json", calls[0])
        self.assertIn("--json", calls[1])
        self.assertNotIn("--no-fetch", calls[0])
        self.assertIn("--no-fetch", calls[1])
        self.assertEqual(calls[0][calls[0].index("--file") + 1], calls[1][calls[1].index("--file") + 1])

    def test_offline_flags_are_passed_to_both_runs(self):
        rc, calls, _ = self.audit_main(completed("", 0, TERM_NOFETCH), completed(json.dumps(good_report()), 0),
                                       ["--", "--no-fetch", "--stale"])
        self.assertEqual(rc, 0)
        for argv in calls:
            self.assertIn("--stale", argv)
            self.assertEqual(argv.count("--no-fetch"), 1)

    def test_zero_status_json_with_empty_stderr_but_terminal_index_failure_fails(self):
        term = completed("", 0, TERM_OK + "warning: couldn't open crates.io index: cache corrupt\n")
        rc, calls, err = self.audit_main(term, completed(json.dumps(good_report()), 0, ""))
        self.assertEqual(rc, 1)
        self.assertIn("NOT verified", err)
        self.assertEqual(len(calls), 1)  # fails before trusting (or even running) the quiet JSON scan

    def test_terminal_failure_modes_fail_main(self):
        good_json = completed(json.dumps(good_report()), 0)
        for term in (completed("", 2, TERM_OK), completed("", -15, TERM_OK), completed("", 0, ""),
                     completed("", 0, TERM_OK + "error: couldn't check if the package is yanked: x\n")):
            with self.subTest(rc=term.returncode, err=term.stderr[-40:]):
                self.assertEqual(self.audit_main(term, good_json)[0], 1)

    def test_json_must_agree_with_terminal(self):
        term = completed("", 0, TERM_OK)
        self.assertEqual(self.audit_main(term, completed(json.dumps(good_report()), 1))[0], 1)
        js = completed(json.dumps(good_report(warnings={"yanked": [YANKED]})), 0)
        self.assertEqual(self.audit_main(term, js)[0], 1)

    def test_yanked_config_checked_before_terminal_run(self):
        with tempfile.TemporaryDirectory() as d, mock.patch.object(ap.subprocess, "run") as run:
            root = pathlib.Path(d)
            (root / ".cargo").mkdir()
            (root / ".cargo" / "audit.toml").write_text("[yanked]\nenabled = false\n")
            with self.assertRaises(SystemExit):
                ap.run_terminal_audit(root, [])
            run.assert_not_called()


class ToolVersionTests(unittest.TestCase):
    def test_pins(self):
        self.assertEqual(ap.version_errors("audit", "cargo-audit-audit 0.22.2\n"), [])
        self.assertEqual(ap.version_errors("deny", "cargo-deny 0.20.2\n"), [])
        self.assertTrue(ap.version_errors("audit", "cargo-audit-audit 0.22.3\n"))
        self.assertTrue(ap.version_errors("deny", "cargo-deny 0.20.20\n"))


class TargetTests(unittest.TestCase):
    def _release(self, text):
        d = tempfile.TemporaryDirectory()
        self.addCleanup(d.cleanup)
        root = pathlib.Path(d.name)
        (root / ".github" / "workflows").mkdir(parents=True)
        if text is not None:
            (root / ".github" / "workflows" / "release-please.yml").write_text(text)
        return root

    WORKFLOW = """name: x
jobs:
  recovery:
    strategy:
      matrix:
        include:
          - target: i686-unknown-linux-gnu
  build:
    name: build (${{ matrix.target }})
    strategy:
      fail-fast: false
      matrix:
        include:
          - runner: a
            target: x86_64-unknown-linux-gnu
          # - target: riscv64gc-unknown-linux-gnu
          - runner: b
            target: aarch64-apple-darwin  # trailing comment
    steps:
      - run: echo
        env:
          target: powerpc64-unknown-linux-gnu
  publish:
    steps:
      - target: s390x-unknown-linux-gnu
"""

    def test_release_triples_only_from_build_matrix_include(self):
        root = self._release(self.WORKFLOW)
        self.assertEqual(td.release_triples(root), {"x86_64-unknown-linux-gnu", "aarch64-apple-darwin"})

    def test_release_triples_absent_is_unverified_not_equal(self):
        self.assertIsNone(td.release_triples(self._release(None)))

    def test_release_triples_present_but_matrix_missing_fails(self):
        for text in ("jobs:\n  build:\n    steps: []\n", "name: x\n",
                     "jobs:\n  build:\n    strategy:\n      matrix:\n        os: [a]\n"):
            with self.assertRaises(SystemExit):
                td.release_triples(self._release(text))

    def test_actual_release_workflow_matches_deny(self):
        got = td.release_triples(td.ROOT)
        if got is not None:
            self.assertEqual(got, set(td.deny_triples(td.ROOT)))

    def test_sentinels(self):
        self.assertEqual(td.problems("aarch64-apple-darwin", {"objc2-core-location", "accesskit_macos"}), [])
        self.assertTrue(td.problems("aarch64-apple-darwin", {"accesskit_macos"}))
        self.assertTrue(td.problems("x86_64-unknown-linux-gnu", {"accesskit_unix", "accesskit_windows"}))
        self.assertTrue(td.problems("x86_64-pc-windows-msvc", {"accesskit_windows"}))  # windows-sys missing


VET_NOTES = "owner=@kerryhatcher; review-by=2027-05-31T00:00:00Z; rationale=baseline review debt, not audited."


def vet_store(exempt=None, ceiling=None, extra="", notes=VET_NOTES, lock=None, audits="[audits]\n", criteria='"safe-to-deploy"'):
    """Write a throwaway supply-chain store; default has every sentinel crate in Cargo.lock and exempted."""
    every = sorted(set().union(*vp.sentinels().values()))
    names = exempt if exempt is not None else every
    cfg = '[cargo-vet]\nversion = "0.10"\n' + extra
    for n in names:
        cfg += f'\n[[exemptions.{n}]]\nversion = "1.0.0"\ncriteria = {criteria}\nnotes = "{notes}"\n'
    d = tempfile.TemporaryDirectory()
    root = pathlib.Path(d.name)
    (root / "supply-chain").mkdir()
    (root / "supply-chain" / "config.toml").write_text(cfg)
    (root / "supply-chain" / "audits.toml").write_text(audits)
    (root / "Cargo.lock").write_text("".join(
        f'[[package]]\nname = "{n}"\nversion = "1.0.0"\n\n' for n in (lock if lock is not None else every)))
    cap = len(names) if ceiling is None else ceiling
    (root / "supply-chain" / "policy.toml").write_text(f"max-exemptions = {cap}\n")
    return d, root


class VetPolicyTests(unittest.TestCase):
    def run_check(self, now=NOW, **kw):
        d, root = vet_store(**kw)
        with d:
            return vp.check(root, now)

    def test_good_store_passes(self):
        errs, warns, count = self.run_check()
        self.assertEqual((errs, warns), ([], []))
        self.assertEqual(count, len(set().union(*vp.sentinels().values())))

    def test_expired_review_by_fails_at_the_instant(self):
        at = dt.datetime(2027, 5, 31, tzinfo=dt.timezone.utc)
        self.assertTrue(any("past review-by" in e for e in self.run_check(now=at)[0]))
        self.assertEqual(self.run_check(now=at - dt.timedelta(seconds=1))[0], [])

    def test_review_by_beyond_horizon_fails(self):
        early = dt.datetime(2026, 10, 1, tzinfo=dt.timezone.utc)
        self.assertTrue(any("days ahead" in e for e in self.run_check(now=early)[0]))

    def test_warns_inside_window(self):
        soon = dt.datetime(2027, 5, 15, tzinfo=dt.timezone.utc)
        errs, warns, _ = self.run_check(now=soon)
        self.assertEqual(errs, [])
        self.assertEqual(len(warns), 1)

    def test_missing_or_bad_notes_fail(self):
        for notes in ("", "owner=@kerryhatcher; rationale=a rationale that is long enough",
                      "review-by=2027-05-31T00:00:00Z; rationale=no owner but a long rationale",
                      "owner=kerry; review-by=2027-05-31T00:00:00Z; rationale=handle lacks the at sign",
                      "owner=@kerryhatcher; review-by=2027-05-31; rationale=date lacks UTC time of day",
                      "owner=@kerryhatcher; review-by=2027-05-31T00:00:00Z; rationale=short"):
            with self.subTest(notes=notes):
                self.assertTrue(self.run_check(notes=notes)[0])

    def test_rationale_field_is_required_in_order(self):
        for notes in (
            "owner=@kerryhatcher; review-by=2027-05-31T00:00:00Z",
            "owner=@kerryhatcher; review-by=2027-05-31T00:00:00Z; baseline review debt, not audited.",  # unlabeled
            "review-by=2027-05-31T00:00:00Z; owner=@kerryhatcher; rationale=baseline review debt, not audited.",
            "owner=@kerryhatcher; review-by=2027-05-31T00:00:00Z; rationale=   ",
            "owner=@kerryhatcher; owner=@kerryhatcher; review-by=2027-05-31T00:00:00Z",
            "owner=@kerryhatcher; review-by=2027-05-31T00:00:00Z; category=unmaintained",
        ):
            with self.subTest(notes=notes):
                self.assertTrue(any("notes" in e for e in self.run_check(notes=notes)[0]))
        ok = "owner=@kerryhatcher; review-by=2027-05-31T00:00:00Z; rationale=review debt; kept, not audited."
        self.assertEqual(self.run_check(notes=ok)[0], [])  # the rationale may contain ';'

    def test_growth_past_ceiling_fails(self):
        self.assertTrue(any("max-exemptions" in e for e in self.run_check(ceiling=1)[0]))

    def test_imports_and_trust_are_rejected(self):
        for extra in ('\n[imports.mozilla]\nurl = "https://example.invalid/audits.toml"\n',
                      '\n[[trusted.serde]]\ncriteria = "safe-to-deploy"\nuser-id = 1\nstart = "2026-01-01"\nend = "2026-12-01"\n'):
            with self.subTest(extra=extra):
                self.assertTrue(any("not allowed" in e for e in self.run_check(extra=extra)[0]))

    def test_audits_toml_trust_is_rejected(self):
        for audits in ('[audits]\n\n[[trusted.serde]]\ncriteria = "safe-to-deploy"\nuser-id = 3618\nstart = "2026-01-01"\nend = "2026-12-01"\n',
                       '[[wildcard-audits.serde]]\ncriteria = "safe-to-deploy"\nuser-id = 3618\nstart = "2026-01-01"\nend = "2026-12-01"\n'):
            with self.subTest(audits=audits):
                self.assertTrue(any("audits.toml" in e and "not allowed" in e for e in self.run_check(audits=audits)[0]))
        self.assertTrue(any("audits.toml" in e for e in self.run_check(audits="[audits\n")[0]))

    def test_missing_target_sentinel_fails_on_the_lockfile(self):
        every = sorted(set().union(*vp.sentinels().values()))
        names = [n for n in every if n != "objc2-core-location"]
        self.assertTrue(any("objc2-core-location" in e for e in self.run_check(lock=names)[0]))

    def test_sentinels_do_not_depend_on_exemptions(self):
        # An audited crate has no exemption; that must not read as a missing target.
        names = sorted(set().union(*vp.sentinels().values()) - {"objc2-core-location"})
        self.assertEqual(self.run_check(exempt=names, ceiling=len(names))[0], [])

    def test_list_criteria_are_normalized_with_controlled_errors(self):
        self.assertEqual(vp.normalize_criteria("safe-to-run"), (["safe-to-run"], None))
        self.assertEqual(vp.normalize_criteria(["safe-to-run", "safe-to-deploy"])[1], None)
        for bad in (None, 3, [], [1], ["safe-to-run", 2], ["nope"], {"a": 1}, ["safe-to-run", ["x"]]):
            self.assertTrue(vp.normalize_criteria(bad)[1], bad)
        self.assertEqual(self.run_check(criteria='["safe-to-deploy", "safe-to-run"]')[0], [])
        self.assertTrue(any("criteria" in e for e in self.run_check(criteria='[["safe-to-deploy"]]')[0]))
        self.assertTrue(any("criteria" in e for e in self.run_check(criteria='{ a = 1 }')[0]))

    def test_malformed_exemption_shapes_are_controlled_errors(self):
        for extra in ('\n[exemptions.serde]\nversion = "1"\n',  # table, not array of tables
                      '\n[[exemptions.serde]]\nversion = 1\ncriteria = "safe-to-run"\nnotes = "x"\n',
                      '\n[[exemptions.serde]]\ncriteria = "safe-to-run"\nnotes = 5\n'):
            with self.subTest(extra=extra):
                self.assertTrue(self.run_check(extra=extra)[0])

    def test_selected_root_is_used_by_run(self):
        d, root = vet_store()
        with d, mock.patch.object(vp.subprocess, "run", return_value=mock.Mock(
                returncode=0, stdout="Vetting Succeeded\n", stderr="")) as run:
            self.assertEqual(vp.run_vet(root, []), [])
            self.assertEqual(run.call_args.kwargs["cwd"], root)
            self.assertIn(str(root / "Cargo.toml"), run.call_args.args[0])

    def test_extra_args_only_for_run(self):
        with self.assertRaises(SystemExit) as cm, mock.patch.object(sys, "stderr"):
            vp.main(["check", "--", "--frozen"])
        self.assertEqual(cm.exception.code, 2)

    def test_bad_criteria_and_duplicates_fail(self):
        d, root = vet_store()
        with d:
            cfg = root / "supply-chain" / "config.toml"
            cfg.write_text(cfg.read_text() + f'\n[[exemptions.accesskit_unix]]\nversion = "1.0.0"\ncriteria = "safe-to-everything"\nnotes = "{VET_NOTES}"\n')
            errs = vp.check(root, NOW)[0]
        self.assertTrue(any("duplicate" in e for e in errs))
        self.assertTrue(any("criteria" in e for e in errs))

    def test_unreadable_store_fails(self):
        with tempfile.TemporaryDirectory() as d:
            self.assertTrue(vp.check(pathlib.Path(d), NOW)[0])

    def test_committed_store_passes_today_and_expires(self):
        errs, _, count = vp.check(vp.ROOT, NOW)
        self.assertEqual(errs, [])
        self.assertGreater(count, 0)
        self.assertTrue(vp.check(vp.ROOT, dt.datetime(2027, 6, 1, tzinfo=dt.timezone.utc))[0])

    def test_run_vet_fails_closed(self):
        def fake(rc, out=""):
            return mock.Mock(returncode=rc, stdout=out, stderr="")
        for proc, ok in ((fake(0, "Vetting Succeeded (1 exempted)\n"), True), (fake(255, "Vetting Failed!\n"), False),
                         (fake(0, ""), False), (fake(0, "all fine\n"), False), (fake(-15, ""), False)):
            with self.subTest(rc=proc.returncode, out=proc.stdout), mock.patch.object(vp.subprocess, "run", return_value=proc):
                self.assertEqual(vp.run_vet(vp.ROOT, []) == [], ok)


cp = sys.modules["ci_pins"]


def make_repo(files):
    d = tempfile.TemporaryDirectory()
    root = pathlib.Path(d.name)
    for rel, text in files.items():
        (root / rel).parent.mkdir(parents=True, exist_ok=True)
        (root / rel).write_text(text)
    return d, root


INSTALL = """name: x
runs:
  using: composite
  steps:
    - shell: bash
      env:
        VET_VERSION: "0.10.4"
        VET_SHA256: e367f8ac156208711511274abab0c309e19ed0f11ef2bbe8a7b0294f824cb032
      run: |
        set -euo pipefail
        curl --proto '=https' --tlsv1.2 -fsSL -o a.tar.xz "https://example.invalid/v${VET_VERSION}"
        echo "${VET_SHA256}  a.tar.xz" | sha256sum --check --strict -
        tar -xJf a.tar.xz
"""


class CiPinTests(unittest.TestCase):
    def test_pyyaml_pin_matches_requirements_and_runtime(self):
        reqs = (SCRIPTS / "requirements.txt").read_text()
        self.assertIn(f"PyYAML=={cp.PYYAML_VERSION} ", reqs)
        self.assertIn("--hash=sha256:", reqs)
        self.assertEqual(cp._yaml().__version__, cp.PYYAML_VERSION)

    def test_wrong_or_missing_pyyaml_is_a_controlled_error(self):
        with mock.patch.dict(sys.modules, {"yaml": None}), self.assertRaises(cp.PinError):
            cp._yaml()
        with mock.patch.dict(sys.modules, {"yaml": mock.Mock(__version__="0.0.1")}), self.assertRaises(cp.PinError):
            cp._yaml()

    def test_matrix_parsing_is_structural(self):
        flow = "jobs:\n  build:\n    strategy: {matrix: {include: [{target: x86_64-unknown-linux-gnu}, {runner: r, target: \"aarch64-apple-darwin\"}]}}\n"
        d, root = make_repo({".github/workflows/release-please.yml": flow})
        with d:
            self.assertEqual(cp.release_triples(root), {"x86_64-unknown-linux-gnu", "aarch64-apple-darwin"})
        for bad in ("jobs:\n  build:\n    strategy:\n      matrix:\n        include: [{target: 5}]\n",
                    "jobs:\n  build:\n    strategy:\n      matrix:\n        include: []\n",
                    "jobs: [1]\n", "- a\n", "a: [unclosed\n",
                    "jobs:\n  build:\n    strategy:\n      matrix:\n        include: [3]\n"):
            d, root = make_repo({".github/workflows/release-please.yml": bad})
            with d, self.assertRaises(cp.PinError, msg=bad):
                cp.release_triples(root)

    def test_install_action_tool_pins_are_checked(self):
        wf = ("jobs:\n  a:\n    steps:\n"
              "      - uses: taiki-e/install-action@abc  # v2\n        with:\n          tool: cargo-audit@0.22.2,cargo-deny@0.20.3,typos-cli\n")
        d, root = make_repo({".github/workflows/ci.yml": wf})
        with d:
            errs = cp.tool_pin_errors(root, {"cargo-audit": "0.22.2", "cargo-deny": "0.20.2"})
        self.assertEqual(len(errs), 1)
        self.assertIn("cargo-deny@0.20.3", errs[0])
        d, root = make_repo({".github/workflows/ci.yml": "jobs:\n  a:\n    steps:\n      - uses: taiki-e/install-action@x\n"})
        with d, self.assertRaises(cp.PinError):
            cp.tool_pin_errors(root, {})

    def test_repository_pins_match_the_scripts(self):
        self.assertEqual(cp.tool_pin_errors(ap.ROOT, {n: v for n, v in ap.TOOLS.values()}), [])
        self.assertEqual(cp.installer_errors(vp.ROOT, vp.VET_VERSION), [])

    def test_installer_lint(self):
        def errors(text):
            d, root = make_repo({".github/actions/install-cargo-vet/action.yml": text})
            with d:
                return cp.installer_errors(root, "0.10.4")
        self.assertEqual(errors(INSTALL), [])
        self.assertTrue(errors(INSTALL.replace('"0.10.4"', "0.10")))            # float, not the pinned string
        self.assertTrue(errors(INSTALL.replace("e367f8ac", "E367F8AC")))        # not lowercase hex
        self.assertTrue(errors(INSTALL.replace("set -euo pipefail", "set -e")))
        self.assertTrue(errors(INSTALL.replace(" --tlsv1.2", "")))
        self.assertTrue(errors(INSTALL.replace("--proto '=https'", "")))
        self.assertTrue(errors(INSTALL.replace("--check --strict", "--check")))
        self.assertTrue(errors(INSTALL + "        curl -s https://x | sh\n"))
        self.assertTrue(errors(INSTALL.replace("echo \"${VET_SHA256}  a.tar.xz\" | sha256sum --check --strict -\n        tar -xJf a.tar.xz",
                                               "tar -xJf a.tar.xz\n        echo \"${VET_SHA256}  a.tar.xz\" | sha256sum --check --strict -")))
        self.assertEqual(cp.installer_errors(pathlib.Path("/nonexistent"), "0.10.4"), [])


if __name__ == "__main__":
    unittest.main()
