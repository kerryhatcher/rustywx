"""Tests for scripts/release_evidence.py (offline release-evidence stage, #47).

Run: python3 -I -m unittest discover -s scripts/tests   (just release-evidence-test)
"""

import contextlib
import gzip
import hashlib
import importlib.util
import io
import json
import pathlib
import shutil
import stat
import tarfile
import tempfile
import unittest
import warnings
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


def sbom_doc(row, version=VERSION, target=None, subject=None, subject_sha="0" * 64):
    return {"bomFormat": "CycloneDX", "specVersion": "1.5",
            "metadata": {"tools": {"components": [{"type": "application", "name": "cargo-cyclonedx", "version": "0.5.7"}]},
                         "component": {"type": "application", "name": "rustywx", "version": version, "bom-ref": "root"},
                         "properties": [{"name": "rustywx:target", "value": target or row["target"]},
                                        {"name": "rustywx:subject", "value": subject or row["sbom_of"]},
                                        {"name": "rustywx:subject-sha256", "value": subject_sha},
                                        {"name": "rustywx:source-sha", "value": SHA},
                                        {"name": "rustywx:cargo-lock-sha256", "value": "d" * 64}]},
            "components": [{"type": "library", "name": "serde", "version": "1.0.0", "bom-ref": "serde"}],
            "dependencies": [{"ref": "root", "dependsOn": ["serde"]}, {"ref": "serde"}]}


def sbom_bytes(row, **kw):
    return json.dumps(sbom_doc(row, **kw)).encode()


def subject_sha(d, row):
    return hashlib.sha256((d / row["sbom_of"]).read_bytes()).hexdigest()


def write_archive(path, name, members=None):
    """members: optional list of (member name, TarInfo type, mode, payload) to replace the default."""
    stem = name.rsplit(".tar.gz", 1)[0] if name.endswith(".tar.gz") else name[:-4]
    exe = "rustywx.exe" if name.endswith(".zip") else "rustywx"
    members = members if members is not None else [(f"{stem}/{exe}", tarfile.REGTYPE, 0o755, b"bin")]
    if name.endswith(".zip"):
        with zipfile.ZipFile(path, "w") as z:
            for mname, typ, mode, payload in members:
                zi = zipfile.ZipInfo(mname)
                zi.create_system = 3
                kind = {tarfile.SYMTYPE: stat.S_IFLNK, tarfile.DIRTYPE: stat.S_IFDIR}.get(typ, stat.S_IFREG)
                zi.external_attr = (kind | mode) << 16
                with warnings.catch_warnings():
                    warnings.simplefilter("ignore")  # duplicate-name fixtures are intentional
                    z.writestr(zi, payload)
    else:
        with tarfile.open(path, "w:gz") as t:
            for mname, typ, mode, payload in members:
                info = tarfile.TarInfo(mname)
                info.type, info.mode = typ, mode
                if typ in (tarfile.SYMTYPE, tarfile.LNKTYPE):
                    info.linkname = "x"
                    t.addfile(info)
                else:
                    info.size = len(payload) if typ == tarfile.REGTYPE else 0
                    t.addfile(info, io.BytesIO(payload) if typ == tarfile.REGTYPE else None)


def make_payloads(d):
    rows = re_.load_manifest(MANIFEST, VERSION)
    for r in rows:
        p = d / r["name"]
        if r["kind"] == "archive":
            write_archive(p, r["name"])
        elif r["kind"] == "sbom":
            p.write_bytes(sbom_bytes(r, subject_sha=subject_sha(d, r)))
        elif r["kind"] != "appimage-sha256":
            p.write_bytes(f"payload {r['name']}\n".encode())
    for r in rows:
        if r["kind"] == "appimage-sha256":
            app = r["name"][: -len(".sha256")]
            (d / r["name"]).write_bytes(f"{hashlib.sha256((d / app).read_bytes()).hexdigest()}  {app}\n".encode())
    return rows


