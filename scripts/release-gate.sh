#!/usr/bin/env bash
# Fail-closed release gate: one predicate over the four build jobs.
#
# Usage: release-gate.sh --mode rehearsal-signed --version X.Y.Z --tag vX.Y.Z \
#          --source-sha SHA --helper-sha SHA --needs needs.json --artifacts DIR \
#          --provenance DIR --manifest FILE --out gate.json --run-id N --run-attempt N
#
# --source-sha is the commit that was built; --helper-sha is the commit that
# supplied the workflow and scripts (they may differ). DIR holds one
# subdirectory per build job, each fetched by artifact ID with
# scripts/fetch-artifact.sh, which hashed the raw ZIP against the upload digest
# before extraction and wrote <job>.json into the provenance directory. The gate
# re-checks that record, so it never trusts bytes it cannot tie to this run.
# No `set -e`: bash disables errexit inside `||`/`if`, so every command below
# is tested explicitly and a failure calls `fail`, which records the first
# reason in gate.json and exits 1.
set -uo pipefail

REQUIRED_JOBS=(build-linux-x86_64 build-linux-aarch64 build-macos-aarch64 build-windows-x86_64)
mode='' version='' tag='' source_sha='' helper_sha='' needs='' artifacts='' provenance='' manifest='' out='' run_id='' run_attempt=''

usage() { echo 'usage: release-gate.sh --mode rehearsal-signed --version V --tag T --source-sha S --helper-sha H --needs F --artifacts D --provenance D --manifest F --out F --run-id N --run-attempt N' >&2; exit 2; }
while (($#)); do
  [[ $# -ge 2 ]] || usage
  case "$1" in
    --mode) mode=$2 ;; --version) version=$2 ;; --tag) tag=$2 ;; --source-sha) source_sha=$2 ;; --helper-sha) helper_sha=$2 ;; --provenance) provenance=$2 ;;
    --needs) needs=$2 ;; --artifacts) artifacts=$2 ;; --manifest) manifest=$2 ;; --out) out=$2 ;;
    --run-id) run_id=$2 ;; --run-attempt) run_attempt=$2 ;;
    *) usage ;;
  esac
  shift 2
done
[[ -n $out && -n $mode && -n $needs && -n $artifacts && -n $manifest ]] || usage  # identity fields are validated below so an empty one is recorded as a gate failure

declare -A job_id job_digest job_meta
assets='[]' launch_fail='[]'

write_json() { # $1 = pass (true|false), $2 = reason
  local ids='{}' job tmp
  for job in "${!job_id[@]}"; do
    ids=$(jq -c --arg j "$job" --arg id "${job_id[$job]}" --arg d "${job_digest[$job]:-}" --argjson m "${job_meta[$job]:-{\}}" \
      '. + {($j): ({id: $id, digest: $d} + $m)}' <<<"$ids") || ids='{}'
  done
  tmp=$(mktemp "$out.XXXXXX") || return 1
  jq -n --argjson pass "$1" --arg reason "$2" --arg mode "$mode" --arg version "$version" --arg tag "$tag" \
    --arg source_sha "$source_sha" --arg helper_sha "$helper_sha" --arg run_id "$run_id" --arg run_attempt "$run_attempt" \
    --argjson artifacts "$ids" --argjson assets "$assets" --argjson launch_fail "$launch_fail" \
    '{pass: $pass, reason: $reason, mode: $mode, version: $version, tag: $tag, source_sha: $source_sha, helper_sha: $helper_sha,
      run_id: $run_id, run_attempt: $run_attempt, launch_smoke_failures: $launch_fail,
      artifacts: $artifacts, assets: $assets}' >"$tmp" || { rm -f "$tmp"; return 1; }
  mv -f "$tmp" "$out"
}
fail() {
  echo "GATE FAILED: $1" >&2
  write_json false "$1" || echo 'GATE FAILED: could not write gate.json' >&2
  exit 1
}

