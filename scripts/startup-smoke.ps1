<#
Bounded startup probe for Windows. Same contract as scripts/startup-smoke.sh:
isolated storage (APPDATA), fixed readiness deadline, stderr capture, exact
process termination, and a final `startup result=...` line.

Exit status: 0 pass, 77 graphics advisory (only with -AllowGraphicsAdvisory),
1 failure, 2 usage error.
#>
[CmdletBinding()]
param(
  [Parameter(Mandatory = $true)][string]$Binary,
  [int]$Deadline = 10,
  [switch]$AllowGraphicsAdvisory,
  [string]$LogDir = '',
  [string[]]$AppArgs = @()
)
$ErrorActionPreference = 'Stop'

if (-not (Test-Path -LiteralPath $Binary -PathType Leaf)) {
  Write-Error "startup-smoke: executable not found: $Binary"; exit 2
}
if ($Deadline -lt 1) { Write-Error 'startup-smoke: -Deadline must be >= 1'; exit 2 }

$graphicsRe = '(?i)(wgl|opengl|pixel ?format|egl|no suitable (device|adapter)|failed to create (a )?(window|gl|opengl|context)|failed to (initiali[sz]e|load) (gl|opengl|graphics)|window creation failed)'

$root = Join-Path ([IO.Path]::GetTempPath()) ("rustywx-smoke-" + [Guid]::NewGuid().ToString('N'))
$appdata = Join-Path $root 'appdata'
New-Item -ItemType Directory -Force -Path $appdata | Out-Null
$outFile = Join-Path $root 'stdout.log'
$errFile = Join-Path $root 'stderr.log'
$env:APPDATA = $appdata
$env:LOCALAPPDATA = Join-Path $root 'localappdata'
New-Item -ItemType Directory -Force -Path $env:LOCALAPPDATA | Out-Null

$psi = @{
  FilePath               = $Binary
  RedirectStandardOutput = $outFile
  RedirectStandardError  = $errFile
  PassThru               = $true
  NoNewWindow            = $true
}
if ($AppArgs.Count -gt 0) { $psi.ArgumentList = $AppArgs }
$proc = Start-Process @psi
Write-Host "startup launch pid=$($proc.Id) deadline=${Deadline}s storage_root=$appdata"

function Read-Err { if (Test-Path $errFile) { Get-Content -Raw -LiteralPath $errFile } else { '' } }
function Read-Out { if (Test-Path $outFile) { Get-Content -Raw -LiteralPath $outFile } else { '' } }
function Test-Phases {
  $e = Read-Err
  return ($e -match 'startup phase=storage_ready') -and ($e -match 'startup phase=settings_ready')
}

function Finish([int]$code, [string]$kind, [string]$reason) {
  $cleanup = 'already-exited'
  $exitStatus = 'n/a'
  if (-not $proc.HasExited) {
    # Exact process only; the tree is killed so no child can outlive the probe.
    Stop-Process -Id $proc.Id -Force -ErrorAction SilentlyContinue
    [void]$proc.WaitForExit(5000)
    $cleanup = 'killed'
  }
  if ($proc.HasExited) { $exitStatus = $proc.ExitCode } else {
    $code = 1; $kind = 'fail'; $reason = 'process survived cleanup'
  }
  Write-Host "startup process pid=$($proc.Id) cleanup=$cleanup exit_status=$exitStatus"
  if ($LogDir) {
    New-Item -ItemType Directory -Force -Path $LogDir | Out-Null
    Copy-Item -LiteralPath $errFile -Destination (Join-Path $LogDir 'startup-stderr.log') -ErrorAction SilentlyContinue
    Copy-Item -LiteralPath $outFile -Destination (Join-Path $LogDir 'startup-stdout.log') -ErrorAction SilentlyContinue
  }
  if ($kind -ne 'pass') {
    Write-Host '--- stderr (last 40 lines) ---'
    if (Test-Path $errFile) { Get-Content -LiteralPath $errFile -Tail 40 | Write-Host }
    Write-Host '--- end stderr ---'
  }
  $line = "startup result=$kind reason=$reason storage_root=$appdata"
  Write-Host $line
  if ($LogDir) { Set-Content -LiteralPath (Join-Path $LogDir 'startup-result.txt') -Value $line }
  Remove-Item -Recurse -Force -LiteralPath $root -ErrorAction SilentlyContinue
  exit $code
}

try {
  $sw = [Diagnostics.Stopwatch]::StartNew()
  while ($sw.Elapsed.TotalSeconds -lt $Deadline) {
    if (Test-Phases) { break }
    if ($proc.HasExited) { break }
    Start-Sleep -Milliseconds 100
  }

  if (Test-Phases) {
    if ($proc.HasExited) { Finish 1 'fail' 'process exited after readiness (no longer alive)' }
    if ((Read-Err) -match 'panicked') { Finish 1 'fail' "stderr contains 'panicked'" }
    Finish 0 'pass' 'both startup phases reached'
  }

  if ($proc.HasExited) { $state = "exited early with status $($proc.ExitCode)" }
  else { $state = "still running at the ${Deadline}s deadline" }
  if ($AllowGraphicsAdvisory -and (((Read-Err) + (Read-Out)) -match $graphicsRe)) {
    Finish 77 'advisory' "no usable graphics session ($state)"
  }
  Finish 1 'fail' "startup phases not reached: $state"
}
finally {
  if ($proc -and -not $proc.HasExited) { Stop-Process -Id $proc.Id -Force -ErrorAction SilentlyContinue }
}
