#!/usr/bin/env bash
# Shared helpers for the release preflight/resolve/stage/promote scripts.
# Source it after setting PROG. It never enables `set -e`: bash disables errexit
# inside `||`/`if`, so every command is tested explicitly and a failure calls
# `die`. Everything here is read-only except the helpers the writers call, and
# those writers refuse to run unless `require_writers` passes.

die() { echo "$PROG FAILED: $1" >&2; exit 1; }

need_tools() {
  local t
  for t in "$@"; do command -v "$t" >/dev/null || die "required tool is missing: $t"; done
}

is_sha40() { [[ ${1:-} =~ ^[0-9a-f]{40}$ ]]; }
is_hex64() { [[ ${1:-} =~ ^[0-9a-f]{64}$ ]]; }
is_tag() { [[ ${1:-} =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]]; }
is_repo() { [[ ${1:-} =~ ^[A-Za-z0-9._-]+/[A-Za-z0-9._-]+$ ]]; }
is_id() { [[ ${1:-} =~ ^[1-9][0-9]*$ ]]; }

# Every page of a list endpoint as one JSON array. Any API error fails.
api_list() {
  local out
  out=$(gh api --paginate --slurp "$1") || return 1
  jq -ce 'if type == "array" then (add // []) else error("not a list") end' <<<"$out"
}

# Load and validate a candidate.json (the immutable identity of one release
# candidate). Sets REPO TAG VERSION RELEASE_ID SOURCE_SHA HELPER_SHA.
load_candidate() {
  local f=$1
  [[ -r $f && ! -L $f ]] || die "unreadable candidate file"
  jq -e 'type == "object"' "$f" >/dev/null 2>&1 || die "candidate is not a JSON object"
  REPO=$(jq -r '.repo // ""' "$f") || die "cannot read candidate"
  TAG=$(jq -r '.tag // ""' "$f") || die "cannot read candidate"
  VERSION=$(jq -r '.version // ""' "$f") || die "cannot read candidate"
  RELEASE_ID=$(jq -r '.release_id // "" | tostring' "$f") || die "cannot read candidate"
  SOURCE_SHA=$(jq -r '.source_sha // ""' "$f") || die "cannot read candidate"
  HELPER_SHA=$(jq -r '.helper_sha // ""' "$f") || die "cannot read candidate"
  is_repo "$REPO" || die "candidate has an invalid repo"
  is_tag "$TAG" || die "candidate has an invalid tag"
  [[ $TAG == "v$VERSION" ]] || die "candidate tag does not match its version"
  is_id "$RELEASE_ID" || die "candidate has an invalid release id"
  is_sha40 "$SOURCE_SHA" || die "candidate has an invalid source sha"
  is_sha40 "$HELPER_SHA" || die "candidate has an invalid helper sha"
}

# The gate record must be a passing production record for exactly this
# candidate. Sets GATE_ARTIFACTS (job -> {id,digest}) as compact JSON.
bind_gate() {
  local g=$1 jobs
  [[ -r $g && ! -L $g ]] || die "unreadable gate record"
  jq -e '.pass == true' "$g" >/dev/null 2>&1 || die "gate record is not a pass"
  [[ $(jq -r '.mode // ""' "$g") == production ]] || die "gate record is not production mode (rehearsal records can never stage a release)"
  [[ $(jq -r '.tag // ""' "$g") == "$TAG" ]] || die "gate record is for a different tag"
  [[ $(jq -r '.version // ""' "$g") == "$VERSION" ]] || die "gate record is for a different version"
  [[ $(jq -r '.source_sha // ""' "$g") == "$SOURCE_SHA" ]] || die "gate record is for a different source sha"
  [[ $(jq -r '.helper_sha // ""' "$g") == "$HELPER_SHA" ]] || die "gate record is for a different helper sha"
  # No waiver mechanism exists yet: any native launch-smoke failure blocks.
  jq -e '(.launch_smoke_failures // null) == []' "$g" >/dev/null 2>&1 \
    || die "gate record has unwaived native launch smoke failures: $(jq -rc '.launch_smoke_failures // "unrecorded"' "$g")"
  jobs=$(jq -r '.artifacts | keys | join(",")' "$g") || die "gate record has no artifacts"
  [[ $jobs == build-linux-aarch64,build-linux-x86_64,build-macos-aarch64,build-windows-x86_64 ]] || die "gate record does not name exactly the four build jobs"
  jq -e '[.artifacts[] | (.id | tostring | test("^[1-9][0-9]*$")) and (.digest | test("^[0-9a-f]{64}$"))] | all' "$g" >/dev/null 2>&1 \
    || die "gate record has an invalid artifact id or digest"
  GATE_ARTIFACTS=$(jq -c '.artifacts | map_values({id: (.id | tostring), digest})' "$g") || die "cannot read gate artifacts"
}

