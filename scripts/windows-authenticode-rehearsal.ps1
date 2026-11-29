$ErrorActionPreference = 'Stop'
if ($env:RUNNER_ENVIRONMENT -cne 'github-hosted') { throw 'This rehearsal requires a GitHub-hosted runner' }
$binary = Join-Path $env:GITHUB_WORKSPACE 'target/x86_64-pc-windows-msvc/release/rustywx.exe'
$unsigned = Join-Path $env:RUNNER_TEMP 'wx48-unsigned.exe'
$altered = Join-Path $env:RUNNER_TEMP 'wx48-altered.exe'
$certificate = $null
$publicCertPath = Join-Path $env:RUNNER_TEMP 'wx48-public.cer'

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

    Write-Host 'Creating ephemeral certificate...'
    $certificate = New-SelfSignedCertificate -Type CodeSigningCert -Subject 'CN=wx48 ephemeral rehearsal' `
        -CertStoreLocation 'Cert:\CurrentUser\My' -KeyExportPolicy NonExportable -HashAlgorithm SHA256
    Write-Host 'Certificate created.'
    $rootPath = "Cert:\LocalMachine\Root\$($certificate.Thumbprint)"
    [IO.File]::WriteAllBytes($publicCertPath, $certificate.Export([System.Security.Cryptography.X509Certificates.X509ContentType]::Cert))
    Write-Host 'Importing temporary Root trust...'
    & certutil.exe -f -addstore Root $publicCertPath | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "Root import failed with exit code $LASTEXITCODE" }
    if (-not (Test-Path -LiteralPath $rootPath)) { throw 'Generated certificate missing from LocalMachine Root' }
    Write-Host 'Temporary Root trust verified.'

    Write-Host 'Signing binary...'
    $result = Set-AuthenticodeSignature -LiteralPath $binary -Certificate $certificate -HashAlgorithm SHA256
    Write-Host 'Signing returned.'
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
    Write-Host 'Cleaning up temporary certificate and trust...'
    try {
        if ($null -ne $certificate) {
            $rootPath = "Cert:\LocalMachine\Root\$($certificate.Thumbprint)"
            if (Test-Path -LiteralPath $rootPath) {
                & certutil.exe -f -delstore Root $certificate.Thumbprint | Out-Null
                if ($LASTEXITCODE -ne 0) { throw "Root removal failed with exit code $LASTEXITCODE" }
            }
            if (Test-Path -LiteralPath $rootPath) { throw 'Generated certificate remains in LocalMachine Root' }
        }
    } finally {
        try {
            if ($null -ne $certificate) {
                Remove-Item -LiteralPath "Cert:\CurrentUser\My\$($certificate.Thumbprint)" -DeleteKey -ErrorAction Stop
            }
        } finally {
            Remove-Item -LiteralPath $publicCertPath -Force -ErrorAction SilentlyContinue
        }
    }
    Write-Host 'Temporary certificate and trust cleanup complete.'
}

@'
### Authenticode rehearsal
The exact native x64 build passed signature and signer checks with an ephemeral, locally trusted self-signed certificate. Unsigned, altered, and wrong-signer checks were rejected, and the temporary certificate was removed. This does not establish public Windows trust, SmartScreen reputation, timestamping, or application launch.
'@ | Out-File -FilePath $env:GITHUB_STEP_SUMMARY -Append -Encoding utf8
