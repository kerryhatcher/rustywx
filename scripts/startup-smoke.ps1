<#
Bounded startup probe for Windows. Same contract as scripts/startup-smoke.sh:
isolated storage (APPDATA), fixed readiness deadline, stderr capture, exact
process termination, and a final `startup result=...` line.

Process contract: the probe owns exactly one process, the app PID it launched.
It force-stops that PID on every exit path and fails if it survives. It does not
stop a process tree; tree cleanup is not portable.

Advisory contract: exit 77 only when the app exited before both startup phases
and its stderr shows a known terminal graphics diagnostic. A timeout, an
unrelated panic or any other early exit is a failure.

Exit status: 0 pass, 77 graphics advisory (only with -AllowGraphicsAdvisory),
1 failure, 2 usage error.
#>
[CmdletBinding()]
param(
  [Parameter(Mandatory = $true)][string]$Binary,
  [int]$Deadline = 10,
  [switch]$AllowGraphicsAdvisory,
  [switch]$AllowWindowsWglAdvisory,
  [string]$LogDir = '',
  [string[]]$AppArgs = @()
)
$ErrorActionPreference = 'Stop'

if (-not (Test-Path -LiteralPath $Binary -PathType Leaf)) {
  Write-Error "startup-smoke: executable not found: $Binary"; exit 2
}
if ($Deadline -lt 1) { Write-Error 'startup-smoke: -Deadline must be >= 1'; exit 2 }

# Known terminal graphics diagnostics (case-sensitive where the source is). Only
# the fatal message counts; informational lines such as "OpenGL initialized" do not.
$graphicsRe = '(WGL: |Failed to load opengl32\.dll|[Cc]annot open display|[Cc]an.t open display|Failed to open (X )?display|[Nn]o suitable (device|adapter)|[Ff]ailed to create (a )?(window|GL|OpenGL) ?context)'

# Hosted Windows runners lack WGL_ARB_pixel_format: miniquad-ply 0.4.8
# native/windows/wgl.rs panics `WGL_ARB_pixel_format is required`. The location
# and the message must be in the SAME panic; either alone never counts. Needs
# -AllowWindowsWglAdvisory (and -AllowGraphicsAdvisory).
$winLocRe = 'miniquad-ply[^\s]*[/\\]native[/\\]windows[/\\]wgl\.rs'
$winMsgRe = 'WGL_ARB_pixel_format is required'

$root = Join-Path ([IO.Path]::GetTempPath()) ("rustywx-smoke-" + [Guid]::NewGuid().ToString('N'))
$appdata = Join-Path $root 'appdata'
New-Item -ItemType Directory -Force -Path $appdata | Out-Null
$outFile = Join-Path $root 'stdout.log'
$errFile = Join-Path $root 'stderr.log'
$localappdata = Join-Path $root 'localappdata'
New-Item -ItemType Directory -Force -Path $localappdata | Out-Null

$psi = @{
  FilePath               = $Binary
  RedirectStandardOutput = $outFile
  RedirectStandardError  = $errFile
  PassThru               = $true
  NoNewWindow            = $true
}
if ($AppArgs.Count -gt 0) { $psi.ArgumentList = $AppArgs }
# The child inherits the environment at launch, so the isolation only has to
# hold while it starts. Restore the caller's values on every path, including a
# failed launch, so a dot-sourced or in-process call never leaks them (an unset
# variable is restored as unset).
$savedAppData = $env:APPDATA
$savedLocalAppData = $env:LOCALAPPDATA
try {
  $env:APPDATA = $appdata
  $env:LOCALAPPDATA = $localappdata
  $proc = Start-Process @psi
}
catch {
  Remove-Item -Recurse -Force -LiteralPath $root -ErrorAction SilentlyContinue
  throw
}
finally {
  $env:APPDATA = $savedAppData
  $env:LOCALAPPDATA = $savedLocalAppData
}
Write-Host "startup launch pid=$($proc.Id) deadline=${Deadline}s storage_root=$appdata"

function Read-Err { if (Test-Path $errFile) { Get-Content -Raw -LiteralPath $errFile } else { '' } }
function Read-Out { if (Test-Path $outFile) { Get-Content -Raw -LiteralPath $outFile } else { '' } }
function Test-Phases {
  $e = Read-Err
  return ($e -match 'startup phase=storage_ready') -and ($e -match 'startup phase=settings_ready')
}

