#!/usr/bin/env bash
# Fixture tests for the early, host-independent checks of verify-appimage.sh:
# private snapshot staging, checksum-before-execution and the in-tree AppRun
# rule. A tiny native ELF stands in for the AppImage, so no real image, Xvfb or
# signing key is needed. Signature, closure and smoke checks need real images
# and run in the release rehearsal jobs.
set -uo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
case $(uname -m) in x86_64|aarch64) arch=$(uname -m) ;; *) echo "skip: unsupported host $(uname -m)"; exit 0 ;; esac
command -v cc >/dev/null || { echo 'skip: no C compiler'; exit 0; }
version=9.8.7
work=$(mktemp -d) || exit 2
trap 'rm -rf "$work"' EXIT

cat >"$work/fake.c" <<'C'
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
int main(int argc, char **argv) {
  char self[4096]; ssize_t n = readlink("/proc/self/exe", self, sizeof self - 1);
  if (n < 0) return 3; self[n] = 0;
  const char *log = getenv("FAKE_LOG");
  if (log) { FILE *f = fopen(log, "a"); if (f) { fprintf(f, "%s %s\n", self, argc > 1 ? argv[1] : ""); fclose(f); } }
  if (argc > 1 && !strcmp(argv[1], "--appimage-updateinformation")) {
    const char *b = strrchr(self, '/'); printf("gh-releases-zsync|kerryhatcher|rustywx|latest|%s\n", b + 1); return 0;
  }
  if (argc > 1 && !strcmp(argv[1], "--appimage-extract")) {
    const char *m = getenv("FAKE_APPRUN"); char cmd[1024];
    snprintf(cmd, sizeof cmd, "mkdir -p squashfs-root/usr/bin && printf '#!/bin/sh\\n' >squashfs-root/usr/bin/rustywx && chmod 755 squashfs-root/usr/bin/rustywx && case '%s' in "
      "ok) ln -s usr/bin/rustywx squashfs-root/AppRun;; "
      "script) printf '#!/bin/sh\\n' >squashfs-root/AppRun && chmod 755 squashfs-root/AppRun;; "
      "escape) ln -s /bin/sh squashfs-root/AppRun;; "
      "dangling) ln -s usr/bin/nothing squashfs-root/AppRun;; "
      "nonexec) printf 'x' >squashfs-root/AppRun && chmod 644 squashfs-root/AppRun;; "
      "dir) mkdir squashfs-root/AppRun;; esac", m ? m : "ok");
    return system(cmd) ? 4 : 0;
  }
  return 0;
}
C
cc -o "$work/fake" "$work/fake.c" || { echo 'FAILED: compile fixture' >&2; exit 1; }

total=0 bad=0
# run_case NAME EXPECT... ; env FAKE_APPRUN selects the AppRun layout.
run_case() {
  local name=$1 apprun=$2 expect=$3 log="$work/log"
  local dir="$work/case" image
  rm -rf "$dir" "$log"; mkdir "$dir"
  image="$dir/rustywx-$version-$arch.AppImage"
  cp "$work/fake" "$image"
  (cd "$dir" && sha256sum "$(basename "$image")" >"$(basename "$image").sha256")
  [[ $name == bad-checksum ]] && printf '%064d  %s\n' 0 "$(basename "$image")" >"$image.sha256"
  [[ $name == missing-sidecar ]] && rm "$image.sha256"
  local out status=0
  out=$(FAKE_LOG="$log" FAKE_APPRUN=$apprun "$here/verify-appimage.sh" "$image" "$arch" "$version" unsigned 2>&1) || status=$?
  total=$((total+1))
  if [[ $out == *"$expect"* && $status != 0 ]]; then
    case $name in
      bad-checksum|missing-sidecar) if [[ -e $log ]]; then echo "FAILED: $name executed the candidate" >&2; bad=$((bad+1)); return; fi ;;
      snapshot) if grep -Fq "$image " "$log" || ! grep -q '/snapshot/' "$log"; then echo "FAILED: $name ran the caller's path" >&2; bad=$((bad+1)); return; fi ;;
    esac
    echo "ok: $name"
  else
    echo "FAILED: $name (status $status; wanted '$expect')" >&2; echo "$out" | sed 's/^/  | /' >&2; bad=$((bad+1))
  fi
}

run_case apprun-symlink-inside ok 'ok: apprun'
run_case apprun-regular-file script 'ok: apprun'
run_case apprun-escapes-image escape 'FAILED: apprun'
run_case apprun-dangling dangling 'FAILED: apprun'
run_case apprun-not-executable nonexec 'FAILED: apprun'
run_case apprun-directory dir 'FAILED: apprun'
run_case snapshot ok 'ok: sha256'
run_case bad-checksum ok 'FAILED: sha256'
run_case missing-sidecar ok 'FAILED: snapshot'

# Exercise closure inventory for both architectures without a cross compiler.
# The fake readelf reports one requested DT_NEEDED entry for a minimal ELF header.
mkdir -p "$work/closure/usr/bin" "$work/tools"
cat >"$work/tools/readelf" <<'SH'
#!/bin/sh
printf ' 0x0000000000000001 (NEEDED) Shared library: [%s]\n' "$FIXTURE_DEP"
SH
chmod +x "$work/tools/readelf"
closure_case() {
  local target=$1 dep=$2 expected=$3 status=0 out
  python3 - "$work/closure/usr/bin/rustywx" "$target" <<'PYELF'
import struct, sys
header = bytearray(20)
header[:6] = b'\x7fELF\x02\x01'
struct.pack_into('<H', header, 18, {'x86_64': 62, 'aarch64': 183}[sys.argv[2]])
open(sys.argv[1], 'wb').write(header)
PYELF
  out=$(PATH="$work/tools:$PATH" FIXTURE_DEP="$dep" python3 "$here/appimage-closure.py" "$work/closure" "$target" "$here/linuxdeploy-excludelist.txt" 2>&1) || status=$?
  total=$((total+1))
  if { [[ $expected == pass && $status == 0 ]] || [[ $expected == fail && $status != 0 && $out == *"missing dependency: $dep"* ]]; }; then
    echo "ok: closure $target $dep $expected"
  else
    echo "FAILED: closure $target $dep $expected (status $status): $out" >&2; bad=$((bad+1))
  fi
}
closure_case x86_64 ld-linux-x86-64.so.2 pass
closure_case aarch64 ld-linux-aarch64.so.1 pass
closure_case x86_64 ld-linux-aarch64.so.1 fail
closure_case aarch64 ld-linux-x86-64.so.2 fail
closure_case aarch64 ld-linux.so.2 fail
closure_case aarch64 libunknown.so.1 fail

echo "$((total-bad))/$total verifier fixtures passed"
[[ $bad == 0 ]]
