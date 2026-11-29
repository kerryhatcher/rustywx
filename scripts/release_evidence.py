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
that passes the STRUCTURAL checks here (string specVersion 1.4/1.5/1.6, typed
metadata members, known component types, tools with name and version,
dependencies whose refs all name a bom-ref in the document). This is not full
CycloneDX schema conformance: no official validator runs here. The SBOM's
metadata.component is rustywx@VERSION with a bom-ref and a dependencies entry.
Its metadata.tools contains the producing job's facts.jobs.<job>.sbom_tool
(name + version), and its metadata.properties include rustywx:target (the
target triple of the producing build job), rustywx:subject (the exact file
the SBOM describes), rustywx:source-sha and rustywx:cargo-lock-sha256
(matching the checked evidence facts), and rustywx:subject-sha256 (that file's
sha256). A swapped or mislabelled SBOM fails even when its own bytes are well
formed.

Archives must hold only regular files and directories under <stem>/, with
safe names, and exactly one non-empty regular executable <stem>/rustywx
(rustywx.exe in zips). SHA256SUMS.subjects is optional in verify; when
present it must be a regular file with exactly the derived bytes.

Trusted inputs. `build` runs after the #41 gate and refuses to emit anything
unless every payload's bytes (size + sha256) match the trusted gate inventory
(gate.json: pass=true, same version/tag/source/helper/run, same per-job
artifact id + digest, and one asset row per manifest file). The gate file and
the facts are trusted inputs; this script does not authenticate them.

Trust boundary of `verify`. verify proves LOCAL CONSISTENCY ONLY: the files in
DIR agree with SHA256SUMS, evidence.json agrees with the payload bytes, and
the payloads are well formed. SHA256SUMS is plain text: anyone who can replace
the files can also replace SHA256SUMS and evidence.json, and both verify modes
(full set and --file) will still pass. Release authenticity needs SHA256SUMS
authenticated out of band (its attestation or a signature, checked by a
separate tool, e.g. `gh attestation verify`) and the manifest, this script and
the producer facts trusted. Without that, a passing verify says "these files
match each other", not "these files came from the release workflow".

  release_evidence.py build  --version V --manifest M --facts F --gate G --payload DIR --out DIR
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
import stat
import tarfile
import zipfile
import zlib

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
    try:
        text = raw.decode("utf-8")
    except UnicodeDecodeError:
        raise Fail("manifest is not valid UTF-8") from None
    rows, seen = [], set()
    for no, line in enumerate(text.split("\n"), 1):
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
        if r["kind"] == "appimage-sha256":
            image = by_name.get(r["name"].removesuffix(".sha256"))
            need(image is not None and image["job"] == r["job"],
                 f"{r['name']}: no matching AppImage in the build job")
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
def validate_payloads(rows, version, entries, facts):
    """Check names, types and contents of the 16 payloads in {name: path}."""
    jobs = facts["jobs"]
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
            want = f"{sha256_file(paths[app])}  {app}\n".encode("ascii")
            need(p.read_bytes() == want, f"{r['name']}: does not name and match {app} byte for byte")
        elif r["kind"] == "sbom":
            check_sbom(p, r, version, jobs[r["job"]]["sbom_tool"], sha256_file(paths[r["sbom_of"]]), facts["source_sha"], facts["cargo_lock_sha256"])
    return paths


def safe_member(name, stem, what):
    need(isinstance(name, str) and name, f"{what}: empty member name")
    need(not any(ord(c) < 0x20 or ord(c) == 0x7F for c in name), f"{what}: control character in member name")
    need("\\" not in name and ":" not in name and not name.startswith("/"), f"{what}: unsafe member name {name!r}")
    parts = name[:-1].split("/") if name.endswith("/") else name.split("/")
    need(all(p not in ("", ".", "..") for p in parts), f"{what}: unsafe member name {name!r}")
    need(parts[0] == stem, f"{what}: archive member outside {stem}/: {name!r}")
    return "/".join(parts)


