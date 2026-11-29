#!/usr/bin/env bash
# Stage gated bytes onto the DRAFT release. Plan-only unless --apply, and --apply
# also needs require_writers (variable, main, workflow_dispatch) plus an approval
# record bound to the release ID, artifact digests and the exact computed changes.
# Never creates a release or a tag, never touches a public release, never uses
# --clobber, never deletes anything but a draft asset of the expected manifest.
#
# Usage: release-stage.sh --candidate F --gate F --assets DIR --manifest F --out stage.json
#          [--approval F] [--apply]
set -uo pipefail
PROG=release-stage
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd) || exit 2
# shellcheck source=scripts/release-common.sh
source "$here/release-common.sh"

cand='' gate='' assets='' manifest='' out='' approval='' apply=0
usage() { echo 'usage: release-stage.sh --candidate F --gate F --assets DIR --manifest F --out F [--approval F] [--apply]' >&2; exit 2; }
while (($#)); do
  case "$1" in
    --apply) apply=1; shift ;;
    --candidate) cand=${2:-}; shift 2 ;; --gate) gate=${2:-}; shift 2 ;; --assets) assets=${2:-}; shift 2 ;;
    --manifest) manifest=${2:-}; shift 2 ;; --out) out=${2:-}; shift 2 ;; --approval) approval=${2:-}; shift 2 ;;
    *) usage ;;
  esac
done
[[ -n $cand && -n $gate && -n $assets && -n $manifest && -n $out ]] || usage
need_tools gh jq sha256sum stat
load_candidate "$cand"
bind_gate "$gate"
[[ -d $assets && ! -L $assets ]] || die "asset directory is missing"
[[ -r $manifest ]] || die "unreadable manifest"

# --- the gated set must be exactly the production manifest -----------------
want_rows=''
while IFS=' ' read -r job name extra; do
  [[ -z $job || $job == \#* ]] && continue
  [[ -z $extra && -n $name ]] || die "malformed manifest row: $job $name"
  want_rows+="$job ${name//@VERSION@/$VERSION}"$'\n'
done <"$manifest"
want_rows=$(printf '%s' "$want_rows" | LC_ALL=C sort)
have_rows=$(jq -r '.assets[] | .job + " " + .name' "$gate" | LC_ALL=C sort) || die "gate record has no assets"
[[ $want_rows == "$have_rows" && -n $want_rows ]] || die "gate assets are not exactly the production manifest"

# Re-hash every local byte against the gate record before anything is planned.
while IFS=$'\t' read -r job name size sum; do
  f="$assets/$job/$name"
  [[ -f $f && ! -L $f ]] || die "$name: gated file is missing"
  [[ $(stat -c %s -- "$f") == "$size" ]] || die "$name: size differs from the gate record"
  got=$(sha256sum -- "$f") || die "$name: cannot hash"
  [[ ${got%% *} == "$sum" ]] || die "$name: sha256 differs from the gate record"
done < <(jq -r '.assets[] | [.job, .name, (.size | tostring), .sha256] | @tsv' "$gate")

# Upload order: archives, AppImages, checksums, then zsync maps.
rank() { case $1 in *.tar.gz|*.zip) echo 1 ;; *.AppImage) echo 2 ;; *.sha256) echo 3 ;; *.zsync) echo 4 ;; *) echo 9 ;; esac; }
ordered=$(jq -r '.assets[] | [.job, .name] | @tsv' "$gate" | while IFS=$'\t' read -r j n; do printf '%s\t%s\t%s\n' "$(rank "$n")" "$j" "$n"; done | LC_ALL=C sort) || die "cannot order assets"

recheck_binding true
existing=$(api_list "repos/$REPO/releases/$RELEASE_ID/assets?per_page=100") || die "cannot list release assets"
dups=$(jq -r 'group_by(.name) | map(select(length > 1) | .[0].name) | join(",")' <<<"$existing") || die "cannot read release assets"
[[ -z $dups ]] || die "duplicate asset names on the draft: $dups"
unexpected=$(jq -r --argjson want "$(jq -c '[.assets[].name]' "$gate")" '[.[] | select(.name as $n | $want | index($n) | not) | .name] | join(",")' <<<"$existing") || die "cannot read release assets"
[[ -z $unexpected ]] || die "draft has assets outside the manifest (nothing was written; decide by hand): $unexpected"

