#!/usr/bin/env bash
# Read-only crates.io sparse-index check. Prints `skip` (exact version already
# published) or `publish`. With --expect-present it succeeds only if the version
# is present. HTTP 404, any other status, a network error or a parse error FAILS;
# none of them is ever read as "absent". Registry publication has its own
# approval; this script never publishes. Every index line must be for the
# requested crate, and an empty index is an error.
#
# Usage: crates-index-check.sh --crate NAME --version X.Y.Z [--expect-present]
set -uo pipefail
PROG=crates-index-check
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd) || exit 2
# shellcheck source=scripts/release-common.sh
source "$here/release-common.sh"
crate='' version='' expect=0
while (($#)); do
  [[ $1 == --expect-present || $# -ge 2 ]] || die "option requires a value: $1"
  case "$1" in --crate) crate=${2:-}; shift 2 ;; --version) version=${2:-}; shift 2 ;; --expect-present) expect=1; shift ;; *) die "usage: --crate N --version V [--expect-present]" ;; esac
done
[[ $crate =~ ^[a-z0-9_-]+$ && $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "invalid crate or version"
need_tools curl jq
n=${#crate}
case $n in 1) p="1/$crate" ;; 2) p="2/$crate" ;; 3) p="3/${crate:0:1}/$crate" ;; *) p="${crate:0:2}/${crate:2:2}/$crate" ;; esac
body=$(mktemp) || die "cannot create scratch file"
trap 'rm -f "$body"' EXIT
code=$(curl --proto '=https' --tlsv1.2 -sS --max-time 30 -o "$body" -w '%{http_code}' "https://index.crates.io/$p") || die "network error reading the index"
[[ $code == 200 ]] || die "index returned HTTP $code (404 means the crate is missing, which is an error)"
jq -es --arg c "$crate" 'length > 0 and all(.[]; .name == $c and (.vers | type == "string"))' "$body" >/dev/null 2>&1 || die "index is empty, unparsable or names another crate"
found=$(jq -rs --arg v "$version" '[.[] | select(.vers == $v)] | length' "$body") || die "cannot parse the index"
[[ $found =~ ^[0-9]+$ ]] || die "cannot parse the index"
if ((found > 0)); then echo skip; exit 0; fi
if ((expect)); then die "version $version is not in the index"; fi
echo publish