def check_gzip(path, what):
    """Decompress the whole file as exactly one gzip member.

    zlib checks the CRC-32 and ISIZE trailer, so a truncated stream, a damaged
    trailer or a bad deflate block fails. Bytes after the member (including a
    second member or padding) are rejected. tarfile alone never reads to the end.
    """
    d = zlib.decompressobj(wbits=zlib.MAX_WBITS | 16)
    with open(path, "rb") as f:
        while True:
            chunk = f.read(1 << 20)
            if not chunk:
                break
            need(not d.eof, f"{what}: data after the end of the gzip stream")
            buf = chunk
            while buf and not d.eof:
                d.decompress(buf, 1 << 20)  # bounded output per step
                buf = d.unconsumed_tail
    need(d.eof, f"{what}: truncated gzip stream (no valid trailer)")
    need(not d.unused_data, f"{what}: data after the end of the gzip stream")


def check_archive(path, row, version):
    what = row["name"]
    is_zip = what.endswith(".zip")
    stem = re.sub(r"\.(tar\.gz|zip)$", "", what)
    exe = "rustywx.exe" if is_zip else "rustywx"
    want = f"{stem}/{exe}"
    seen, regular_files, exe_ok = set(), set(), False
    try:
        if is_zip:
            with zipfile.ZipFile(path) as z:
                for i in z.infolist():
                    raw_name = i.orig_filename
                    need("\0" not in raw_name, f"{what}: NUL in ZIP member name")
                    member = raw_name.replace("\\", "/")
                    key = safe_member(member, stem, what)
                    is_dir = member.endswith("/")
                    need(key not in seen, f"{what}: duplicate member {key}")
                    seen.add(key)
                    need(not i.flag_bits & 0x1, f"{what}: encrypted member {key}")
                    need(not i.flag_bits & 0x60, f"{what}: unsupported ZIP member flags for {key}")
                    need(i.compress_type in (zipfile.ZIP_STORED, zipfile.ZIP_DEFLATED),
                         f"{what}: unsupported ZIP compression for {key}")
                    if not is_dir:
                        regular_files.add(key)
                    unix = i.external_attr >> 16 if i.create_system == 3 else 0
                    if unix:
                        kind = stat.S_IFMT(unix)
                        need(kind in ((stat.S_IFDIR,) if is_dir else (stat.S_IFREG,)), f"{what}: non-regular member {key}")
                    if key == want:
                        need(not is_dir and i.file_size > 0, f"{what}: {want} is not a non-empty regular file")
                        exe_ok = True
                need(z.testzip() is None, f"{what}: corrupt zip member")
        else:
            check_gzip(path, what)
            with tarfile.open(path, "r:gz") as t:
                for m in t:
                    key = safe_member(m.name, stem, what)
                    need(key not in seen, f"{what}: duplicate member {key}")
                    seen.add(key)
                    need(m.isreg() or m.isdir(), f"{what}: non-regular member {key}")
                    if m.isreg():
                        regular_files.add(key)
                    if key == want:
                        need(m.isreg() and m.size > 0 and m.mode & 0o111, f"{what}: {want} is not a non-empty executable regular file")
                        exe_ok = True
                # tarfile stops before checking the standard end records.
                t.fileobj.seek(t.offset)
                end = bytes(2 * tarfile.BLOCKSIZE)
                need(t.fileobj.read(len(end)) == end, f"{what}: missing TAR end records")
                while padding := t.fileobj.read(1 << 20):
                    need(not padding.strip(b"\0"), f"{what}: nonzero data after TAR end records")
    except (tarfile.TarError, zipfile.BadZipFile, OSError, EOFError, UnicodeError, zlib.error) as e:
        raise Fail(f"{what}: unreadable archive ({e})") from None
    for key in seen:
        for parent in pathlib.PurePosixPath(key).parents:
            need(str(parent) not in regular_files, f"{what}: member {parent} is both a file and a parent directory")
    need(exe_ok, f"{what}: archive lacks {want}")


