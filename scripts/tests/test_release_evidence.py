"""Tests for scripts/release_evidence.py (offline release-evidence stage, #47).

Run: python3 -I -m unittest discover -s scripts/tests   (just release-evidence-test)
"""

import contextlib
import hashlib
import importlib.util
import io
import json
import pathlib
import shutil
import tarfile
import tempfile
import unittest
import zipfile

SCRIPTS = pathlib.Path(__file__).resolve().parent.parent
MANIFEST = SCRIPTS.parent / ".github" / "release" / "manifest.evidence.txt"
spec = importlib.util.spec_from_file_location("release_evidence", SCRIPTS / "release_evidence.py")
re_ = importlib.util.module_from_spec(spec)
spec.loader.exec_module(re_)

VERSION = "1.2.3"
SHA = "a" * 40


def rustc_vv(target):
    return (f"rustc 1.100.1 (abcdef123 2026-11-01)\nbinary: rustc\ncommit-hash: {'b' * 40}\n"
            f"commit-date: 2026-11-01\nhost: {target}\nrelease: 1.100.1\nLLVM version: 21.0.0\n")


def facts_doc():
    jobs = {}
    for i, (job, target) in enumerate(sorted(re_.JOB_TARGET.items()), 1):
        jobs[job] = {"target": target, "runner": "r", "image_os": "ubuntu22", "image_version": "20261101.1",
                     "artifact_id": str(1000 + i), "artifact_digest": f"{i:x}" * 64, "rustc_vv": rustc_vv(target),
                     "cargo_v": "cargo 1.100.1 (abc123def 2026-10-20)", "sbom_tool": {"name": "cargo-cyclonedx", "version": "0.5.7"}}
    return {"schema": re_.FACTS_SCHEMA, "tag": f"v{VERSION}", "version": VERSION, "source_sha": SHA, "helper_sha": "c" * 40,
            "producer": {"repository": "kerryhatcher/rustywx", "workflow": ".github/workflows/release-rehearsal.yml",
                         "run_id": "42", "run_attempt": "1"},
            "cargo_lock_sha256": "d" * 64, "cargo_auditable": "0.7.8",
            "profile": {"name": "release", "opt-level": "3", "lto": "thin", "codegen-units": "1", "strip": "true"},
            "features": [], "jobs": jobs}


def sbom_bytes(row, version=VERSION, target=None, subject=None):
    return json.dumps({"bomFormat": "CycloneDX", "specVersion": "1.5",
                       "metadata": {"tools": {"components": [{"name": "cargo-cyclonedx", "version": "0.5.7"}]},
                                    "component": {"name": "rustywx", "version": version},
                                    "properties": [{"name": "rustywx:target", "value": target or row["target"]},
                                                   {"name": "rustywx:subject", "value": subject or row["sbom_of"]}]},
                       "components": [{"name": "serde", "version": "1.0.0"}]}).encode()


def write_archive(path, name):
    stem = name.rsplit(".tar.gz", 1)[0] if name.endswith(".tar.gz") else name[:-4]
    exe = "rustywx.exe" if name.endswith(".zip") else "rustywx"
    if name.endswith(".zip"):
        with zipfile.ZipFile(path, "w") as z:
            z.writestr(f"{stem}/{exe}", b"bin")
    else:
        with tarfile.open(path, "w:gz") as t:
            info = tarfile.TarInfo(f"{stem}/{exe}")
            info.size = 3
            t.addfile(info, io.BytesIO(b"bin"))


def make_payloads(d):
    rows = re_.load_manifest(MANIFEST, VERSION)
    for r in rows:
        p = d / r["name"]
        if r["kind"] == "archive":
            write_archive(p, r["name"])
        elif r["kind"] == "sbom":
            p.write_bytes(sbom_bytes(r))
        elif r["kind"] != "appimage-sha256":
            p.write_bytes(f"payload {r['name']}\n".encode())
    for r in rows:
        if r["kind"] == "appimage-sha256":
            app = r["name"][: -len(".sha256")]
            (d / r["name"]).write_text(f"{hashlib.sha256((d / app).read_bytes()).hexdigest()}  {app}\n")
    return rows


def run(*argv):
    out, err = io.StringIO(), io.StringIO()
    with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
        code = re_.main(list(argv))
    return code, err.getvalue()


