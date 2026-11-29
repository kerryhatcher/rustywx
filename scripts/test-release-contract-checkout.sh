#!/usr/bin/env bash
# Exercise the contract in a checkout without a local main branch.
set -euo pipefail
root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
base=$(git -C "$root" rev-parse HEAD^)
git clone -q --no-local --depth 1 --no-checkout "file://$root" "$tmp/checkout"
git -C "$tmp/checkout" checkout -q --detach HEAD
git -C "$tmp/checkout" fetch -q --unshallow
# Test the current fixture, including uncommitted changes.
cp "$root/scripts/test-release-contract.sh" "$tmp/checkout/scripts/"
cd "$tmp/checkout"
if git show-ref --verify --quiet refs/heads/main; then
  echo "local main branch unexpectedly exists" >&2
  exit 1
fi
RELEASE_CONTRACT_BASE=$base scripts/test-release-contract.sh
if RELEASE_CONTRACT_BASE=0000000000000000000000000000000000000000 scripts/test-release-contract.sh >/dev/null 2>&1; then
  echo 'invalid base unexpectedly passed' >&2; exit 1
fi
printf '\n# fixture modification\n' >> .github/workflows/release-please.yml
if RELEASE_CONTRACT_BASE=$base scripts/test-release-contract.sh >/dev/null 2>&1; then
  echo 'legacy modification unexpectedly passed' >&2; exit 1
fi
git checkout -q -- .github/workflows/release-please.yml

# Lock extra-files delta: base without it (positive), then mutations (negative).
cfg=release-please-config.json
cp "$cfg" "$tmp/cfg.good"
jq 'del(.packages.app["extra-files"])' "$tmp/cfg.good" > "$cfg"
git -c user.name=t -c user.email=t@t commit -q -am 'fixture base without lock extra-files'
fbase=$(git rev-parse HEAD)
cp "$tmp/cfg.good" "$cfg"
git -c user.name=t -c user.email=t@t commit -q -am 'fixture add lock extra-files'
RELEASE_CONTRACT_BASE=$fbase scripts/test-release-contract.sh >/dev/null \
  || { echo 'documented Cargo.lock extra-files delta unexpectedly failed' >&2; exit 1; }
mutate() { # name, jq filter
  jq "$2" "$tmp/cfg.good" > "$cfg"
  if RELEASE_CONTRACT_BASE=$fbase scripts/test-release-contract.sh >/dev/null 2>&1; then
    echo "mutation unexpectedly passed: $1" >&2; exit 1
  fi
}
mutate 'extra-files path' '.packages.app["extra-files"][0].path = "/other/Cargo.lock"'
mutate 'extra-files jsonpath' '.packages.app["extra-files"][0].jsonpath = "$.package[0].version"'
mutate 'extra extra-files entry' '.packages.app["extra-files"] += [{"type":"json","path":"/x.json","jsonpath":"$.v"}]'
mutate 'unrelated config key' '.["bump-minor-pre-major"] = true'
cp "$tmp/cfg.good" "$cfg"
printf '\n# fixture modification\n' >> .github/workflows/release-please.yml
if RELEASE_CONTRACT_BASE=$fbase scripts/test-release-contract.sh >/dev/null 2>&1; then
  echo 'legacy modification with lock delta unexpectedly passed' >&2; exit 1
fi
echo 'checkout regression passed'