CDX_SPECS = {
    "1.4": {"application", "framework", "library", "container", "operating-system", "device", "firmware", "file"},
    "1.5": {"application", "framework", "library", "container", "platform", "operating-system", "device", "device-driver",
            "firmware", "file", "machine-learning-model", "data"},
    "1.6": {"application", "framework", "library", "container", "platform", "operating-system", "device", "device-driver",
            "firmware", "file", "machine-learning-model", "data", "cryptographic-asset"},
}
CDX_ROOT_KEYS = {"$schema", "bomFormat", "specVersion", "serialNumber", "version", "metadata", "components", "services",
                 "externalReferences", "dependencies", "compositions", "vulnerabilities", "annotations", "formulation",
                 "properties", "signature", "declarations", "definitions"}
CDX_META_KEYS = {"timestamp", "lifecycles", "tools", "authors", "component", "manufacture", "manufacturer", "supplier",
                 "licenses", "properties"}
SERIAL_RE = re.compile(r"^urn:uuid:[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$")


META_TYPES = {"timestamp": str, "lifecycles": list, "tools": (list, dict), "authors": list, "component": dict,
              "manufacture": dict, "manufacturer": dict, "supplier": dict, "licenses": list, "properties": list}
DEP_KEYS = {"ref", "dependsOn", "provides"}
TS_RE = re.compile(r"^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}(\.[0-9]+)?(Z|[+-][0-9]{2}:[0-9]{2})$")


def str_field(obj, key, what, required=True):
    v = obj.get(key)
    if v is None and not required:
        return None
    need(isinstance(v, str) and v.strip() == v and v, f"{what}: {key} must be a non-empty string")
    return v


def check_cdx_component(c, types, refs, what):
    need(isinstance(c, dict), f"{what}: not an object")
    t = c.get("type")
    need(isinstance(t, str) and t in types, f"{what}: component type {t!r} is not valid for this specVersion")
    str_field(c, "name", what)
    str_field(c, "version", what, required=False)
    ref = c.get("bom-ref")
    if ref is not None:
        need(isinstance(ref, str) and ref, f"{what}: bom-ref must be a non-empty string")
        need(ref not in refs, f"{what}: duplicate bom-ref {ref}")
        refs.add(ref)
    sub = c.get("components")
    if sub is not None:
        need(isinstance(sub, list), f"{what}: components must be an array")
        for i, s in enumerate(sub):
            check_cdx_component(s, types, refs, f"{what}.components[{i}]")


def check_cdx_dependencies(deps, refs, root_ref, name):
    need(isinstance(deps, list) and deps, f"{name}: dependencies must be a non-empty array")
    seen = set()
    for i, d in enumerate(deps):
        w = f"{name}: dependencies[{i}]"
        need(isinstance(d, dict) and set(d) <= DEP_KEYS, f"{w}: not an object with ref/dependsOn/provides")
        ref = d.get("ref")
        need(isinstance(ref, str) and ref in refs, f"{w}: ref {ref!r} is not a bom-ref in this SBOM")
        need(ref not in seen, f"{w}: duplicate ref {ref}")
        seen.add(ref)
        for key in ("dependsOn", "provides"):
            targets = d.get(key, [])
            need(isinstance(targets, list), f"{w}: {key} must be an array")
            need(all(isinstance(t, str) and t in refs for t in targets), f"{w}: {key} names an unknown bom-ref")
            need(len(set(targets)) == len(targets), f"{w}: duplicate {key} entry")
    need(root_ref in seen, f"{name}: dependencies has no entry for the root component")


def check_unique_bom_refs(doc, name):
    refs, pending = set(), [doc]
    while pending:
        node = pending.pop()
        if isinstance(node, dict):
            if "bom-ref" in node:
                ref = str_field(node, "bom-ref", name)
                need(ref not in refs, f"{name}: duplicate bom-ref {ref}")
                refs.add(ref)
            pending.extend(node.values())
        elif isinstance(node, list):
            pending.extend(node)


