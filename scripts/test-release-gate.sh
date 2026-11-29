#!/usr/bin/env bash
# Fixture tests for scripts/release-gate.sh: a good tree must pass, and each
# fault must fail with the expected reason recorded in gate.json.
set -uo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
gate="$here/release-gate.sh"
manifest="$here/../.github/release/manifest.rehearsal-signed.txt"
version=9.8.7
sha=0123456789abcdef0123456789abcdef01234567
helper=fedcba9876543210fedcba9876543210fedcba98
work=$(mktemp -d) || exit 2
trap 'rm -rf "$work"' EXIT
jobs=(build-linux-x86_64 build-linux-aarch64 build-macos-aarch64 build-windows-x86_64)
total=0 bad=0
command -v cc >/dev/null && command -v gpg >/dev/null && command -v objcopy >/dev/null || { echo 'skip: needs cc, gpg and objcopy'; exit 0; }

# Real signed stand-ins for the AppImages: a tiny native ELF with the three
# sections appimagetool adds, signed over the digest that
# appimage-signature-digest.py reconstructs. They are never executed; the gate
# authenticates them statically. $work/proto/other.asc is an unrelated key.
make_signed_image() { # $1 = arch, $2 = output file, $3 = home dir of the signing key, $4 = fingerprint
  local arch=$1 out=$2 home=$3 fingerprint=$4 d="$work/proto/build-$1"
  mkdir -p "$d"
  head -c 4096 /dev/zero >"$d/sig0"; head -c 8192 /dev/zero >"$d/key0"
  printf 'gh-releases-zsync|kerryhatcher|rustywx|latest|rustywx-%s-%s.AppImage' "$version" "$arch" >"$d/upd"
  truncate -s 1024 "$d/upd"
  cp "$work/proto/base" "$d/elf"
  # objcopy only handles the host architecture, so add the sections first and
  # patch e_machine afterwards; the contents are then written in place.
  objcopy --add-section .sha256_sig="$d/sig0" --add-section .sig_key="$d/key0" --add-section .upd_info="$d/upd" "$d/elf" "$out" || return 1
  if [[ $arch == aarch64 ]]; then printf '\xb7\x00' | dd of="$out" bs=1 seek=18 conv=notrunc 2>/dev/null; fi
  python3 -I "$here/appimage-signature-digest.py" "$out" >"$d/digest" || return 1
  GNUPGHOME=$home gpg --batch --yes --armor --detach-sign --local-user "$fingerprint" -o "$d/sig" "$d/digest" 2>/dev/null || return 1
  GNUPGHOME=$home gpg --batch --armor --export "$fingerprint" >"$d/key" || return 1
  truncate -s 4096 "$d/sig" && truncate -s 8192 "$d/key" || return 1
  python3 -I -c '
import struct, sys
path, sig, key = sys.argv[1:4]
data = bytearray(open(path, "rb").read())
shoff = struct.unpack_from("<Q", data, 40)[0]
entsize, count, names_index = struct.unpack_from("<HHH", data, 58)
sec = lambda i: struct.unpack_from("<IIQQQQIIQQ", data, shoff + i * entsize)
start, size = sec(names_index)[4:6]
names = bytes(data[start:start + size])
for i in range(count):
    e = sec(i); name = names[e[0]:names.index(b"\0", e[0])]
    for want, src in ((b".sha256_sig", sig), (b".sig_key", key)):
        if name == want:
            payload = open(src, "rb").read(); assert len(payload) == e[5]
            data[e[4]:e[4] + e[5]] = payload
open(path, "wb").write(data)' "$out" "$d/sig" "$d/key"
}
make_key() { # $1 = home, $2 = output asc
  mkdir -m 700 "$1"
  GNUPGHOME=$1 gpg --batch --passphrase '' --quick-gen-key 'gate-fixture <f@invalid>' rsa3072 sign never >/dev/null 2>&1 || return 1
  GNUPGHOME=$1 gpg --batch --armor --export >"$2" 2>/dev/null
}
mkdir -p "$work/proto"
printf 'int main(void){return 0;}\n' >"$work/proto/base.c"
cc -o "$work/proto/base" "$work/proto/base.c" || { echo 'FAILED: compile fixture' >&2; exit 1; }
make_key "$work/proto/home" "$work/proto/pubkey.asc" && make_key "$work/proto/home2" "$work/proto/other.asc" \
  || { echo 'FAILED: create fixture keys' >&2; exit 1; }
fingerprint=$(GNUPGHOME=$work/proto/home gpg --batch --with-colons --list-secret-keys 2>/dev/null | awk -F: '/^fpr:/ {print $10; exit}')
for arch in x86_64 aarch64; do
  make_signed_image "$arch" "$work/proto/rustywx-$version-$arch.AppImage" "$work/proto/home" "$fingerprint" \
    || { echo "FAILED: sign fixture image $arch" >&2; exit 1; }
