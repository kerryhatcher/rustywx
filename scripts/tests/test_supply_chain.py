"""Tests for scripts/advisory_policy.py and scripts/check_target_deps.py.

Run: python3 -I -m unittest discover -s scripts/tests   (just supply-chain-test)
"""

import datetime as dt
import importlib.util
import pathlib
import tempfile
import unittest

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
            self.assertEqual(len(ap.check_drift(root)), 2)
            (root / "Justfile").write_text("cargo audit\n")
            (root / ".cargo" / "audit.toml").unlink()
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


class TargetTests(unittest.TestCase):
    def test_release_triples_parse(self):
        text = "matrix:\n  include:\n    - os: a\n      target: x86_64-unknown-linux-gnu\n      target: aarch64-apple-darwin\n    - target: x86_64-pc-windows-msvc\n  target: ${{ matrix.target }}\n"
        with tempfile.TemporaryDirectory() as d:
            root = pathlib.Path(d)
            (root / ".github" / "workflows").mkdir(parents=True)
            (root / ".github" / "workflows" / "release-build.yml").write_text(text)
            self.assertEqual(td.release_triples(root),
                             {"x86_64-unknown-linux-gnu", "aarch64-apple-darwin", "x86_64-pc-windows-msvc"})

    def test_sentinels(self):
        self.assertEqual(td.problems("aarch64-apple-darwin", {"objc2-core-location", "accesskit_macos"}), [])
        self.assertTrue(td.problems("aarch64-apple-darwin", {"accesskit_macos"}))
        self.assertTrue(td.problems("x86_64-unknown-linux-gnu", {"accesskit_unix", "accesskit_windows"}))
        self.assertTrue(td.problems("x86_64-pc-windows-msvc", {"accesskit_windows"}))  # windows-sys missing


if __name__ == "__main__":
    unittest.main()
