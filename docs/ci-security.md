# CI workflow security policy

## Token permissions

- `ci.yml` and `sonar.yml` set `permissions: contents: read` at workflow level.
- Job-level writes, each with a reason:
  - `cargo audit`: `checks: write` (`rustsec/audit-check` publishes a check run). #46 replaces this writer.
  - `gitleaks`: `pull-requests: read` (lists the commits of a pull request).
- Every `actions/checkout` sets `persist-credentials: false`. No job pushes with the checkout token.
- `release-please.yml` is out of scope here. #41 owns it.

## zizmor (advisory)

The `zizmor` job in `ci.yml` runs a pinned release, offline, over the whole tree:

```sh
uvx zizmor==1.32.0 --offline --min-severity medium --format plain .
```

- Advisory only: the job has `continue-on-error: true` and is not a required check.
- No ignore file exists. Nothing is suppressed. The default persona hides low-confidence findings; use `--persona auditor` to see them.
- Known findings (all in `release-please.yml`, to be fixed by #41): 3 × `artipacked`, 2 × `excessive-permissions` (high), `cache-poisoning` (high), and two informational (`use-trusted-publishing`, `superfluous-actions`).
- Make the job blocking after #41 lands and the scan is clean: remove `continue-on-error`.