# --- inputs ---------------------------------------------------------------
[[ $mode == rehearsal-signed ]] || fail "unsupported mode: $mode"
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || fail "invalid version: $version"
[[ $tag == "v$version" ]] || fail "tag $tag does not match version $version"
[[ $source_sha =~ ^[0-9a-f]{40}$ ]] || fail "invalid source sha"
[[ $helper_sha =~ ^[0-9a-f]{40}$ ]] || fail "invalid helper sha"
[[ $run_id =~ ^[1-9][0-9]*$ ]] || fail "invalid run id"
[[ $run_attempt =~ ^[1-9][0-9]*$ ]] || fail "invalid run attempt"
[[ -r $needs ]] || fail "unreadable needs file"
[[ -r $manifest ]] || fail "unreadable manifest"
[[ -d $artifacts && ! -L $artifacts ]] || fail "artifact directory is missing"
[[ -d $provenance && ! -L $provenance ]] || fail "provenance directory is missing"
for tool in gpg python3 sha256sum; do command -v "$tool" >/dev/null || fail "required tool is missing: $tool"; done
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd) || fail "cannot locate the gate directory"
jq -e 'type == "object"' "$needs" >/dev/null 2>&1 || fail "needs is not a JSON object"

# --- build results, artifact IDs and digests -------------------------------
# upload-artifact reports the digest of the ZIP it uploaded as bare lowercase
# hex (no "sha256:" prefix), so that is the only form accepted here.
declare -A job_triple=([build-linux-x86_64]=x86_64-unknown-linux-gnu [build-linux-aarch64]=aarch64-unknown-linux-gnu
  [build-macos-aarch64]=aarch64-apple-darwin [build-windows-x86_64]=x86_64-pc-windows-msvc)
declare -A seen_id seen_digest
for job in "${REQUIRED_JOBS[@]}"; do
  result=$(jq -r --arg j "$job" '.[$j].result // "missing"' "$needs") || fail "cannot read needs.$job"
  [[ $result == success ]] || fail "needs.$job.result is $result"
  out_of() { jq -r --arg j "$job" --arg k "$1" '.[$j].outputs[$k] // ""' "$needs"; }
  id=$(out_of artifact-id) || fail "cannot read needs.$job"
  digest=$(out_of artifact-digest) || fail "cannot read needs.$job"
  [[ $id =~ ^[1-9][0-9]*$ ]] || fail "needs.$job has no valid artifact-id"
  [[ $digest =~ ^[0-9a-f]{64}$ ]] || fail "needs.$job has no valid artifact-digest"
  [[ -z ${seen_id[$id]:-} ]] || fail "needs.$job reuses artifact-id $id of ${seen_id[$id]}"
  [[ -z ${seen_digest[$digest]:-} ]] || fail "needs.$job reuses artifact-digest of ${seen_digest[$digest]}"
  seen_id[$id]=$job seen_digest[$digest]=$job
  job_id[$job]=$id job_digest[$job]=$digest
  toolchain=$(out_of toolchain) || fail "cannot read needs.$job"
  [[ $toolchain == rustc\ [0-9]* && $toolchain == *"host: ${job_triple[$job]};"* ]] || fail "needs.$job has no toolchain record for ${job_triple[$job]}"
  archive_smoke=$(out_of archive-smoke) || fail "cannot read needs.$job"
  native_smoke=$(out_of native-smoke) || fail "cannot read needs.$job"
  launch_smoke=$(out_of launch-smoke) || fail "cannot read needs.$job"
  case "$job" in
    build-linux-*)
      [[ $native_smoke == pass ]] || fail "needs.$job native smoke is '${native_smoke:-missing}'"
      archive_smoke=${archive_smoke:-n/a} launch_smoke=${launch_smoke:-n/a} ;;
    *)
      [[ $archive_smoke == pass ]] || fail "needs.$job archive smoke is '${archive_smoke:-missing}'"
      [[ $launch_smoke == pass || $launch_smoke == fail ]] || fail "needs.$job has no launch smoke outcome"
      native_smoke=${native_smoke:-n/a} ;;
  esac
  job_meta[$job]=$(jq -nc --arg t "$toolchain" --arg a "$archive_smoke" --arg n "$native_smoke" --arg l "$launch_smoke" \
    '{toolchain: $t, archive_smoke: $a, native_smoke: $n, launch_smoke: $l}') || fail "cannot record needs.$job"
done
launch_fail='[]'
for job in "${REQUIRED_JOBS[@]}"; do
  if [[ $(jq -r '.launch_smoke' <<<"${job_meta[$job]}") == fail ]]; then launch_fail=$(jq -c --arg j "$job" '. + [$j]' <<<"$launch_fail"); fi
