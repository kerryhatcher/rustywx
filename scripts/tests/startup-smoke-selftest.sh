#!/usr/bin/env bash
# Self-test for scripts/startup-smoke.sh using stub "apps". Offline, no GPU.
set -uo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
probe="$here/../startup-smoke.sh"
work="$(mktemp -d "${TMPDIR:-/tmp}/smoke-selftest.XXXXXX")"
trap 'rm -rf "$work"' EXIT
fails=0

mkstub() { printf '#!/usr/bin/env bash\n%s\n' "$2" >"$work/$1"; chmod +x "$work/$1"; }

expect() { # name want_rc stub-name [probe flags...]
  local name="$1" want="$2" stub="$3"; shift 3
  "$probe" --deadline 3 "$@" -- "$work/$stub" >"$work/$name.out" 2>&1
  local rc=$?
  if [[ $rc -ne $want ]]; then
    echo "FAIL $name: rc=$rc want=$want"; sed 's/^/  | /' "$work/$name.out"; fails=$((fails+1))
  else
    echo "ok   $name (rc=$rc)"
  fi
}

ready='echo "startup phase=storage_ready elapsed_ms=1" >&2; echo "startup phase=settings_ready" >&2'
mkstub pass          "$ready"$'\nexec sleep 61'
mkstub panic         "$ready"$'\necho "thread main panicked at x" >&2\nexec sleep 61'
mkstub exit_after    "$ready"$'\nexit 0'
mkstub only_storage  'echo "startup phase=storage_ready" >&2; exec sleep 61'
mkstub app_error     'echo "Ply storage initialisation: permission denied" >&2; exit 101'
mkstub gfx_exit      'echo "thread main panicked: WGL: Didn'"'"'t find matching pixel format." >&2; exit 101'
mkstub gfx_exit_new  'printf "thread '"'"'main'"'"' (1) panicked at wgl.rs:385:13:\nWGL: Failed to create OpenGL context\n" >&2; exit 101'
mkstub mac_gl 'printf "thread '"'"'main'"'"' panicked at /home/runner/.cargo/registry/src/x/miniquad-ply-0.4.8/src/native/macos.rs:812:9:\nassertion failed: !glpixelformat_obj.is_null()\n" >&2; exit 101'
mkstub mac_gl_msgonly 'printf "thread '"'"'main'"'"' panicked at src/other.rs:1:1:\nassertion failed: !glpixelformat_obj.is_null()\n" >&2; exit 101'
mkstub mac_gl_looconly 'printf "thread '"'"'main'"'"' panicked at /x/miniquad-ply-0.4.8/src/native/macos.rs:9:9:\nindex out of bounds\n" >&2; exit 101'
mkstub mac_gl_mixed 'printf "thread '"'"'main'"'"' panicked at /x/miniquad-ply-0.4.8/src/native/macos.rs:812:9:\nassertion failed: !glpixelformat_obj.is_null()\nthread '"'"'main'"'"' panicked at src/app.rs:3:3:\nsettings: bad json\n" >&2; exit 101'
mkstub win_wgl 'printf "thread '"'"'main'"'"' panicked at C:\\\\Users\\\\runneradmin\\\\.cargo\\\\registry\\\\src\\\\x\\\\miniquad-ply-0.4.8/src/native/windows/wgl.rs:279:9:\nWGL_ARB_pixel_format is required\n" >&2; exit 101'
mkstub win_wgl_msgonly 'printf "thread '"'"'main'"'"' panicked at src/other.rs:1:1:\nWGL_ARB_pixel_format is required\n" >&2; exit 101'
mkstub win_wgl_loconly 'printf "thread '"'"'main'"'"' panicked at /x/miniquad-ply-0.4.8/src/native/windows/wgl.rs:9:9:\nindex out of bounds\n" >&2; exit 101'
mkstub win_wgl_mixed 'printf "thread '"'"'main'"'"' panicked at /x/miniquad-ply-0.4.8/src/native/windows/wgl.rs:279:9:\nWGL_ARB_pixel_format is required\nthread '"'"'main'"'"' panicked at src/app.rs:3:3:\nsettings: bad json\n" >&2; exit 101'
mkstub gfx_x11       'echo "Failed to open display" >&2; exit 1'
# Must never be waived: a graphics-looking line that is not the failure, an
# unrelated panic, a hang that mentions graphics, and a graphics panic mixed
# with an unrelated one.
mkstub gfx_info_panic 'echo "OpenGL initialized: Mesa" >&2; echo "thread main panicked: settings: bad json" >&2; exit 101'
mkstub gfx_info_exit  'echo "WGL: OpenGL initialized" >&2; echo "Ply storage initialisation: permission denied" >&2; exit 1'
mkstub gfx_timeout    'echo "WGL: Failed to create OpenGL context" >&2; exec sleep 61'
mkstub gfx_mixed      'echo "thread main panicked: WGL: pixel format" >&2; echo "thread main panicked: index out of bounds" >&2; exit 101'
mkstub gfx_then_ready "$ready"$'\n''echo "WGL: OpenGL initialized" >&2; exec sleep 61'
mkstub x11_log       "$ready"$'\necho "rustywx: Linux window backend: X11Only" >&2\nexec sleep 61'
mkstub pass_hang     'exec sleep 61'
mkstub storage_env   "$ready"$'\n[[ -n "${XDG_DATA_HOME:-}${HOME:-}" ]] || exit 3\nexec sleep 61'

