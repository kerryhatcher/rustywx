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

`.github/workflows/supply-chain.yml` runs weekly (Monday 06:17 UTC) and on
demand. It does not depend on `ci.yml`, it is not a required check, and it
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
checks the triples equal the release build matrix in `.github/workflows/release*.yml`.
It only reads those files.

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

`.github/dependabot.yml`: weekly, grouped, with a 7 day cooldown (30 days for
major versions). Cargo groups: `nexrad`, `ply`, `cargo-minor-patch`. Actions
update as one group with `ci(deps)`; cargo uses `chore(deps)`. Cargo itself has
no publication-age option, so the cooldown is Dependabot's. Security updates
skip the cooldown. Turning on Dependabot alerts and security updates is a
repository setting and is not done by this change.

## cargo-vet

Not part of this stage. It is a separate stage, with its own pinned tool,
imports and dated exemptions.
