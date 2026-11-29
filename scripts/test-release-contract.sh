#!/usr/bin/env bash
# Static contract checks for the #41 production transition. They keep the
# reserved writers disabled, the legacy release-please flow intact, and the
# draft-first config a reviewed two-key difference until the switch is approved.
set -uo pipefail
root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
cd "$root" || exit 2
python3 -c 'import yaml' 2>/dev/null || { echo 'FAILED: python3 yaml module is required (apt: python3-yaml)' >&2; exit 1; }
total=0 bad=0
t() { total=$((total+1)); if [[ $2 == 0 ]]; then echo "ok: $1"; else echo "FAILED: $1" >&2; bad=$((bad+1)); fi; }
rc() { "$@" >/dev/null 2>&1 && echo 0 || echo 1; }

live=release-please-config.json cand=.github/release/release-please-config.draft.json
prod=.github/workflows/release-production.yml legacy=.github/workflows/release-please.yml

# draft-first config: the reserved candidate differs from live by exactly two keys
t "draft candidate = live config + draft + force-tag-creation only" \
  "$(rc jq -e -n --slurpfile l "$live" --slurpfile c "$cand" '($c[0] | del(.draft, .["force-tag-creation"])) == ($l[0] | del(.draft, .["force-tag-creation"])) and $c[0].draft == true and $c[0]["force-tag-creation"] == true')"
# Release-please PR/changelog automation is preserved.
t "live config keeps rust release-type, v-tags and the app package" \
  "$(rc jq -e '."release-type" == "rust" and ."include-v-in-tag" == true and ."include-component-in-tag" == false and .packages.app."package-name" == "rustywx"' "$live")"
t "legacy release-please workflow still drives release-please" "$(rc grep -q 'googleapis/release-please-action@' "$legacy")"
# Until the switch: live config must not be draft while the legacy upload path exists.
if jq -e '.draft == true' "$live" >/dev/null 2>&1; then
  t "live draft config requires the legacy upload/publish/lock-rewrite path to be gone" \
    "$(grep -qE 'softprops/action-gh-release|cargo publish|cargo update|gh release create' "$legacy" && echo 1 || echo 0)"
else
  t "live config is not draft while the legacy upload path still exists (switch not made)" 0
fi
t "release-please manifest and Cargo version are untouched by this work" \
  "$(rc test "$(jq -r .app .release-please-manifest.json)" = "$(awk -F '"' '/^version = / { print $2; exit }' app/Cargo.toml)")"

# manifests
t "production manifest is exactly 10 unique assets" \
  "$(rc test "$(grep -vE '^(#|$)' .github/release/manifest.production.txt | sort -u | wc -l)" = 10)"
rows() { grep -vE '^(#|$)' "$1" | LC_ALL=C sort; }
extra=$(LC_ALL=C comm -13 <(rows .github/release/manifest.production.txt) <(rows .github/release/manifest.rehearsal-signed.txt))
missing=$(LC_ALL=C comm -23 <(rows .github/release/manifest.production.txt) <(rows .github/release/manifest.rehearsal-signed.txt))
t "signed rehearsal manifest = production + exactly the two throwaway pubkeys" \
  "$([[ -z $missing && $(grep -c . <<<"$extra") == 2 && $(grep -c rehearsal-pubkey <<<"$extra") == 2 ]] && echo 0 || echo 1)"
t "production manifest has no globs or rehearsal files" "$(rows .github/release/manifest.production.txt | grep -qE '[*?]|rehearsal' && echo 1 || echo 0)"

# reserved workflow
py() { python3 -I - "$prod" <<PY >/dev/null 2>&1 && echo 0 || echo 1
import sys, yaml
w = yaml.safe_load(open(sys.argv[1]))
on = w.get(True, w.get('on'))
jobs = w['jobs']
$1
PY
}
t "release-production triggers only on workflow_dispatch" "$(py 'assert set(on) == {"workflow_dispatch"}')"
t "release-production top-level permissions are empty" "$(py 'assert w["permissions"] == {}')"
t "release-production declares per-tag concurrency without cancelling" "$(py 'assert w["concurrency"]["cancel-in-progress"] is False and "inputs.tag" in w["concurrency"]["group"]')"
t "only the disabled writers may write contents" \
  "$(py 'bad = [k for k, j in jobs.items() if (j.get("permissions") or {}).get("contents") == "write" and k not in ("stage", "promote")]; assert not bad, bad')"
t "writers are gated on the off-by-default variable" \
  "$(py 'assert all("vars.RELEASE_WRITERS_ENABLED == \"true\"" in jobs[k]["if"].replace("'"'"'", "\"") for k in ("stage", "promote", "publish-crate")); assert "CRATES_PUBLISH_ENABLED" in jobs["publish-crate"]["if"]')"
t "every writer ends in an unconditional blocked step" \
  "$(py 'assert all(any("exit 1" in (s.get("run") or "") and "if" not in s for s in jobs[k]["steps"]) for k in ("stage", "promote", "publish-crate"))')"
t "writers use their protected environments" \
  "$(py 'assert jobs["stage"]["environment"] == "release-publish" and jobs["promote"]["environment"] == "release-publish" and jobs["publish-crate"]["environment"] == "crates-publish"')"
t "read-only jobs have no environment and only contents: read" \
  "$(py 'assert all(jobs[k]["permissions"] == {"contents": "read"} and "environment" not in jobs[k] for k in ("guard", "preflight", "resolve"))')"
t "release-production has no push/pull_request/workflow_run trigger" "$(grep -qE '^\s+(push|pull_request|pull_request_target|workflow_run|schedule):' "$prod" && echo 1 || echo 0)"
t "release-production references no secrets" "$(grep -q 'secrets\.' "$prod" && echo 1 || echo 0)"
t "release-production runs no cargo update and no unlocked cargo" "$(grep -E '^\s*(run:\s*)?cargo ' "$prod" | grep -vq -- '--locked' && echo 1 || { grep -q 'cargo update' "$prod" && echo 1 || echo 0; })"
t "every checkout is pinned to a SHA with persist-credentials: false" \
  "$(py 'import re
for j in jobs.values():
    for s in j["steps"]:
        if str(s.get("uses", "")).startswith("actions/checkout@"):
            assert re.fullmatch(r"actions/checkout@[0-9a-f]{40}", s["uses"]) and s["with"]["persist-credentials"] is False')"
code() { sed -e 's/[[:space:]]#.*$//' -e '/^[[:space:]]*#/d' "$@"; }
t "writer scripts never use --clobber" "$(code scripts/release-stage.sh scripts/release-promote.sh | grep -q -- '--clobber' && echo 1 || echo 0)"
t "scripts create no release or tag and never push" \
  "$(code scripts/release-stage.sh scripts/release-promote.sh scripts/release-resolve.sh scripts/release-preflight.sh | grep -qE 'gh release create|git tag|git push|-X POST|cargo publish' && echo 1 || echo 0)"
t "scripts delete only by draft asset ID" \
  "$(code scripts/release-*.sh | grep -n -- '-X DELETE' | grep -vq 'releases/assets/\$aid' && echo 1 || echo 0)"

echo "$total checks, $bad failed"
[[ $bad == 0 ]]