class Base(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmp.cleanup)
        self.root = pathlib.Path(self._tmp.name)
        self.payload = self.root / "payload"
        self.payload.mkdir()
        self.rows = make_payloads(self.payload)
        self.facts = self.root / "facts.json"
        self.facts.write_text(json.dumps(facts_doc()))
        self.out = self.root / "out"
        self.out.mkdir()

    def build(self, out=None):
        return run("build", "--version", VERSION, "--manifest", str(MANIFEST), "--facts", str(self.facts),
                   "--payload", str(self.payload), "--out", str(out or self.out))

    def verify(self, *extra, d=None):
        return run("verify", "--version", VERSION, "--manifest", str(MANIFEST), "--dir", str(d or self.out), *extra)

    def built(self):
        code, err = self.build()
        self.assertEqual(code, 0, err)

    def assertFails(self, result, needle):
        code, err = result
        self.assertEqual(code, 1, err)
        self.assertIn(needle, err)


class ManifestTests(unittest.TestCase):
    def test_real_manifest_shape(self):
        rows = re_.load_manifest(MANIFEST, VERSION)
        self.assertEqual(len(rows), 16)
        self.assertEqual(sum(r["kind"] == "sbom" for r in rows), 6)
        self.assertEqual({r["job"] for r in rows}, set(re_.JOB_TARGET))

    def load_text(self, text):
        with tempfile.TemporaryDirectory() as d:
            p = pathlib.Path(d) / "m.txt"
            p.write_text(text)
            return re_.load_manifest(p, VERSION)

    def test_negatives(self):
        good = MANIFEST.read_text()
        first = next(l for l in good.splitlines() if l.startswith("build-linux-x86_64 "))
        sbom_x86 = next(l for l in good.splitlines() if l.endswith("x86_64-unknown-linux-gnu.tar.gz") and "sbom-of" in l)
        cases = {
            "dupe": good + first + "\n",
            "short": good.replace(first + "\n", ""),
            "glob": good.replace("x86_64.AppImage.zsync", "*.zsync"),
            "double space": good.replace(first, first.replace(" ", "  ", 1)),
            "crlf": good.replace("\n", "\r\n"),
            "unknown job": good.replace("build-macos-aarch64", "build-macos-x86_64"),
            "sbom to other job": good.replace(sbom_x86, sbom_x86.replace("build-linux-x86_64", "build-linux-aarch64")),
            "sbom of sbom": good.replace(sbom_x86.split(" ")[2], "sbom-of=rustywx-@VERSION@-x86_64.AppImage.cdx.json"),
            "unknown column": good.replace(".cdx.json sbom-of=", ".cdx.json sbom-for=", 1),
        }
        for label, text in cases.items():
            with self.subTest(label), self.assertRaises(re_.Fail):
                self.load_text(text)


class BuildTests(Base):
    def test_build_outputs_17_and_18(self):
        self.built()
        sums = (self.out / "SHA256SUMS").read_text().splitlines()
        subjects = (self.out / "SHA256SUMS.subjects").read_text().splitlines()
        self.assertEqual(len(sums), 17)
        self.assertEqual(len(subjects), 18)
        names = [l.split("  ")[1] for l in sums]
        self.assertEqual(names, re_.c_sorted(names))
        self.assertIn("evidence.json", names)
        self.assertNotIn("SHA256SUMS", names)
        self.assertEqual(sorted(subjects), sorted(sums + [f"{hashlib.sha256((self.out / 'SHA256SUMS').read_bytes()).hexdigest()}  SHA256SUMS"]))

    def test_no_circular_digest(self):
        self.built()
        ev = (self.out / "evidence.json").read_text()
        sums_digest = hashlib.sha256((self.out / "SHA256SUMS").read_bytes()).hexdigest()
        ev_digest = hashlib.sha256((self.out / "evidence.json").read_bytes()).hexdigest()
        self.assertNotIn(sums_digest, ev)
        self.assertNotIn(ev_digest, ev)
        self.assertNotIn("SHA256SUMS", ev)

    def test_stable_across_builds(self):
        self.built()
        second = self.root / "out2"
        second.mkdir()
        self.assertEqual(self.build(second)[0], 0)
        for n in ("evidence.json", "SHA256SUMS", "SHA256SUMS.subjects"):
            self.assertEqual((self.out / n).read_bytes(), (second / n).read_bytes(), n)

    def test_evidence_content(self):
        self.built()
        ev = json.loads((self.out / "evidence.json").read_text())
        self.assertEqual(ev["release"]["source_sha"], SHA)
        self.assertEqual(ev["release"]["helper_sha"], "c" * 40)
        self.assertEqual(ev["producer"]["run_id"], "42")
        self.assertEqual(len(ev["files"]), 16)
        by = {f["name"]: f for f in ev["files"]}
        app = f"rustywx-{VERSION}-x86_64.AppImage"
        self.assertEqual(by[app]["sbom"]["name"], app + ".cdx.json")
        self.assertEqual(by[app + ".cdx.json"]["sbom_of"], app)
        self.assertEqual(by[app]["target"], "x86_64-unknown-linux-gnu")
        self.assertIn("host: x86_64-unknown-linux-gnu", ev["jobs"]["build-linux-x86_64"]["rustc_vv"])

    def test_out_must_be_empty(self):
        (self.out / "junk").write_text("x")
        self.assertFails(self.build(), "empty directory")


