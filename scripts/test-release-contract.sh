#!/usr/bin/env bash
# Static contract checks for the #41 read-only release inspection. They keep the
# inspect workflow and scripts free of repository, release, and registry
# mutation paths, and compare legacy files against an explicit base commit.
set -uo pipefail
root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
cd "$root" || exit 2
python3 -c 'import yaml' 2>/dev/null || { echo 'FAILED: python3 yaml module is required (apt: python3-yaml)' >&2; exit 1; }
total=0 bad=0
t() { total=$((total+1)); if [[ $2 == 0 ]]; then echo "ok: $1"; else echo "FAILED: $1" >&2; bad=$((bad+1)); fi; }
rc() { "$@" >/dev/null 2>&1 && echo 0 || echo 1; }
none() { grep -qE -e "$1" && echo 1 || echo 0; } # 0 when the pattern is absent from the files

live=release-please-config.json
insp=.github/workflows/release-inspect.yml legacy=.github/workflows/release-please.yml
code() { sed -e 's/[[:space:]]#.*$//' -e '/^[[:space:]]*#/d' "$@"; }

# Legacy production flow: preserved, not draft-first, no new triggers into it.
t "live config keeps rust release-type, v-tags and the app package" \
  "$(rc jq -e '."release-type" == "rust" and ."include-v-in-tag" == true and ."include-component-in-tag" == false and .packages.app."package-name" == "rustywx"' "$live")"
t "live config is not draft while the legacy upload path exists" "$(rc jq -e '(.draft // false) == false' "$live")"
t "legacy release-please workflow still drives release-please" "$(rc grep -q 'googleapis/release-please-action@' "$legacy")"
# The legacy workflow must be byte-identical to the base. The live config must
# match the base except for the one documented delta: the root Cargo.lock
# extra-files entry (release-please's rust updater targets the nonexistent
# app/Cargo.lock). Any other config change, or any other extra-files value, fails.
lock_extra='[{"type":"toml","path":"/Cargo.lock","jsonpath":"$.package[?(@.name.value==\u0027rustywx\u0027)].version"}]'
strip_lock='del(.packages.app["extra-files"])'
legacy_unchanged() {
  local base=${RELEASE_CONTRACT_BASE:-} ancestor
  [[ $base =~ ^[0-9a-f]{40}$ ]] && git cat-file -e "$base^{commit}" 2>/dev/null || return 1
  ancestor=$(git merge-base HEAD "$base" 2>/dev/null) || return 1
  git diff --quiet "$ancestor" -- "$legacy" || return 1
  if git diff --quiet "$ancestor" -- "$live"; then return 0; fi
  [[ $(git show "$ancestor:$live" | jq -S -c "$strip_lock") == "$(jq -S -c "$strip_lock" "$live")" ]] || return 1
  [[ $(git show "$ancestor:$live" | jq -c '.packages.app["extra-files"] // null') == null ]] || return 1
  [[ $(jq -S -c '.packages.app["extra-files"]' "$live") == "$(jq -S -c . <<<"$lock_extra")" ]]
}
t "legacy workflow is byte-identical and live config differs only by the documented Cargo.lock extra-files" \
  "$(rc legacy_unchanged)"
t "release-please manifest and Cargo version agree" \
  "$(rc test "$(jq -r .app .release-please-manifest.json)" = "$(awk -F '"' '/^version = / { print $2; exit }' app/Cargo.toml)")"
t "nothing dispatches or reruns the legacy workflow" \
  "$(code .github/workflows/*.yml $(find scripts -maxdepth 1 -name '*.sh' ! -name 'test-release-contract.sh' -print) | grep -qE 'gh (workflow run|run rerun)|actions/workflows/release-please|release-please\.yml/(dispatches|rerun)' && echo 1 || echo 0)"

# Manifests
t "production manifest is exactly 10 unique assets" \
  "$(rc test "$(grep -vE '^(#|$)' .github/release/manifest.production.txt | sort -u | wc -l)" = 10)"
rows() { grep -vE '^(#|$)' "$1" | LC_ALL=C sort; }
extra=$(LC_ALL=C comm -13 <(rows .github/release/manifest.production.txt) <(rows .github/release/manifest.rehearsal-signed.txt))
missing=$(LC_ALL=C comm -23 <(rows .github/release/manifest.production.txt) <(rows .github/release/manifest.rehearsal-signed.txt))
t "signed rehearsal manifest = production + exactly the two throwaway pubkeys" \
  "$([[ -z $missing && $(grep -c . <<<"$extra") == 2 && $(grep -c rehearsal-pubkey <<<"$extra") == 2 ]] && echo 0 || echo 1)"
t "production manifest has no globs or rehearsal files" "$(rows .github/release/manifest.production.txt | none '[*?]|rehearsal')"

# Inspect workflow: read-only by construction
py() { python3 -I - "$insp" <<PY >/dev/null 2>&1 && echo 0 || echo 1
import sys, yaml
w = yaml.safe_load(open(sys.argv[1]))
on = w.get(True, w.get('on'))
jobs = w['jobs']
$1
PY
}
t "release-inspect triggers only on workflow_dispatch" "$(py 'assert set(on) == {"workflow_dispatch"}')"
t "release-inspect top-level permissions are empty" "$(py 'assert w["permissions"] == {}')"
t "release-inspect has exactly the guard, preflight and resolve jobs" "$(py 'assert set(jobs) == {"guard", "preflight", "resolve"}')"
t "every job is contents: read only, with no environment" \
  "$(py 'assert all(j["permissions"] == {"contents": "read"} and "environment" not in j for j in jobs.values())')"
t "release-inspect has no write scope, environment, secret or writer switch" \
  "$(code "$insp" | none 'write|environment:|secrets\.|RELEASE_WRITERS_ENABLED|CRATES_PUBLISH_ENABLED')"
t "release-inspect runs no cargo" "$(code "$insp" | none '(^|[[:space:]])cargo[[:space:]]')"
t "every checkout is pinned to a SHA with persist-credentials: false" \
  "$(py 'import re
for j in jobs.values():
    for s in j["steps"]:
        if str(s.get("uses", "")).startswith("actions/checkout@"):
            assert re.fullmatch(r"actions/checkout@[0-9a-f]{40}", s["uses"]) and s["with"]["persist-credentials"] is False')"

# Scripts: no repository, release, or registry mutation path
t "no stage or promote script exists" "$(ls scripts/release-stage.sh scripts/release-promote.sh >/dev/null 2>&1 && echo 1 || echo 0)"
t "release scripts have no write, delete, upload, publish or --apply path" \
  "$(code scripts/release-preflight.sh scripts/release-resolve.sh scripts/release-common.sh scripts/crates-index-check.sh | none 'release upload|-X|--method|--input|gh release|git (tag|push)|cargo publish|--clobber|--apply|gh api[^|]*[[:space:]]-[fF][[:space:]]')"
t "release scripts call gh only as 'gh api <GET path>'" \
  "$(code scripts/release-preflight.sh scripts/release-resolve.sh scripts/release-common.sh | grep -E '(^|[^a-z_-])gh ' | grep -vE 'gh api|need_tools|command -v' | grep -q . && echo 1 || echo 0)"

echo "$total checks, $bad failed"
[[ $bad == 0 ]]
