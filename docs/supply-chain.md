# Supply-chain checks

Issue #46. One policy, the same commands locally and in CI.

## Where checks run

| Check | Local | CI (`ci.yml`, job name unchanged) | Scheduled |
|---|---|---|---|
| Exception policy (fields, UTC expiry, drift) | `just deny` | `cargo deny` | yes |
| `cargo deny --locked check` (advisories, bans, licenses, sources) | `just deny` | `cargo deny` | yes |
| `cargo audit` judged against the policy | `just audit` (`just audit-offline` uses the local advisory DB) | `cargo audit` | yes |
| Target dependency coverage | `just deny` | `cargo deny` | yes |
| Script unit tests | `just supply-chain-test` | `cargo deny` | yes |

PR CI and the scheduled scan install the same pinned tools directly with
`taiki-e/install-action` and run the same commands. There is no
`cargo-deny-action`.

## Tool requirements

| Tool | Pin | Where |
|---|---|---|
| `cargo-audit` | 0.22.2 | `ci.yml` audit job, `supply-chain.yml`, `just supply-chain-tools` |
| `cargo-deny` | 0.20.2 | `ci.yml` deny job, `supply-chain.yml`, `just supply-chain-tools` |
| `python3` | 3.11 or newer (`tomllib`) | run as `python3 -I`; PyYAML is not needed |

`advisory_policy.py audit|deny` check the installed version first and fail on a
mismatch. `just supply-chain-tools` checks both.

## Fail-closed behaviour

- `audit` validates the `cargo audit --json` report schema (database,
  lockfile, `settings.ignore == []`, vulnerabilities, warnings, each entry's
  package and advisory id). Missing, empty, non-JSON or schema-drifted output
  fails; it is never read as "no findings".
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
`{ id, reason }` and `reason` must read:

```
owner=@handle; review-by=YYYY-MM-DDTHH:MM:SSZ; category=unmaintained; <rationale>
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

Not part of this stage. It is a separate stage, with its own pinned tool,
imports and dated exemptions.
