#!/usr/bin/env python3
"""Read CI YAML structurally for the supply-chain scripts (issue #46).

The only third-party dependency of scripts/ is PyYAML, pinned in
scripts/requirements.txt (with hashes) and provisioned by
`.github/actions/setup-supply-chain-python` in CI and `just supply-chain-venv`
locally. Loaded by file path (no `sys.path` entry under `python3 -I`).

  * release_triples: `target` of every `jobs.build.strategy.matrix.include`
    entry in release-please.yml, parsed (not scanned line by line)
  * tool_pins: `tool:` inputs of every `taiki-e/install-action` step in the
    workflows and local composite actions
  * action_env: the `env` of the install-cargo-vet composite step
  * installer_errors: defensive lint of that installer (pin, checksum, TLS)
"""

from __future__ import annotations

import pathlib
import re

PYYAML_VERSION = "6.0.3"  # keep in step with scripts/requirements.txt
RELEASE_WORKFLOW = ".github/workflows/release-please.yml"
RELEASE_JOB = "build"
VET_ACTION = ".github/actions/install-cargo-vet/action.yml"
INSTALL_ACTION = "taiki-e/install-action"
TRIPLE_RE = re.compile(r"^[a-z0-9_]+-[a-z0-9_]+-[a-z0-9_]+(?:-[a-z0-9_]+)?$")


class PinError(Exception):
    """A controlled, user-readable failure (never a traceback)."""


def _yaml():
    try:
        import yaml
    except ImportError:
        raise PinError(
            f"PyYAML {PYYAML_VERSION} is required (pip install --require-hashes -r scripts/requirements.txt, "
            "or `just supply-chain-venv`); see docs/supply-chain.md"
        ) from None
    if yaml.__version__ != PYYAML_VERSION:
        raise PinError(f"PyYAML {PYYAML_VERSION} is required (pinned), got {yaml.__version__}")
    return yaml


def load(path: pathlib.Path) -> object:
    yaml = _yaml()
    try:
        return yaml.safe_load(path.read_text(encoding="utf-8"))
    except (OSError, UnicodeDecodeError, yaml.YAMLError) as exc:
        raise PinError(f"cannot parse {path.name}: {str(exc).splitlines()[0] if str(exc) else type(exc).__name__}") from None


def parse_fields(text: object, keys: tuple[str, ...]) -> tuple[dict[str, str], str | None]:
    """Parse `k1=v1; k2=v2; ...; rationale=<free text>` with exactly `keys` in order.

    The last key must be `rationale` and takes the rest of the string (it may
    contain `;`), at least 20 characters. Returns (fields, error); on error the
    fields are partial and must not be trusted.
    """
    assert keys and keys[-1] == "rationale"
    if not isinstance(text, str):
        return {}, "must be a string"
    parts = text.split(";", len(keys) - 1)
    fields: dict[str, str] = {}
    for want, part in zip(keys, parts):
        key, sep, value = part.strip().partition("=")
        if not sep or key != want:
            return fields, f"needs {want}=... in this order: {'; '.join(k + '=...' for k in keys)}"
        if want != "rationale" and (not value or re.search(r"\s", value)):
            return fields, f"{want} must be a single token"
        fields[want] = value.strip() if want == "rationale" else value
    if len(parts) < len(keys):
        return fields, f"needs {keys[len(parts)]}=... (all of {', '.join(keys)} are required)"
    if len(fields["rationale"]) < 20:
        return fields, "rationale must be at least 20 characters"
    return fields, None


def _dict(value: object, where: str) -> dict:
    if not isinstance(value, dict):
        raise PinError(f"{where} must be a mapping")
    return value


def release_triples(root: pathlib.Path) -> set[str] | None:
    """Triples of the build job's matrix include list; None when the file is absent.

    A file that exists but has no usable matrix raises PinError: that is drift.
    """
    path = root / RELEASE_WORKFLOW
    if not path.is_file():
        return None
    doc = _dict(load(path), RELEASE_WORKFLOW)
    job = _dict(_dict(doc.get("jobs"), f"{RELEASE_WORKFLOW} jobs").get(RELEASE_JOB), f"jobs.{RELEASE_JOB}")
    strategy = _dict(job.get("strategy"), f"jobs.{RELEASE_JOB}.strategy")
    matrix = _dict(strategy.get("matrix"), f"jobs.{RELEASE_JOB}.strategy.matrix")
    include = matrix.get("include")
    if not isinstance(include, list) or not include:
        raise PinError(f"{RELEASE_WORKFLOW}: jobs.{RELEASE_JOB}.strategy.matrix has no include list")
    found: set[str] = set()
    for i, entry in enumerate(include):
        target = _dict(entry, f"matrix.include[{i}]").get("target")
        if not isinstance(target, str) or not TRIPLE_RE.match(target):
            raise PinError(f"{RELEASE_WORKFLOW}: matrix.include[{i}].target must be a target triple, got {target!r}")
        found.add(target)
    return found


