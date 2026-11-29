#!/usr/bin/env bash
# Bounded startup probe for POSIX hosts (Linux, macOS).
#
# Launches the app with an isolated storage root, waits up to a fixed readiness
# deadline for both `startup phase=storage_ready` and `startup phase=settings_ready`
# on stderr, then terminates the exact process it started and removes the
# isolated storage. A pass shows that the process entered the frame loop and
# finished settings. It does not show that a frame rendered, and it does not
# depend on any feed endpoint.
#
# Usage:
#   startup-smoke.sh [options] -- BINARY [ARGS...]
#
# Options:
#   --deadline SECS            readiness deadline (default 10, the wx41 §3.6 value)
#   --allow-graphics-advisory  report a missing display/GL stack as exit 77
#                              instead of a failure (never applies to other errors)
#   --allow-macos-gl-advisory  with the above, also accept the paired miniquad-ply
#                              macOS pixel-format panic (see macos_loc_re); for
#                              hosted macOS runners only
#   --allow-windows-wgl-advisory  with the above, also accept the paired
#                              miniquad-ply Windows WGL_ARB_pixel_format panic;
#                              for hosted Windows runners only
#   --expect-log REGEX         also require REGEX in stderr (ERE)
#   --log-dir DIR              keep stdout/stderr copies and a result file here
#
# Process contract: the probe owns exactly one process, the app PID it launched.
# It terminates that PID (SIGTERM, then SIGKILL) on every exit path and fails if
# it survives. It does not signal a process tree; tree cleanup is not portable.
#
# Advisory contract: exit 77 only when the app exited before both startup phases
# and its stderr shows a known terminal graphics diagnostic (see graphics_re).
# A timeout, an unrelated panic or any other early exit is a failure.
#
# Exit status: 0 pass, 77 graphics advisory (only with the flag), 1 failure,
# 2 usage error. A result line `startup result=<pass|advisory|fail> reason=...`
# is always printed last.
set -uo pipefail

deadline=10
allow_graphics=0
allow_macos_gl=0
allow_win_wgl=0
expect_log=""
log_dir=""

while [[ $# -gt 0 ]]; do
  case "$1" in
    --deadline) deadline="${2:?--deadline needs a value}"; shift 2 ;;
    --allow-graphics-advisory) allow_graphics=1; shift ;;
    --allow-macos-gl-advisory) allow_macos_gl=1; shift ;;
    --allow-windows-wgl-advisory) allow_win_wgl=1; shift ;;
    --expect-log) expect_log="${2:?--expect-log needs a value}"; shift 2 ;;
    --log-dir) log_dir="${2:?--log-dir needs a value}"; shift 2 ;;
    --) shift; break ;;
    *) echo "startup-smoke: unknown option: $1" >&2; exit 2 ;;
  esac
done
[[ $# -ge 1 ]] || { echo "startup-smoke: missing BINARY after --" >&2; exit 2; }
[[ "$deadline" =~ ^[0-9]+$ && "$deadline" -ge 1 ]] || { echo "startup-smoke: --deadline must be a positive integer" >&2; exit 2; }
[[ -x "$1" ]] || { echo "startup-smoke: executable not found: $1" >&2; exit 2; }

# Known terminal graphics diagnostics: the fatal message of a host that cannot
# provide a window or GL context (miniquad's `WGL:` panics, a failed
# opengl32.dll load, an unreachable X display). Only honoured with
# --allow-graphics-advisory, only after an early exit, and only when it is the
# failure itself. Informational lines such as "OpenGL initialized" never match.
graphics_re='(WGL: |Failed to load opengl32[.]dll|[Cc]annot open display|[Cc]an.t open display|Failed to open (X )?display|[Nn]o suitable (device|adapter)|[Ff]ailed to create (a )?(window|GL|OpenGL) ?context)'

# Hosted macOS runners have no usable GL pixel format. miniquad-ply 0.4.8 then
# panics in native/macos.rs with `assertion failed: !glpixelformat_obj.is_null()`.
# Both halves must appear in the SAME panic (location and assertion); either
# alone, or a different panic, is never waived. Needs --allow-macos-gl-advisory.
macos_loc_re='miniquad-ply[^[:space:]]*/native/macos[.]rs'
macos_msg_re='assertion failed: !glpixelformat_obj[.]is_null[(][)]'
# Hosted Windows runners lack WGL_ARB_pixel_format: miniquad-ply 0.4.8
# native/windows/wgl.rs panics `WGL_ARB_pixel_format is required`. Same pairing
# rule as macOS; needs --allow-windows-wgl-advisory.
win_loc_re='miniquad-ply[^[:space:]]*/native/windows/wgl[.]rs'
win_msg_re='WGL_ARB_pixel_format is required'

root="$(mktemp -d "${TMPDIR:-/tmp}/rustywx-smoke.XXXXXX")"
out="$root/stdout.log"
err="$root/stderr.log"
app_pid=""
result_line=""

# Isolated storage (Ply 1.1.1: XDG_DATA_HOME on Linux, HOME on macOS).
case "$(uname -s)" in
  Darwin)
    mkdir -p "$root/home"
    export HOME="$root/home"
    storage_root="$HOME"
    ;;
  *)
    mkdir -p "$root/xdg-data" "$root/xdg-config" "$root/xdg-cache"
    export XDG_DATA_HOME="$root/xdg-data" XDG_CONFIG_HOME="$root/xdg-config" XDG_CACHE_HOME="$root/xdg-cache"
    storage_root="$XDG_DATA_HOME"
    ;;
esac

