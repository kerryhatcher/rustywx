#!/usr/bin/env bash
# Standalone native diagnostics; unsigned mode is for disposable rehearsals.
set -uo pipefail
if [[ $# != 4 || ( $4 != unsigned && $4 != signed ) ]]; then
  echo 'Usage: verify-appimage.sh APPIMAGE ARCH VERSION unsigned|signed' >&2; exit 2
fi
source_image=$(realpath "$1") || exit 2
arch=$2 version=$3 mode=$4
[[ $arch == x86_64 || $arch == aarch64 ]] || { echo "invalid architecture" >&2; exit 2; }
scratch=$(mktemp -d) || exit 2
here=$(dirname "${BASH_SOURCE[0]}")
# The temporary keyring starts its own gpg-agent; stop it before deleting the keyring.
trap 'GNUPGHOME="$scratch/keyring" gpgconf --kill gpg-agent >/dev/null 2>&1; rm -rf "$scratch"' EXIT
# Stage a private snapshot of the image and its checksum once. Every later
# check and every execution uses this copy, never the caller's path, so a
# writable artifact directory cannot change the bytes after authentication.
mkdir -m 700 "$scratch/snapshot" || exit 2
image="$scratch/snapshot/$(basename "$source_image")"
cp -- "$source_image" "$image" && cp -- "$source_image.sha256" "$image.sha256" || { echo 'FAILED: snapshot' >&2; exit 1; }
chmod 700 "$image" && chmod 600 "$image.sha256" || exit 2
failed=0
check() { local name=$1; shift; if "$@"; then echo "ok: $name"; else echo "FAILED: $name" >&2; failed=1; fi; }
extract() { (cd "$scratch" && "$image" --appimage-extract >/dev/null); }
checksum() {
  local expected actual line name
  [[ $(basename "$source_image") == "rustywx-${version}-${arch}.AppImage" ]] || return 1
  IFS= read -r line <"$image.sha256" || return 1
  [[ $line =~ ^([[:xdigit:]]{64})[[:space:]][[:space:]\*](.*)$ ]] || return 1
  expected=${BASH_REMATCH[1]} name=${BASH_REMATCH[2]}
  [[ $name == "$(basename "$source_image")" && $(wc -l <"$image.sha256") == 1 ]] || return 1
  actual=$(sha256sum "$image") || return 1
  [[ ${actual%% *} == "$expected" ]]
}
update_info() { local output; output=$("$image" --appimage-updateinformation) && [[ $output == "gh-releases-zsync|kerryhatcher|rustywx|latest|$(basename "$source_image")" ]]; }
signature_exit() { objcopy --dump-section .sha256_sig="$scratch/signature" --dump-section .sig_key="$scratch/key" "$image" /dev/null && [[ -s $scratch/signature && -s $scratch/key ]]; }
signature_grep() { grep -Fq -- 'BEGIN PGP SIGNATURE' "$scratch/signature"; }
closure() {
  python3 "$here/appimage-closure.py" "$scratch/squashfs-root" "$arch" "$here/linuxdeploy-excludelist.txt"
}
# Static inventory only: DT_NEEDED names against bundled files. The native
# smoke below is the only runtime evidence.
verify_signature() {
  local fingerprint=${APPIMAGE_GPG_FINGERPRINT:-} signing primary embedded
  [[ $fingerprint =~ ^[[:xdigit:]]{40,64}$ ]] || { echo 'APPIMAGE_GPG_FINGERPRINT is required' >&2; return 1; }
  python3 "$here/appimage-signature-digest.py" "$image" >"$scratch/digest" || return 1
  gpg --batch --status-fd 1 --verify "$scratch/signature" "$scratch/digest" >"$scratch/gpg-status" 2>"$scratch/gpg-error" || { cat "$scratch/gpg-error" >&2; return 1; }
  read -r signing primary < <(awk '$1 == "[GNUPG:]" && $2 == "VALIDSIG" {print $3, $12; exit}' "$scratch/gpg-status")
  [[ -n $signing && -n $primary && ${primary^^} == ${fingerprint^^} ]] || return 1
  mkdir -m 700 "$scratch/keyring"
  GNUPGHOME="$scratch/keyring" gpg --batch --import "$scratch/key" >/dev/null 2>&1 || return 1
  embedded=$(GNUPGHOME="$scratch/keyring" gpg --batch --with-colons --fingerprint --list-keys | awk -F: '$1 == "pub" {n++} $1 == "fpr" && !f {f=$10} END {if (n == 1) print f}')
  [[ ${embedded^^} == ${primary^^} ]] || return 1
  # Compare canonical public key exports, including signing subkeys and bindings.
  gpg --batch --export "$primary" >"$scratch/trusted-key" || return 1
  GNUPGHOME="$scratch/keyring" gpg --batch --export "$primary" >"$scratch/embedded-key" || return 1
  cmp -s "$scratch/trusted-key" "$scratch/embedded-key"
}
smoke() {
  local status
  APPIMAGE_EXTRACT_AND_RUN=1 timeout 10s xvfb-run -a "$image" >"$scratch/smoke.out" 2>"$scratch/smoke.err"; status=$?
  cat "$scratch/smoke.err" >&2
  if [[ $status != 124 ]]; then cat "$scratch/smoke.out" >&2; fi
  [[ $status == 124 ]] && ! grep -qi panicked "$scratch/smoke.err"
}
# Authentication is a hard gate: never execute an unauthenticated candidate.
check sha256 checksum
[[ $failed == 0 ]] || exit 1
if [[ $mode == signed ]]; then
  check signature-exit signature_exit
  [[ $failed == 0 ]] || exit 1
  check signature-grep signature_grep
  check signature-verify verify_signature
  [[ $failed == 0 ]] || exit 1
fi
check architecture python3 "$here/appimage-closure.py" --elf "$image" "$arch"
[[ $failed == 0 ]] || exit 1
check update-info update_info
check extract extract
[[ $failed == 0 ]] || exit 1
root="$scratch/squashfs-root"
check apprun python3 "$here/appimage-closure.py" --apprun "$root"
check bin test -x "$root/usr/bin/rustywx"
check desktop test -f "$root/rustywx.desktop"
check icon test -f "$root/rustywx.svg"
check metainfo test -f "$root/usr/share/metainfo/com.github.kerryhatcher.rustywx.metainfo.xml"
check desktop-file desktop-file-validate "$root/rustywx.desktop"
check appstream appstreamcli validate "$root/usr/share/metainfo/com.github.kerryhatcher.rustywx.metainfo.xml"
check dependency-closure closure
[[ $failed == 0 ]] || exit 1
check "smoke-$arch" smoke
exit "$failed"
