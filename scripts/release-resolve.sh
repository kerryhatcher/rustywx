#!/usr/bin/env bash
# Read-only: bind one explicit, immutable release candidate. Requires exactly one
# draft release for the tag with the expected ID, a lightweight tag that resolves
# to the expected source SHA, and matching package/manifest versions in the
# checked-out source. A failed lookup is an error, never "not found".
#
# Usage: release-resolve.sh --repo R --tag vX.Y.Z --release-id N --source-sha S \
#          --helper-sha H --source-dir DIR --helper-dir DIR --out candidate.json
set -uo pipefail
PROG=release-resolve
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd) || exit 2
# shellcheck source=scripts/release-common.sh
source "$here/release-common.sh"

repo='' tag='' rid='' ssha='' hsha='' sdir='' hdir='' out=''
usage() { echo 'usage: release-resolve.sh --repo R --tag T --release-id N --source-sha S --helper-sha H --source-dir D --helper-dir D --out F' >&2; exit 2; }
while (($#)); do
  [[ $# -ge 2 ]] || usage
  case "$1" in --repo) repo=$2 ;; --tag) tag=$2 ;; --release-id) rid=$2 ;; --source-sha) ssha=$2 ;; --helper-sha) hsha=$2 ;;
    --source-dir) sdir=$2 ;; --helper-dir) hdir=$2 ;; --out) out=$2 ;; *) usage ;; esac
  shift 2
done
[[ -n $repo && -n $tag && -n $rid && -n $ssha && -n $hsha && -n $sdir && -n $hdir && -n $out ]] || usage
need_tools gh jq git awk
is_repo "$repo" || die "invalid repository"
is_tag "$tag" || die "invalid tag"
is_id "$rid" || die "invalid release id"
is_sha40 "$ssha" || die "source sha must be 40 lowercase hex characters"
is_sha40 "$hsha" || die "helper sha must be 40 lowercase hex characters"
version=${tag#v}

head_of() { git -C "$1" rev-parse HEAD 2>/dev/null; }
[[ $(head_of "$sdir") == "$ssha" ]] || die "source checkout HEAD is not $ssha"
[[ $(head_of "$hdir") == "$hsha" ]] || die "helper checkout HEAD is not $hsha"
pkg=$(awk -F '"' '/^version = / { print $2; exit }' "$sdir/app/Cargo.toml") || die "cannot read app/Cargo.toml"
man=$(jq -r '.app // ""' "$sdir/.release-please-manifest.json") || die "cannot read the release-please manifest"
[[ $pkg == "$version" ]] || die "app/Cargo.toml says '$pkg', not $version"
[[ $man == "$version" ]] || die "release-please manifest says '$man', not $version"

# The releases/tags/ endpoint hides drafts, so list and filter.
all=$(api_list "repos/$repo/releases?per_page=100") || die "cannot list releases"
match=$(jq -c --arg t "$tag" '[.[] | select(.tag_name == $t)]' <<<"$all") || die "cannot filter releases"
[[ $(jq length <<<"$match") == 1 ]] || die "expected exactly one release for $tag, found $(jq length <<<"$match")"
[[ $(jq -r '.[0].id | tostring' <<<"$match") == "$rid" ]] || die "release id for $tag is not $rid"
[[ $(jq -r '.[0].draft | tostring' <<<"$match") == true ]] || die "release $tag is not a draft"

ref=$(gh api "repos/$repo/git/ref/tags/$tag") || die "cannot read tag ref $tag"
[[ $(jq -r '.object.type // ""' <<<"$ref") == commit ]] || die "tag $tag is not a lightweight tag"
[[ $(jq -r '.object.sha // ""' <<<"$ref") == "$ssha" ]] || die "tag $tag does not resolve to $ssha"

write_atomic "$out" "$(jq -n --arg repo "$repo" --arg tag "$tag" --arg version "$version" --argjson rid "$rid" --arg s "$ssha" --arg h "$hsha" \
  '{repo: $repo, tag: $tag, version: $version, release_id: $rid, source_sha: $s, helper_sha: $h}')" || die "cannot write $out"
echo "RESOLVED $tag release $rid at $ssha"
