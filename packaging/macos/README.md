# macOS application staging

`stage-app.py` creates an unsigned `rustywx.app` from an existing macOS
binary. Python 3 is the only requirement. Supply an output path that does not
already exist; its parent must exist and remain stable and trusted for the
entire staging operation, including cleanup on failure. Do not use a parent
that another user or process can replace or modify concurrently.

```sh
python3 packaging/macos/stage-app.py \
  --binary path/to/rustywx --version 0.11.0 --output /tmp/rustywx.app
python3 packaging/macos/test-stage-app.py
```

The version must have exactly three numeric components. The input bytes are
copied unchanged to `Contents/MacOS/rustywx`, with mode 755. The generated
`Info.plist` identifies the app and supplies the location permission text used
by the app. The fixture checks the directory structure and repeatable file
contents; filesystem timestamps are not normalized. The utility does not
verify that the input is a macOS executable. It does not add an icon, sign,
create a DMG, or modify release workflows.

Before production use, verify on macOS: lint the plist with `plutil`, launch a
real staged binary in a graphical session, and confirm the CoreLocation prompt
and location behavior. Test the hardened runtime with and without the location
entitlement. The dedicated `macos-rehearsal.yml` workflow exercises native arm64 staging,
ad-hoc signing, DMG readback, and reports the Gatekeeper assessment. Run it
manually or by pushing the exact `rehearsal/wx48-macos` branch. Its ad-hoc
identity is not a trusted production signature and it does not launch the app. Developer ID signing,
notarization, stapling and native verification remain separate work; submitting
to Apple discloses the binary and requires owner approval. No native behavior
is established by the local fixture.

## Historical v0.11.0 release

The existing Windows ZIP, asset `806587613`, must be preserved byte-for-byte
(SHA-256 `b68519a3e8287c6dcdf1a63f4f1476755b9d994e8decc2f453883684fed258af`).
A rebuilt ZIP is not a substitute, and signing it would change those bytes.
For the missing AppImages, preserve the existing signing requirement: sign
newly recovered assets with the established production key and verify them
before any upload. If that key is unavailable, defer those assets or obtain
explicit approval for a disclosed exception. The unsigned-backfill blanket
statement in `../plans/wx48.md` is superseded by the t835 review on this
point. Backfill and any public upload require separate authorization.
