$ErrorActionPreference = 'Stop'
$binary = Join-Path $env:GITHUB_WORKSPACE 'target/x86_64-pc-windows-msvc/release/rustywx.exe'
$unsigned = Join-Path $env:RUNNER_TEMP 'wx48-unsigned.exe'
$altered = Join-Path $env:RUNNER_TEMP 'wx48-altered.exe'
$certificate = $null
$root = $null
$rootOpen = $false

function Assert-Signature([string] $Path, [string] $Thumbprint) {
    $signature = Get-AuthenticodeSignature -LiteralPath $Path
    if ($signature.Status -ne 'Valid') { throw "Signature status: $($signature.Status)" }
    if ($null -eq $signature.SignerCertificate -or
        $signature.SignerCertificate.Thumbprint -ne $Thumbprint) {
        throw 'Unexpected signer thumbprint'
    }
}

function Assert-Rejected([string] $Label, [scriptblock] $Check) {
    $rejected = $false
    try { & $Check } catch { $rejected = $true; Write-Host "$Label rejected: $_" }
    if (-not $rejected) { throw "$Label unexpectedly passed" }
}

try {
    # Check the PE machine and find a byte in the first nonempty section to alter.
    $bytes = [IO.File]::ReadAllBytes($binary)
    if ([BitConverter]::ToUInt16($bytes, 0) -ne 0x5a4d) { throw 'Missing DOS header' }
    $pe = [BitConverter]::ToInt32($bytes, 0x3c)
    if ([BitConverter]::ToUInt32($bytes, $pe) -ne 0x4550 -or
        [BitConverter]::ToUInt16($bytes, $pe + 4) -ne 0x8664) { throw 'Expected an x64 PE binary' }
    $section = $pe + 24 + [BitConverter]::ToUInt16($bytes, $pe + 20)
    $offset = [BitConverter]::ToUInt32($bytes, $section + 20)
    $size = [BitConverter]::ToUInt32($bytes, $section + 16)
    if ($size -eq 0 -or $offset -eq 0 -or $offset -ge $bytes.Length) { throw 'Invalid first PE section' }
    Copy-Item -LiteralPath $binary -Destination $unsigned

    $certificate = New-SelfSignedCertificate -Type CodeSigningCert -Subject 'CN=wx48 ephemeral rehearsal' `
        -CertStoreLocation 'Cert:\CurrentUser\My' -KeyExportPolicy NonExportable -HashAlgorithm SHA256
    $root = [System.Security.Cryptography.X509Certificates.X509Store]::new('Root', 'CurrentUser')
    $root.Open([System.Security.Cryptography.X509Certificates.OpenFlags]::ReadWrite)
    $rootOpen = $true
    $publicCertificate = [System.Security.Cryptography.X509Certificates.X509Certificate2]::new($certificate.RawData)
    $root.Add($publicCertificate)

    $result = Set-AuthenticodeSignature -LiteralPath $binary -Certificate $certificate -HashAlgorithm SHA256
    if ($result.Status -ne 'Valid') { throw "Signing failed: $($result.Status) $($result.StatusMessage)" }
    Assert-Signature $binary $certificate.Thumbprint
    Assert-Rejected 'Unsigned binary' { Assert-Signature $unsigned $certificate.Thumbprint }
    $bytes = [IO.File]::ReadAllBytes($binary)
    $bytes[$offset] = $bytes[$offset] -bxor 1
    [IO.File]::WriteAllBytes($altered, $bytes)
    Assert-Rejected 'Altered signed binary' { Assert-Signature $altered $certificate.Thumbprint }
    $wrongThumbprint = if ($certificate.Thumbprint -eq ('0' * 40)) { '1' * 40 } else { '0' * 40 }
    Assert-Rejected 'Wrong expected signer' { Assert-Signature $binary $wrongThumbprint }
    Write-Host "Verified exact built binary and signer $($certificate.Thumbprint); all negative checks rejected."
    @'
### Authenticode rehearsal
The exact native x64 build passed signature and signer checks with an ephemeral, locally trusted self-signed certificate. Unsigned, altered, and wrong-signer checks were rejected. This does not establish public Windows trust, SmartScreen reputation, timestamping, or application launch.
'@ | Out-File -FilePath $env:GITHUB_STEP_SUMMARY -Append -Encoding utf8
} finally {
    try {
        if ($null -ne $certificate -and $rootOpen) {
            foreach ($item in @($root.Certificates | Where-Object { $_.Thumbprint -eq $certificate.Thumbprint })) { $root.Remove($item) }
        }
    } finally {
        if ($null -ne $root) { $root.Close() }
        if ($null -ne $certificate) {
            Remove-Item -LiteralPath "Cert:\CurrentUser\My\$($certificate.Thumbprint)" -DeleteKey -ErrorAction Stop
        }
    }
}
