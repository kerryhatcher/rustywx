"""Tests for scripts/release_sbom.py stamp/bind logic. Fixtures only: no cargo, no network.

Run: python3 -I -m unittest discover -s scripts/tests -p 'test_release_sbom.py'
"""

import copy
import hashlib
import importlib.util
import json
import pathlib
import subprocess
import tempfile
import unittest

SCRIPTS = pathlib.Path(__file__).resolve().parent.parent
spec = importlib.util.spec_from_file_location("release_sbom", SCRIPTS / "release_sbom.py")
rs = importlib.util.module_from_spec(spec)
spec.loader.exec_module(rs)

VERSION, TARGET, SHA = "1.2.3", "x86_64-unknown-linux-gnu", "a" * 40
SUBJECT = f"rustywx-{VERSION}-{TARGET}.tar.gz"
H = "e" * 64
ROOT_REF = "path+file:///work/repo/app#rustywx@1.2.3"
SERDE = "registry+https://github.com/rust-lang/crates.io-index#serde@1.0.0"


def raw_doc():
    return {"bomFormat": "CycloneDX", "specVersion": "1.5", "version": 1,
            "serialNumber": "urn:uuid:00000000-0000-4000-8000-000000000000",
            "metadata": {"timestamp": "2026-11-29T06:04:11.633988072Z",
                         "tools": [{"vendor": "CycloneDX", "name": "cargo-cyclonedx", "version": "0.5.7"}],
                         "component": {"type": "application", "bom-ref": ROOT_REF, "name": "rustywx", "version": VERSION,
                                       "purl": "pkg:cargo/rustywx@1.2.3?download_url=file://."},
                         "properties": [{"name": "cdx:rustc:sbom:target:triple", "value": TARGET}]},
            "components": [{"type": "library", "bom-ref": SERDE, "name": "serde", "version": "1.0.0",
                            "hashes": [{"alg": "SHA-256", "content": H}]}],
            "dependencies": [{"ref": ROOT_REF, "dependsOn": [SERDE]}, {"ref": SERDE}]}


