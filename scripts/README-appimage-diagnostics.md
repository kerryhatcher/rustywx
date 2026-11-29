# Standalone AppImage diagnostics

`verify-appimage.sh APPIMAGE ARCH VERSION unsigned|signed` runs named checks on
an artifact and its adjacent `.sha256`. It requires Bash, Python 3, binutils,
GnuPG, desktop-file-validate, appstreamcli, xvfb-run, xauth and timeout. A
signed check also requires `APPIMAGE_GPG_FINGERPRINT` and a GnuPG keyring
containing the trusted public key. Set `GNUPGHOME` to an isolated directory for
test keys. An unsigned run is only for local rehearsals. Every check reports
`ok:` or `FAILED:`; the script exits nonzero if any check fails.

The verifier copies the image and its `.sha256` into a private 0700 snapshot
once, then checks and runs only that copy. It requires `AppRun` to resolve,
through any symlinks, to an executable regular file inside the extracted image.

The dependency check is a static inventory, not a proof of closure. It inspects DT_NEEDED in the executable and bundled `.so` files.
It accepts an empty `usr/lib` when every dependency is on the pinned linuxdeploy
excludelist or explicitly excluded driver list. It matches names against bundled files
and does not model loader search paths. Libraries loaded dynamically with
`dlopen` do not appear in DT_NEEDED. Only the native launch smoke supplies
runtime evidence, and only for the architecture it ran on. It is not a compatibility check for every Linux
distribution or driver.

For a separate application checkout, use `build-appimage.sh --source-root DIR`
and provide its compiled executable with `--binary`. Supply `--runtime-file`
to use type2-runtime release `20251108`; the build script checks its SHA-256
against the architecture-specific pin. Omitting that option preserves the
existing workflow's runtime behavior until workflow wiring is changed.

Signature verification reconstructs the bytes signed by appimagetool 1.9.1 by
zeroing the embedded signature and public-key ELF sections, hashes the image,
and verifies the detached signature with the caller's keyring and expected
primary fingerprint. The signing key may be that primary key or a valid signing subkey. The embedded key is imported only into a temporary keyring and its canonical public export must match the trusted primary key, including subkeys and bindings. Authentication failures stop before any AppImage command runs. The checksum alone in unsigned mode does not authenticate the artifact.

## Local reproduction, 2026-11-28

In disposable Ubuntu 22.04 x86_64, source commit
`a627cdd29f6b4cac0cba62c628bcdd2461ed7c21` was built with rustc 1.100.1;
`cargo update --workspace` made no lockfile changes. linuxdeploy
`1-alpha-20240109-1`, appimagetool `1.9.1`, and the checksum-pinned runtime
above were used. Signing used a disposable RSA key in an isolated GnuPG home.
The binary's DT_NEEDED entries were `libgcc_s.so.1`, `libm.so.6`, `libc.so.6`
and `ld-linux-x86-64.so.2`.

| Original workflow check | Result on signed tagged-source artifact |
| --- | --- |
| desktop-file, appstream, sha256, update-info | pass |
| signature-exit, signature-grep | pass |
| extract, apprun, bin, desktop, icon, metainfo | pass |
| so-present | **fail** |
| smoke | pass |

The standalone verifier passed the signed and unsigned tagged artifacts,
including dependency closure and the Xvfb smoke. Negative artifacts failed
for removed metainfo, a missing non-excluded DT_NEEDED library, an unsigned
artifact checked as signed, and a corrupted checksum. The metainfo and missing
library fixtures also produced other expected failures after repackaging.
The original run did not name its failing command; this reproduction supports
an inference, and does not establish historical runtime or build parity.
Ubuntu's minimal container needed `file`, `gpg-agent`, `xauth`, `python3`, and
`libxkbcommon0` in addition to the workflow's listed packages. The Fedora host
could not launch its own newer-glibc build inside Ubuntu 22.04. ARM64, macOS,
and Windows were not tested locally.

### Review-fix rerun, 2026-11-29

The same pinned tools (linuxdeploy `1-alpha-20240109-1`, appimagetool `1.9.1`,
runtime `20251108`, each checked against its SHA-256 pin) were rerun in a
disposable Ubuntu 22.04 x86_64 container with an ephemeral signing key. Current
unsigned and signed artifacts passed. These negatives failed at the expected
check, and an `strace -f -e execve` log showed that the candidate was never
executed: unsigned artifact checked as signed, wrong fingerprint, missing
fingerprint, bad checksum, an embedded key replaced by a different valid key
(detached signature still valid), a flipped byte in the embedded key, a payload
byte changed with a refreshed checksum, an `aarch64` claim for an x86_64 image,
a wrong `e_machine`, and a truncated ELF header. Dependency-closure negatives
covered a missing dependency, a wrong-architecture library or executable, absolute,
relative, dangling, directory and nested symlinks, and a dependency satisfied by an
escaping link. The run also found that the temporary keyring's `gpg-agent` outlived
the verifier; the exit trap now stops it. An unsigned image still carries
zero-filled signature sections, so `signature-exit` alone does not reject it;
`signature-grep` and `signature-verify` do.
