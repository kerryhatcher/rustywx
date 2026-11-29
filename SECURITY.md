# Security Policy

## Supported Versions

Security fixes are applied to the latest released version. Please upgrade to the
most recent [release](https://github.com/kerryhatcher/rustywx/releases) before
reporting.

| Version | Supported |
|---------|-----------|
| latest  | ✅        |
| older   | ❌        |

## Reporting a Vulnerability

**Please do not open a public issue for security vulnerabilities.**

Report privately by email to **kerry@kerryhatcher.com** with details and, if
possible, steps to reproduce.

If GitHub's [private vulnerability reporting](https://github.com/kerryhatcher/rustywx/security/advisories/new)
(**Security → Report a vulnerability**) is available for this repository, you may
use it instead. Email always works.

## What to Expect

- **Acknowledgement** within 7 days.
- An assessment of the report and, if confirmed, a fix timeline.
- Credit in the release notes once a fix ships, unless you prefer to remain
  anonymous.

## Intake, Ownership and Escalation

rustywx currently has a single maintainer, [@kerryhatcher](https://github.com/kerryhatcher),
who owns intake and triage for every security report. Reports sent through
any available channel reach the maintainer directly.

If a report is not acknowledged within the window above, or you cannot reach the
maintainer, resend it by email. If GitHub private vulnerability reporting is
available, you may also resend it there. Do not post the details in a public
issue, pull request or discussion. If you need to nudge, ask for a status
update without repeating technical details.

There is no separate security team to escalate to. Any escalation happens through
the maintainer, who may involve upstream projects, data providers or GitHub
Security as the facts of a report require. Any such sharing is limited to what is
necessary, is done in confidence, and is consistent with coordinated disclosure
below.

## Coordinated Disclosure

- Reports, reproduction details and related discussion stay confidential between
  the reporter and the maintainer, apart from the limited, necessary sharing
  described above, until a fix is available.
- The maintainer will work with the reporter on timing for public disclosure and
  will not publish details of a report without agreeing the timing first, except
  where users must be warned about an active risk.
- Fixes are developed privately where practical, for example in a private
  advisory or an unpublished branch, and are released through the normal release
  process.
- After a fix ships, details may be published as a GitHub Security Advisory and in
  the release notes. Credit follows the acknowledgement terms above.

## Tracking Corrective Actions

Each accepted report is tracked until it is resolved. Follow-up work such as the
fix, regression tests, dependency updates and process or documentation changes is
recorded as ordinary issues or pull requests. Those public records use neutral
wording and omit exploit details, affected-user information, reporter identity
(unless the reporter has agreed to credit) and any other private report content.
The private report or advisory remains the place for the full details.

## Scope

rustywx fetches data over the network from public NOAA/NWS/NHC endpoints and the
public `unidata-nexrad-level2` S3 bucket. It requires no credentials and stores
no secrets. Reports involving parsing untrusted network responses (malformed
Level II volumes, alert/tropical feeds) are in scope and especially welcome.