def gate_doc(d, rows, facts=None):
    facts = facts or facts_doc()
    return {"pass": True, "reason": "", "mode": "rehearsal", "version": VERSION, "tag": f"v{VERSION}", "source_sha": SHA,
            "helper_sha": "c" * 40, "run_id": "42", "run_attempt": "1",
            "artifacts": {j: {"id": v["artifact_id"], "digest": v["artifact_digest"]} for j, v in facts["jobs"].items()},
            "assets": [{"job": r["job"], "name": r["name"], "size": (d / r["name"]).stat().st_size,
                        "sha256": hashlib.sha256((d / r["name"]).read_bytes()).hexdigest()} for r in rows]
            + [{"job": "build-linux-x86_64", "name": "rehearsal-pubkey-x.asc", "size": 1, "sha256": "0" * 64}]}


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
        self.gate = self.root / "gate.json"
        self.write_gate()
        self.out = self.root / "out"
        self.out.mkdir()

    def write_gate(self, mutate=None):
        doc = gate_doc(self.payload, self.rows)
        if mutate:
            mutate(doc)
        self.gate.write_text(json.dumps(doc))

    def build(self, out=None):
        return run("build", "--version", VERSION, "--manifest", str(MANIFEST), "--facts", str(self.facts),
                   "--gate", str(self.gate), "--payload", str(self.payload), "--out", str(out or self.out))

    def verify(self, *extra, d=None):
        return run("verify", "--version", VERSION, "--manifest", str(MANIFEST), "--dir", str(d or self.out), *extra)

    def built(self):
        code, err = self.build()
        self.assertEqual(code, 0, err)

    def rewrite_sums(self):
        pairs = [(p.name, hashlib.sha256(p.read_bytes()).hexdigest()) for p in self.out.iterdir()
                 if p.name not in ("SHA256SUMS", "SHA256SUMS.subjects")]
        (self.out / "SHA256SUMS").write_bytes(re_.sums_text(pairs).encode("ascii"))
        sums = hashlib.sha256((self.out / "SHA256SUMS").read_bytes()).hexdigest()
        (self.out / "SHA256SUMS.subjects").write_bytes(re_.sums_text(pairs + [("SHA256SUMS", sums)]).encode("ascii"))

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
            p.write_bytes(text if isinstance(text, bytes) else text.encode("utf-8"))
            return re_.load_manifest(p, VERSION)

    def test_negatives(self):
        good = MANIFEST.read_text(encoding="utf-8")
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
            "invalid utf-8": good.encode("utf-8") + b"\xff\xfe\n",
        }
        for label, text in cases.items():
            with self.subTest(label), self.assertRaises(re_.Fail):
                self.load_text(text)


