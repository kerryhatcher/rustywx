# Windows Authenticode rehearsal

The dedicated workflow runs on GitHub-hosted Windows x64 for pushes to
`rehearsal/wx48-windows`, or manual dispatch on `main` or that exact branch.
It checks out the selected event commit without persisted credentials, confirms
the host, compiler and executable architecture, and builds with the lockfile.
It signs the exact built executable with a new, non-exportable self-signed code
signing certificate. Its non-exportable private key stays in CurrentUser My.
Only its public certificate is temporarily added to LocalMachine Root on the
ephemeral hosted VM; this machine-wide trust applies during the rehearsal. The
script rejects non-GitHub-hosted runners, and a `finally` block removes the
exact Root thumbprint and the current-user certificate and private key. The workflow checks the signed binary's Authenticode status and
signer thumbprint, and requires unsigned, modified, and wrong-signer cases to
fail. The job summary reports the outcome. Inspect the Actions run and selected
commit to verify the rehearsal; a local lint or syntax check cannot establish a
Windows run succeeded.

This is a credential-free mechanism test, not public Windows trust or an app
launch test. It does not demonstrate SmartScreen reputation, a vendor-issued
identity, a timestamp, or validity after the temporary certificate expires. It
uses no network timestamp, enrollment, OIDC, repository secrets, artifact upload,
or publishing. Hosted runner termination also discards its temporary state if
an interruption prevents cleanup.

Earlier hosted canary 46236557261 completed the native build but was canceled
after signing remained silent for over three minutes; its logs did not establish
the cause. Canary 46237246505 completed the native build and created the
certificate, then timed out during the CurrentUser Root `certutil -addstore`
operation; its cleanup marker appeared. The LocalMachine Root approach still
requires a successful hosted run to establish its behavior.