# Re-read the release by ID and the tag ref, and require the recorded identity.
# $1 = expected draft state (true|false). Called before every write.
recheck_binding() {
  local want_draft=$1 rel ref
  rel=$(gh api "repos/$REPO/releases/$RELEASE_ID") || die "cannot read release $RELEASE_ID"
  [[ $(jq -r '.id | tostring' <<<"$rel") == "$RELEASE_ID" ]] || die "release id changed"
  [[ $(jq -r '.tag_name // ""' <<<"$rel") == "$TAG" ]] || die "release $RELEASE_ID no longer has tag $TAG"
  [[ $(jq -r '.draft | tostring' <<<"$rel") == "$want_draft" ]] || die "release $RELEASE_ID draft state is not $want_draft"
  ref=$(gh api "repos/$REPO/git/ref/tags/$TAG") || die "cannot read tag ref $TAG"
  [[ $(jq -r '.ref // ""' <<<"$ref") == "refs/tags/$TAG" ]] || die "tag ref is not refs/tags/$TAG"
  [[ $(jq -r '.object.type // ""' <<<"$ref") == commit ]] || die "tag $TAG is not a lightweight tag"
  [[ $(jq -r '.object.sha // ""' <<<"$ref") == "$SOURCE_SHA" ]] || die "tag $TAG no longer resolves to the recorded source sha"
}

# Writers are off unless every one of these holds. Tests set the same
# variables against a stub `gh`; nothing else enables a write.
require_writers() { # $1 = apply flag (0|1)
  [[ $1 == 1 ]] || die "internal: require_writers called without --apply"
  [[ ${RELEASE_WRITERS_ENABLED:-} == true ]] || die "writers are disabled (RELEASE_WRITERS_ENABLED is not 'true')"
  [[ ${GITHUB_REF:-} == refs/heads/main ]] || die "writers run only from refs/heads/main"
  [[ ${GITHUB_EVENT_NAME:-} == workflow_dispatch ]] || die "writers run only from workflow_dispatch"
  [[ ${GITHUB_REPOSITORY:-} == "$REPO" ]] || die "GITHUB_REPOSITORY does not match the candidate repo"
}

# An approval record is bound to exact values. $1 = file, $2 = action,
# $3 = compact JSON of the expected extra fields (compared field by field).
check_approval() {
  local f=$1 action=$2 want=$3 got
  [[ -n $f && -r $f && ! -L $f ]] || die "an approval record is required for --apply"
  jq -e 'type == "object"' "$f" >/dev/null 2>&1 || die "approval is not a JSON object"
  [[ $(jq -r '.action // ""' "$f") == "$action" ]] || die "approval is not for action $action"
  [[ $(jq -r '.release_id // "" | tostring' "$f") == "$RELEASE_ID" ]] || die "approval names a different release id"
  [[ $(jq -r '.tag // ""' "$f") == "$TAG" ]] || die "approval names a different tag"
  [[ $(jq -r '.source_sha // ""' "$f") == "$SOURCE_SHA" ]] || die "approval names a different source sha"
  [[ $(jq -r '.helper_sha // ""' "$f") == "$HELPER_SHA" ]] || die "approval names a different helper sha"
  got=$(jq -cS '.artifact_digests // null' "$f") || die "cannot read approval"
  [[ $got == "$(jq -cS '.artifact_digests' <<<"$want")" ]] || die "approval artifact digests differ from the gate record"
  got=$(jq -cS '.changes // null' "$f") || die "cannot read approval"
  [[ $got == "$(jq -cS '.changes' <<<"$want")" ]] || die "approval changes differ from the computed plan (nothing was written)"
}

# Digest map {job: digest} from GATE_ARTIFACTS.
gate_digests() { jq -c 'map_values(.digest)' <<<"$GATE_ARTIFACTS"; }

# Atomic JSON write.
write_atomic() { # $1 = path, $2 = JSON text
  local tmp
  tmp=$(mktemp "$1.XXXXXX") || return 1
  printf '%s\n' "$2" >"$tmp" && mv -f "$tmp" "$1" || { rm -f "$tmp"; return 1; }
}