class BuildTests(Base):
    def test_build_outputs_17_and_18(self):
        self.built()
        sums = (self.out / "SHA256SUMS").read_text(encoding="ascii").splitlines()
        subjects = (self.out / "SHA256SUMS.subjects").read_text(encoding="ascii").splitlines()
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
        try:
            p.symlink_to(self.payload / f"rustywx-{VERSION}-x86_64.AppImage")
        except (OSError, NotImplementedError):
            self.skipTest("symlinks unavailable (Windows without privilege)")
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
        self.assertFails(self.build(), "outside")

    def rebind(self, subject):
        """Re-stamp the SBOM of `subject` with the subject's current sha256."""
        r = next(r for r in self.rows if r["kind"] == "sbom" and r["sbom_of"] == subject)
        (self.payload / r["name"]).write_bytes(sbom_bytes(r, subject_sha=subject_sha(self.payload, r)))

    def archive_case(self, name, members):
        write_archive(self.payload / name, name, members)
        self.rebind(name)
        self.write_gate()
        shutil.rmtree(self.out)
        self.out.mkdir()
        return self.build()

    def test_archive_strictness(self):
        tar = f"rustywx-{VERSION}-x86_64-unknown-linux-gnu.tar.gz"
        zp = f"rustywx-{VERSION}-x86_64-pc-windows-msvc.zip"
        R, D, S, H = tarfile.REGTYPE, tarfile.DIRTYPE, tarfile.SYMTYPE, tarfile.LNKTYPE
        for name, ext in ((tar, "rustywx"), (zp, "rustywx.exe")):
            stem = name.rsplit(".", 2)[0] if name.endswith(".tar.gz") else name[:-4]
            exe = f"{stem}/{ext}"
            cases = {
                "parent traversal": ([(exe, R, 0o755, b"bin"), (f"{stem}/../evil", R, 0o644, b"x")], "unsafe member"),
                "absolute": ([(exe, R, 0o755, b"bin"), ("/etc/evil", R, 0o644, b"x")], "unsafe member"),
                "backslash traversal": ([(exe, R, 0o755, b"bin"), (f"{stem}\\..\\evil", R, 0o644, b"x")], "unsafe member"),
                "drive": ([(exe, R, 0o755, b"bin"), ("C:evil", R, 0o644, b"x")], "unsafe member"),
                "outside stem": ([(exe, R, 0o755, b"bin"), ("other/x", R, 0o644, b"x")], "outside"),
                "duplicate": ([(exe, R, 0o755, b"bin"), (exe, R, 0o755, b"bin")], "duplicate member"),
                "exe is symlink": ([(exe, S, 0o755, b"")], "non-regular"),
                "other symlink": ([(exe, R, 0o755, b"bin"), (f"{stem}/l", S, 0o777, b"")], "non-regular"),
                "exe is dir": ([(exe, D, 0o755, b"")], "non-regular" if name == zp else "not a non-empty"),
                "empty exe": ([(exe, R, 0o755, b"")], "not a non-empty"),
                "file as parent": (
                    [(exe, R, 0o755, b"bin"), (f"{exe}/extra", R, 0o644, b"x")],
                    "both a file and a parent directory",
                ),
                "no exe": ([(f"{stem}/other", R, 0o755, b"bin")], "archive lacks"),
            }
            if name == tar:
                cases["hardlink"] = ([(exe, R, 0o755, b"bin"), (f"{stem}/h", H, 0o644, b"")], "non-regular")
                cases["not executable"] = ([(exe, R, 0o644, b"bin")], "not a non-empty executable")
            for label, (members, needle) in cases.items():
                with self.subTest(f"{name} {label}"):
                    self.assertFails(self.archive_case(name, members), needle)
            with self.subTest(f"{name} dirs ok"):
                code, err = self.archive_case(name, [(f"{stem}/", D, 0o755, b""), (exe, R, 0o755, b"bin")])
                self.assertEqual(code, 0, err)

    def test_archive_corrupt(self):
        name = f"rustywx-{VERSION}-x86_64-pc-windows-msvc.zip"
        (self.payload / name).write_bytes(b"PK\x03\x04 not a zip")
        self.write_gate()
        self.assertFails(self.build(), "unreadable archive")

    def test_gzip_trailer_and_truncation(self):
        name = f"rustywx-{VERSION}-x86_64-unknown-linux-gnu.tar.gz"
        good = (self.payload / name).read_bytes()
        flip_crc = good[:-8] + bytes([good[-8] ^ 0xFF]) + good[-7:]
        flip_isize = good[:-1] + bytes([good[-1] ^ 0xFF])
        cases = {
            "crc corrupt": (flip_crc, "unreadable archive"),
            "isize corrupt": (flip_isize, "unreadable archive"),
            "trailer cut": (good[:-4], "truncated gzip"),
            "trailer gone": (good[:-8], "truncated gzip"),
            "body cut": (good[: len(good) // 2], "truncated gzip"),
            "trailing garbage": (good + b"junk", "after the end of the gzip"),
            "trailing zeros": (good + b"\0" * 16, "after the end of the gzip"),
            "second member": (good + good, "after the end of the gzip"),
        }
        for label, (data, needle) in cases.items():
            with self.subTest(label):
                (self.payload / name).write_bytes(data)
                self.write_gate()
                self.assertFails(self.build(), needle)

    def test_tar_end_records_required(self):
        name = f"rustywx-{VERSION}-x86_64-unknown-linux-gnu.tar.gz"
        path = self.payload / name
        data = gzip.decompress(path.read_bytes())
        with tarfile.open(path, "r:gz") as archive:
            list(archive)
            end = archive.offset
        for label, changed, reason in (
            ("missing", data[:end], "missing TAR end records"),
            ("trailing", data[:end + 1024] + b"extra", "nonzero data after TAR end records"),
        ):
            with self.subTest(label):
                path.write_bytes(gzip.compress(changed))
                self.rebind(name)
                self.write_gate()
                self.assertFails(self.build(), reason)

    def test_gzip_valid_member_accepted_when_large(self):
        # Multiple read chunks and bounded decompress steps still accept a good file.
        name = f"rustywx-{VERSION}-x86_64-unknown-linux-gnu.tar.gz"
        stem = name[: -len(".tar.gz")]
        write_archive(self.payload / name, name, [(f"{stem}/rustywx", tarfile.REGTYPE, 0o755, b"\0" * (6 << 20))])
        self.rebind(name)
        self.write_gate()
        self.built()

    def test_appimage_sha256_sidecar_byte_exact(self):
        app = f"rustywx-{VERSION}-x86_64.AppImage"
        good = (self.payload / (app + ".sha256")).read_bytes()
        for label, data in (("crlf", good.replace(b"\n", b"\r\n")), ("no newline", good[:-1]), ("single space", good.replace(b"  ", b" ")),
                            ("non-utf8", good + b"\xff"), ("upper", good.upper())):
            with self.subTest(label):
                (self.payload / (app + ".sha256")).write_bytes(data)
                self.write_gate()
                self.assertFails(self.build(), "byte for byte")

    def test_empty_payload(self):
        (self.payload / f"rustywx-{VERSION}-x86_64.AppImage.zsync").write_bytes(b"")
        self.assertFails(self.build(), "empty payload")


class GateBindingTests(Base):
    def gate_fails(self, mutate, needle):
        self.write_gate(mutate)
        self.assertFails(self.build(), needle)
        self.assertEqual(list(self.out.iterdir()), [], "nothing may be emitted on failure")

    def test_payload_byte_flip_after_gate(self):
        p = self.payload / f"rustywx-{VERSION}-x86_64.AppImage.zsync"
        p.write_bytes(p.read_bytes() + b"x")
        self.assertFails(self.build(), "size does not match")
        self.assertEqual(list(self.out.iterdir()), [])

    def test_same_size_substitution(self):
        p = self.payload / f"rustywx-{VERSION}-x86_64.AppImage.zsync"
        data = bytearray(p.read_bytes())
        data[0] ^= 1
        p.write_bytes(bytes(data))
        self.assertFails(self.build(), "sha256 does not match")
        self.assertEqual(list(self.out.iterdir()), [])

    def test_gate_negatives(self):
        def asset(d, name=None):
            return next(a for a in d["assets"] if a["name"] == (name or f"rustywx-{VERSION}-aarch64-apple-darwin.tar.gz"))
        cases = {
            "not passing": (lambda d: d.update({"pass": False}), "not a passing gate"),
            "pass string": (lambda d: d.update({"pass": "true"}), "not a passing gate"),
            "source sha": (lambda d: d.update(source_sha="b" * 40), "source_sha"),
            "helper sha": (lambda d: d.update(helper_sha="b" * 40), "helper_sha"),
            "tag": (lambda d: d.update(tag="v9.9.9"), "tag"),
            "run id": (lambda d: d.update(run_id="43"), "run_id"),
            "artifact digest": (lambda d: d["artifacts"]["build-macos-aarch64"].update(digest="f" * 64), "artifact id/digest"),
            "artifact id": (lambda d: d["artifacts"]["build-macos-aarch64"].update(id="999999"), "artifact id/digest"),
            "missing artifact": (lambda d: d["artifacts"].pop("build-macos-aarch64"), "artifacts must be exactly"),
            "missing asset": (lambda d: d["assets"].remove(asset(d)), "no inventory row"),
            "dup asset": (lambda d: d["assets"].append(dict(asset(d))), "duplicate asset"),
            "wrong job": (lambda d: asset(d).update(job="build-linux-x86_64"), "is from job"),
            "bool size": (lambda d: asset(d).update(size=True), "size does not match"),
            "wrong sha": (lambda d: asset(d).update(sha256="0" * 64), "sha256 does not match"),
            "assets not list": (lambda d: d.update(assets={}), "not a list"),
        }
        for label, (fn, needle) in cases.items():
            with self.subTest(label):
                self.gate_fails(fn, needle)

    def test_gate_extra_rows_ignored(self):
        self.built()  # fixture gate carries an extra pubkey row


class SbomShapeTests(Base):
    def case(self, mutate, needle, name=None):
        r = next(r for r in self.rows if r["name"] == (name or f"rustywx-{VERSION}-x86_64.AppImage.cdx.json"))
        doc = sbom_doc(r, subject_sha=subject_sha(self.payload, r))
        mutate(doc)
        (self.payload / r["name"]).write_text(json.dumps(doc), encoding="utf-8")
        self.write_gate()
        self.assertFails(self.build(), needle)

    def test_negatives(self):
        cases = {
            "unknown spec": (lambda d: d.update(specVersion="9.9"), "specVersion"),
            "missing spec": (lambda d: d.pop("specVersion"), "specVersion"),
            "extra root key": (lambda d: d.update(bogus=1), "unknown top-level"),
            "bad serial": (lambda d: d.update(serialNumber="abc"), "serialNumber"),
            "bad bom version": (lambda d: d.update(version="1"), "BOM version"),
            "unknown meta key": (lambda d: d["metadata"].update(bogus=1), "unknown metadata key"),
            "root no type": (lambda d: d["metadata"]["component"].pop("type"), "component type"),
            "root bad type": (lambda d: d["metadata"]["component"].update(type="widget"), "component type"),
            "component no type": (lambda d: d["components"][0].pop("type"), "component type"),
            "component no name": (lambda d: d["components"][0].pop("name"), "name must be"),
            "component ml in 1.4": (lambda d: (d.update(specVersion="1.4"), d["metadata"].update(tools=[{"name": "cargo-cyclonedx", "version": "0.5.7"}]), d["components"][0].update(type="data")), "component type"),
            "dup bom-ref": (lambda d: d["components"].append(dict(d["components"][0], **{"bom-ref": "a"})) or d["components"][0].update({"bom-ref": "a"}), "duplicate bom-ref"),
            "no components": (lambda d: d.update(components=[]), "no components"),
            "tool no version": (lambda d: d["metadata"]["tools"]["components"][0].pop("version"), "version must be"),
            "tool no name": (lambda d: d["metadata"]["tools"]["components"][0].pop("name"), "name must be"),
            "tool wrong version": (lambda d: d["metadata"]["tools"]["components"][0].update(version="9.9.9"), "producer sbom_tool"),
            "tool wrong name": (lambda d: d["metadata"]["tools"]["components"][0].update(name="syft"), "producer sbom_tool"),
            "tool object in 1.4": (lambda d: d.update(specVersion="1.4"), "needs specVersion >= 1.5"),
            "no tools": (lambda d: d["metadata"].pop("tools"), "missing SBOM tools"),
            "bad property": (lambda d: d["metadata"]["properties"].append({"name": 1}), "invalid metadata property"),
            "bad timestamp": (lambda d: d["metadata"].update(timestamp="yesterday"), "timestamp"),
            # controlled types: wrong JSON types must be a clean FAIL, never a Python exception
            "spec list": (lambda d: d.update(specVersion=["1.5"]), "specVersion"),
            "spec number": (lambda d: d.update(specVersion=1.5), "specVersion"),
            "spec null": (lambda d: d.update(specVersion=None), "specVersion"),
            "metadata list": (lambda d: d.update(metadata=[]), "missing metadata"),
            "metadata.tools string": (lambda d: d["metadata"].update(tools="cargo-cyclonedx"), "wrong JSON type"),
            "metadata.tools.components string": (lambda d: d["metadata"]["tools"].update(components="x"), "must be an array"),
            "metadata.tools.services string": (lambda d: d["metadata"]["tools"].update(services="x"), "must be an array"),
            "tool type list": (lambda d: d["metadata"]["tools"]["components"][0].update(type=[]), "tool component type"),
            "metadata.component string": (lambda d: d["metadata"].update(component="rustywx"), "wrong JSON type"),
            "metadata.properties dict": (lambda d: d["metadata"].update(properties={}), "wrong JSON type"),
            "metadata.timestamp number": (lambda d: d["metadata"].update(timestamp=1), "wrong JSON type"),
            "metadata.authors strings": (lambda d: d["metadata"].update(authors=["me"]), "must be objects"),
            "metadata.lifecycles dict": (lambda d: d["metadata"].update(lifecycles={}), "wrong JSON type"),
            "component type list": (lambda d: d["components"][0].update(type=[]), "component type"),
            "component bom-ref number": (lambda d: d["components"][0].update({"bom-ref": 1}), "bom-ref must be"),
            "nested components string": (lambda d: d["components"][0].update(components="x"), "must be an array"),
            "root no bom-ref": (lambda d: d["metadata"]["component"].pop("bom-ref"), "no bom-ref"),
            "no dependencies": (lambda d: d.pop("dependencies"), "dependencies must be"),
            "empty dependencies": (lambda d: d.update(dependencies=[]), "dependencies must be"),
            "dependencies dict": (lambda d: d.update(dependencies={}), "dependencies must be"),
            "dependency string": (lambda d: d["dependencies"].append("x"), "not an object"),
            "dependency extra key": (lambda d: d["dependencies"][1].update(bogus=1), "not an object"),
            "dependency ref unknown": (lambda d: d["dependencies"].append({"ref": "ghost"}), "not a bom-ref"),
            "dependency ref list": (lambda d: d["dependencies"].append({"ref": ["root"]}), "not a bom-ref"),
            "dependency duplicate": (lambda d: d["dependencies"].append({"ref": "serde"}), "duplicate ref"),
            "dependsOn string": (lambda d: d["dependencies"][0].update(dependsOn="serde"), "must be an array"),
            "dependsOn unknown": (lambda d: d["dependencies"][0].update(dependsOn=["ghost"]), "unknown bom-ref"),
            "dependsOn nested list": (lambda d: d["dependencies"][0].update(dependsOn=[["serde"]]), "unknown bom-ref"),
            "dependsOn dup": (lambda d: d["dependencies"][0].update(dependsOn=["serde", "serde"]), "duplicate dependsOn"),
            "no root dependency": (lambda d: d.update(dependencies=[{"ref": "serde"}]), "no entry for the root"),
            "subject sha wrong": (lambda d: d["metadata"]["properties"][2].update(value="1" * 64), "subject digest"),
            "subject sha missing": (lambda d: d["metadata"]["properties"].pop(2), "subject digest"),
        }
        for label, (fn, needle) in cases.items():
            with self.subTest(label):
                self.case(fn, needle)

    def test_legacy_tools_array_ok(self):
        r = next(r for r in self.rows if r["name"] == f"rustywx-{VERSION}-x86_64.AppImage.cdx.json")
        doc = sbom_doc(r, subject_sha=subject_sha(self.payload, r))
        doc["specVersion"] = "1.4"
        doc["metadata"]["tools"] = [{"vendor": "CycloneDX", "name": "cargo-cyclonedx", "version": "0.5.7"}]
        (self.payload / r["name"]).write_text(json.dumps(doc), encoding="utf-8")
        self.write_gate()
        self.built()

    def test_tool_must_match_its_own_job_facts(self):
        # macOS SBOM stamped with a different tool than facts.jobs.build-macos-aarch64.sbom_tool.
        doc = facts_doc()
        doc["jobs"]["build-macos-aarch64"]["sbom_tool"] = {"name": "cargo-cyclonedx", "version": "0.6.0"}
        self.facts.write_text(json.dumps(doc))
        self.write_gate()
        self.assertFails(self.build(), "producer sbom_tool")

    def test_sbom_source_and_lock_must_match_facts_on_build_and_verify(self):
        for index, needle in ((3, "SBOM source SHA"), (4, "SBOM Cargo.lock SHA-256")):
            with self.subTest(needle=needle):
                r = next(r for r in self.rows if r["kind"] == "sbom")
                doc = sbom_doc(r, subject_sha=subject_sha(self.payload, r))
                doc["metadata"]["properties"][index]["value"] = "9" * (40 if index == 3 else 64)
                path = self.payload / r["name"]
                original = path.read_bytes()
                path.write_text(json.dumps(doc))
                self.write_gate()
                self.assertFails(self.build(), needle)
                path.write_bytes(original)
                self.write_gate()
                self.built()
                (self.out / r["name"]).write_text(json.dumps(doc))
                self.rewrite_sums()
                self.assertFails(self.verify(), needle)
                for item in self.out.iterdir():
                    item.unlink()

    def test_verify_rejects_tool_mismatch_after_build(self):
        self.built()
        name = f"rustywx-{VERSION}-aarch64-apple-darwin.cdx.json"
        r = next(r for r in self.rows if r["name"] == name)
        doc = sbom_doc(r, subject_sha=subject_sha(self.payload, r))
        doc["metadata"]["tools"]["components"][0]["version"] = "0.0.1"
        (self.out / name).write_text(json.dumps(doc), encoding="utf-8")
        self.rewrite_sums()
        self.assertFails(self.verify(), "producer sbom_tool")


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
        (self.out / "evidence.json").write_bytes(json.dumps(ev).encode())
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
        (self.out / "SHA256SUMS.subjects").write_bytes(b"")
        self.assertFails(self.verify(), "SHA256SUMS.subjects")

    def test_subjects_must_be_regular_file(self):
        self.built()
        subj = self.out / "SHA256SUMS.subjects"
        subj.unlink()
        subj.mkdir()
        self.assertFails(self.verify(), "not a regular file")
        subj.rmdir()
        try:
            subj.symlink_to(self.out / "SHA256SUMS")
        except (OSError, NotImplementedError):
            self.skipTest("symlinks unavailable (Windows without privilege)")
        self.assertFails(self.verify(), "not a regular file")

    def test_subjects_optional(self):
        self.built()
        (self.out / "SHA256SUMS.subjects").unlink()
        self.assertEqual(self.verify()[0], 0)

    def test_pass_states_trust_boundary(self):
        self.built()
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            self.assertEqual(re_.main(["verify", "--version", VERSION, "--manifest", str(MANIFEST), "--dir", str(self.out)]), 0)
        self.assertIn("authenticity is not checked", out.getvalue())

    def test_consistent_replacement_passes_local_verify(self):
        # Documents the trust boundary: a wholly regenerated, self-consistent set verifies locally.
        # Only authenticating SHA256SUMS (attestation/signature) can tell it from the real release.
        (self.payload / f"rustywx-{VERSION}-x86_64.AppImage.zsync").write_bytes(b"forged\n")
        self.write_gate()
        self.built()
        self.assertEqual(self.verify()[0], 0)



class CliTests(unittest.TestCase):
    def test_usage_error_exit_2(self):
        with contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit) as cm:
            re_.main(["verify"])
        self.assertEqual(cm.exception.code, 2)


if __name__ == "__main__":
    unittest.main()
