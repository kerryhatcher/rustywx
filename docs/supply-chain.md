# Supply-chain checks

Issue #46. One policy, the same commands locally and in CI.

## Where checks run

| Check | Local | CI (`ci.yml`, job name unchanged) | Scheduled |
|---|---|---|---|
| Exception policy (fields, UTC expiry, drift) | `just deny` | `cargo deny` | yes |
| `cargo deny --locked check` (advisories, bans, licenses, sources) | `just deny` | `cargo deny` | yes |
| `cargo audit` judged against the policy | `just audit` (`just audit-offline` uses the local advisory DB) | `cargo audit` | yes |
| Target dependency coverage | `just deny` | `cargo deny` | yes |
| cargo-vet exemption policy and `cargo vet --locked` | `just vet` | `cargo vet` | yes |
| Script unit tests | `just supply-chain-test` | `cargo deny` | yes |

PR CI and the scheduled scan install the same pinned tools directly with
`taiki-e/install-action` (cargo-vet: see below) and run the same commands. There is no
`cargo-deny-action`.

## Tool requirements

| Tool | Pin | Where |
|---|---|---|
| `cargo-audit` | 0.22.2 | `ci.yml` audit job, `supply-chain.yml`, `just supply-chain-tools` |
| `cargo-deny` | 0.20.2 | `ci.yml` deny job, `supply-chain.yml`, `just supply-chain-tools` |
| `cargo-vet` | 0.10.4, SHA-256 `e367f8ac…cb032` | `.github/actions/install-cargo-vet`, `ci.yml` vet job, `supply-chain.yml`, `just supply-chain-tools` |
| `python3` | 3.11 or newer (`tomllib`) | run as `python3 -I` |
| `PyYAML` | 6.0.3, hash-pinned in `scripts/requirements.txt` | the only Python dependency: parses the release matrix and CI action inputs. CI: `.github/actions/setup-supply-chain-python` (venv, `--require-hashes`). Local: `just supply-chain-venv`, then `export SUPPLY_CHAIN_PYTHON=target/supply-chain-venv/bin/python` |

`advisory_policy.py audit|deny` and `vet_policy.py run` check the installed
version first and fail on a mismatch. `just supply-chain-tools` checks all of them, PyYAML included. The scripts also read the workflows as YAML and fail if an `install-action` `tool:` pin of cargo-audit or cargo-deny, or the cargo-vet installer's version, checksum or shell/TLS hygiene, drifts from the scripts' pins.

## Fail-closed behaviour

