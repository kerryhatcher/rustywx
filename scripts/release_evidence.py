#!/usr/bin/env python3
"""Offline release-evidence stage (#47): SHA256SUMS + evidence.json.

Standalone, stdlib only, no network, no secrets, no attestation. It freezes
16 verified payloads (10 assets + 6 SBOMs) and writes:

  evidence.json         producer/source/helper/toolchain facts bound to files
  SHA256SUMS            17 rows: the 16 payloads + evidence.json
  SHA256SUMS.subjects   18 rows: SHA256SUMS' rows + SHA256SUMS (internal only;
                        the future attest step feeds this to subject-checksums)

No digest is circular. evidence.json never holds its own digest or the digest
of SHA256SUMS, and SHA256SUMS never lists itself. Output is deterministic:
sorted keys, LC_ALL=C file order, LF endings, no timestamps.

SBOM contract (the future SBOM integration must stamp these): CycloneDX JSON
whose metadata.component is rustywx@VERSION, and whose metadata.properties
include rustywx:target (the target triple of the producing build job) and
rustywx:subject (the exact file the SBOM describes). A swapped or mislabelled
SBOM therefore fails even when its own bytes are well formed.

  release_evidence.py build  --version V --manifest M --facts F --payload DIR --out DIR
  release_evidence.py verify --version V --manifest M --dir DIR [--file NAME]

verify without --file checks the full set. verify --file NAME checks only that
one file against SHA256SUMS (which is still parsed and shape-checked in full).
Exit 0 = ok, 1 = verification failure ("FAIL: reason"), 2 = usage error.
"""

import argparse
import hashlib
import json
import pathlib
import re
import sys
import tarfile
import zipfile

SUMS = "SHA256SUMS"
SUBJECTS = "SHA256SUMS.subjects"
EVIDENCE = "evidence.json"
EVIDENCE_SCHEMA = "rustywx-release-evidence/1"
FACTS_SCHEMA = "rustywx-release-facts/1"
N_PAYLOADS = 16
N_SBOMS = 6

JOB_TARGET = {
    "build-linux-x86_64": "x86_64-unknown-linux-gnu",
    "build-linux-aarch64": "aarch64-unknown-linux-gnu",
    "build-macos-aarch64": "aarch64-apple-darwin",
    "build-windows-x86_64": "x86_64-pc-windows-msvc",
}
HEX64 = re.compile(r"^[0-9a-f]{64}$")
HEX40 = re.compile(r"^[0-9a-f]{40}$")
VERSION_RE = re.compile(r"^[0-9]+\.[0-9]+\.[0-9]+$")
NAME_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]*$")
POS_INT = re.compile(r"^[1-9][0-9]{0,18}$")
SUM_LINE = re.compile(r"^([0-9a-f]{64})  ([A-Za-z0-9][A-Za-z0-9._-]*)\n$")


class Fail(Exception):
    pass


def need(cond, msg):
    if not cond:
        raise Fail(msg)


