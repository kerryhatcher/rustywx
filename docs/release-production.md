# Read-only release inspection (issue #41)

Status: **The inspection workflow and release scripts do not mutate the repository, releases, or registry.**
There is no stage, promote, upload, delete, patch or publish code, no writer
job, no environment binding, no secret and no write scope. The legacy
production flow is **unchanged**.

## Legacy production is untouched

`release-please.yml` and `release-please-config.json` are byte-identical to
the merge base with the supplied commit (checked by `scripts/test-release-contract.sh`).
CI supplies the PR base SHA, the previous commit for pushes, or the checked-out
SHA for manual runs. The check fails if the commit or merge base is unavailable.
Nothing in this change
dispatches or reruns `release-please.yml`, including its `tag_name`
`workflow_dispatch`, and nothing changes how a release is cut, uploaded or
published today. Switching to a draft-first flow, removing the legacy
upload/publish path, and enabling any writer are separate changes that wait on
the owner decisions below.

## What is in the tree

| Piece | Role | Writes? |
|---|---|---|
| `release-rehearsal.yml`, `release-gate.sh`, `fetch-artifact.sh` | Native rehearsal build and the gate | no |
| `release-inspect.yml` | Dispatch-only, main-only, `contents: read`: `guard`, `preflight`, `resolve` | no |
| `release-preflight.sh` | Reads environments, reviewers, branch policy and the `APPIMAGE_GPG_FINGERPRINT` variable; fails closed; optional gate record check | no (GET only) |
| `release-resolve.sh` | Binds one immutable draft candidate (release ID, lightweight tag, SHAs, versions) | no (GET only) |
| `crates-index-check.sh` | Exact-version sparse-index check; only `skip`/`publish`, never publishes | no |
| `.github/release/manifest.production.txt` | The strict 10-asset production set | n/a |

When rerunning a rehearsal, rerun all jobs. The gate requires every build
artifact to belong to the current attempt; rerunning only failed jobs leaves
older artifacts and the gate rejects them.

`scripts/test-release-readonly.sh` (fixtures, stub `gh`/`curl` that fails the run
on any non-GET request) and `scripts/test-release-contract.sh` (static checks
for selected mutation paths and legacy files against the merge base) run in `ci.yml`.

Note: `release-inspect.yml` `preflight` is expected to **fail** until the owner
creates the environments and variable it reads. That is the safe outcome, not a
bug. Whether `GITHUB_TOKEN` can read the environment endpoints is unconfirmed.

## Evidence recorded for #41

| Item | Result |
|---|---|
| Hosted rehearsal on `b9f5f50` (run 46230311586) | Passed (gate record `pass: true`), with native launch smoke failures recorded for macOS and Windows. |
| Exact-tag rehearsal `v0.11.0` (run 46230818912) | Passed gate; same macOS and Windows launch smoke failures. |
| Deliberately failed gate (fault injection) | Gate failed as intended and the assert job was green (run 46230783469): the gate fails closed. |
| macOS and Windows native launch smoke | **Failing**: GL context (pixel format) creation fails on the hosted runners. Not waived. |
| AppImage signing key and approvals | **Pending** owner: committed public key `.github/release/appimage-signing.pub.asc`, `APPIMAGE_GPG_FINGERPRINT`, environments and reviewers. |

## Pending owner decisions (nothing below is implemented)

1. Gate `production` mode and the committed AppImage public key.
2. Extraction of a reusable production build job from `release-rehearsal.yml`.
3. Native launch-smoke fix (a GL-capable runner) or an explicit, recorded waiver.
4. Admin changes: environments, reviewers, secrets and variables.
5. Sandbox repository rehearsal of draft creation, resume and promotion.
6. Draft-first release-please config, removal of the legacy upload path, and
   any release writer. When these are approved they are designed and reviewed
   as their own change; no dormant writer code is kept in the meantime.
