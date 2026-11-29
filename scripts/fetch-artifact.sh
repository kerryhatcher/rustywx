#!/usr/bin/env bash
# Fetch one Actions artifact by ID and extract it only after the raw ZIP has
# been authenticated against the digest that this run's upload step reported.
#
# Usage: fetch-artifact.sh --repo OWNER/REPO --run-id N --id N --name NAME \
#          --digest HEX64 --head-sha SHA40 --dest DIR --provenance FILE
#
# Needs `gh` (GH_TOKEN with actions: read), jq, python3 and sha256sum. Read-only:
# it never writes to GitHub. Order matters and is fail-closed:
#   1. artifact metadata must match this run, name, head commit and not expired;
#   2. the raw ZIP is downloaded to a scratch file and hashed;
#   3. the hash must equal the upload digest (bare lowercase SHA-256);
#   4. only then is the ZIP unpacked, flat files only, into a new directory.
# A failure at 1-3 leaves DEST uncreated.
set -uo pipefail

repo='' run_id='' id='' name='' digest='' head_sha='' dest='' provenance=''
usage() { echo 'usage: fetch-artifact.sh --repo R --run-id N --id N --name NAME --digest HEX64 --head-sha SHA --dest DIR --provenance FILE' >&2; exit 2; }
while (($#)); do
  [[ $# -ge 2 ]] || usage
  case "$1" in
    --repo) repo=$2 ;; --run-id) run_id=$2 ;; --id) id=$2 ;; --name) name=$2 ;; --digest) digest=$2 ;;
    --head-sha) head_sha=$2 ;; --dest) dest=$2 ;; --provenance) provenance=$2 ;;
    *) usage ;;
  esac
  shift 2
done
[[ -n $repo && -n $run_id && -n $id && -n $name && -n $digest && -n $head_sha && -n $dest && -n $provenance ]] || usage
fail() { echo "FETCH FAILED: $1" >&2; exit 1; }

[[ $repo =~ ^[A-Za-z0-9._-]+/[A-Za-z0-9._-]+$ ]] || fail "invalid repository"
[[ $run_id =~ ^[1-9][0-9]*$ ]] || fail "invalid run id"
[[ $id =~ ^[1-9][0-9]*$ ]] || fail "invalid artifact id"
[[ $name =~ ^[A-Za-z0-9._-]+$ ]] || fail "invalid artifact name"
[[ $digest =~ ^[0-9a-f]{64}$ ]] || fail "digest is not a bare lowercase sha256"
[[ $head_sha =~ ^[0-9a-f]{40}$ ]] || fail "invalid head sha"
[[ ! -e $dest ]] || fail "destination already exists"
command -v gh >/dev/null && command -v jq >/dev/null && command -v python3 >/dev/null || fail "gh, jq and python3 are required"

scratch=$(mktemp -d) || fail "cannot create scratch directory"
trap 'rm -rf "$scratch"' EXIT

meta=$(gh api "repos/$repo/actions/artifacts/$id") || fail "cannot read metadata of artifact $id"
field() { jq -er "$1" <<<"$meta" 2>/dev/null; }
[[ $(field '.id | tostring') == "$id" ]] || fail "artifact id does not match $id"
[[ $(field '.name') == "$name" ]] || fail "artifact $id is not named $name"
[[ $(field '.expired | tostring') == false ]] || fail "artifact $id has expired"
[[ $(field '.workflow_run.id | tostring') == "$run_id" ]] || fail "artifact $id belongs to a different run"
[[ $(field '.workflow_run.head_sha') == "$head_sha" ]] || fail "artifact $id was built from a different commit"
api_digest=$(jq -r '.digest // ""' <<<"$meta") || fail "cannot read artifact digest"
created_at=$(jq -r '.created_at // ""' <<<"$meta") || fail "cannot read created_at"

gh api "repos/$repo/actions/artifacts/$id/zip" >"$scratch/artifact.zip" || fail "cannot download artifact $id"
[[ -s $scratch/artifact.zip ]] || fail "downloaded ZIP is empty"
zip_size=$(stat -c %s -- "$scratch/artifact.zip") || fail "cannot stat ZIP"
sum=$(sha256sum -- "$scratch/artifact.zip") || fail "cannot hash ZIP"
sum=${sum%% *}
[[ $sum == "$digest" ]] || fail "raw ZIP sha256 $sum does not match upload digest $digest"
[[ -z $api_digest || $api_digest == "sha256:$digest" ]] || fail "service digest differs from the upload digest"

mkdir -m 700 -- "$dest" || fail "cannot create destination"
python3 -I - "$scratch/artifact.zip" "$dest" <<'PY' || { rm -rf -- "$dest"; fail "unsafe or unreadable ZIP contents"; }
import os, stat, sys, zipfile
zip_path, dest = sys.argv[1:3]
limit = 2 * 1024 ** 3
with zipfile.ZipFile(zip_path) as zf:
    infos = zf.infolist()
    if not infos:
        raise SystemExit('empty archive')
    seen, total = set(), 0
    for info in infos:
        n = info.filename
        mode = info.external_attr >> 16
        if (info.is_dir() or not n or '/' in n or '\\' in n or n in ('.', '..') or n in seen
                or any(ord(c) < 32 for c in n) or info.flag_bits & 1
                or (stat.S_IFMT(mode) and not stat.S_ISREG(mode))):
            raise SystemExit('unsafe member: %r' % n)
        seen.add(n)
        total += info.file_size
        if total > limit:
            raise SystemExit('archive too large')
    for info in infos:
        target = os.path.join(dest, info.filename)
        with zf.open(info) as src, open(target, 'xb') as out:
            written = 0
            while chunk := src.read(1 << 20):
                written += len(chunk)
                if written > info.file_size:
                    raise SystemExit('member larger than declared: %r' % info.filename)
                out.write(chunk)
PY

jq -n --arg id "$id" --arg name "$name" --arg run_id "$run_id" --arg head_sha "$head_sha" \
  --arg created_at "$created_at" --arg zip_sha256 "$sum" --argjson zip_size "$zip_size" \
  --arg service_digest "$api_digest" \
  '{id: $id, name: $name, run_id: $run_id, head_sha: $head_sha, expired: false, created_at: $created_at,
    zip_sha256: $zip_sha256, zip_size: $zip_size, service_digest: $service_digest}' >"$provenance" \
  || { rm -rf -- "$dest"; fail "cannot write provenance"; }
echo "fetched artifact $id ($name): raw ZIP sha256 $sum matches the upload digest"
