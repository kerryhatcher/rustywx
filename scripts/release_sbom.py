#!/usr/bin/env python3
"""Credential-free Linux SBOM generation for the release-evidence stage (#47).

Stdlib only, no secrets, no attestation, no network of its own. It runs the
pinned cargo-cyclonedx over the locked native dependency graph of one target,
checks the result against Cargo.lock and `cargo metadata --locked`, and binds
the SBOM to the one file it describes so that release_evidence.py accepts it.

  release_sbom.py generate --root REPO --target T --version V --subject FILE
                           --source-sha SHA --out SBOM.cdx.json

Pinned tool: cargo-cyclonedx 0.5.7 from crates.io (crate sha256
ed20afa5ee0c8e397f97e1ee0f71fd6c16d055abdaeddda483e4c3f73f35502b, the value the
crates.io API publishes and cargo checks at install). Install it into a private
root, never globally, from the official registry:

  cargo install --locked --root DIR cargo-cyclonedx@0.5.7     # then put DIR/bin on PATH

What generate does, and what it does not claim:
  * refuses any tool other than cargo-cyclonedx at the pinned version, and any
    spec other than CycloneDX 1.5 (the newest 0.5.7 can emit);
  * Git HEAD must equal the asserted source SHA, and working Cargo.lock bytes
    must equal that commit’s Cargo.lock, before and after generation;
  * `cargo metadata --locked --filter-platform T` must succeed (a stale
    Cargo.lock fails), and Cargo.lock must have the same sha256 after the tool ran;
  * the SBOM's registry components must equal the normal+build dependency
    closure of rustywx for T, each with the SHA-256 recorded in Cargo.lock;
  * the checkout's absolute path is rewritten to "." in bom-refs so the SBOM
    does not leak the build host layout (the timestamp is kept);
  * stamps rustywx:target, rustywx:subject, rustywx:subject-sha256,
    rustywx:source-sha and rustywx:cargo-lock-sha256, then runs the verifier's
    own check_sbom over the result.
It does NOT run an official CycloneDX schema validator, so the output is not
claimed to be schema-conformant. It binds the SBOM to Cargo.lock and the
subject bytes; it does not authenticate either of them or establish a clean
checkout, dependency edges, linked dependencies, or packaged contents.
"""

import argparse
import hashlib
import importlib.util
import json
import os
import pathlib
import re
import subprocess
import sys
import tempfile
import tomllib
from urllib.parse import unquote

HERE = pathlib.Path(__file__).resolve().parent
_spec = importlib.util.spec_from_file_location("release_evidence", HERE / "release_evidence.py")
RE = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(RE)
Fail, need = RE.Fail, RE.need

TOOL = {"name": "cargo-cyclonedx", "version": "0.5.7"}
SPEC = "1.5"
TARGET_RE = re.compile(r"^[a-z0-9_]+(-[a-z0-9_]+){2,3}$")
REF_RE = re.compile(r"^registry\+https://github\.com/rust-lang/crates\.io-index#(.+)@([^@]+)$")


def lock_checksums(lock_path):
    pkgs = tomllib.loads(lock_path.read_text(encoding="utf-8")).get("package", [])
    return {(p["name"], p["version"]): p.get("checksum") for p in pkgs}


def run(cmd, cwd, what):
    p = subprocess.run(cmd, cwd=cwd, capture_output=True, text=True)
    need(p.returncode == 0, f"{what} failed: {p.stderr.strip()[-400:]}")
    return p.stdout


def locked_graph(root, target):
    """(name, version) of the normal+build closure of the root package for target, from the lock."""
    meta = json.loads(run(["cargo", "metadata", "--locked", "--format-version", "1", "--filter-platform", target,
                           "--manifest-path", str(root / "app" / "Cargo.toml")], root, "cargo metadata --locked"))
    names = {p["id"]: (p["name"], p["version"]) for p in meta["packages"]}
    nodes = {n["id"]: n for n in meta["resolve"]["nodes"]}
    start = meta["resolve"]["root"]
    need(start in nodes, "cargo metadata: no root package")
    seen, todo = {start}, [start]
    while todo:
        for d in nodes[todo.pop()]["deps"]:
            if any(k.get("kind") in (None, "build") for k in d["dep_kinds"]) and d["pkg"] not in seen:
                seen.add(d["pkg"])
                todo.append(d["pkg"])
    return {names[i] for i in seen if i != start}