done
trap 'for h in home home2; do GNUPGHOME="$work/proto/$h" gpgconf --kill gpg-agent >/dev/null 2>&1; done; rm -rf "$work"' EXIT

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
    cp "$work/proto/$img" "$d/$img"; echo zsync >"$d/$img.zsync"
    (cd "$d" && sha256sum "$img" >"$img.sha256")
    cp "$work/proto/pubkey.asc" "$d/rehearsal-pubkey-$arch.asc"
  done
  make_tar "$root/build-macos-aarch64/rustywx-$version-aarch64-apple-darwin.tar.gz" rustywx
  make_zip "$root/build-windows-x86_64/rustywx-$version-x86_64-pc-windows-msvc.zip"
}
triple_of() { case $1 in
  build-linux-x86_64) echo x86_64-unknown-linux-gnu ;; build-linux-aarch64) echo aarch64-unknown-linux-gnu ;;
  build-macos-aarch64) echo aarch64-apple-darwin ;; build-windows-x86_64) echo x86_64-pc-windows-msvc ;; esac; }
good_needs() {
  local job n='{}' i=100 t a nsm l
  for job in "${jobs[@]}"; do
    i=$((i+1)); t=$(triple_of "$job"); a='' nsm='' l=''
    case $job in build-linux-*) nsm=pass ;; *) a=pass l=pass ;; esac
    n=$(jq -c --arg j "$job" --arg id "$i" --arg d "$(printf '%064x' "$i")" --arg tc "rustc 1.100.0 (abc 2026-01-01);host: $t;release: 1.100.0;" \
      --arg a "$a" --arg nsm "$nsm" --arg l "$l" \
      '. + {($j): {result: "success", outputs: {"artifact-id": $id, "artifact-digest": $d, toolchain: $tc,
        "archive-smoke": $a, "native-smoke": $nsm, "launch-smoke": $l}}}' <<<"$n")
  done
  echo "$n"
}
# One provenance record per job, as fetch-artifact.sh writes them, matching good_needs.
good_provenance() { # $1 = directory
  local job i=100
  rm -rf "$1" && mkdir -p "$1"
  for job in "${jobs[@]}"; do
    i=$((i+1))
    jq -n --arg id "$i" --arg name "rehearsal-$job-attempt-1" --arg h "$helper" --arg z "$(printf '%064x' "$i")" \
      '{id: $id, name: $name, run_id: "1", head_sha: $h, expired: false, created_at: "2026-11-29T00:00:00Z", zip_sha256: $z, zip_size: 1234, service_digest: ("sha256:" + $z)}' >"$1/$job.json"
  done
}

# run_case NAME EXPECTED_REASON_SUBSTRING|PASS NEEDS_JSON [extra gate args...]
run_case() {
  local name=$1 want=$2 needs_json=$3; shift 3
  local status=0 pass reason
  printf '%s' "$needs_json" >"$work/needs.json"
  rm -f "$work/gate.json"
  "$gate" --mode rehearsal-signed --version "$version" --tag "v$version" --source-sha "$sha" --helper-sha "$helper" \
    --provenance "$work/provenance" --needs "$work/needs.json" --artifacts "$work/tree" --manifest "$manifest" --out "$work/gate.json" \
    --run-id 1 --run-attempt 1 "$@" >/dev/null 2>&1 || status=$?
  total=$((total+1))
  pass=$(jq -r '.pass' "$work/gate.json" 2>/dev/null) || pass=unreadable
  reason=$(jq -r '.reason' "$work/gate.json" 2>/dev/null) || reason=unreadable
  if [[ $want == PASS ]]; then
    if [[ $status == 0 && $pass == true ]] && jq -e '(.assets | length) == 12 and (.artifacts | length) == 4 and .run_id == "1" and .run_attempt == "1" and .helper_sha == "'"$helper"'" and .source_sha == "'"$sha"'" and (.artifacts | to_entries | all(.value.toolchain != "" and .value.zip_size == 1234))' "$work/gate.json" >/dev/null; then echo "ok: $name"; else echo "FAILED: $name (status $status, reason: $reason)" >&2; bad=$((bad+1)); fi
  else
    if [[ $status == 1 && $pass == false && $reason == *"$want"* ]] && jq -e '.assets == []' "$work/gate.json" >/dev/null; then echo "ok: $name"; else echo "FAILED: $name (status $status, pass $pass, reason: $reason, wanted: $want)" >&2; bad=$((bad+1)); fi
  fi
}
fresh() { build_tree "$work/tree"; good_provenance "$work/provenance"; }
# Edit one provenance record: prov JOB JQ_FILTER
prov() { jq -c "$2" "$work/provenance/$1.json" >"$work/prov.tmp" && mv "$work/prov.tmp" "$work/provenance/$1.json"; }
needs=$(good_needs)