class BuildNegatives(Base):
    def test_missing_payload(self):
        (self.payload / self.rows[0]["name"]).unlink()
        self.assertFails(self.build(), "missing payload")

    def test_extra_payload(self):
        (self.payload / "extra.txt").write_text("x")
        self.assertFails(self.build(), "unexpected payload")

    def test_symlink_payload(self):
        p = self.payload / f"rustywx-{VERSION}-x86_64.AppImage.zsync"
        p.unlink()
        p.symlink_to(self.payload / f"rustywx-{VERSION}-x86_64.AppImage")
        self.assertFails(self.build(), "not a regular file")

    def test_wrong_sbom_association_subject(self):
        # x86_64 AppImage SBOM carries the aarch64 AppImage as its subject.
        r = next(r for r in self.rows if r["name"] == f"rustywx-{VERSION}-x86_64.AppImage.cdx.json")
        (self.payload / r["name"]).write_bytes(sbom_bytes(r, subject=f"rustywx-{VERSION}-aarch64.AppImage"))
        self.assertFails(self.build(), "SBOM describes")

    def test_wrong_sbom_association_swapped_files(self):
        a = self.payload / f"rustywx-{VERSION}-x86_64.AppImage.cdx.json"
        b = self.payload / f"rustywx-{VERSION}-aarch64.AppImage.cdx.json"
        ab, bb = a.read_bytes(), b.read_bytes()
        a.write_bytes(bb)
        b.write_bytes(ab)
        self.assertFails(self.build(), "SBOM target")

    def test_sbom_archive_vs_appimage_swap_same_target(self):
        a = self.payload / f"rustywx-{VERSION}-x86_64-unknown-linux-gnu.cdx.json"
        b = self.payload / f"rustywx-{VERSION}-x86_64.AppImage.cdx.json"
        ab, bb = a.read_bytes(), b.read_bytes()
        a.write_bytes(bb)
        b.write_bytes(ab)
        self.assertFails(self.build(), "SBOM describes")

    def test_wrong_sbom_target_and_version(self):
        r = next(r for r in self.rows if r["kind"] == "sbom" and r["job"] == "build-macos-aarch64")
        (self.payload / r["name"]).write_bytes(sbom_bytes(r, target="x86_64-apple-darwin"))
        self.assertFails(self.build(), "SBOM target")
        (self.payload / r["name"]).write_bytes(sbom_bytes(r, version="9.9.9"))
        self.assertFails(self.build(), "root version")

    def test_bad_sbom_json(self):
        r = next(r for r in self.rows if r["kind"] == "sbom")
        (self.payload / r["name"]).write_text("{not json")
        self.assertFails(self.build(), "invalid JSON")
        (self.payload / r["name"]).write_text('{"bomFormat":"SPDX"}')
        self.assertFails(self.build(), "not CycloneDX")

    def test_appimage_sha256_must_match(self):
        (self.payload / f"rustywx-{VERSION}-x86_64.AppImage").write_bytes(b"tampered")
        self.assertFails(self.build(), "does not name and match")

    def test_archive_wrong_content(self):
        write_archive(self.payload / f"rustywx-{VERSION}-aarch64-apple-darwin.tar.gz", f"rustywx-{VERSION}-x86_64-unknown-linux-gnu.tar.gz")
        self.assertFails(self.build(), "archive lacks")

    def test_empty_payload(self):
        (self.payload / f"rustywx-{VERSION}-x86_64.AppImage.zsync").write_bytes(b"")
        self.assertFails(self.build(), "empty payload")