def check_sbom(path, row, version, sbom_tool, subject_sha, source_sha, lock_sha):
    """Structural checks of the contract below. NOT full CycloneDX schema validation:
    no official CycloneDX validator or JSON Schema is run here, so a pass does not
    claim the document conforms to the published schema."""
    name = row["name"]
    doc = strict_json(path, name)
    need(isinstance(doc, dict) and doc.get("bomFormat") == "CycloneDX", f"{name}: bomFormat is not CycloneDX")
    spec = doc.get("specVersion")
    need(isinstance(spec, str) and spec in CDX_SPECS, f"{name}: specVersion {spec!r} is not one of {sorted(CDX_SPECS)}")
    types = CDX_SPECS[spec]
    check_unique_bom_refs(doc, name)
    need(set(doc) <= CDX_ROOT_KEYS, f"{name}: unknown top-level key {sorted(set(doc) - CDX_ROOT_KEYS)}")
    if "serialNumber" in doc:
        need(isinstance(doc["serialNumber"], str) and SERIAL_RE.match(doc["serialNumber"]), f"{name}: invalid serialNumber")
    if "version" in doc:
        need(type(doc["version"]) is int and doc["version"] >= 1, f"{name}: invalid BOM version")
    meta = doc.get("metadata")
    need(isinstance(meta, dict), f"{name}: missing metadata")
    need(set(meta) <= CDX_META_KEYS, f"{name}: unknown metadata key {sorted(set(meta) - CDX_META_KEYS)}")
    for key, want in META_TYPES.items():
        if key in meta:
            need(isinstance(meta[key], want), f"{name}: metadata.{key} has the wrong JSON type")
    for key in ("lifecycles", "authors"):
        need(all(isinstance(x, dict) for x in meta.get(key, [])), f"{name}: metadata.{key} entries must be objects")
    if "timestamp" in meta:
        need(TS_RE.match(meta["timestamp"]), f"{name}: invalid metadata.timestamp")
    refs = set()
    comp = meta.get("component")
    need(isinstance(comp, dict) and comp.get("name") == "rustywx", f"{name}: root component is not rustywx")
    check_cdx_component(comp, types, refs, f"{name}: metadata.component")
    need(comp.get("version") == version, f"{name}: root version {comp.get('version')!r} is not {version}")
    need(isinstance(comp.get("bom-ref"), str), f"{name}: root component has no bom-ref")
    tools = meta.get("tools")
    if isinstance(tools, dict):
        need(spec != "1.4", f"{name}: metadata.tools object form needs specVersion >= 1.5")
        need(set(tools) <= {"components", "services"}, f"{name}: unknown metadata.tools key")
        for key in ("components", "services"):
            need(isinstance(tools.get(key, []), list), f"{name}: metadata.tools.{key} must be an array")
        tool_list = tools.get("components")
        for t in tool_list or []:
            need(isinstance(t, dict) and isinstance(t.get("type"), str) and t["type"] in types, f"{name}: invalid tool component type")
    else:
        tool_list = tools
    need(isinstance(tool_list, list) and tool_list, f"{name}: missing SBOM tools")
    found = False
    for t in tool_list:
        need(isinstance(t, dict), f"{name}: tool is not an object")
        str_field(t, "name", f"{name}: tool")
        str_field(t, "version", f"{name}: tool")
        found = found or (t["name"] == sbom_tool["name"] and t["version"] == sbom_tool["version"])
    need(found, f"{name}: tools do not include the producer sbom_tool {sbom_tool['name']} {sbom_tool['version']}")
    props = meta.get("properties")
    need(isinstance(props, list), f"{name}: missing metadata.properties")
    got = {}
    for p in props:
        need(isinstance(p, dict) and isinstance(p.get("name"), str) and isinstance(p.get("value", ""), str),
             f"{name}: invalid metadata property")
        if p["name"].startswith("rustywx:"):
            need(p["name"] not in got, f"{name}: duplicate property {p['name']}")
            got[p["name"]] = p.get("value")
    need(got.get("rustywx:target") == row["target"], f"{name}: SBOM target {got.get('rustywx:target')!r} is not {row['target']}")
    need(got.get("rustywx:subject") == row["sbom_of"], f"{name}: SBOM describes {got.get('rustywx:subject')!r}, not {row['sbom_of']}")
    need(got.get("rustywx:subject-sha256") == subject_sha,
         f"{name}: SBOM subject digest {got.get('rustywx:subject-sha256')!r} is not the sha256 of {row['sbom_of']}")
    need(got.get("rustywx:source-sha") == source_sha, f"{name}: SBOM source SHA does not match evidence")
    need(got.get("rustywx:cargo-lock-sha256") == lock_sha, f"{name}: SBOM Cargo.lock SHA-256 does not match evidence")
    comps = doc.get("components")
    need(isinstance(comps, list) and comps, f"{name}: no components")
    for i, c in enumerate(comps):
        check_cdx_component(c, types, refs, f"{name}: components[{i}]")
    check_cdx_dependencies(doc.get("dependencies"), refs, comp["bom-ref"], name)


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
def render_evidence(facts, rows, digests):
    sbom_for = {r["sbom_of"]: r["name"] for r in rows if r["sbom_of"]}
    files = []
    for r in rows:
        e = {"name": r["name"], "sha256": digests[r["name"]][0], "size": digests[r["name"]][1],
             "kind": r["kind"], "build_job": r["job"], "target": r["target"]}
        if r["kind"] == "sbom":
            e["sbom_of"] = r["sbom_of"]
        elif r["name"] in sbom_for:
            e["sbom"] = {"name": sbom_for[r["name"]], "sha256": digests[sbom_for[r["name"]]][0]}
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