fresh; run_case good-tree PASS "$needs"
jq -e '.launch_smoke_failures == [] and (.artifacts["build-linux-x86_64"].native_smoke == "pass")' "$work/gate.json" >/dev/null \
  || { echo 'FAILED: good-tree smoke records' >&2; bad=$((bad+1)); }
for job in "${jobs[@]}"; do
  for result in failure skipped cancelled; do
    fresh; run_case "$job-$result" "needs.$job.result is $result" "$(jq -c --arg j "$job" --arg r "$result" '.[$j].result = $r' <<<"$needs")"
  done
  fresh; run_case "$job-missing-job" "needs.$job.result is missing" "$(jq -c --arg j "$job" 'del(.[$j])' <<<"$needs")"
  fresh; run_case "$job-empty-artifact-id" "needs.$job has no valid artifact-id" "$(jq -c --arg j "$job" '.[$j].outputs["artifact-id"] = ""' <<<"$needs")"
  fresh; run_case "$job-bad-digest" "needs.$job has no valid artifact-digest" "$(jq -c --arg j "$job" '.[$j].outputs["artifact-digest"] = "sha256:zz"' <<<"$needs")"
  fresh; run_case "$job-prefixed-digest" "needs.$job has no valid artifact-digest" "$(jq -c --arg j "$job" '.[$j].outputs["artifact-digest"] |= "sha256:" + .' <<<"$needs")"
  fresh; run_case "$job-uppercase-digest" "needs.$job has no valid artifact-digest" "$(jq -c --arg j "$job" '.[$j].outputs["artifact-digest"] |= "A" + .[1:]' <<<"$needs")"
  fresh; run_case "$job-no-toolchain" "needs.$job has no toolchain record" "$(jq -c --arg j "$job" '.[$j].outputs.toolchain = ""' <<<"$needs")"
  fresh; run_case "$job-wrong-host-toolchain" "needs.$job has no toolchain record" "$(jq -c --arg j "$job" '.[$j].outputs.toolchain = "rustc 1.1.0 (x 2026);host: riscv64gc-unknown-linux-gnu;"' <<<"$needs")"
  fresh; rm "$work/provenance/$job.json"; run_case "$job-no-provenance" "$job: provenance record is missing" "$needs"
  fresh; prov "$job" '.name = "rehearsal-'"$job"'-attempt-2"'; run_case "$job-wrong-attempt" "$job: artifact is not 'rehearsal-$job-attempt-1'" "$needs"
  fresh; prov "$job" '.run_id = "2"'; run_case "$job-other-run" "$job: artifact belongs to a different run" "$needs"
  fresh; prov "$job" '.head_sha = "'"$sha"'"'; run_case "$job-other-commit" "$job: artifact was built from a different commit" "$needs"
  fresh; prov "$job" '.expired = true'; run_case "$job-expired" "$job: artifact has expired" "$needs"
  fresh; prov "$job" '.id = "999"'; run_case "$job-provenance-other-id" "$job: provenance names a different artifact id" "$needs"
  fresh; prov "$job" '.zip_sha256 = "'"$(printf '%064x' 7)"'"'; run_case "$job-zip-hash-mismatch" "$job: raw ZIP hash does not match the upload digest" "$needs"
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
fresh; stage="rustywx-$version-aarch64-apple-darwin"; make_tar "$work/tree/build-macos-aarch64/$stage.tar.gz" rustywx; rm "$work/pkg/$stage/assets/a"; tar -czf "$work/tree/build-macos-aarch64/$stage.tar.gz" -C "$work/pkg" "$stage"
run_case tar-empty-assets 'missing assets' "$needs"
fresh; stage="rustywx-$version-x86_64-pc-windows-msvc"; rm "$work/pkg/$stage/assets/a" "$work/tree/build-windows-x86_64/$stage.zip"; (cd "$work/pkg" && zip -qr "$work/tree/build-windows-x86_64/$stage.zip" "$stage")
run_case zip-empty-assets 'missing assets' "$needs"
fresh; printf 'junk' >"$work/tree/build-windows-x86_64/rustywx-$version-x86_64-pc-windows-msvc.zip"
run_case bad-zip "unreadable archive" "$needs"
fresh; printf 'not a key\n' >"$work/tree/build-linux-aarch64/rehearsal-pubkey-aarch64.asc"
run_case bad-pubkey "not a public key block" "$needs"

