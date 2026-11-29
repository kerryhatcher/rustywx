#!/usr/bin/env bash
# Fixture tests for scripts/release-gate.sh: a good tree must pass, and each
# fault must fail with the expected reason recorded in gate.json.
set -uo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
gate="$here/release-gate.sh"
manifest="$here/../.github/release/manifest.rehearsal-signed.txt"
version=9.8.7
sha=0123456789abcdef0123456789abcdef01234567
work=$(mktemp -d) || exit 2
trap 'rm -rf "$work"' EXIT
jobs=(build-linux-x86_64 build-linux-aarch64 build-macos-aarch64 build-windows-x86_64)
total=0 bad=0

make_tar() { # $1 = archive, $2 = binary name
  local stage=${1##*/}; stage=${stage%.tar.gz}
  rm -rf "$work/pkg" && mkdir -p "$work/pkg/$stage/assets"
  echo bin >"$work/pkg/$stage/$2"; echo r >"$work/pkg/$stage/README.md"; echo l >"$work/pkg/$stage/LICENSE"; echo a >"$work/pkg/$stage/assets/a"
  tar -czf "$1" -C "$work/pkg" "$stage"
}
make_zip() {
  local stage=${1##*/}; stage=${stage%.zip}
  rm -rf "$work/pkg" && mkdir -p "$work/pkg/$stage/assets"
  echo bin >"$work/pkg/$stage/rustywx.exe"; echo r >"$work/pkg/$stage/README.md"; echo l >"$work/pkg/$stage/LICENSE"; echo a >"$work/pkg/$stage/assets/a"
  (cd "$work/pkg" && zip -qr "$1" "$stage")
}
build_tree() { # $1 = directory
  local root=$1 job arch
  rm -rf "$root" && mkdir -p "$root"
  for job in "${jobs[@]}"; do mkdir "$root/$job"; done
  for arch in x86_64 aarch64; do
    local d="$root/build-linux-$arch" img="rustywx-$version-$arch.AppImage"
    make_tar "$d/rustywx-$version-$arch-unknown-linux-gnu.tar.gz" rustywx
    echo "image $arch" >"$d/$img"; echo zsync >"$d/$img.zsync"
    (cd "$d" && sha256sum "$img" >"$img.sha256")
    printf -- '-----BEGIN PGP PUBLIC KEY BLOCK-----\nx\n' >"$d/rehearsal-pubkey-$arch.asc"
  done
  make_tar "$root/build-macos-aarch64/rustywx-$version-aarch64-apple-darwin.tar.gz" rustywx
  make_zip "$root/build-windows-x86_64/rustywx-$version-x86_64-pc-windows-msvc.zip"
}
good_needs() {
  local job n='{}' i=100
  for job in "${jobs[@]}"; do
    i=$((i+1))
    n=$(jq -c --arg j "$job" --arg id "$i" --arg d "sha256:$(printf '%064x' "$i")" \
      '. + {($j): {result: "success", outputs: {"artifact-id": $id, "artifact-digest": $d}}}' <<<"$n")
  done
  echo "$n"
}

# run_case NAME EXPECTED_REASON_SUBSTRING|PASS NEEDS_JSON [extra gate args...]
run_case() {
  local name=$1 want=$2 needs_json=$3; shift 3
  local status=0 pass reason
  printf '%s' "$needs_json" >"$work/needs.json"
  rm -f "$work/gate.json"
  "$gate" --mode rehearsal-signed --version "$version" --tag "v$version" --source-sha "$sha" \
    --needs "$work/needs.json" --artifacts "$work/tree" --manifest "$manifest" --out "$work/gate.json" \
    --run-id 1 --run-attempt 1 "$@" >/dev/null 2>&1 || status=$?
  total=$((total+1))
  pass=$(jq -r '.pass' "$work/gate.json" 2>/dev/null) || pass=unreadable
  reason=$(jq -r '.reason' "$work/gate.json" 2>/dev/null) || reason=unreadable
  if [[ $want == PASS ]]; then
    if [[ $status == 0 && $pass == true ]] && jq -e '(.assets | length) == 12 and (.artifacts | length) == 4 and .run_id == "1"' "$work/gate.json" >/dev/null; then echo "ok: $name"; else echo "FAILED: $name (status $status, reason: $reason)" >&2; bad=$((bad+1)); fi
  else
    if [[ $status == 1 && $pass == false && $reason == *"$want"* ]]; then echo "ok: $name"; else echo "FAILED: $name (status $status, pass $pass, reason: $reason, wanted: $want)" >&2; bad=$((bad+1)); fi
  fi
}
fresh() { build_tree "$work/tree"; }
needs=$(good_needs)

fresh; run_case good-tree PASS "$needs"
for job in "${jobs[@]}"; do
  for result in failure skipped cancelled; do
    fresh; run_case "$job-$result" "needs.$job.result is $result" "$(jq -c --arg j "$job" --arg r "$result" '.[$j].result = $r' <<<"$needs")"
  done
  fresh; run_case "$job-missing-job" "needs.$job.result is missing" "$(jq -c --arg j "$job" 'del(.[$j])' <<<"$needs")"
  fresh; run_case "$job-empty-artifact-id" "needs.$job has no valid artifact-id" "$(jq -c --arg j "$job" '.[$j].outputs["artifact-id"] = ""' <<<"$needs")"
  fresh; run_case "$job-bad-digest" "needs.$job has no valid artifact-digest" "$(jq -c --arg j "$job" '.[$j].outputs["artifact-digest"] = "sha256:zz"' <<<"$needs")"
  fresh; run_case "$job-no-digest" "needs.$job has no valid artifact-digest" "$(jq -c --arg j "$job" 'del(.[$j].outputs["artifact-digest"])' <<<"$needs")"
done
fresh; run_case extra-needs-failed "needs.fixtures did not succeed" "$(jq -c '. + {fixtures: {result: "failure", outputs: {}}}' <<<"$needs")"
fresh; run_case extra-needs-success PASS "$(jq -c '. + {fixtures: {result: "success", outputs: {}}}' <<<"$needs")"
fresh; run_case needs-not-object "not a JSON object" '[]'
fresh; run_case needs-garbage "not a JSON object" 'nope'

fresh; rm "$work/tree/build-windows-x86_64/rustywx-$version-x86_64-pc-windows-msvc.zip"
run_case missing-asset "build-windows-x86_64: missing rustywx-$version-x86_64-pc-windows-msvc.zip" "$needs"
fresh; touch "$work/tree/build-macos-aarch64/extra.txt"
run_case extra-asset "build-macos-aarch64: unexpected extra.txt" "$needs"
fresh; rm "$work/tree/build-linux-x86_64/rehearsal-pubkey-x86_64.asc"
run_case missing-pubkey "missing rehearsal-pubkey-x86_64.asc" "$needs"
fresh; mkdir "$work/tree/build-linux-x86_64/sub"
run_case nested-directory "not a regular top-level file" "$needs"
fresh; ln -s /etc/passwd "$work/tree/build-linux-x86_64/link"
run_case symlink "not a regular top-level file" "$needs"
fresh; mkdir "$work/tree/stray"
run_case extra-artifact-dir "not exactly the four build jobs" "$needs"
fresh; rmdir "$work/tree/build-macos-aarch64" 2>/dev/null || rm -rf "$work/tree/build-macos-aarch64"
run_case missing-artifact-dir "not exactly the four build jobs" "$needs"
fresh; : >"$work/tree/build-linux-aarch64/rustywx-$version-aarch64.AppImage.zsync"
run_case zero-byte "zero-byte file" "$needs"
fresh; printf 'tampered' >>"$work/tree/build-linux-x86_64/rustywx-$version-x86_64.AppImage"
run_case corrupt-appimage "digest does not match the AppImage" "$needs"
fresh; printf '%064d  %s\n' 0 "rustywx-$version-x86_64.AppImage" >"$work/tree/build-linux-x86_64/rustywx-$version-x86_64.AppImage.sha256"
run_case corrupt-checksum "digest does not match the AppImage" "$needs"
fresh; printf '%s  other.AppImage\n' "$(printf '%064d' 1)" >"$work/tree/build-linux-x86_64/rustywx-$version-x86_64.AppImage.sha256"
run_case checksum-names-other "names a different file" "$needs"
fresh; printf 'junk' >"$work/tree/build-linux-x86_64/rustywx-$version-x86_64-unknown-linux-gnu.tar.gz"
run_case bad-tarball "unreadable archive" "$needs"
fresh; make_tar "$work/tree/build-macos-aarch64/rustywx-$version-aarch64-apple-darwin.tar.gz" other
run_case tar-missing-binary "missing rustywx-$version-aarch64-apple-darwin/rustywx" "$needs"
fresh; printf 'junk' >"$work/tree/build-windows-x86_64/rustywx-$version-x86_64-pc-windows-msvc.zip"
run_case bad-zip "unreadable archive" "$needs"
fresh; printf 'not a key\n' >"$work/tree/build-linux-aarch64/rehearsal-pubkey-aarch64.asc"
run_case bad-pubkey "not a public key block" "$needs"

fresh; run_case bad-version "invalid version" "$needs" --version 9.8
fresh; run_case tag-mismatch "does not match version" "$needs" --tag v1.2.3
fresh; run_case bad-sha "invalid source sha" "$needs" --source-sha abc
fresh; run_case bad-mode "unsupported mode" "$needs" --mode production

# A failure case must also leave a readable gate.json with no assets claimed.
fresh; run_case no-assets-on-failure "needs.build-windows-x86_64.result is failure" "$(jq -c '.["build-windows-x86_64"].result = "failure"' <<<"$needs")"
if jq -e '.assets == [] and .pass == false' "$work/gate.json" >/dev/null; then echo "ok: failure-claims-no-assets"; else echo 'FAILED: failure-claims-no-assets' >&2; bad=$((bad+1)); fi
total=$((total+1))

echo "$((total-bad))/$total release gate fixtures passed"
[[ $bad == 0 ]]
