# Production release transition (issue #41, plan wx41 section 7)

Status: **staged, writers disabled.** Nothing here has run against live GitHub.
No production credential, environment or setting was read or written while it
was built. All behaviour is proven by fixtures against stub `gh`/`curl`
(`scripts/test-release-writers.sh`, `scripts/test-release-contract.sh`).

## What is in the tree

| Piece | Role | Can write? |
|---|---|---|
| `release-rehearsal.yml`, `release-gate.sh`, `fetch-artifact.sh` | Read-only native rehearsal and the gate | no |
| `release-production.yml` | Reserved dispatch-only workflow: `guard`, `preflight`, `resolve` | read-only |
| same file: `stage`, `promote`, `publish-crate` | Writers | **disabled** (see below) |
| `release-preflight.sh` | Live environment/variable settings, fail closed | no |
| `release-resolve.sh` | Binds one immutable draft candidate | no |
| `release-stage.sh`, `release-promote.sh` | Draft staging and promotion | plan-only unless `--apply` and every guard passes |
| `crates-index-check.sh` | Exact-version sparse-index check | no |
| `.github/release/manifest.production.txt` | The strict 10-asset production set | n/a |
| `.github/release/release-please-config.draft.json` | Reserved draft-first config (live config plus `draft` and `force-tag-creation`) | n/a, not used |

`release-please.yml` and `release-please-config.json` are **unchanged**. The
release PR and changelog automation keeps working, and the legacy direct upload
and `cargo publish` path stays in place and untouched until the gated flow is
complete. It is replaced in one change, not piecemeal.

## Contract

- **Draft first.** A release is never public until every target passed the gate.
  The draft and the lightweight tag come from release-please (reserved config).
- **Immutable candidate.** `release-resolve.sh` binds `{repo, tag, release_id,
  source_sha, helper_sha}`. Inputs are full 40-hex SHAs. The job checks both
  checkouts equal their SHA, the tag is lightweight and resolves to
  `source_sha`, exactly one draft has that release ID, and `app/Cargo.toml` and
  the manifest equal the tag version.
- **Gate record binds bytes.** Stage and promote accept only a `production`-mode
  `gate.json` with `pass: true`, the same tag/version/SHAs, exactly the four
  build jobs with artifact IDs and digests, and assets equal to the production
  manifest. Local bytes are re-hashed against it. Rehearsal records are refused.
- **Native launch smoke fails closed.** Any entry in `launch_smoke_failures`, or a
  record that does not say, blocks preflight, stage and promote. There is no
  waiver mechanism. Hosted rehearsal 46230311586 recorded macOS and Windows
  launch failures (pixel format creation), so it blocks today by design.
- **Writers need all of:** `--apply`; repository variable
  `RELEASE_WRITERS_ENABLED=true`; ref `refs/heads/main`; event
  `workflow_dispatch`; matching repository; and an approval record that names the
  release ID, the four artifact digests and the exact computed changes (or the
  asset IDs for promote). Any difference refuses with no write.
- **Before every write** the release is re-read by ID (draft, tag name) and the
  tag ref must still be a lightweight tag at `source_sha`.
- **Stage** keeps matching draft assets, deletes only a mismatched *draft* asset
  by ID, uploads without `--clobber` one at a time, re-lists and verifies size,
  `state` and digest after each, and refuses any asset outside the manifest. A
  re-run resumes from the live list. `stage.json` records the asset IDs.
- **Promote** re-lists and requires the IDs, names, sizes and digests in
  `stage.json` and nothing extra, publishes, then reads back `draft == false`.
  An already-public release with exactly those assets is a no-op.
- **Registry and backfill are separate approvals.** `publish-crate` is its own
  environment, own variable and own approval, and `crates-index-check.sh` treats
  404, other statuses, network and parse errors as failures, never "absent".
  v0.11.0 backfill is not implemented here at all.
- **Locked builds.** The reserved path runs no `cargo update`; the rehearsal
  builds already use `cargo metadata --locked` and `--locked` builds. The legacy
  `cargo update --workspace` steps go away with the legacy path, not before.

## Not done, and why (decisions or access required)

1. **Gate `production` mode.** Needs the committed AppImage public key
   `.github/release/appimage-signing.pub.asc` and `APPIMAGE_GPG_FPR`; that is
   production key material and was not touched. Until it exists, `stage` cannot
   receive a valid record.
2. **Production build job.** The four build jobs live inside
   `release-rehearsal.yml`; extraction into a reusable `release-build.yml` is not
   done, so there is no production gate wiring.
3. **Native launch waiver** (plan 5.5): not approved. macOS and Windows still fail.
4. **Admin changes** (5.4): environments `release-signing`, `release-publish`,
   `crates-publish`, secrets, variables. Not created; preflight will fail until a
   human makes them. Whether `GITHUB_TOKEN` can read environment and variable
   endpoints is unconfirmed; if not, preflight fails (the safe outcome) and the
   workflow needs a documented manual check instead.
5. **Sandbox repository rehearsal** of draft creation, resume and promotion (5.3).
6. **`gh release upload` against a draft** and `make_latest` on PATCH are
   unverified live; fixtures stub them.
7. **Switching `release-please-config.json`** to the draft config, deleting the
   legacy workflow path, and enabling writers: one dedicated change after the
   evidence below.

## Enabling writers (plan 7.5) — record all in #41 first

- Preflight passes against live settings.
- Sandbox rehearsal passes: draft creation, resume, promotion, and a fault that
  leaves Latest unchanged.
- Native macOS and Windows launch smoke passes with a graphics context, or the
  user approves an explicit waiver (and a waiver mechanism is added).
- The user approves 5.1 through 5.4.
