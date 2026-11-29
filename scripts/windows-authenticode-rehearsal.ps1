$ErrorActionPreference = 'Stop'
$binary = Join-Path $env:GITHUB_WORKSPACE 'target/x86_64-pc-windows-msvc/release/rustywx.exe'
$unsigned = Join-Path $env:RUNNER_TEMP 'wx48-unsigned.exe'
$altered = Join-Path $env:RUNNER_TEMP 'wx48-altered.exe'
$certificate = $null
$root = $null
$rootOpen = $false

function Test-ExpectedSigner($Signature, [string] $Thumbprint) {
    return $Signature.Status -eq 'Valid' -and
        $null -ne $Signature.SignerCertificate -and
        $Signature.SignerCertificate.Thumbprint -eq $Thumbprint
}

function Assert-Status($Signature, [string] $Expected, [string] $Label) {
    if ($Signature.Status -ne $Expected) {
        throw "$Label expected $Expected, got $($Signature.Status): $($Signature.StatusMessage)"
    }
    Write-Host "$Label status: $Expected"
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
    $signedSignature = Get-AuthenticodeSignature -LiteralPath $binary
    if (-not (Test-ExpectedSigner $signedSignature $certificate.Thumbprint)) {
        throw 'Signed binary did not have a valid signature from the expected signer'
    }
    $unsignedSignature = Get-AuthenticodeSignature -LiteralPath $unsigned
    Assert-Status $unsignedSignature 'NotSigned' 'Unsigned binary'
    $bytes = [IO.File]::ReadAllBytes($binary)
    $bytes[$offset] = $bytes[$offset] -bxor 1
    [IO.File]::WriteAllBytes($altered, $bytes)
    $alteredSignature = Get-AuthenticodeSignature -LiteralPath $altered
    Assert-Status $alteredSignature 'HashMismatch' 'Altered signed binary'
    $wrongThumbprint = if ($certificate.Thumbprint -eq ('0' * 40)) { '1' * 40 } else { '0' * 40 }
    Assert-Status $signedSignature 'Valid' 'Wrong-signer fixture'
    if ($null -eq $signedSignature.SignerCertificate -or
        $signedSignature.SignerCertificate.Thumbprint -eq $wrongThumbprint -or
        (Test-ExpectedSigner $signedSignature $wrongThumbprint)) {
        throw 'Wrong expected signer was not rejected'
    }
    Write-Host "Verified exact built binary and signer $($certificate.Thumbprint); all negative checks rejected."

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

@'
### Authenticode rehearsal
The exact native x64 build passed signature and signer checks with an ephemeral, locally trusted self-signed certificate. Unsigned, altered, and wrong-signer checks were rejected, and the temporary certificate was removed. This does not establish public Windows trust, SmartScreen reputation, timestamping, or application launch.
'@ | Out-File -FilePath $env:GITHUB_STEP_SUMMARY -Append -Encoding utf8
