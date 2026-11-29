#!/usr/bin/env bash
# Promote a fully staged DRAFT to public. Plan-only unless --apply (same writer
# guard and approval record as staging). Re-lists the draft and requires the
# asset IDs, names, sizes and digests in stage.json and nothing extra, then reads
# the release back. A release that is already public with exactly those assets is
# reported as already promoted, with no write.
#
# Usage: release-promote.sh --candidate F --gate F --stage stage.json --out promote.json [--approval F] [--apply]
set -uo pipefail
PROG=release-promote
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd) || exit 2
# shellcheck source=scripts/release-common.sh
source "$here/release-common.sh"

cand='' gate='' stage='' out='' approval='' apply=0
usage() { echo 'usage: release-promote.sh --candidate F --gate F --stage F --out F [--approval F] [--apply]' >&2; exit 2; }
while (($#)); do
  case "$1" in
    --apply) apply=1; shift ;;
    --candidate) cand=${2:-}; shift 2 ;; --gate) gate=${2:-}; shift 2 ;; --stage) stage=${2:-}; shift 2 ;;
    --out) out=${2:-}; shift 2 ;; --approval) approval=${2:-}; shift 2 ;;
    *) usage ;;
  esac
done
[[ -n $cand && -n $gate && -n $stage && -n $out ]] || usage
need_tools gh jq
load_candidate "$cand"
bind_gate "$gate"
[[ -r $stage && ! -L $stage ]] || die "unreadable stage record"
jq -e --arg repo "$REPO" --arg tag "$TAG" --argjson rid "$RELEASE_ID" --arg s "$SOURCE_SHA" --arg h "$HELPER_SHA" --argjson arts "$GATE_ARTIFACTS" \
  '.repo == $repo and .tag == $tag and .release_id == $rid and .source_sha == $s and .helper_sha == $h and .artifacts == $arts and (.assets | length > 0)' "$stage" >/dev/null 2>&1 \
  || die "stage record does not match the candidate and gate record"

assets_match() { # stage.json assets == live assets exactly
  local live
  live=$(api_list "repos/$REPO/releases/$RELEASE_ID/assets?per_page=100") || die "cannot list release assets"
  jq -e --slurpfile st "$stage" '
    ($st[0].assets | sort_by(.name)) as $want
    | (map({id: (.id | tostring), name, size, digest, state}) | sort_by(.name)) as $have
    | ($have | length) == ($want | length)
      and all(range(0; $have | length); ($have[.].state == "uploaded") and ($have[.] | del(.state)) == $want[.])' >/dev/null <<<"$live"
}

rel=$(gh api "repos/$REPO/releases/$RELEASE_ID") || die "cannot read release $RELEASE_ID"
if [[ $(jq -r '.draft | tostring' <<<"$rel") == false ]]; then
  recheck_binding false
  assets_match || die "release is public but its assets differ from stage.json"
  echo "already promoted: release $RELEASE_ID is public with exactly the staged assets; no write"
  exit 0
fi
recheck_binding true
assets_match || die "draft assets differ from stage.json (an ID, digest, size or name changed, or an extra asset exists)"
echo "PLAN promote release $RELEASE_ID ($TAG) with $(jq '.assets | length' "$stage") staged assets"
if [[ $apply != 1 ]]; then echo "plan only: no writes (pass --apply with an approved record to promote)"; exit 0; fi

require_writers "$apply"
check_approval "$approval" promote "$(jq -cn --argjson d "$(gate_digests)" --slurpfile st "$stage" '{artifact_digests: $d, changes: {assets: ($st[0].assets | map(.id) | sort)}}')"
approved_ids=$(jq -cS '.changes.assets // null' "$approval") || die "cannot read approval"
[[ $approved_ids == "$(jq -cS '.assets | map(.id) | sort' "$stage")" ]] || die "approval asset IDs differ from stage.json"

recheck_binding true
assets_match || die "draft assets changed since the plan"
gh api -X PATCH "repos/$REPO/releases/$RELEASE_ID" -F draft=false -f make_latest=true >/dev/null || die "cannot publish release $RELEASE_ID"
recheck_binding false
assets_match || die "published release assets differ from stage.json"
write_atomic "$out" "$(jq -n --arg tag "$TAG" --argjson rid "$RELEASE_ID" '{tag: $tag, release_id: $rid, draft: false}')" || die "cannot write $out"
echo "PROMOTED $TAG"