keep='[]' add='[]' replace='[]' uploads=()
while IFS=$'\t' read -r _ job name; do
  size=$(jq -r --arg n "$name" '.assets[] | select(.name == $n) | .size' "$gate")
  sum=$(jq -r --arg n "$name" '.assets[] | select(.name == $n) | .sha256' "$gate")
  cur=$(jq -c --arg n "$name" '[.[] | select(.name == $n)] | .[0] // empty' <<<"$existing")
  if [[ -z $cur ]]; then
    add=$(jq -c --arg n "$name" '. + [$n]' <<<"$add"); uploads+=("$job"$'\t'"$name"$'\t'"")
  elif jq -e --argjson size "$size" --arg d "sha256:$sum" '.state == "uploaded" and .size == $size and .digest == $d' >/dev/null <<<"$cur"; then
    keep=$(jq -c --arg n "$name" '. + [$n]' <<<"$keep")
  else
    aid=$(jq -r '.id | tostring' <<<"$cur")
    replace=$(jq -c --arg n "$name" '. + [$n]' <<<"$replace"); uploads+=("$job"$'\t'"$name"$'\t'"$aid")
  fi
done <<<"$ordered"
changes=$(jq -cn --argjson add "$add" --argjson replace "$replace" '{add: $add, replace: ($replace | sort)}')
echo "PLAN keep=$(jq -c . <<<"$keep") changes=$changes"
if [[ $apply != 1 ]]; then echo "plan only: no writes (pass --apply with an approved record to stage)"; exit 0; fi

# --- writes ----------------------------------------------------------------
require_writers "$apply"
check_approval "$approval" stage "$(jq -cn --argjson d "$(gate_digests)" --argjson c "$(jq -cS '{add: (.add | sort), replace}' <<<"$changes")" '{artifact_digests: $d, changes: $c}')"

verify_asset() { # $1 = name; requires exactly one uploaded asset matching the gate
  local name=$1 size sum list
  size=$(jq -r --arg n "$name" '.assets[] | select(.name == $n) | .size' "$gate")
  sum=$(jq -r --arg n "$name" '.assets[] | select(.name == $n) | .sha256' "$gate")
  list=$(api_list "repos/$REPO/releases/$RELEASE_ID/assets?per_page=100") || die "cannot re-list assets"
  jq -e --arg n "$name" --argjson size "$size" --arg d "sha256:$sum" \
    '[.[] | select(.name == $n)] | length == 1 and (.[0].state == "uploaded" and .[0].size == $size and .[0].digest == $d)' >/dev/null <<<"$list" \
    || die "$name: uploaded asset does not match the gate record (stopped; re-run resumes from the re-list)"
}
for row in "${uploads[@]}"; do
  IFS=$'\t' read -r job name aid <<<"$row"
  recheck_binding true
  if [[ -n $aid ]]; then
    gh api -X DELETE "repos/$REPO/releases/assets/$aid" >/dev/null || die "$name: cannot delete stale draft asset $aid"
  fi
  gh release upload "$TAG" "$assets/$job/$name" --repo "$REPO" || die "$name: upload failed (re-run resumes)"
  verify_asset "$name"
  echo "staged $name"
done

recheck_binding true
final=$(api_list "repos/$REPO/releases/$RELEASE_ID/assets?per_page=100") || die "cannot list final assets"
rec=$(jq -c --slurpfile g "$gate" '
  ($g[0].assets) as $want
  | if (length == ($want | length)) and ([.[].name] | sort) == ([$want[].name] | sort)
       and all(.[]; . as $a | $a.state == "uploaded" and ($want[] | select(.name == $a.name) | (.size == $a.size and ("sha256:" + .sha256) == $a.digest)))
    then [.[] | {id: (.id | tostring), name, size, digest}] | sort_by(.name) else error("mismatch") end' <<<"$final") || die "final asset set does not equal the gate record"
write_atomic "$out" "$(jq -n --arg repo "$REPO" --arg tag "$TAG" --argjson rid "$RELEASE_ID" --arg s "$SOURCE_SHA" --arg h "$HELPER_SHA" \
  --argjson arts "$GATE_ARTIFACTS" --arg run "$(jq -r '.run_id' "$gate")" --arg att "$(jq -r '.run_attempt' "$gate")" --argjson assets "$rec" \
  '{repo: $repo, tag: $tag, release_id: $rid, source_sha: $s, helper_sha: $h, gate_run_id: $run, gate_run_attempt: $att, artifacts: $arts, assets: $assets}')" || die "cannot write $out"
echo "STAGED $(jq length <<<"$rec") assets"