terminate_app() {
  # Terminate exactly the process we started; record how it ended.
  [[ -n "$app_pid" ]] || return 0
  local status="already-exited"
  if kill -0 "$app_pid" 2>/dev/null; then
    kill -TERM "$app_pid" 2>/dev/null || true
    local i
    for i in $(seq 1 50); do
      kill -0 "$app_pid" 2>/dev/null || break
      sleep 0.1
    done
    if kill -0 "$app_pid" 2>/dev/null; then
      kill -KILL "$app_pid" 2>/dev/null || true
      status="killed(SIGKILL)"
    else
      status="terminated(SIGTERM)"
    fi
  fi
  wait "$app_pid" 2>/dev/null
  echo "startup process pid=$app_pid cleanup=$status exit_status=$?"
  if kill -0 "$app_pid" 2>/dev/null; then
    echo "startup-smoke: process $app_pid is still alive after cleanup" >&2
    return 1
  fi
  app_pid=""
}

finish() {
  local code="$1" kind="$2" reason="$3" cleanup_rc=0
  terminate_app || cleanup_rc=1
  if [[ -n "$log_dir" ]]; then
    mkdir -p "$log_dir"
    cp "$out" "$log_dir/startup-stdout.log" 2>/dev/null || true
    cp "$err" "$log_dir/startup-stderr.log" 2>/dev/null || true
  fi
  if [[ $cleanup_rc -ne 0 && "$kind" != fail ]]; then
    code=1; kind=fail; reason="process survived cleanup"
  fi
  if [[ "$kind" != pass ]]; then
    echo "--- stderr (last 40 lines) ---"
    tail -n 40 "$err" 2>/dev/null || true
    echo "--- end stderr ---"
  fi
  result_line="startup result=$kind reason=$reason storage_root=$storage_root"
  echo "$result_line"
  if [[ -n "$log_dir" ]]; then echo "$result_line" >"$log_dir/startup-result.txt"; fi
  trap - EXIT
  rm -rf "$root"
  exit "$code"
}
trap 'terminate_app >/dev/null 2>&1; rm -rf "$root"' EXIT
trap 'finish 1 fail "interrupted"' INT TERM HUP

"$@" >"$out" 2>"$err" &
app_pid=$!
echo "startup launch pid=$app_pid deadline=${deadline}s storage_root=$storage_root"

has_phases() {
  grep -q 'startup phase=storage_ready' "$err" && grep -q 'startup phase=settings_ready' "$err"
}
# Prints the diagnostic and returns 0 only when the stderr failure is a known
# terminal graphics diagnostic: every panic message matches, and at least one
# panic matches or (with no panics) the last non-empty line matches. Lines after
# the last panic must be its own trailer (note:, backtrace), else it fails.
graphics_diagnostic() {
  GFX_RE="$graphics_re" MAC_ON="$allow_macos_gl" MAC_LOC="$macos_loc_re" MAC_MSG="$macos_msg_re" WIN_ON="$allow_win_wgl" WIN_LOC="$win_loc_re" WIN_MSG="$win_msg_re" awk '
    /panicked/ {
      sub(/^.*panicked/, ""); msg = $0; loc = $0
      if (msg ~ /:[[:space:]]*$/ && (getline nxt) > 0) msg = nxt
      mac = (ENVIRON["MAC_ON"] == "1" && loc ~ ENVIRON["MAC_LOC"] && msg ~ ENVIRON["MAC_MSG"])
      win = (ENVIRON["WIN_ON"] == "1" && loc ~ ENVIRON["WIN_LOC"] && msg ~ ENVIRON["WIN_MSG"])
      if (mac || win || msg ~ ENVIRON["GFX_RE"]) { g++; if (diag == "") diag = msg } else u++
      late = 0
      next
    }
    NF {
      last = $0
      # After a panic only its own trailer (note:, backtrace) may follow; any
      # other later line is a separate failure.
      if (g + u > 0 && $0 !~ /^(note: |stack backtrace:|[[:space:]]*[0-9]+: |[[:space:]]+at )/) late = 1
    }
    END {
      if (u > 0 || late) exit 1
      if (g > 0) { print diag; exit 0 }
      if (last ~ ENVIRON["GFX_RE"]) { print last; exit 0 }
      exit 1
    }' "$err" 2>/dev/null
}

end=$((SECONDS + deadline))
while (( SECONDS < end )); do
  if has_phases; then break; fi
  kill -0 "$app_pid" 2>/dev/null || break
  sleep 0.1
done

if has_phases; then
  if ! kill -0 "$app_pid" 2>/dev/null; then
    finish 1 fail "process exited after readiness (no longer alive)"
  fi
  if grep -q 'panicked' "$err"; then
    finish 1 fail "stderr contains 'panicked'"
  fi
  if [[ -n "$expect_log" ]] && ! grep -Eq "$expect_log" "$err"; then
    finish 1 fail "stderr is missing expected log /$expect_log/"
  fi
  finish 0 pass "both startup phases reached"
fi

# Not ready. A timeout is never waived.
if kill -0 "$app_pid" 2>/dev/null; then
  finish 1 fail "startup phases not reached: still running at the ${deadline}s deadline"
fi
wait "$app_pid" 2>/dev/null; rc=$?
app_pid=""
if [[ $allow_graphics -eq 1 ]] && diag="$(graphics_diagnostic)"; then
  finish 77 advisory "known graphics diagnostic: $(printf '%s' "$diag" | tr -s '[:space:]' ' ' | cut -c1-160) (exited with status $rc)"
fi
finish 1 fail "startup phases not reached: exited early with status $rc"