# Returns the diagnostic text when the stderr failure is a known terminal
# graphics diagnostic, otherwise $null. Every panic message must match, and at
# least one panic matches or (with no panics) the last non-empty line matches.
# After the last panic only its own trailer (note:, backtrace) may follow; any
# other later line is a separate failure and the advisory is withdrawn.
$trailerRe = '^(note: |stack backtrace:|\s*\d+: |\s+at )'
function Get-GraphicsDiagnostic {
  $lines = @((Read-Err) -split "`r?`n")
  $good = @(); $unrelated = 0; $last = ''; $late = $false
  for ($i = 0; $i -lt $lines.Count; $i++) {
    $l = $lines[$i]
    if ($l -match 'panicked(.*)$') {
      $msg = $Matches[1]; $loc = $msg
      if ($msg -match ':\s*$' -and ($i + 1) -lt $lines.Count) { $i++; $msg = $lines[$i] }
      $win = $AllowWindowsWglAdvisory -and ($loc -cmatch $winLocRe) -and ($msg -cmatch $winMsgRe)
      if ($win -or ($msg -cmatch $graphicsRe)) { $good += $msg } else { $unrelated++ }
      $late = $false
    } elseif ($l.Trim()) {
      $last = $l
      if (($good.Count + $unrelated) -gt 0 -and $l -notmatch $trailerRe) { $late = $true }
    }
  }
  if ($unrelated -gt 0 -or $late) { return $null }
  if ($good.Count -gt 0) { return $good[0] }
  if ($last -cmatch $graphicsRe) { return $last }
  return $null
}

$script:cleanup = 'already-exited'
$script:exitStatus = 'n/a'
function Stop-App {
  # Exact PID only; idempotent so every path (result, error, finally) can call it.
  if (-not $proc.HasExited) {
    Stop-Process -Id $proc.Id -Force -ErrorAction SilentlyContinue
    [void]$proc.WaitForExit(5000)
    $script:cleanup = 'killed'
  }
  if ($proc.HasExited) { $script:exitStatus = $proc.ExitCode }
  return $proc.HasExited
}

$script:finished = $false
function Finish([int]$code, [string]$kind, [string]$reason) {
  $script:finished = $true
  if (-not (Stop-App)) { $code = 1; $kind = 'fail'; $reason = 'process survived cleanup' }
  Write-Host "startup process pid=$($proc.Id) cleanup=$($script:cleanup) exit_status=$($script:exitStatus)"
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
  $script:exitCode = $code
}

$script:exitCode = 1
try {
  $sw = [Diagnostics.Stopwatch]::StartNew()
  while ($sw.Elapsed.TotalSeconds -lt $Deadline) {
    if (Test-Phases) { break }
    if ($proc.HasExited) { break }
    Start-Sleep -Milliseconds 100
  }

  if (Test-Phases) {
    if ($proc.HasExited) { Finish 1 'fail' 'process exited after readiness (no longer alive)' }
    elseif ((Read-Err) -match 'panicked') { Finish 1 'fail' "stderr contains 'panicked'" }
    else { Finish 0 'pass' 'both startup phases reached' }
  }
  elseif (-not $proc.HasExited) {
    # A timeout is never waived.
    Finish 1 'fail' "startup phases not reached: still running at the ${Deadline}s deadline"
  }
  else {
    $rc = $proc.ExitCode
    $diag = $null
    if ($AllowGraphicsAdvisory) { $diag = Get-GraphicsDiagnostic }
    if ($diag) {
      $short = ($diag -replace '\s+', ' ').Trim()
      if ($short.Length -gt 160) { $short = $short.Substring(0, 160) }
      Finish 77 'advisory' "known graphics diagnostic: $short (exited with status $rc)"
    } else {
      Finish 1 'fail' "startup phases not reached: exited early with status $rc"
    }
  }
}
catch {
  Write-Host "startup-smoke: unexpected error: $_"
  if (-not $script:finished) { Finish 1 'fail' "probe error: $($_.Exception.Message)" }
}
finally {
  # Runs on every path, including errors thrown before Finish.
  [void](Stop-App)
  Remove-Item -Recurse -Force -LiteralPath $root -ErrorAction SilentlyContinue
}
exit $script:exitCode