def check_gate(gate, facts, rows, data):
    """Bind the payload bytes and facts to the trusted gate inventory."""
    need(isinstance(gate, dict), "gate: not an object")
    need(gate.get("pass") is True, "gate: inventory is not a passing gate")
    prod = facts["producer"]
    for key, want in (("version", facts["version"]), ("tag", facts["tag"]), ("source_sha", facts["source_sha"]),
                      ("helper_sha", facts["helper_sha"]), ("run_id", prod["run_id"]), ("run_attempt", prod["run_attempt"])):
        need(gate.get(key) == want, f"gate: {key} {gate.get(key)!r} does not match facts {want!r}")
    arts = gate.get("artifacts")
    need(isinstance(arts, dict) and set(arts) == set(JOB_TARGET), f"gate: artifacts must be exactly {sorted(JOB_TARGET)}")
    for job, j in facts["jobs"].items():
        need(isinstance(arts[job], dict) and arts[job].get("id") == j["artifact_id"] and arts[job].get("digest") == j["artifact_digest"],
             f"gate: artifact id/digest for {job} does not match facts")
    assets = gate.get("assets")
    need(isinstance(assets, list), "gate: assets is not a list")
    by_name = {}
    for a in assets:
        need(isinstance(a, dict) and isinstance(a.get("name"), str), "gate: malformed asset row")
        need(a["name"] not in by_name, f"gate: duplicate asset {a['name']}")
        by_name[a["name"]] = a
    for r in rows:
        a = by_name.get(r["name"])
        need(a is not None, f"gate: no inventory row for {r['name']}")
        digest, size = hashlib.sha256(data[r["name"]]).hexdigest(), len(data[r["name"]])
        need(a.get("job") == r["job"], f"gate: {r['name']} is from job {a.get('job')!r}, not {r['job']}")
        need(type(a.get("size")) is int and a["size"] == size, f"gate: {r['name']} size does not match the inventory")
        need(a.get("sha256") == digest, f"gate: {r['name']} sha256 does not match the inventory")