done

# --- provenance: every artifact is tied to this run, attempt and commit ----
for job in "${REQUIRED_JOBS[@]}"; do
  record="$provenance/$job.json"
  [[ -f $record && ! -L $record ]] || fail "$job: provenance record is missing"
  want_name="rehearsal-${job}-attempt-$run_attempt"
  p=$(jq -c . "$record") || fail "$job: unreadable provenance record"
  pf() { jq -r --arg k "$1" '.[$k] | if . == null then "" else tostring end' <<<"$p"; }
  [[ $(pf id) == "${job_id[$job]}" ]] || fail "$job: provenance names a different artifact id"
  [[ $(pf name) == "$want_name" ]] || fail "$job: artifact is not '$want_name' (wrong attempt or name)"
  [[ $(pf run_id) == "$run_id" ]] || fail "$job: artifact belongs to a different run"
  [[ $(pf head_sha) == "$helper_sha" ]] || fail "$job: artifact was built from a different commit"
  [[ $(pf expired) == false ]] || fail "$job: artifact has expired"
  [[ $(pf zip_sha256) == "${job_digest[$job]}" ]] || fail "$job: raw ZIP hash does not match the upload digest"
  job_meta[$job]=$(jq -c --argjson p "$p" '. + {artifact_name: $p.name, created_at: $p.created_at, zip_size: $p.zip_size, service_digest: $p.service_digest}' <<<"${job_meta[$job]}") || fail "$job: cannot record provenance"
done
# Any other job the caller lists must also have succeeded.
others=$(jq -r --argjson req "$(printf '%s\n' "${REQUIRED_JOBS[@]}" | jq -R . | jq -sc .)" \
  'to_entries[] | select(.key as $k | $req | index($k) | not) | select(.value.result != "success") | .key' "$needs") || fail "cannot read needs"
[[ -z $others ]] || fail "needs.${others%%$'\n'*} did not succeed"

