#!/usr/bin/env bash
# Rehearsal packaging for one Linux architecture. Needs a built release binary.
# Signs with a throwaway key made here (never a production secret), verifies
# the signed AppImage with scripts/verify-appimage.sh, and stages exactly the
# files that manifest.rehearsal-signed.txt expects for this architecture.
# The pins and commands mirror .github/workflows/release-please.yml.
#
# The scripts and packaging files come from the helper tree (this checkout).
# The binary, README, LICENSE and assets come from SOURCE_ROOT, a separate
# checkout of the commit being rehearsed; it defaults to this checkout.
#
# Usage: [SOURCE_ROOT=DIR] release-package-linux.sh ARCH TARGET VERSION OUTDIR   (ARCH: x86_64|aarch64)
set -euo pipefail

[[ $# == 4 ]] || { echo 'usage: release-package-linux.sh ARCH TARGET VERSION OUTDIR' >&2; exit 2; }
arch=$1 target=$2 version=$3 outdir=$4
case "$arch" in
  x86_64)
    linuxdeploy_sha=c86d6540f1df31061f02f539a2d3445f8d7f85cc3994eee1e74cd1ac97b76df0
    appimagetool_sha=ed4ce84f0d9caff66f50bcca6ff6f35aae54ce8135408b3fa33abfc3cb384eb0 ;;
  aarch64)
    linuxdeploy_sha=77d4d5918b5c9c7620dd74465c717ea59e8655eb83410cd86ebd24cec38c4679
    appimagetool_sha=f0837e7448a0c1e4e650a93bb3e85802546e60654ef287576f46c71c126a9158 ;;
  *) echo "unsupported arch: $arch" >&2; exit 2 ;;
esac
[[ $target == "$arch-unknown-linux-gnu" ]] || { echo "target $target does not match arch $arch" >&2; exit 2; }
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || { echo "invalid version: $version" >&2; exit 2; }

# Resolve every caller-relative path before changing directory.
mkdir -p "$outdir"
outdir=$(cd "$outdir" && pwd)
helper_root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
source_root=$(cd "${SOURCE_ROOT:-$helper_root}" && pwd) || { echo 'SOURCE_ROOT is not a directory' >&2; exit 2; }
binary="$source_root/target/$target/release/rustywx"
[[ -x $binary ]] || { echo "missing $binary" >&2; exit 1; }
cd "$helper_root"
mkdir -p .tools

curl --fail --location --retry 3 --output .tools/linuxdeploy \
  "https://github.com/linuxdeploy/linuxdeploy/releases/download/1-alpha-20240109-1/linuxdeploy-$arch.AppImage"
curl --fail --location --retry 3 --output .tools/appimagetool \
  "https://github.com/AppImage/appimagetool/releases/download/1.9.1/appimagetool-$arch.AppImage"
curl --fail --location --retry 3 --output .tools/runtime \
  "https://github.com/AppImage/type2-runtime/releases/download/20251108/runtime-$arch"
echo "$linuxdeploy_sha  .tools/linuxdeploy" | sha256sum --check --strict
echo "$appimagetool_sha  .tools/appimagetool" | sha256sum --check --strict
chmod +x .tools/linuxdeploy .tools/appimagetool   # build-appimage.sh checks the runtime pin itself

export GNUPGHOME
GNUPGHOME=$(mktemp -d)
chmod 700 "$GNUPGHOME"
stage_root=$(mktemp -d)
trap 'gpgconf --kill gpg-agent >/dev/null 2>&1 || true; rm -rf "$GNUPGHOME" "$stage_root"' EXIT
passphrase=$(openssl rand -hex 24)
gpg --batch --pinentry-mode loopback --passphrase "$passphrase" \
  --quick-gen-key 'rustywx-rehearsal <rehearsal@invalid>' rsa3072 sign never
fingerprint=$(gpg --batch --with-colons --list-secret-keys | awk -F: '/^fpr:/ { print $10; exit }')
[[ $fingerprint =~ ^[0-9A-F]{40}$ ]]
gpg --batch --armor --export "$fingerprint" >"$outdir/rehearsal-pubkey-$arch.asc"

APPIMAGE_GPG_KEY_ID=$fingerprint APPIMAGETOOL_SIGN_PASSPHRASE=$passphrase \
LINUXDEPLOY="$PWD/.tools/linuxdeploy" APPIMAGETOOL="$PWD/.tools/appimagetool" \
  packaging/appimage/build-appimage.sh \
    --binary "$binary" --icon-file "$source_root/app/assets/icon/rustywx.svg" --version "$version" --arch "$arch" \
    --runtime-file .tools/runtime --output "$outdir/appimage"
image="$outdir/appimage/rustywx-$version-$arch.AppImage"

APPIMAGE_GPG_FINGERPRINT=$fingerprint scripts/verify-appimage.sh "$image" "$arch" "$version" signed

stage="rustywx-$version-$target"
mkdir "$stage_root/$stage"
cp "$binary" "$source_root/README.md" "$source_root/LICENSE" "$stage_root/$stage/"
cp -R "$source_root/app/assets" "$stage_root/$stage/assets"
tar -czf "$outdir/$stage.tar.gz" -C "$stage_root" "$stage"
mv "$image" "$image.zsync" "$image.sha256" "$outdir/"
rmdir "$outdir/appimage"
ls -l "$outdir"
