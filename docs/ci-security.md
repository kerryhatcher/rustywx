# CI workflow security policy

## Token permissions

- `ci.yml` and `sonar.yml` set `permissions: contents: read` at workflow level.
- Job-level permission exceptions:
  - `cargo audit`: `checks: write` (`rustsec/audit-check` publishes a check run). Keep this grant until #46 replaces the writer; resolve the #46 merge so its replacement audit and vet jobs remain read-only, including checkout credentials.
  - `gitleaks`: `pull-requests: read` (lists the commits of a pull request); PR comments are disabled.
- Every `actions/checkout` sets `persist-credentials: false`. No job pushes with the checkout token.
- `release-please.yml` is out of scope here. #41 owns it.

## zizmor (advisory)

The `zizmor` job in `ci.yml` scans the tree with a pinned release. The scan runs offline without a GitHub token; setup and installation can fetch dependencies:

```sh
uvx zizmor==1.32.0 --offline --min-severity medium --format plain .
```

- Advisory only: the scan step accepts zizmor finding exit codes (11–14), emits a warning and adds a job summary; the full findings remain in the log. Checkout, setup, installation and scan errors still fail the job. Required-check settings are managed separately.
- No ignore file exists. The command filters out findings below medium severity; the default persona also filters by confidence. Use `--persona auditor` and adjust the severity filter to inspect more findings.
- The configured scan reports six findings in `release-please.yml`: 3 × `artipacked`, 2 × `excessive-permissions`, and `cache-poisoning`. #41 owns release workflow changes.
- Make the job blocking after #41 lands and the scan is clean: remove the scan step's exit-code handling and run the command directly.