def stamp(raw, *, root, lock, graph, target, version, subject, source_sha, out):
    need(isinstance(raw, dict) and raw.get("bomFormat") == "CycloneDX" and raw.get("specVersion") == SPEC,
         f"raw SBOM is not CycloneDX {SPEC}")
    meta = raw.get("metadata")
    need(isinstance(meta, dict), "raw SBOM has no metadata")
    tools = meta.get("tools")
    need(isinstance(tools, list) and len(tools) == 1 and isinstance(tools[0], dict)
         and (tools[0].get("name"), tools[0].get("version")) == (TOOL["name"], TOOL["version"]),
         f"raw SBOM was not produced by exactly {TOOL['name']} {TOOL['version']}")
    props = meta.get("properties", [])
    need(isinstance(props, list), "raw SBOM metadata.properties is not an array")
    triple = [p.get("value") for p in props if isinstance(p, dict) and p.get("name") == "cdx:rustc:sbom:target:triple"]
    need(triple == [target], f"raw SBOM target triple {triple} is not {target}")
    comp = meta.get("component")
    need(isinstance(comp, dict) and comp.get("name") == "rustywx" and comp.get("version") == version,
         f"raw SBOM root is not rustywx {version}")

    # Locked graph: registry components == cargo's closure for the target, hashes == Cargo.lock.
    got = set()
    for c in raw.get("components", []):
        m = REF_RE.match(str(c.get("bom-ref")))
        need(m is not None, f"component {c.get('name')!r} is not a crates.io registry package")
        key = (c.get("name"), c.get("version"))
        need(m.group(1) == key[0] and m.group(2) == key[1], f"component {key} disagrees with its bom-ref")
        need(key in lock, f"component {key} is not in Cargo.lock")
        hashes = [h.get("content") for h in c.get("hashes", []) if h.get("alg") == "SHA-256"]
        need(hashes == [lock[key]], f"component {key} hash does not match Cargo.lock")
        got.add(key)
    need(got == graph, "SBOM components differ from the locked graph: only in SBOM "
         f"{sorted(got - graph)[:5]}, only in lock graph {sorted(graph - got)[:5]}")

    checkout_uris = (f"file://{root}", root.as_uri())
    checkout_uri = re.compile(
        "(?:" + "|".join(re.escape(uri) for uri in checkout_uris) + r")(?=[/\\?#]|$)"
    )

    def contains_checkout(value):
        return any(
            path in representation
            for path in {str(root), root.as_posix()}
            for representation in (value, unquote(value))
        )

    def portable(value, field=None):
        if isinstance(value, dict):
            need(not any(contains_checkout(key) for key in value), "build path appears in a JSON key")
            return {key: portable(item, key) for key, item in value.items()}
        if isinstance(value, list):
            return [portable(item, field) for item in value]
        if isinstance(value, str):
            if field in {"bom-ref", "purl", "ref", "dependsOn", "provides"}:
                value = checkout_uri.sub("file://.", value)
            need(not contains_checkout(value), "build path appears outside recognised SBOM references")
        return value

    doc = portable(raw)

    subject_sha = hashlib.sha256(subject.read_bytes()).hexdigest()
    lock_sha = hashlib.sha256((root / "Cargo.lock").read_bytes()).hexdigest()
    bound = {"rustywx:target": target, "rustywx:subject": subject.name, "rustywx:subject-sha256": subject_sha,
             "rustywx:source-sha": source_sha, "rustywx:cargo-lock-sha256": lock_sha}
    doc["metadata"]["properties"] = [p for p in doc["metadata"].get("properties", []) if not p["name"].startswith("rustywx:")] \
        + [{"name": k, "value": v} for k, v in sorted(bound.items())]
    with out.open("xb") as output:
        output.write(RE.canonical(doc))
    row = {"name": out.name, "target": target, "sbom_of": subject.name}
    try:
        RE.check_sbom(out, row, version, TOOL, subject_sha, source_sha, lock_sha)
    except Fail:
        out.unlink()
        raise
    return bound


def check_source(root, source_sha, lock_bytes):
    head = run(["git", "rev-parse", "--verify", "HEAD"], root, "git HEAD").strip()
    need(head == source_sha, "Git HEAD does not match --source-sha")
    p = subprocess.run(["git", "show", f"{source_sha}:Cargo.lock"], cwd=root, capture_output=True)
    need(p.returncode == 0, "cannot read Cargo.lock from source commit")
    need(p.stdout == lock_bytes, "Cargo.lock bytes differ from source commit")


def cmd_generate(a):
    root = pathlib.Path(a.root).resolve()
    subject, out = pathlib.Path(a.subject), pathlib.Path(a.out)
    need(TARGET_RE.match(a.target), f"bad target {a.target!r}")
    need(RE.VERSION_RE.match(a.version) and RE.HEX40.match(a.source_sha), "bad --version or --source-sha")
    RE.regular(subject, "subject")
    need(not out.exists() and not out.is_symlink(), f"refusing to overwrite {out}")
    lock_path = root / "Cargo.lock"
    before = lock_path.read_bytes()
    check_source(root, a.source_sha, before)
    ver = run(["cargo", "cyclonedx", "-V"], root, "cargo cyclonedx -V").strip()
    need(ver.endswith(f" {TOOL['version']}") and "cyclonedx" in ver, f"cargo-cyclonedx is {ver!r}, need {TOOL['version']}")
    graph = locked_graph(root, a.target)
    lock = lock_checksums(lock_path)
    tmp = root / "app" / "release-sbom-raw.json"
    need(not tmp.exists() and not tmp.is_symlink(), f"stale {tmp}")
    try:
        run(["cargo", "cyclonedx", "--manifest-path", str(root / "app" / "Cargo.toml"), "--format", "json", "--target", a.target,
             "--spec-version", SPEC, "--override-filename", "release-sbom-raw"], root, "cargo cyclonedx")
        raw = RE.strict_json(tmp, "raw SBOM")
    finally:
        tmp.unlink(missing_ok=True)
    need(lock_path.read_bytes() == before, "Cargo.lock changed while generating the SBOM")
    check_source(root, a.source_sha, lock_path.read_bytes())
    bound = stamp(raw, root=root, lock=lock, graph=graph, target=a.target, version=a.version, subject=subject,
                  source_sha=a.source_sha, out=out)
    print(f"ok: {out.name} binds {subject.name} ({bound['rustywx:subject-sha256'][:12]}) with {len(graph)} locked components")
    return 0


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    sub = ap.add_subparsers(dest="cmd", required=True)
    g = sub.add_parser("generate")
    for k in ("root", "target", "version", "subject", "source-sha", "out"):
        g.add_argument(f"--{k}", required=True)
    a = ap.parse_args(argv)
    try:
        return cmd_generate(a)
    except Fail as e:
        print(f"FAIL: {e}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