# Distinct identities: two builds may not share an artifact ID or digest.
fresh; run_case duplicate-artifact-id "reuses artifact-id" "$(jq -c '.["build-linux-aarch64"].outputs["artifact-id"] = .["build-linux-x86_64"].outputs["artifact-id"]' <<<"$needs")"
fresh; run_case duplicate-artifact-digest "reuses artifact-digest" "$(jq -c '.["build-macos-aarch64"].outputs["artifact-digest"] = .["build-windows-x86_64"].outputs["artifact-digest"]' <<<"$needs")"
# Smoke outcomes are recorded; hosted launch failure is recorded, not gated.
fresh; run_case linux-native-smoke-failed "native smoke is 'fail'" "$(jq -c '.["build-linux-x86_64"].outputs["native-smoke"] = "fail"' <<<"$needs")"
fresh; run_case linux-native-smoke-missing "native smoke is 'missing'" "$(jq -c '.["build-linux-aarch64"].outputs["native-smoke"] = ""' <<<"$needs")"
fresh; run_case macos-archive-smoke-failed "archive smoke is 'fail'" "$(jq -c '.["build-macos-aarch64"].outputs["archive-smoke"] = "fail"' <<<"$needs")"
fresh; run_case windows-no-launch-outcome "has no launch smoke outcome" "$(jq -c '.["build-windows-x86_64"].outputs["launch-smoke"] = ""' <<<"$needs")"
fresh; run_case windows-launch-failure-recorded PASS "$(jq -c '.["build-windows-x86_64"].outputs["launch-smoke"] = "fail"' <<<"$needs")" \
  && jq -e '.launch_smoke_failures == ["build-windows-x86_64"] and .artifacts["build-windows-x86_64"].launch_smoke == "fail"' "$work/gate.json" >/dev/null \
  || { echo 'FAILED: launch failure not recorded in gate.json' >&2; bad=$((bad+1)); }
# Signed Linux images are authenticated statically against the shipped key.
for arch in x86_64 aarch64; do
  d="$work/tree/build-linux-$arch" img="rustywx-$version-$arch.AppImage"
  fresh; printf 'x' >>"$d/$img"; (cd "$d" && sha256sum "$img" >"$img.sha256")
  run_case "appimage-$arch-tampered-checksum-refreshed" "AppImage not authenticated: FAILED: signature-verify" "$needs"
  fresh; cp "$work/proto/other.asc" "$d/rehearsal-pubkey-$arch.asc"
  run_case "appimage-$arch-wrong-key" "AppImage not authenticated: FAILED: signature-verify" "$needs"
  fresh; cp "$work/proto/rustywx-$version-x86_64.AppImage" "$d/$img"; (cd "$d" && sha256sum "$img" >"$img.sha256")
  [[ $arch == x86_64 ]] && continue
  run_case "appimage-$arch-wrong-architecture" "AppImage not authenticated: FAILED: architecture" "$needs"
done
fresh; cp "$work/proto/rustywx-$version-aarch64.AppImage" "$work/tree/build-linux-x86_64/rustywx-$version-x86_64.AppImage"; (cd "$work/tree/build-linux-x86_64" && sha256sum "rustywx-$version-x86_64.AppImage" >"rustywx-$version-x86_64.AppImage.sha256")
run_case appimage-x86_64-holds-aarch64-image "AppImage not authenticated" "$needs"
fresh; : >"$work/tree/build-linux-x86_64/rehearsal-pubkey-x86_64.asc"
run_case empty-pubkey "zero-byte file" "$needs"

fresh; run_case bad-version "invalid version" "$needs" --version 9.8
fresh; run_case tag-mismatch "does not match version" "$needs" --tag v1.2.3
fresh; run_case bad-sha "invalid source sha" "$needs" --source-sha abc
fresh; run_case bad-helper-sha "invalid helper sha" "$needs" --helper-sha abc
fresh; run_case bad-run-id "invalid run id" "$needs" --run-id 0
fresh; run_case bad-run-attempt "invalid run attempt" "$needs" --run-attempt x
fresh; run_case bad-mode "unsupported mode" "$needs" --mode production

# A failure case must also leave a readable gate.json with no assets claimed.
fresh; run_case no-assets-on-failure "needs.build-windows-x86_64.result is failure" "$(jq -c '.["build-windows-x86_64"].result = "failure"' <<<"$needs")"
if jq -e '.assets == [] and .pass == false' "$work/gate.json" >/dev/null; then echo "ok: failure-claims-no-assets"; else echo 'FAILED: failure-claims-no-assets' >&2; bad=$((bad+1)); fi
total=$((total+1))

echo "$((total-bad))/$total release gate fixtures passed"
[[ $bad == 0 ]]