expect pass             0  pass
expect panic            1  panic
expect exit_after       1  exit_after
expect only_storage     1  only_storage
expect app_error        1  app_error --allow-graphics-advisory
expect gfx_exit_strict  1  gfx_exit
expect gfx_exit_advice  77 gfx_exit --allow-graphics-advisory
expect gfx_exit_new     77 gfx_exit_new --allow-graphics-advisory
expect gfx_info_panic   1  gfx_info_panic --allow-graphics-advisory
expect gfx_info_exit    1  gfx_info_exit  --allow-graphics-advisory
expect gfx_timeout_flag 1  gfx_timeout    --allow-graphics-advisory
expect gfx_mixed        1  gfx_mixed      --allow-graphics-advisory
expect gfx_then_ready   0  gfx_then_ready --allow-graphics-advisory
expect mac_gl_strict    1  mac_gl
expect mac_gl_advisory  1  mac_gl         --allow-graphics-advisory
expect mac_gl_flag      77 mac_gl         --allow-graphics-advisory --allow-macos-gl-advisory
expect mac_gl_msgonly   1  mac_gl_msgonly --allow-graphics-advisory --allow-macos-gl-advisory
expect mac_gl_looconly  1  mac_gl_looconly --allow-graphics-advisory --allow-macos-gl-advisory
expect mac_gl_mixed     1  mac_gl_mixed   --allow-graphics-advisory --allow-macos-gl-advisory
expect win_wgl_strict   1  win_wgl
expect win_wgl_advisory 1  win_wgl         --allow-graphics-advisory
expect win_wgl_flag     77 win_wgl         --allow-graphics-advisory --allow-windows-wgl-advisory
expect win_wgl_msgonly  1  win_wgl_msgonly --allow-graphics-advisory --allow-windows-wgl-advisory
expect win_wgl_loconly  1  win_wgl_loconly --allow-graphics-advisory --allow-windows-wgl-advisory
expect win_wgl_mixed    1  win_wgl_mixed   --allow-graphics-advisory --allow-windows-wgl-advisory
expect win_wgl_on_mac   1  mac_gl          --allow-graphics-advisory --allow-windows-wgl-advisory
expect gfx_x11_advice   77 gfx_x11  --allow-graphics-advisory
expect expect_log_ok    0  x11_log   --expect-log 'window backend: X11Only'
expect expect_log_miss  1  pass      --expect-log 'window backend: X11Only'
expect storage_env      0  storage_env

# The advisory result must name the diagnostic; a timeout must say so.
grep -q 'result=advisory reason=known graphics diagnostic: .*WGL:' "$work/gfx_exit_advice.out" \
  && echo "ok   advisory names the diagnostic" || { echo "FAIL advisory reason"; fails=$((fails+1)); }
grep -q 'still running at the 3s deadline' "$work/gfx_timeout_flag.out" \
  && echo "ok   timeout reported as timeout" || { echo "FAIL timeout reason"; fails=$((fails+1)); }

# Cleanup on a fatal signal: the probe must stop the exact app PID and remove storage.
"$probe" --deadline 30 -- "$work/pass_hang" >"$work/sig.out" 2>&1 &
probe_pid=$!
for _ in $(seq 1 50); do grep -q 'startup launch pid=' "$work/sig.out" 2>/dev/null && break; sleep 0.1; done
kill -TERM "$probe_pid" 2>/dev/null; wait "$probe_pid" 2>/dev/null; sig_rc=$?
[[ $sig_rc -eq 1 ]] && echo "ok   signal exit (rc=1)" || { echo "FAIL signal rc=$sig_rc"; fails=$((fails+1)); }
grep -q 'cleanup=' "$work/sig.out" && echo "ok   signal cleanup reported" || { echo "FAIL signal cleanup"; fails=$((fails+1)); }

# The probe must leave no stub process behind and no storage directory.
if pgrep -f "[s]leep 61" >/dev/null 2>&1; then echo "FAIL leaked process"; fails=$((fails+1)); else echo "ok   no leaked process"; fi
if ls "${TMPDIR:-/tmp}"/rustywx-smoke.* >/dev/null 2>&1; then echo "FAIL leaked storage dir"; fails=$((fails+1)); else echo "ok   no leaked storage dir"; fi

[[ $fails -eq 0 ]] || { echo "$fails failure(s)"; exit 1; }
echo "all startup-smoke self-tests passed"
