#!/usr/bin/env bash
# Verify the release version is consistent across app/Cargo.toml, the
# workspace-root Cargo.lock and .release-please-manifest.json, and that cargo
# accepts the lock with --locked. Release Please's rust updater only edits
# app/Cargo.lock (which does not exist), so release-please-config.json must
# list the root Cargo.lock under extra-files.
set -euo pipefail
cd "$(dirname "$0")/.."

pkg=$(awk -F '"' '/^version = / { print $2; exit }' app/Cargo.toml)
lock=$(awk '/^name = "rustywx"$/ { getline; split($0, a, "\""); print a[2]; exit }' Cargo.lock)
manifest=$(jq -er '.app' .release-please-manifest.json)

fail=0
if [ "$pkg" != "$lock" ]; then
  echo "error: app/Cargo.toml is $pkg but Cargo.lock rustywx is $lock" >&2; fail=1
fi
if [ "$pkg" != "$manifest" ]; then
  echo "error: app/Cargo.toml is $pkg but .release-please-manifest.json is $manifest" >&2; fail=1
fi
if ! jq -e '.packages.app["extra-files"][]? | select(.path == "/Cargo.lock" and .type == "toml")' release-please-config.json >/dev/null; then
  echo "error: release-please-config.json lacks the /Cargo.lock extra-files entry" >&2; fail=1
fi
cargo metadata --locked --offline --format-version 1 >/dev/null || fail=1
exit "$fail"