- `audit` validates the `cargo audit --json` report schema (database,
  lockfile, vulnerabilities, warnings, each entry's package and advisory id)
  and that the scan was unfiltered: `settings.ignore == []`, no severity floor,
  no target OS or architecture filter, and `unmaintained`, `unsound` and
  `notice` all enabled. Missing, empty, non-JSON or schema-drifted output
  fails; it is never read as "no findings". Only `--no-fetch` and `--stale`
  may follow `--`; any flag that could narrow the scan is rejected, and so is
  `--report` on anything but `audit`.
- Cargo Audit 0.22.2 hides index failures in JSON mode: `auditor.rs` skips the
  "couldn't update/open crates.io index" warning when `output.is_quiet()` (true
  for `--json`), drops the index and silently skips the yanked check, with
  exit 0 and no coverage signal in the report. `audit` therefore first runs a
  terminal-mode `cargo audit` with the same config, lock file and flags, and
  fails unless it loaded the advisory database, updated the crates.io index
  (when fetching), printed no index or yanked-lookup error and exited 0 or 1.
  Only then does it run the JSON scan that is judged, with `--no-fetch` so it
  reuses the database and index just refreshed (one fetch, not two). The JSON
  exit status and yanked-crate count must match the terminal run. A saved
  `--report` replay has no terminal run and proves nothing about the index.
- Any sign on stderr that the advisory or yanked index could not be read fails
  the audit, as for `deny`.
- `--root DIR` selects the checkout for everything: policy files, and the
  `cargo audit`, `cargo deny` and `cargo vet` runs themselves.
- The exit status must agree with the report: 0 with no vulnerabilities, 1 with
  vulnerabilities. A signal (such as SIGTERM) or any other status fails.
- `deny` fails if `cargo deny` is killed, prints nothing, exits non-zero, or
  could not reach the registry index. In that last case cargo-deny only warns
  ("unable to check for yanked crates") and exits 0, so the wrapper treats the
  yanked check as not done and does not report success.

`.github/workflows/supply-chain.yml` runs weekly (Monday 06:17 UTC) and on
demand. GitHub emails a failed scheduled run to the user who last edited the
cron line in that file (a manual run notifies whoever started it). Keep that
person on the project, or re-edit the schedule when ownership changes. It does not depend on `ci.yml`, it is not a required check, and it
needs only `contents: read`. A hosted run has not happened yet: the first
scheduled or manual run after merge is the first evidence of a green hosted scan.

## Targets

`deny.toml [graph] targets` lists the four shipped triples:
`x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`,
`aarch64-apple-darwin`, `x86_64-pc-windows-msvc`. The app has no Cargo
features, so default features is the whole shipped matrix.
`scripts/check_target_deps.py` resolves each triple with `cargo tree` and
checks target-specific crates (Linux `accesskit_unix`; macOS
`objc2-core-location`, `accesskit_macos`; Windows `accesskit_windows`,
`windows-sys`), checks that other OS families' crates do not leak in, and
checks the triples equal the `target:` entries of the `build` job's
`strategy.matrix.include` in `.github/workflows/release-please.yml`. It only
reads that file. If the file is absent the script prints a warning and the
equality is **unverified** (so are the release rehearsal and handoff commands
from the release-gate work, which this change does not check). A present file
with no matrix is an error.

## Advisory exceptions

`deny.toml [advisories] ignore` is the only list. Each entry is
`{ id, reason }` and `reason` must read (all four fields, in this order; `rationale` takes the rest
and needs 20 or more characters):

```
owner=@handle; review-by=YYYY-MM-DDTHH:MM:SSZ; category=unmaintained; rationale=<why>
```

- `review-by` is UTC. The exception is invalid from that instant. It may not
  be more than 120 days ahead; the script warns inside 14 days.
- Only informational categories (today `unmaintained`) can be excepted. The
  deny header sets `unmaintained`, `unsound` and `yanked` explicitly.
- `scripts/advisory_policy.py audit` runs `cargo audit --json` with no ignore
  flags and fails on: any vulnerability; any warning without an exception; an
  excepted ID whose advisory category no longer matches; an exception that
  matches no finding. It also fails if the Justfile, pre-commit config, any
  workflow or `.cargo/{audit,config}.toml` carries its own RUSTSEC ID.
- Renewal needs a commit that re-states the rationale against the current lockfile.
- Early revisit: a new release of the named upstream, an upgrade to a
  vulnerability, or the crate reaching a new shipped target.
- Owner of every exception: `@kerryhatcher`. A scheduled failure is triaged within 7 days
  (fix, bump, or a new time-limited exception). A real vulnerability follows
  [SECURITY.md](../SECURITY.md).
- RUSTSEC-2026-0543 (chrono): no migration issue exists yet. The owner must open one.

## Dependabot

`.github/dependabot.yml`: weekly, grouped, Conventional Commit prefixes
(`chore(deps)` for cargo, `ci(deps)` for actions).

- Cargo: 7 day default cooldown, and 30 days for major versions
  (`semver-major-days`). Groups: `nexrad`, `ply`, `cargo-minor-patch`. Cargo
  itself has no publication-age option, so the cooldown is Dependabot's.
- GitHub Actions: 7 day default cooldown only; the 30 day major cooldown does
  not apply. Updates arrive as one `actions` group.
- Security updates skip the cooldown.
- Turning on Dependabot alerts and security updates is a repository setting and
  is not done by this change. Dependabot pull requests, and the alerts that
  go with them, notify through the repository's normal watch and notification
  settings, not through the scheduled scan above.

## cargo-vet

Stage of issue #46, independent of the advisory stage above.

**Tool.** The official `mozilla/cargo-vet` release v0.10.4 (2026-11-18). It is
the newest release on GitHub but is not on crates.io (newest there is 0.10.3),
and the pinned `taiki-e/install-action` only lists 0.10.0. So CI uses the local
composite action `.github/actions/install-cargo-vet`, which downloads the
x86_64 Linux release asset over HTTPS and checks a pinned SHA-256 before it
runs. The digest equals the one GitHub publishes for that asset. That proves
the bytes did not change after the pin; it is not an independent signature,
and cargo-vet publishes none. Raising the version means updating the action,
`VET_VERSION` in `scripts/vet_policy.py` and this page together.

**Store.** `supply-chain/config.toml` is the real locked graph, written by
`cargo vet init` with `Cargo.lock` unchanged and then `cargo vet prune
--no-imports` (it dropped only the stale entry for our own crate, which is now
`audit-as-crates-io = false`). cargo-vet resolves every target of the lock, so
the Linux, macOS and Windows crates are all in it. `scripts/vet_policy.py`
fails if sentinel crates of any shipped platform (the list in
`scripts/check_target_deps.py`) are missing from `Cargo.lock`. That check reads
the lockfile, not the exemptions, so replacing an exemption with a real audit
never trips it.

**Exemptions are review debt, not reviews.** There are 393, all
`safe-to-deploy`, and `audits.toml` and `imports.lock` hold nothing: no audit
was done or implied, nothing is imported from other organizations, and no
`[[trusted]]` publisher is granted. cargo-vet has no expiry field, so each
exemption states its debt in `notes`:

```
owner=@handle; review-by=YYYY-MM-DDTHH:MM:SSZ; rationale=<why>
```

All 393 are owned by `@kerryhatcher` and expire at **2027-05-31T00:00:00Z**
(UTC; invalid from that instant). `scripts/vet_policy.py check` fails on a
missing or malformed field, a past or more than 190 day away `review-by`, a
duplicate, an unknown or malformed criteria (a string or a list of strings is
accepted), any `[imports.*]` or `[[trusted.*]]` in `config.toml`, any
`[[trusted.*]]` or `[[wildcard-audits.*]]` in `audits.toml`, a target sentinel
missing from `Cargo.lock`, and a count above `max-exemptions` in
`supply-chain/policy.toml` (393: it may only shrink; raising it needs an
owner-reviewed commit). A crate added to `Cargo.lock` without an exemption
fails `cargo vet --locked` itself, and one added with `cargo vet add-exemption`
fails the policy until an owner and date are written.

**Renewal.** Replace an expiring exemption by auditing the crate
(`cargo vet certify`) and removing the entry, or extend `review-by` in a commit
that states why the crate is still unaudited. A warning appears 30 days before
expiry; the weekly scan and the PR job both fail after it.

**Where it runs.** `just vet`, the `cargo vet` job in `ci.yml` (not a required
check) and the weekly `supply-chain.yml` scan, all through
`python3 -I scripts/vet_policy.py run`, which fails closed if cargo-vet is
killed, silent or does not print `Vetting Succeeded`.

**Target check.** Besides the sentinel policy, removing the `objc2-core-location`
(macOS) or `accesskit_windows` (Windows) exemption makes `cargo vet --locked`
fail ("1 unvetted dependencies"), and `cargo vet suggest` lists `objc2*`,
`accesskit_macos`, `accesskit_windows` and `accesskit_unix`. So the vet graph
includes target-specific crates of all four shipped triples.

**Limits.** Hosted runs have not happened. The download was verified on x86_64
Linux only; the CI action supports only `ubuntu-latest`, and macOS or Windows
contributors need to install cargo-vet 0.10.4 themselves. `cargo vet suggest
--locked` panics in 0.10.4 (`src/storage.rs:837`); plain `cargo vet suggest`
works. Imports are off because none were requested; that keeps the baseline
fully unaudited and the exemption count high. `supply-chain/config.toml` is
excluded from `typos` because it holds crate names.
