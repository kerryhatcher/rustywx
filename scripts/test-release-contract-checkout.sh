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
echo 'checkout regression passed'
