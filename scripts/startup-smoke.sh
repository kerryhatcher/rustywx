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
#   --expect-log REGEX         also require REGEX in stderr (ERE)
#   --log-dir DIR              keep stdout/stderr copies and a result file here
#
# Exit status: 0 pass, 77 graphics advisory (only with the flag), 1 failure,
# 2 usage error. A result line `startup result=<pass|advisory|fail> reason=...`
# is always printed last.
set -uo pipefail

deadline=10
allow_graphics=0
expect_log=""
log_dir=""

while [[ $# -gt 0 ]]; do
  case "$1" in
    --deadline) deadline="${2:?--deadline needs a value}"; shift 2 ;;
    --allow-graphics-advisory) allow_graphics=1; shift ;;
    --expect-log) expect_log="${2:?--expect-log needs a value}"; shift 2 ;;
    --log-dir) log_dir="${2:?--log-dir needs a value}"; shift 2 ;;
    --) shift; break ;;
    *) echo "startup-smoke: unknown option: $1" >&2; exit 2 ;;
  esac
done
[[ $# -ge 1 ]] || { echo "startup-smoke: missing BINARY after --" >&2; exit 2; }
[[ "$deadline" =~ ^[0-9]+$ && "$deadline" -ge 1 ]] || { echo "startup-smoke: --deadline must be a positive integer" >&2; exit 2; }
[[ -x "$1" ]] || { echo "startup-smoke: executable not found: $1" >&2; exit 2; }

# Signatures of a host that cannot provide a window or GL context. Matched only
# on a failure path, and only honoured with --allow-graphics-advisory.
graphics_re='(wgl|nsopengl|opengl|pixel ?format|egl|glx|no suitable (device|adapter)|cannot open display|can.t open display|failed to open (x )?display|failed to create (a )?(window|gl|opengl|context)|failed to (initiali[sz]e|load) (gl|opengl|graphics)|no (display|screen)s? (found|available)|window creation failed)'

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
trap 'finish 1 fail "interrupted"' INT TERM

"$@" >"$out" 2>"$err" &
app_pid=$!
echo "startup launch pid=$app_pid deadline=${deadline}s storage_root=$storage_root"

has_phases() {
  grep -q 'startup phase=storage_ready' "$err" && grep -q 'startup phase=settings_ready' "$err"
}
is_graphics_failure() {
  grep -Eiq "$graphics_re" "$err" "$out" 2>/dev/null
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

# Not ready: decide between an environment advisory and a genuine failure.
if kill -0 "$app_pid" 2>/dev/null; then
  state="still running at the ${deadline}s deadline"
else
  wait "$app_pid" 2>/dev/null; rc=$?
  app_pid=""
  state="exited early with status $rc"
fi
if [[ $allow_graphics -eq 1 ]] && is_graphics_failure; then
  finish 77 advisory "no usable graphics session ($state)"
fi
finish 1 fail "startup phases not reached: $state"
