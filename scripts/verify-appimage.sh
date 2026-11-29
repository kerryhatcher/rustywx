#!/usr/bin/env bash
# Standalone native diagnostics; unsigned mode is for disposable rehearsals.
set -uo pipefail
if [[ $# != 4 || ( $4 != unsigned && $4 != signed ) ]]; then
  echo 'Usage: verify-appimage.sh APPIMAGE ARCH VERSION unsigned|signed' >&2; exit 2
fi
image=$(realpath "$1") || exit 2
arch=$2 version=$3 mode=$4
[[ $arch == x86_64 || $arch == aarch64 ]] || { echo "invalid architecture" >&2; exit 2; }
scratch=$(mktemp -d) || exit 2
trap 'rm -rf "$scratch"' EXIT
failed=0
check() { local name=$1; shift; if "$@"; then echo "ok: $name"; else echo "FAILED: $name" >&2; failed=1; fi; }
extract() { (cd "$scratch" && "$image" --appimage-extract >/dev/null); }
checksum() {
  local expected actual line name
  [[ $(basename "$image") == "rustywx-${version}-${arch}.AppImage" ]] || return 1
  IFS= read -r line <"$image.sha256" || return 1
  [[ $line =~ ^([[:xdigit:]]{64})[[:space:]][[:space:]\*](.*)$ ]] || return 1
  expected=${BASH_REMATCH[1]} name=${BASH_REMATCH[2]}
  [[ $name == "$(basename "$image")" && $(wc -l <"$image.sha256") == 1 ]] || return 1
  actual=$(sha256sum "$image") || return 1
  [[ ${actual%% *} == "$expected" ]]
}
update_info() { local output; output=$("$image" --appimage-updateinformation) && [[ $output == "gh-releases-zsync|kerryhatcher|rustywx|latest|$(basename "$image")" ]]; }
signature_exit() { "$image" --appimage-signature >"$scratch/signature"; }
signature_grep() { grep -Fq -- 'BEGIN PGP SIGNATURE' "$scratch/signature"; }
closure() {
  local file dep found
  local libdir="$scratch/squashfs-root/usr/lib"
  [[ -x "$scratch/squashfs-root/usr/bin/rustywx" ]] || return 1
  while IFS= read -r -d '' file; do
    local dynamic
    dynamic=$(readelf -d "$file") || return 1
    while IFS= read -r dep; do
      [[ -z $dep ]] && continue
      if grep -Fxq -- "$dep" "$(dirname "${BASH_SOURCE[0]}")/linuxdeploy-excludelist.txt"; then continue; fi
      case "$dep" in libGL.so.*|libEGL.so.*|libGLX.so.*|libvulkan.so.*|libdrm.so.*) continue ;; esac
      found=$(find "$libdir" \( -type f -o -type l \) -name "$dep" -print -quit 2>/dev/null)
      if [[ -z $found || ! -e $found ]]; then echo "missing dependency: $dep required by $file" >&2; return 1; fi
    done < <(printf '%s\n' "$dynamic" | sed -n 's/.*(NEEDED).*\[\([^]]*\)\].*/\1/p')
  done < <(printf '%s\0' "$scratch/squashfs-root/usr/bin/rustywx"; if [[ -d $libdir ]]; then find "$libdir" -type f -name '*.so*' -print0; fi)
}
verify_signature() {
  local fingerprint=${APPIMAGE_GPG_FINGERPRINT:-} status
  [[ $fingerprint =~ ^[[:xdigit:]]{40,64}$ ]] || { echo 'APPIMAGE_GPG_FINGERPRINT is required' >&2; return 1; }
  python3 "$(dirname "${BASH_SOURCE[0]}")/appimage-signature-digest.py" "$image" >"$scratch/digest" || return 1
  gpg --batch --status-fd 1 --verify "$scratch/signature" "$scratch/digest" >"$scratch/gpg-status" 2>"$scratch/gpg-error" || { cat "$scratch/gpg-error" >&2; return 1; }
  status=$(awk '$1 == "[GNUPG:]" && $2 == "VALIDSIG" {print $3; exit}' "$scratch/gpg-status")
  [[ ${status^^} == ${fingerprint^^} ]]
}
smoke() {
  local status
  APPIMAGE_EXTRACT_AND_RUN=1 timeout 10s xvfb-run -a "$image" >"$scratch/smoke.out" 2>"$scratch/smoke.err"; status=$?
  cat "$scratch/smoke.err" >&2
  if [[ $status != 124 ]]; then cat "$scratch/smoke.out" >&2; fi
  [[ $status == 124 ]] && ! grep -qi panicked "$scratch/smoke.err"
}
check sha256 checksum
check update-info update_info
if [[ $mode == signed ]]; then
  check signature-exit signature_exit
  check signature-grep signature_grep
  check signature-verify verify_signature
fi
check extract extract
root="$scratch/squashfs-root"
check apprun test -x "$root/AppRun"
check bin test -x "$root/usr/bin/rustywx"
check desktop test -f "$root/rustywx.desktop"
check icon test -f "$root/rustywx.svg"
check metainfo test -f "$root/usr/share/metainfo/com.github.kerryhatcher.rustywx.metainfo.xml"
check desktop-file desktop-file-validate "$root/rustywx.desktop"
check appstream appstreamcli validate "$root/usr/share/metainfo/com.github.kerryhatcher.rustywx.metainfo.xml"
check dependency-closure closure
check "smoke-$arch" smoke
exit "$failed"