class StampTests(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmp.cleanup)
        self.d = pathlib.Path(self._tmp.name)
        self.repo = self.d / "work" / "repo"
        self.repo.mkdir(parents=True)
        (self.repo / "Cargo.lock").write_bytes(b"lock\n")
        self.subject = self.d / SUBJECT
        self.subject.write_bytes(b"archive bytes")
        self.out = self.d / f"rustywx-{VERSION}-{TARGET}.cdx.json"

    def stamp(self, raw=None, lock=None, graph=None, **kw):
        args = dict(root=pathlib.Path("/work/repo"), lock={("serde", "1.0.0"): H} if lock is None else lock,
                    graph={("serde", "1.0.0")} if graph is None else graph, target=TARGET, version=VERSION,
                    subject=self.subject, source_sha=SHA, out=self.out)
        args.update(kw)
        # the lock sha is read from root/Cargo.lock
        args["root"] = self.repo if "root" not in kw else kw["root"]
        return rs.stamp(raw or raw_doc(), **args)

    def fails(self, needle, **kw):
        with self.assertRaises(rs.Fail) as cm:
            self.stamp(**kw)
        self.assertIn(needle, str(cm.exception))
        self.assertFalse(self.out.exists(), "a rejected SBOM must not be left behind")

    def test_binds_subject_and_passes_verifier(self):
        bound = self.stamp(raw=self._rooted())
        doc = json.loads(self.out.read_text())
        props = {p["name"]: p["value"] for p in doc["metadata"]["properties"]}
        self.assertEqual(props["rustywx:subject"], SUBJECT)
        self.assertEqual(props["rustywx:subject-sha256"], hashlib.sha256(b"archive bytes").hexdigest())
        self.assertEqual(props["rustywx:cargo-lock-sha256"], hashlib.sha256(b"lock\n").hexdigest())
        self.assertEqual((props["rustywx:target"], props["rustywx:source-sha"]), (TARGET, SHA))
        self.assertEqual(bound["rustywx:subject"], SUBJECT)
        self.assertEqual(self.out.read_bytes(), rs.RE.canonical(doc))

    def _rooted(self):
        """raw doc whose refs carry this test's absolute repo path, as cargo-cyclonedx writes them."""
        text = json.dumps(raw_doc()).replace("file:///work/repo", f"file://{self.repo}")
        return json.loads(text)

    def test_absolute_path_rewritten(self):
        self.stamp(raw=self._rooted())
        text = self.out.read_text()
        self.assertNotIn(str(self.repo), text)
        self.assertIn("path+file://./app#rustywx@1.2.3", text)

    def test_path_leak_outside_refs_rejected(self):
        raw = self._rooted()
        raw["metadata"]["component"]["description"] = f"built in {self.repo}"
        self.fails("build path appears", raw=raw)

    def test_encoded_checkout_is_rewritten_in_component_and_dependency(self):
        repo = self.repo.with_name("release work")
        repo.mkdir()
        (repo / "Cargo.lock").write_bytes(b"lock\n")
        raw = raw_doc()
        ref = f"path+{repo.as_uri()}/app#rustywx@1.2.3"
        raw["metadata"]["component"]["bom-ref"] = ref
        raw["dependencies"][0]["ref"] = ref
        self.stamp(raw=raw, root=repo)
        bom = json.loads(self.out.read_bytes())
        self.assertEqual(bom["metadata"]["component"]["bom-ref"], "path+file://./app#rustywx@1.2.3")
        self.assertEqual(bom["dependencies"][0]["ref"], bom["metadata"]["component"]["bom-ref"])
        self.assertNotIn(repo.as_uri(), self.out.read_text(encoding="utf-8"))

    def test_literal_percent_in_checkout_path_cannot_mask_leak(self):
        repo = self.repo.with_name("release%20work")
        repo.mkdir()
        (repo / "Cargo.lock").write_bytes(b"lock\n")
        raw = raw_doc()
        ref = f"path+{repo.as_uri()}/app#rustywx@1.2.3"
        raw["metadata"]["component"]["bom-ref"] = ref
        raw["dependencies"][0]["ref"] = ref
        raw["metadata"]["component"]["description"] = f"built in {repo}"
        self.fails("build path appears", raw=raw, root=repo)

    def test_checkout_uri_prefix_is_not_rewritten(self):
        raw = self._rooted()
        raw["metadata"]["component"]["purl"] = f"pkg:cargo/rustywx?download_url=file://{self.repo}-other"
        self.fails("build path appears", raw=raw)

    def test_duplicate_reference_outside_components_rejected(self):
        raw = self._rooted()
        raw["services"] = [{"name": "duplicate", "bom-ref": SERDE}]
        self.fails("duplicate bom-ref", raw=raw)

    def test_dangling_output_symlink_remains_untouched(self):
        target = self.out.with_name("should-not-exist.json")
        try:
            self.out.symlink_to(target)
        except (OSError, NotImplementedError):
            self.skipTest("symlink creation unavailable")
        with self.assertRaises(FileExistsError):
            self.stamp(raw=self._rooted())
        self.assertTrue(self.out.is_symlink())
        self.assertFalse(target.exists())

    def test_negatives(self):
        def tool(v):
            def f(d):
                d["metadata"]["tools"][0]["version"] = v
            return f
        cases = {
            "wrong tool version": (tool("0.5.8"), "not produced by exactly"),
            "extra tool": (lambda d: d["metadata"]["tools"].append({"name": "x", "version": "1"}), "not produced by exactly"),
            "wrong spec": (lambda d: d.update(specVersion="1.4"), "is not CycloneDX 1.5"),
            "wrong target": (lambda d: d["metadata"]["properties"][0].update(value="aarch64-unknown-linux-gnu"), "target triple"),
            "wrong version": (lambda d: d["metadata"]["component"].update(version="9.9.9"), "root is not rustywx"),
            "non-registry component": (lambda d: d["components"][0].update({"bom-ref": "git+https://x#serde@1.0.0"}), "not a crates.io"),
            "ref disagrees": (lambda d: d["components"][0].update(version="1.0.1"), "disagrees with its bom-ref"),
            "not in lock": (lambda d: d["components"].append(dict(d["components"][0], name="evil",
                            **{"bom-ref": SERDE.replace("serde", "evil")})), "not in Cargo.lock"),
            "hash mismatch": (lambda d: d["components"][0]["hashes"][0].update(content="f" * 64), "does not match Cargo.lock"),
            "no hash": (lambda d: d["components"][0].pop("hashes"), "does not match Cargo.lock"),
        }
        for label, (fn, needle) in cases.items():
            with self.subTest(label):
                raw = raw_doc()
                fn(raw)
                self.fails(needle, raw=raw)

    def test_graph_mismatch_both_ways(self):
        self.fails("differ from the locked graph", graph={("serde", "1.0.0"), ("tokio", "1.0.0")})
        self.fails("differ from the locked graph", graph=set())

    def test_structurally_bad_output_removed(self):
        raw = raw_doc()
        raw["dependencies"] = []
        self.fails("dependencies must be", raw=raw)


class SourceTests(unittest.TestCase):
    def test_head_and_committed_lock_bytes(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            subprocess.run(["git", "init", "-q", str(root)], check=True)
            (root / "Cargo.lock").write_bytes(b"lock\n")
            subprocess.run(["git", "add", "Cargo.lock"], cwd=root, check=True)
            subprocess.run(["git", "-c", "user.name=Test", "-c", "user.email=test@example.invalid",
                            "-c", "commit.gpgsign=false", "commit", "-qm", "fixture"], cwd=root, check=True)
            sha = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=root, text=True).strip()
            rs.check_source(root, sha, b"lock\n")
            with self.assertRaisesRegex(rs.Fail, "Git HEAD"):
                rs.check_source(root, "a" * 40, b"lock\n")
            with self.assertRaisesRegex(rs.Fail, "Cargo.lock bytes"):
                rs.check_source(root, sha, b"different\n")


if __name__ == "__main__":
    unittest.main()