class FactsNegatives(Base):
    def mutate(self, fn):
        doc = facts_doc()
        fn(doc)
        self.facts.write_text(json.dumps(doc))

    def test_cases(self):
        cases = {
            "tag mismatch": (lambda d: d.update(tag="v9.9.9"), "tag does not match"),
            "short source sha": (lambda d: d.update(source_sha="abc"), "source_sha"),
            "upper helper sha": (lambda d: d.update(helper_sha="A" * 40), "helper_sha"),
            "extra key": (lambda d: d.update(extra=1), "keys must be exactly"),
            "features": (lambda d: d.update(features=["x"]), "features"),
            "run id": (lambda d: d["producer"].update(run_id="0"), "run_id"),
            "workflow path": (lambda d: d["producer"].update(workflow="../x.yml"), "workflow"),
            "missing job": (lambda d: d["jobs"].pop("build-macos-aarch64"), "jobs must be exactly"),
            "job target": (lambda d: d["jobs"]["build-macos-aarch64"].update(target="x86_64-apple-darwin"), "target is not"),
            "rustc host": (lambda d: d["jobs"]["build-windows-x86_64"].update(rustc_vv=rustc_vv("x86_64-unknown-linux-gnu")), "rustc host"),
            "rustc garbage": (lambda d: d["jobs"]["build-windows-x86_64"].update(rustc_vv="oops\n"), "rustc_vv"),
            "cargo garbage": (lambda d: d["jobs"]["build-windows-x86_64"].update(cargo_v="nope"), "cargo_v"),
            "dupe artifact": (lambda d: d["jobs"]["build-macos-aarch64"].update(artifact_id=d["jobs"]["build-linux-aarch64"]["artifact_id"]), "duplicate artifact_id"),
            "digest": (lambda d: d["jobs"]["build-macos-aarch64"].update(artifact_digest="sha256:" + "a" * 64), "artifact_digest"),
            "lock digest": (lambda d: d.update(cargo_lock_sha256="x"), "cargo_lock_sha256"),
            "auditable": (lambda d: d.update(cargo_auditable="latest"), "cargo_auditable"),
        }
        for label, (fn, needle) in cases.items():
            with self.subTest(label):
                self.mutate(fn)
                self.assertFails(self.build(), needle)

    def test_duplicate_json_key(self):
        self.facts.write_text('{"schema":"a","schema":"b"}')
        self.assertFails(self.build(), "duplicate JSON key")