# ── helpers ────────────────────────────────────────────────────────────────
def sha256_file(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def c_sorted(names):
    return sorted(names, key=lambda n: n.encode("utf-8"))


def regular(path, what):
    need(path.is_file() and not path.is_symlink(), f"{what} is missing or not a regular file: {path.name}")


def list_dir(d):
    need(d.is_dir() and not d.is_symlink(), f"not a directory: {d}")
    return {p.name: p for p in d.iterdir()}


def canonical(obj):
    return (json.dumps(obj, indent=2, sort_keys=True, ensure_ascii=True) + "\n").encode("ascii")


def strict_json(path, what):
    def no_dupes(pairs):
        keys = [k for k, _ in pairs]
        need(len(keys) == len(set(keys)), f"{what}: duplicate JSON key")
        return dict(pairs)

    def bad_const(c):
        raise Fail(f"{what}: non-finite JSON number {c}")

    try:
        text = path.read_bytes().decode("utf-8")
        return json.loads(text, object_pairs_hook=no_dupes, parse_constant=bad_const)
    except (UnicodeDecodeError, ValueError) as e:
        raise Fail(f"{what}: invalid JSON ({e})") from None


def exact_keys(obj, keys, what):
    need(isinstance(obj, dict), f"{what}: not an object")
    need(set(obj) == set(keys), f"{what}: keys must be exactly {sorted(keys)}, got {sorted(obj)}")


# ── manifest ───────────────────────────────────────────────────────────────
def load_manifest(path, version):
    """Return ordered rows [{name, job, target, kind, sbom_of}], strictly checked."""
    need(VERSION_RE.match(version or ""), f"invalid version: {version!r}")
    raw = pathlib.Path(path).read_bytes()
    need(b"\r" not in raw, "manifest has CR characters")
    rows, seen = [], set()
    for no, line in enumerate(raw.decode("utf-8").split("\n"), 1):
        if not line or line.startswith("#"):
            continue
        need(line == line.strip() and "  " not in line and "\t" not in line, f"manifest line {no}: bad whitespace")
        parts = line.replace("@VERSION@", version).split(" ")
        need(len(parts) in (2, 3), f"manifest line {no}: expected 2 or 3 fields")
        job, name = parts[0], parts[1]
        need(job in JOB_TARGET, f"manifest line {no}: unknown build job {job}")
        need(NAME_RE.match(name), f"manifest line {no}: bad file name {name!r}")
        need(name not in seen, f"manifest line {no}: duplicate file {name}")
        seen.add(name)
        sbom_of = None
        if len(parts) == 3:
            need(parts[2].startswith("sbom-of="), f"manifest line {no}: unknown column {parts[2]!r}")
            sbom_of = parts[2][len("sbom-of="):]
        rows.append({"name": name, "job": job, "target": JOB_TARGET[job], "sbom_of": sbom_of, "kind": kind_of(name)})
        need((rows[-1]["kind"] == "sbom") == (sbom_of is not None), f"manifest line {no}: sbom-of= is required on .cdx.json rows only")
    need(len(rows) == N_PAYLOADS, f"manifest must list exactly {N_PAYLOADS} files, has {len(rows)}")
    by_name = {r["name"]: r for r in rows}
    need(SUMS not in by_name and EVIDENCE not in by_name and SUBJECTS not in by_name, "manifest lists a reserved file")
    subjects_seen = set()
    for r in rows:
        if r["kind"] != "sbom":
            continue
        subj = by_name.get(r["sbom_of"])
        need(subj is not None and subj["kind"] in ("archive", "appimage"), f"{r['name']}: sbom-of target is not a binary-bearing file")
        need(subj["job"] == r["job"], f"{r['name']}: SBOM and subject are in different build jobs")
        need(r["sbom_of"] not in subjects_seen, f"{r['sbom_of']}: more than one SBOM")
        subjects_seen.add(r["sbom_of"])
        stem = r["name"][: -len(".cdx.json")]
        need(subj["name"] in (stem + ".tar.gz", stem + ".zip", stem), f"{r['name']}: name does not match its subject {subj['name']}")
    need(sum(r["kind"] == "sbom" for r in rows) == N_SBOMS, f"manifest must list exactly {N_SBOMS} SBOMs")
    for r in rows:
        if r["kind"] == "appimage":
            need(r["name"] + ".cdx.json" in by_name, f"{r['name']}: no SBOM")
        if r["kind"] == "archive":
            stem = re.sub(r"\.(tar\.gz|zip)$", "", r["name"])
            need(stem + ".cdx.json" in by_name, f"{r['name']}: no SBOM")
    return rows


def kind_of(name):
    for suffix, kind in ((".cdx.json", "sbom"), (".AppImage.zsync", "zsync"), (".AppImage.sha256", "appimage-sha256"),
                         (".AppImage", "appimage"), (".tar.gz", "archive"), (".zip", "archive")):
        if name.endswith(suffix):
            return kind
    raise Fail(f"unrecognised file kind: {name}")


# ── payload validation ─────────────────────────────────────────────────────
def validate_payloads(rows, version, entries):
    """Check names, types and contents of the 16 payloads in {name: path}."""
    expected = {r["name"] for r in rows}
    missing = c_sorted(expected - set(entries))
    extra = c_sorted(set(entries) - expected)
    need(not missing, f"missing payload: {', '.join(missing)}")
    need(not extra, f"unexpected payload: {', '.join(extra)}")
    paths = {}
    for r in rows:
        p = entries[r["name"]]
        regular(p, "payload")
        need(p.stat().st_size > 0, f"empty payload: {r['name']}")
        paths[r["name"]] = p
    for r in rows:
        p = paths[r["name"]]
        if r["kind"] == "archive":
            check_archive(p, r, version)
        elif r["kind"] == "appimage-sha256":
            app = r["name"][: -len(".sha256")]
            want = f"{sha256_file(paths[app])}  {app}\n"
            need(p.read_text(encoding="utf-8", errors="replace") == want, f"{r['name']}: does not name and match {app}")
        elif r["kind"] == "sbom":
            check_sbom(p, r, version)
    return paths


def check_archive(path, row, version):
    stem = re.sub(r"\.(tar\.gz|zip)$", "", row["name"])
    exe = "rustywx.exe" if row["name"].endswith(".zip") else "rustywx"
    want = f"{stem}/{exe}"
    try:
        if row["name"].endswith(".zip"):
            with zipfile.ZipFile(path) as z:
                names = z.namelist()
        else:
            with tarfile.open(path, "r:gz") as t:
                names = t.getnames()
    except (tarfile.TarError, zipfile.BadZipFile, OSError, EOFError) as e:
        raise Fail(f"{row['name']}: unreadable archive ({e})") from None
    need(want in names, f"{row['name']}: archive lacks {want}")
    need(all(n == stem or n.startswith(stem + "/") for n in names), f"{row['name']}: archive member outside {stem}/")


def check_sbom(path, row, version):
    name = row["name"]
    doc = strict_json(path, name)
    need(isinstance(doc, dict) and doc.get("bomFormat") == "CycloneDX", f"{name}: bomFormat is not CycloneDX")
    need(isinstance(doc.get("specVersion"), str) and doc["specVersion"], f"{name}: missing specVersion")
    meta = doc.get("metadata")
    need(isinstance(meta, dict), f"{name}: missing metadata")
    comp = meta.get("component")
    need(isinstance(comp, dict) and comp.get("name") == "rustywx", f"{name}: root component is not rustywx")
    need(comp.get("version") == version, f"{name}: root version {comp.get('version')!r} is not {version}")
    tools = meta.get("tools")
    tool_list = tools.get("components") if isinstance(tools, dict) else tools
    need(isinstance(tool_list, list) and tool_list and all(isinstance(t, dict) and t.get("name") for t in tool_list),
         f"{name}: missing SBOM tool name")
    props = meta.get("properties")
    need(isinstance(props, list), f"{name}: missing metadata.properties")
    got = {}
    for p in props:
        if isinstance(p, dict) and isinstance(p.get("name"), str) and p["name"].startswith("rustywx:"):
            need(p["name"] not in got, f"{name}: duplicate property {p['name']}")
            got[p["name"]] = p.get("value")
    need(got.get("rustywx:target") == row["target"], f"{name}: SBOM target {got.get('rustywx:target')!r} is not {row['target']}")
    need(got.get("rustywx:subject") == row["sbom_of"], f"{name}: SBOM describes {got.get('rustywx:subject')!r}, not {row['sbom_of']}")
    comps = doc.get("components")
    need(isinstance(comps, list) and comps, f"{name}: no components")


# ── facts ──────────────────────────────────────────────────────────────────
JOB_KEYS = ("target", "runner", "image_os", "image_version", "artifact_id", "artifact_digest", "rustc_vv", "cargo_v", "sbom_tool")
PROFILE_KEYS = ("name", "opt-level", "lto", "codegen-units", "strip")


def check_facts(facts, version, rows):
    exact_keys(facts, ("schema", "tag", "version", "source_sha", "helper_sha", "producer", "cargo_lock_sha256",
                       "cargo_auditable", "profile", "features", "jobs"), "facts")
    need(facts["schema"] == FACTS_SCHEMA, "facts: wrong schema")
    need(facts["version"] == version, "facts: version mismatch")
    need(facts["tag"] == f"v{version}", "facts: tag does not match version")
    need(isinstance(facts["source_sha"], str) and HEX40.match(facts["source_sha"]), "facts: invalid source_sha")
    need(isinstance(facts["helper_sha"], str) and HEX40.match(facts["helper_sha"]), "facts: invalid helper_sha")
    need(isinstance(facts["cargo_lock_sha256"], str) and HEX64.match(facts["cargo_lock_sha256"]), "facts: invalid cargo_lock_sha256")
    need(isinstance(facts["cargo_auditable"], str) and re.match(r"^[0-9]+\.[0-9]+\.[0-9]+$", facts["cargo_auditable"]),
         "facts: invalid cargo_auditable version")
    prod = facts["producer"]
    exact_keys(prod, ("repository", "workflow", "run_id", "run_attempt"), "facts.producer")
    need(isinstance(prod["repository"], str) and re.match(r"^[A-Za-z0-9._-]+/[A-Za-z0-9._-]+$", prod["repository"]), "facts: invalid repository")
    need(isinstance(prod["workflow"], str) and re.match(r"^\.github/workflows/[A-Za-z0-9._-]+\.ya?ml$", prod["workflow"]), "facts: invalid workflow path")
    for k in ("run_id", "run_attempt"):
        need(isinstance(prod[k], str) and POS_INT.match(prod[k]), f"facts: invalid {k}")
    exact_keys(facts["profile"], PROFILE_KEYS, "facts.profile")
    need(all(isinstance(v, str) and v for v in facts["profile"].values()), "facts: profile values must be non-empty strings")
    need(facts["features"] == [], "facts: features must be [] (default feature set)")
    jobs = facts["jobs"]
    need(isinstance(jobs, dict) and set(jobs) == set(JOB_TARGET), f"facts: jobs must be exactly {sorted(JOB_TARGET)}")
    seen_art = set()
    for job, j in jobs.items():
        exact_keys(j, JOB_KEYS, f"facts.jobs.{job}")
        need(j["target"] == JOB_TARGET[job], f"facts.jobs.{job}: target is not {JOB_TARGET[job]}")
        for k in ("runner", "image_os", "image_version"):
            need(isinstance(j[k], str) and j[k].strip() == j[k] and j[k], f"facts.jobs.{job}: invalid {k}")
        need(isinstance(j["artifact_id"], str) and POS_INT.match(j["artifact_id"]), f"facts.jobs.{job}: invalid artifact_id")
        need(j["artifact_id"] not in seen_art, f"facts.jobs.{job}: duplicate artifact_id")
        seen_art.add(j["artifact_id"])
        need(isinstance(j["artifact_digest"], str) and HEX64.match(j["artifact_digest"]), f"facts.jobs.{job}: invalid artifact_digest")
        check_toolchain(job, j)
        exact_keys(j["sbom_tool"], ("name", "version"), f"facts.jobs.{job}.sbom_tool")
        need(all(isinstance(v, str) and v for v in j["sbom_tool"].values()), f"facts.jobs.{job}: empty sbom_tool field")
    return facts


def check_toolchain(job, j):
    rv = j["rustc_vv"]
    need(isinstance(rv, str) and rv.endswith("\n") and "\r" not in rv, f"facts.jobs.{job}: rustc_vv must be LF text from `rustc -vV`")
    lines = rv.rstrip("\n").split("\n")
    m = re.match(r"^rustc ([0-9]+\.[0-9]+\.[0-9]+)(?:-[A-Za-z0-9.]+)? \([0-9a-f]{9,40} [0-9]{4}-[0-9]{2}-[0-9]{2}\)$", lines[0])
    need(m, f"facts.jobs.{job}: rustc_vv first line is not `rustc X.Y.Z (hash date)`")
    kv = dict(line.split(": ", 1) for line in lines[1:] if ": " in line)
    need(kv.get("host") == j["target"], f"facts.jobs.{job}: rustc host {kv.get('host')!r} is not the build target {j['target']}")
    need(kv.get("release", "").split("-")[0] == m.group(1), f"facts.jobs.{job}: rustc release disagrees with its version line")
    need(isinstance(j["cargo_v"], str) and re.match(r"^cargo [0-9]+\.[0-9]+\.[0-9]+(?:-[A-Za-z0-9.]+)? \(.+\)$", j["cargo_v"]),
         f"facts.jobs.{job}: cargo_v is not `cargo X.Y.Z (...)`")


# ── evidence + sums ────────────────────────────────────────────────────────
def render_evidence(facts, rows, paths):
    sbom_for = {r["sbom_of"]: r["name"] for r in rows if r["sbom_of"]}
    files = []
    for r in rows:
        e = {"name": r["name"], "sha256": sha256_file(paths[r["name"]]), "size": paths[r["name"]].stat().st_size,
             "kind": r["kind"], "build_job": r["job"], "target": r["target"]}
        if r["kind"] == "sbom":
            e["sbom_of"] = r["sbom_of"]
        elif r["name"] in sbom_for:
            e["sbom"] = {"name": sbom_for[r["name"]], "sha256": sha256_file(paths[sbom_for[r["name"]]])}
        files.append(e)
    files.sort(key=lambda e: e["name"].encode("utf-8"))
    ev = {
        "schema": EVIDENCE_SCHEMA,
        "release": {"tag": facts["tag"], "version": facts["version"], "source_sha": facts["source_sha"],
                    "helper_sha": facts["helper_sha"], "cargo_lock_sha256": facts["cargo_lock_sha256"]},
        "producer": facts["producer"],
        "build": {"profile": facts["profile"], "features": facts["features"], "cargo_auditable": facts["cargo_auditable"]},
        "jobs": facts["jobs"],
        "files": files,
    }
    return canonical(ev)


def sums_text(pairs):
    return "".join(f"{digest}  {name}\n" for name, digest in sorted(pairs, key=lambda p: p[0].encode("utf-8")))


def cmd_build(a):
    rows = load_manifest(a.manifest, a.version)
    facts = check_facts(strict_json(pathlib.Path(a.facts), "facts"), a.version, rows)
    paths = validate_payloads(rows, a.version, list_dir(pathlib.Path(a.payload)))
    out = pathlib.Path(a.out)
    need(out.is_dir() and not out.is_symlink() and not any(out.iterdir()), "--out must be an existing empty directory")
    ev = render_evidence(facts, rows, paths)
    (out / EVIDENCE).write_bytes(ev)
    pairs = [(r["name"], sha256_file(paths[r["name"]])) for r in rows] + [(EVIDENCE, hashlib.sha256(ev).hexdigest())]
    need(len(pairs) == N_PAYLOADS + 1, "internal: SHA256SUMS must have 17 rows")
    sums = sums_text(pairs).encode("ascii")
    (out / SUMS).write_bytes(sums)
    subj = sums_text(pairs + [(SUMS, hashlib.sha256(sums).hexdigest())]).encode("ascii")
    need(subj.count(b"\n") == N_PAYLOADS + 2, "internal: subjects must have 18 rows")
    (out / SUBJECTS).write_bytes(subj)
    for r in rows:
        (out / r["name"]).write_bytes(paths[r["name"]].read_bytes())
    print(f"ok: wrote {EVIDENCE}, {SUMS} (17 rows), {SUBJECTS} (18 subjects) and {N_PAYLOADS} payloads")


# ── verify ─────────────────────────────────────────────────────────────────
def parse_sums(path, expected_names):
    raw = path.read_bytes()
    need(b"\r" not in raw, f"{SUMS}: CR characters (CRLF) are not allowed")
    need(raw.endswith(b"\n") and raw.strip(), f"{SUMS}: empty or missing final newline")
    try:
        text = raw.decode("ascii")
    except UnicodeDecodeError:
        raise Fail(f"{SUMS}: non-ASCII bytes") from None
    out = {}
    order = []
    for no, line in enumerate(text.splitlines(keepends=True), 1):
        m = SUM_LINE.match(line)
        need(m, f"{SUMS} line {no}: malformed (need '<64 lowercase hex>  <basename>')")
        digest, name = m.groups()
        need(name not in out, f"{SUMS} line {no}: duplicate entry {name}")
        need(name != SUMS, f"{SUMS} line {no}: lists itself")
        out[name] = digest
        order.append(name)
    need(order == c_sorted(order), f"{SUMS}: rows are not in LC_ALL=C order")
    missing = c_sorted(expected_names - set(out))
    extra = c_sorted(set(out) - expected_names)
    need(not missing, f"{SUMS}: missing row: {', '.join(missing)}")
    need(not extra, f"{SUMS}: unlisted file row: {', '.join(extra)}")
    return out


def cmd_verify(a):
    rows = load_manifest(a.manifest, a.version)
    d = pathlib.Path(a.dir)
    entries = list_dir(d)
    expected = {r["name"] for r in rows} | {EVIDENCE}
    need(SUMS in entries, f"missing {SUMS}")
    regular(entries[SUMS], SUMS)
    sums = parse_sums(d / SUMS, expected)
    if a.file is not None:
        name = a.file
        need(NAME_RE.match(name) and "/" not in name, f"--file must be a bare file name: {name!r}")
        need(name in sums, f"{name}: not listed in {SUMS}")
        need(name in entries, f"{name}: file is missing")
        regular(entries[name], name)
        need(sha256_file(entries[name]) == sums[name], f"{name}: sha256 mismatch")
        print(f"ok: {name} matches {SUMS}")
        return
    extra = c_sorted(set(entries) - expected - {SUMS, SUBJECTS})
    need(not extra, f"unexpected file in release set: {', '.join(extra)}")
    for name in c_sorted(expected):
        need(name in entries, f"{name}: file is missing")
        regular(entries[name], name)
        need(sha256_file(entries[name]) == sums[name], f"{name}: sha256 mismatch")
    paths = validate_payloads(rows, a.version, {r["name"]: entries[r["name"]] for r in rows})
    check_evidence(d / EVIDENCE, a.version, rows, paths)
    if SUBJECTS in entries:
        want = sums_text(list(sums.items()) + [(SUMS, sha256_file(d / SUMS))]).encode("ascii")
        need((d / SUBJECTS).read_bytes() == want, f"{SUBJECTS}: does not equal SHA256SUMS rows + SHA256SUMS")
    print(f"ok: full set verified ({len(sums)} files in {SUMS}, evidence.json consistent)")


def check_evidence(path, version, rows, paths):
    raw = path.read_bytes()
    ev = strict_json(path, EVIDENCE)
    exact_keys(ev, ("schema", "release", "producer", "build", "jobs", "files"), EVIDENCE)
    need(ev["schema"] == EVIDENCE_SCHEMA, f"{EVIDENCE}: wrong schema")
    need(canonical(ev) == raw, f"{EVIDENCE}: not in canonical form (sorted keys, 2-space indent, LF)")
    rel = ev["release"]
    exact_keys(rel, ("tag", "version", "source_sha", "helper_sha", "cargo_lock_sha256"), f"{EVIDENCE}.release")
    facts = {"schema": FACTS_SCHEMA, "tag": rel["tag"], "version": rel["version"], "source_sha": rel["source_sha"],
             "helper_sha": rel["helper_sha"], "producer": ev["producer"], "cargo_lock_sha256": rel["cargo_lock_sha256"],
             "cargo_auditable": ev["build"].get("cargo_auditable") if isinstance(ev["build"], dict) else None,
             "profile": ev["build"].get("profile") if isinstance(ev["build"], dict) else None,
             "features": ev["build"].get("features") if isinstance(ev["build"], dict) else None, "jobs": ev["jobs"]}
    exact_keys(ev["build"], ("profile", "features", "cargo_auditable"), f"{EVIDENCE}.build")
    check_facts(facts, version, rows)
    need(raw == render_evidence(facts, rows, paths), f"{EVIDENCE}: file table does not match the payload bytes")


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    sub = ap.add_subparsers(dest="cmd", required=True)
    b = sub.add_parser("build")
    for k in ("version", "manifest", "facts", "payload", "out"):
        b.add_argument(f"--{k}", required=True)
    v = sub.add_parser("verify")
    for k in ("version", "manifest", "dir"):
        v.add_argument(f"--{k}", required=True)
    v.add_argument("--file")
    a = ap.parse_args(argv)
    try:
        (cmd_build if a.cmd == "build" else cmd_verify)(a)
    except Fail as e:
        print(f"FAIL: {e}", file=sys.stderr)
        return 1
    except OSError as e:
        print(f"FAIL: {e}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