# --- exact asset set -------------------------------------------------------
declare -A expected_by_job
expected_all=''
while IFS=' ' read -r job name extra; do
  [[ -z $job || $job == \#* ]] && continue
  [[ -z $extra && -n $name ]] || fail "malformed manifest row: $job $name"
  name=${name//@VERSION@/$version}
  [[ $name =~ ^[A-Za-z0-9._-]+$ ]] || fail "unsafe manifest name: $name"
  [[ -n ${job_id[$job]:-} ]] || fail "manifest names unknown job: $job"
  [[ $'\n'${expected_by_job[$job]:-} != *$'\n'"$name"$'\n'* ]] || fail "duplicate manifest row: $name"
  expected_by_job[$job]+="$name"$'\n'
  expected_all+="$job $name"$'\n'
done <"$manifest"
for job in "${REQUIRED_JOBS[@]}"; do
  [[ -n ${expected_by_job[$job]:-} ]] || fail "manifest has no files for $job"
done

top=$(find "$artifacts" -mindepth 1 -maxdepth 1 -printf '%f\n' | LC_ALL=C sort) || fail "cannot list artifacts"
[[ $top == "$(printf '%s\n' "${REQUIRED_JOBS[@]}" | LC_ALL=C sort)" ]] || fail "artifact directories are not exactly the four build jobs"

for job in "${REQUIRED_JOBS[@]}"; do
  dir="$artifacts/$job"
  [[ -d $dir && ! -L $dir ]] || fail "$job: artifact directory is missing"
  odd=$(find "$dir" -mindepth 1 ! -type f -print -quit) || fail "$job: cannot list files"
  [[ -z $odd ]] || fail "$job: not a regular top-level file: ${odd#"$dir"/}"
  actual=$(find "$dir" -mindepth 1 -maxdepth 1 -type f -printf '%f\n' | LC_ALL=C sort) || fail "$job: cannot list files"
  want=$(printf '%s' "${expected_by_job[$job]}" | LC_ALL=C sort)
  missing=$(LC_ALL=C comm -13 <(printf '%s\n' "$actual") <(printf '%s\n' "$want")) || fail "$job: cannot compare files"
  [[ -z $missing ]] || fail "$job: missing ${missing%%$'\n'*}"
  extra_file=$(LC_ALL=C comm -23 <(printf '%s\n' "$actual") <(printf '%s\n' "$want")) || fail "$job: cannot compare files"
  [[ -z $extra_file ]] || fail "$job: unexpected ${extra_file%%$'\n'*}"
done

# --- per-file content checks ----------------------------------------------
asset_list='[]'
while read -r job name; do
  [[ -n $job ]] || continue
  file="$artifacts/$job/$name"
  size=$(stat -c %s -- "$file") || fail "$name: cannot stat"
  [[ $size -gt 0 ]] || fail "$name: zero-byte file"
  sum=$(sha256sum -- "$file") || fail "$name: cannot hash"
  sum=${sum%% *}
  case "$name" in
    *.AppImage.sha256)
      image="$artifacts/$job/${name%.sha256}"
      [[ $(wc -l <"$file") == 1 ]] || fail "$name: expected exactly one line"
      IFS= read -r line <"$file" || fail "$name: unreadable"
      [[ $line =~ ^([0-9a-f]{64})\ \ (.+)$ ]] || fail "$name: malformed checksum line"
      [[ ${BASH_REMATCH[2]} == "${name%.sha256}" ]] || fail "$name: names a different file"
      image_sum=$(sha256sum -- "$image") || fail "$name: cannot hash image"
      [[ ${image_sum%% *} == "${BASH_REMATCH[1]}" ]] || fail "$name: digest does not match the AppImage"
      ;;
    *.tar.gz)
      stage=${name%.tar.gz}
      listing=$(tar -tzf "$file") || fail "$name: unreadable archive"
      for member in "$stage/rustywx" "$stage/README.md" "$stage/LICENSE"; do
        grep -Fxq -- "$member" <<<"$listing" || fail "$name: missing $member"
      done
      grep -F -- "$stage/assets/" <<<"$listing" | grep -E '/assets/.*[^/]$' >/dev/null || fail "$name: missing assets"
      ;;
    *.zip)
      stage=${name%.zip}
      listing=$(python3 -I -c 'import sys,zipfile
for n in zipfile.ZipFile(sys.argv[1]).namelist(): print(n.replace("\\","/"))' "$file") || fail "$name: unreadable archive"
      for member in "$stage/rustywx.exe" "$stage/README.md" "$stage/LICENSE"; do
        grep -Fxq -- "$member" <<<"$listing" || fail "$name: missing $member"
      done
      grep -F -- "$stage/assets/" <<<"$listing" | grep -E '/assets/.*[^/]$' >/dev/null || fail "$name: missing assets"
      ;;
    rehearsal-pubkey-*.asc)
      IFS= read -r line <"$file" || fail "$name: unreadable"
      [[ $line == '-----BEGIN PGP PUBLIC KEY BLOCK-----' ]] || fail "$name: not a public key block"
      ;;
  esac
  asset_list=$(jq -c --arg job "$job" --arg name "$name" --argjson size "$size" --arg sha256 "$sum" \
    '. + [{job: $job, name: $name, size: $size, sha256: $sha256}]' <<<"$asset_list") || fail "cannot record $name"
done <<<"$expected_all"

# --- authenticate the signed Linux images ----------------------------------
# Static only: checksum, embedded signature, key and architecture, with no
# extraction or execution. The key is the one shipped in the same fetched ZIP, so
# this proves the image matches its own throwaway key (rehearsal-signed mode
# only). A production gate must verify against a key committed to the repo.
for job in build-linux-x86_64 build-linux-aarch64; do
  arch=${job#build-linux-}
  image="$artifacts/$job/rustywx-$version-$arch.AppImage"
  verify_out=$(APPIMAGE_TRUSTED_KEY="$artifacts/$job/rehearsal-pubkey-$arch.asc" \
    "$here/verify-appimage.sh" "$image" "$arch" "$version" static-signed 2>&1)
  verify_status=$?
  [[ $verify_status == 0 ]] || fail "$job: AppImage not authenticated: $(grep -m1 '^FAILED' <<<"$verify_out" || echo 'verifier failed')"
done

assets=$asset_list
write_json true "" || { echo 'GATE FAILED: could not write gate.json' >&2; exit 1; }
echo "GATE PASSED: ${#job_id[@]} builds, $(jq length <<<"$assets") assets"