class VerifyTests(Base):
    def test_full_set_ok(self):
        self.built()
        code, err = self.verify()
        self.assertEqual(code, 0, err)

    def test_single_file_ok(self):
        self.built()
        for name in (f"rustywx-{VERSION}-x86_64.AppImage", "evidence.json"):
            code, err = self.verify("--file", name)
            self.assertEqual(code, 0, err)

    def test_single_file_needs_only_sums_and_file(self):
        self.built()
        lone = self.root / "lone"
        lone.mkdir()
        name = f"rustywx-{VERSION}-aarch64-apple-darwin.tar.gz"
        shutil.copy(self.out / "SHA256SUMS", lone)
        shutil.copy(self.out / name, lone)
        self.assertEqual(self.verify("--file", name, d=lone)[0], 0)

    def test_single_file_tamper_and_unlisted(self):
        self.built()
        name = f"rustywx-{VERSION}-aarch64-apple-darwin.tar.gz"
        with open(self.out / name, "ab") as f:
            f.write(b"\0")
        self.assertFails(self.verify("--file", name), "sha256 mismatch")
        self.assertFails(self.verify("--file", "SHA256SUMS"), "not listed")
        self.assertFails(self.verify("--file", "other.bin"), "not listed")
        self.assertFails(self.verify("--file", "../x"), "bare file name")

    def test_full_set_one_byte_flip(self):
        self.built()
        p = self.out / f"rustywx-{VERSION}-x86_64-pc-windows-msvc.zip"
        data = bytearray(p.read_bytes())
        data[-1] ^= 1
        p.write_bytes(bytes(data))
        self.assertFails(self.verify(), "sha256 mismatch")

    def test_missing_and_extra_file(self):
        self.built()
        (self.out / f"rustywx-{VERSION}-x86_64.AppImage.zsync").unlink()
        self.assertFails(self.verify(), "file is missing")
        self.built_again()
        (self.out / "stray.txt").write_text("x")
        self.assertFails(self.verify(), "unexpected file")

    def built_again(self):
        shutil.rmtree(self.out)
        self.out.mkdir()
        self.built()

    def sums_edit(self, fn):
        p = self.out / "SHA256SUMS"
        p.write_bytes(fn(p.read_bytes()))

    def test_sums_negatives(self):
        self.built()
        orig = (self.out / "SHA256SUMS").read_bytes()
        lines = orig.decode().splitlines(keepends=True)
        extra = f"{'e' * 64}  unlisted.bin\n".encode()
        cases = {
            "CRLF": (orig.replace(b"\n", b"\r\n"), "CR characters"),
            "unlisted row": (orig + extra, "unlisted file row"),
            "unsorted": ("".join(reversed(lines)).encode(), "LC_ALL=C order"),
            "missing row": ("".join(lines[1:]).encode(), "missing row"),
            "duplicate": ("".join(lines[:1] + lines).encode(), "duplicate entry"),
            "uppercase hex": (lines[0].upper().encode() + "".join(lines[1:]).encode(), "malformed"),
            "single space": (orig.replace(b"  ", b" ", 1), "malformed"),
            "binary marker": (orig.replace(b"  ", b" *", 1), "malformed"),
            "path": (orig.replace(b"  rustywx", b"  ./rustywx", 1), "malformed"),
            "no final newline": (orig[:-1], "final newline"),
            "empty": (b"", "empty"),
        }
        for label, (data, needle) in cases.items():
            with self.subTest(label):
                (self.out / "SHA256SUMS").write_bytes(data)
                self.assertFails(self.verify(), needle)
                self.assertFails(self.verify("--file", "evidence.json"), needle)
        (self.out / "SHA256SUMS").write_bytes(orig)

    def test_self_listing_rejected(self):
        self.built()
        self.sums_edit(lambda b: b + f"{'f' * 64}  SHA256SUMS\n".encode())
        self.assertFails(self.verify(), "lists itself")

    def test_evidence_tamper_detected_by_sums(self):
        # A self-consistent edit of evidence facts is only detectable through
        # SHA256SUMS (and later the attestation), which is why it is listed there.
        self.built()
        ev = json.loads((self.out / "evidence.json").read_text())
        ev["release"]["source_sha"] = "9" * 40
        (self.out / "evidence.json").write_bytes(re_.canonical(ev))
        self.assertFails(self.verify(), "sha256 mismatch")
        self.assertFails(self.verify("--file", "evidence.json"), "sha256 mismatch")

    def test_evidence_noncanonical_rejected(self):
        self.built()
        ev = json.loads((self.out / "evidence.json").read_text())
        (self.out / "evidence.json").write_text(json.dumps(ev))
        self.rewrite_sums()
        self.assertFails(self.verify(), "not in canonical form")

    def test_evidence_wrong_sbom_binding_detected(self):
        self.built()
        ev = json.loads((self.out / "evidence.json").read_text())
        app = f"rustywx-{VERSION}-x86_64.AppImage"
        other = f"rustywx-{VERSION}-aarch64.AppImage.cdx.json"
        for f in ev["files"]:
            if f["name"] == app:
                f["sbom"] = {"name": other, "sha256": next(g["sha256"] for g in ev["files"] if g["name"] == other)}
        (self.out / "evidence.json").write_bytes(re_.canonical(ev))
        self.rewrite_sums()
        self.assertFails(self.verify(), "file table does not match")

    def test_payload_sbom_swap_after_build_detected(self):
        # Swap two SBOMs and recompute SHA256SUMS: digests agree, association does not.
        self.built()
        a = self.out / f"rustywx-{VERSION}-x86_64.AppImage.cdx.json"
        b = self.out / f"rustywx-{VERSION}-aarch64.AppImage.cdx.json"
        ab, bb = a.read_bytes(), b.read_bytes()
        a.write_bytes(bb)
        b.write_bytes(ab)
        self.rewrite_sums()
        self.assertFails(self.verify(), "SBOM target")

    def test_subjects_mismatch(self):
        self.built()
        (self.out / "SHA256SUMS.subjects").write_text("")
        self.assertFails(self.verify(), "SHA256SUMS.subjects")

    def rewrite_sums(self):
        pairs = [(p.name, hashlib.sha256(p.read_bytes()).hexdigest()) for p in self.out.iterdir()
                 if p.name not in ("SHA256SUMS", "SHA256SUMS.subjects")]
        (self.out / "SHA256SUMS").write_text(re_.sums_text(pairs))
        sums = hashlib.sha256((self.out / "SHA256SUMS").read_bytes()).hexdigest()
        (self.out / "SHA256SUMS.subjects").write_text(re_.sums_text(pairs + [("SHA256SUMS", sums)]))


class CliTests(unittest.TestCase):
    def test_usage_error_exit_2(self):
        with contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit) as cm:
            re_.main(["verify"])
        self.assertEqual(cm.exception.code, 2)


if __name__ == "__main__":
    unittest.main()