def _yaml_files(root: pathlib.Path) -> list[pathlib.Path]:
    out: list[pathlib.Path] = []
    for pattern in (".github/workflows/*.yml", ".github/workflows/*.yaml",
                    ".github/actions/*/action.yml", ".github/actions/*/action.yaml"):
        out += sorted(root.glob(pattern))
    return out


def _steps(doc: object) -> list[dict]:
    if not isinstance(doc, dict):
        return []
    steps: list = []
    for job in (doc.get("jobs") or {}).values() if isinstance(doc.get("jobs"), dict) else []:
        if isinstance(job, dict) and isinstance(job.get("steps"), list):
            steps += job["steps"]
    runs = doc.get("runs")
    if isinstance(runs, dict) and isinstance(runs.get("steps"), list):
        steps += runs["steps"]
    return [s for s in steps if isinstance(s, dict)]


def tool_pins(root: pathlib.Path) -> list[tuple[str, str, str]]:
    """(file, tool, version) for each `tool:` entry of taiki-e/install-action steps.

    A step without a string `with.tool` is an error; unpinned tools give version "".
    """
    pins: list[tuple[str, str, str]] = []
    for path in _yaml_files(root):
        rel = str(path.relative_to(root))
        for step in _steps(load(path)):
            uses = step.get("uses")
            if not isinstance(uses, str) or uses.split("@", 1)[0] != INSTALL_ACTION:
                continue
            inputs = step.get("with")
            tool = inputs.get("tool") if isinstance(inputs, dict) else None
            if not isinstance(tool, str):
                raise PinError(f"{rel}: {INSTALL_ACTION} step needs a string `with.tool`")
            for item in (t.strip() for t in tool.split(",")):
                name, _, version = item.partition("@")
                if name:
                    pins.append((rel, name, version))  # version "" when unpinned
    return pins


def tool_pin_errors(root: pathlib.Path, expected: dict[str, str]) -> list[str]:
    """Every install-action pin of a tool in `expected` must equal the script's pin."""
    errs = []
    for rel, name, version in tool_pins(root):
        if name in expected and version != expected[name]:
            errs.append(f"{rel}: {name}@{version or '(unpinned)'} differs from the scripts' pin {expected[name]}")
    return errs


def installer_step(root: pathlib.Path) -> dict | None:
    path = root / VET_ACTION
    if not path.is_file():
        return None
    steps = _steps(load(path))
    if len(steps) != 1:
        raise PinError(f"{VET_ACTION}: expected exactly one step, found {len(steps)}")
    return steps[0]


def installer_errors(root: pathlib.Path, vet_version: str) -> list[str]:
    """Defensive lint of the cargo-vet installer: pinned version, checksum, strict shell and TLS."""
    step = installer_step(root)
    if step is None:
        return []
    errs = []
    env = step.get("env") if isinstance(step.get("env"), dict) else {}
    # YAML types an unquoted 0.10 as a float; require strings so a pin cannot silently change.
    if env.get("VET_VERSION") != vet_version:
        errs.append(f"{VET_ACTION}: env.VET_VERSION must be the string {vet_version!r}, got {env.get('VET_VERSION')!r}")
    sha = env.get("VET_SHA256")
    if not isinstance(sha, str) or not re.fullmatch(r"[0-9a-f]{64}", sha):
        errs.append(f"{VET_ACTION}: env.VET_SHA256 must be 64 lowercase hex characters")
    run = step.get("run") if isinstance(step.get("run"), str) else ""
    for needle, why in (("set -euo pipefail", "fail on any error"),
                        ("--proto '=https'", "https only"),
                        ("--tlsv1.2", "TLS 1.2 or newer"),
                        ("sha256sum --check --strict", "verify the checksum before extracting"),
                        ("${VET_SHA256}", "use the pinned checksum")):
        if needle not in run:
            errs.append(f"{VET_ACTION}: run script must contain {needle!r} ({why})")
    if run and "sha256sum" in run and "tar " in run and run.index("sha256sum") > run.index("tar "):
        errs.append(f"{VET_ACTION}: checksum must be verified before tar extracts the archive")
    for rx, what in ((r"\|\s*(?:sh|bash)\b", "a pipe into a shell"), (r"\bsudo\b", "sudo")):
        if re.search(rx, run):
            errs.append(f"{VET_ACTION}: run script must not contain {what}")
    return errs
