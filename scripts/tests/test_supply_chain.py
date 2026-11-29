"""Tests for scripts/advisory_policy.py and scripts/check_target_deps.py.

Run: python3 -I -m unittest discover -s scripts/tests   (just supply-chain-test)
"""

import datetime as dt
import importlib.util
import pathlib
import json
import subprocess
import tempfile
import unittest
from unittest import mock

SCRIPTS = pathlib.Path(__file__).resolve().parent.parent


def load(name):
    spec = importlib.util.spec_from_file_location(name, SCRIPTS / f"{name}.py")
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


ap = load("advisory_policy")
td = load("check_target_deps")
NOW = dt.datetime(2026, 11, 29, tzinfo=dt.timezone.utc)
GOOD = "owner=@kerryhatcher; review-by=2027-02-28T00:00:00Z; category=unmaintained; rationale long enough to pass."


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
        "settings": {"ignore": []},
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
            return ap.run_cargo_audit([])

    def test_valid_payload_and_status_returned(self):
        doc, rc = self.run_with(completed(json.dumps(good_report()), 0))
        self.assertEqual((ap.validate_report(doc), rc), ([], 0))

    def test_empty_missing_and_garbage_payloads_exit(self):
        for result in (completed("", 0), completed("  \n", 1), completed("", -15),
                       completed("Fetching advisory database", 0), completed("{", 0), FileNotFoundError()):
            with self.assertRaises(SystemExit, msg=repr(result)):
                self.run_with(result)

    def test_sigterm_with_valid_payload_still_fails(self):
        doc, rc = self.run_with(completed(json.dumps(good_report()), -15))
        self.assertTrue(ap.status_errors(doc, rc))

    def test_non_object_payloads_fail_validation(self):
        for text in ("[]", "null", "42", '"x"'):
            doc, _ = self.run_with(completed(text, 0))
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
            self.assertTrue(ap.run_cargo_deny([]))
            self.assertTrue(ap.tool_errors(["audit"]))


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


if __name__ == "__main__":
    unittest.main()