def cmd_build(a):
    rows = load_manifest(a.manifest, a.version)
    facts = check_facts(strict_json(pathlib.Path(a.facts), "facts"), a.version, rows)
    gate = strict_json(pathlib.Path(a.gate), "gate")
    paths = validate_payloads(rows, a.version, list_dir(pathlib.Path(a.payload)), facts)
    # Read every payload once; the bytes checked against the gate are the bytes written.
    data = {r["name"]: paths[r["name"]].read_bytes() for r in rows}
    check_gate(gate, facts, rows, data)
    out = pathlib.Path(a.out)
    need(out.is_dir() and not out.is_symlink() and not any(out.iterdir()), "--out must be an existing empty directory")
    digests = {n: (hashlib.sha256(b).hexdigest(), len(b)) for n, b in data.items()}
    ev = render_evidence(facts, rows, digests)
    pairs = [(n, d[0]) for n, d in digests.items()] + [(EVIDENCE, hashlib.sha256(ev).hexdigest())]
    need(len(pairs) == N_PAYLOADS + 1, "internal: SHA256SUMS must have 17 rows")
    sums = sums_text(pairs).encode("ascii")
    subj = sums_text(pairs + [(SUMS, hashlib.sha256(sums).hexdigest())]).encode("ascii")
    need(subj.count(b"\n") == N_PAYLOADS + 2, "internal: subjects must have 18 rows")
    (out / EVIDENCE).write_bytes(ev)
    (out / SUMS).write_bytes(sums)
    (out / SUBJECTS).write_bytes(subj)
    for n, b in data.items():
        (out / n).write_bytes(b)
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
        print(f"ok: {name} matches {SUMS} (local consistency only; SHA256SUMS authenticity is not checked)")
        return
    extra = c_sorted(set(entries) - expected - {SUMS, SUBJECTS})
    need(not extra, f"unexpected file in release set: {', '.join(extra)}")
    for name in c_sorted(expected):
        need(name in entries, f"{name}: file is missing")
        regular(entries[name], name)
        need(sha256_file(entries[name]) == sums[name], f"{name}: sha256 mismatch")
    facts = evidence_facts(d / EVIDENCE, a.version, rows)
    paths = validate_payloads(rows, a.version, {r["name"]: entries[r["name"]] for r in rows}, facts)
    check_evidence(d / EVIDENCE, facts, rows, paths, sums)
    if SUBJECTS in entries:
        regular(entries[SUBJECTS], SUBJECTS)
        want = sums_text(list(sums.items()) + [(SUMS, sha256_file(d / SUMS))]).encode("ascii")
        need((d / SUBJECTS).read_bytes() == want, f"{SUBJECTS}: does not equal SHA256SUMS rows + SHA256SUMS")
    print(f"ok: full set verified ({len(sums)} files in {SUMS}, evidence.json consistent); "
          f"local consistency only, SHA256SUMS authenticity is not checked")


def evidence_facts(path, version, rows):
    """Parse evidence.json and rebuild + validate the facts it claims."""
    raw = path.read_bytes()
    ev = strict_json(path, EVIDENCE)
    exact_keys(ev, ("schema", "release", "producer", "build", "jobs", "files"), EVIDENCE)
    need(ev["schema"] == EVIDENCE_SCHEMA, f"{EVIDENCE}: wrong schema")
    need(canonical(ev) == raw, f"{EVIDENCE}: not in canonical form (sorted keys, 2-space indent, LF)")
    rel = ev["release"]
    exact_keys(rel, ("tag", "version", "source_sha", "helper_sha", "cargo_lock_sha256"), f"{EVIDENCE}.release")
    exact_keys(ev["build"], ("profile", "features", "cargo_auditable"), f"{EVIDENCE}.build")
    facts = {"schema": FACTS_SCHEMA, "tag": rel["tag"], "version": rel["version"], "source_sha": rel["source_sha"],
             "helper_sha": rel["helper_sha"], "producer": ev["producer"], "cargo_lock_sha256": rel["cargo_lock_sha256"],
             "cargo_auditable": ev["build"]["cargo_auditable"], "profile": ev["build"]["profile"],
             "features": ev["build"]["features"], "jobs": ev["jobs"]}
    return check_facts(facts, version, rows)


def check_evidence(path, facts, rows, paths, sums):
    digests = {n: (sums[n], paths[n].stat().st_size) for n in paths}
    need(path.read_bytes() == render_evidence(facts, rows, digests), f"{EVIDENCE}: file table does not match the payload bytes")


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    sub = ap.add_subparsers(dest="cmd", required=True)
    b = sub.add_parser("build")
    for k in ("version", "manifest", "facts", "gate", "payload", "out"):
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
    except (OSError, UnicodeError) as e:
        print(f"FAIL: {e}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
