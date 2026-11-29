# Keyboard and assistive technology checks

These are manual checks, not an accessibility certification. Record the commit,
OS and version, display backend, window size, font, assistive technology (AT)
version, input method, and each result. Separate the accessibility tree read by
a client from what a screen reader actually speaks. A tree or simulated key
pass is not a speech pass.

## Evidence to date

On 2026-11-29, commit `e8dd9f4` was tested on Fedora 45 with Ply 1.1.1,
accesskit_unix 0.20 and at-spi2-core 2.62.2, in private headless Mutter/Xwayland.
With the stock AT-SPI bridge enabled, a GTK3 control exposed its button,
checkbox and entry, while rustywx was absent from the registry. The stock
`org.a11y.Status` lacked `ScreenReaderEnabled`. This is the Linux bridge
problem tracked in [#70](https://github.com/kerryhatcher/rustywx/issues/70),
not a screen reader result.

A **test-only compatibility shim**, supplying that property and a private
accessibility bus, activated the adapter. At 1300 px with Inter, the toolbar
exposed labels and roles; Tab and held Shift+Tab traversed the 12 controls in
both directions with wrap, and Space/Return toggled Borders while retaining
focus. Toggle state appeared as `pressed`, not `checked`. At 700 px with
OpenDyslexic enabled, the same toolbar order was observed. In Settings, focus
stayed on the opener, Tab could reach background controls, and Escape closed
the dialog without moving focus. One close-button attempt lost focus. A
checkbox responded to Space and Return, and `f` invoked fullscreen while a
button had focus. These are shimmed tree and synthetic keyboard observations,
not stock bridge or speech results.

Unresolved observations require independent reproduction: a fast synthetic
Shift+Tab chord was unreliable although held or delayed Shift worked; no GTK
chord control was run. A panic after typing and Escape was not isolated to a
cause. The location entry was not successfully reached or typed into; the
forecast search, alert and NHC dialogs, visible focus rings and font glyphs were
not reviewed. Offline network alerts affected the headless runs. No Orca speech
pass or native macOS/Windows result has been recorded.

## Host-isolated Linux checklist

Only use this procedure on a disposable test environment with the required
namespace and graphics support. The original scripts and captures were scratch
artifacts and were not retained; this checklist specifies the harness to
recreate, not a ready-to-run script. Do not send input until every isolation
and control check passes. Abort if the display, session bus, or accessibility
bus points outside the private harness. The mounts below mask desktop socket
paths. Other host sockets under `/run`, such as the system journal, may
remain visible and are outside the desktop isolation check.

1. Build `cargo build --release` and copy `target/release/rustywx` to scratch.
   Record versions and the commit. Capture the real session's
   `toolkit-accessibility`, `screen-reader-enabled`, and AT-SPI `IsEnabled`
   values for comparison after teardown; do not change them.
2. Run the entire harness under `unshare -r -m -n -p -f --kill-child` and
   `env -i`. Mount a private proc and tmpfs over `/tmp`, `/run/user`, and
   `/run/dbus`; bind only a scratch results directory into the namespace.
   Set private HOME and XDG config/data/cache/runtime directories (runtime mode
   0700), `GSETTINGS_BACKEND=memory`, and start `dbus-run-session`. Ensure
   host `DISPLAY`, `WAYLAND_DISPLAY`, `XAUTHORITY`, and `DBUS_*` are absent.
   Verify `/proc/net/dev` contains only loopback, the host user runtime directory
   is absent, and `/tmp/.X11-unix` is empty before starting the compositor.
3. Start private `mutter --headless --wayland --wayland-display wxpriv
   --virtual-monitor 1300x1000`. Use only its Xwayland display and its private
   `$XDG_RUNTIME_DIR/.mutter-Xwaylandauth.*` cookie. A matching display number
   alone does not establish isolation. Verify the sockets belong to this
   namespace. The earlier Weston headless setup did not deliver XTEST keys.
4. Start the private AT-SPI launcher and registry manually if bus activation is
   denied. With stock `IsEnabled=true`, run a GTK3 window containing a named
   button, checkbox and entry. Confirm its nodes appear on the private a11y
   bus and that Tab and Space reach and activate it. Then launch rustywx with
   `RUSTYWX_LINUX_BACKEND=x11 RUSTYWX_WIN_W=1300 RUSTYWX_WIN_H=960` and a
   fresh private data directory. Record whether both applications appear.
   A missing GTK control invalidates the stock negative result.
5. For a separate **shim lane**, replace the stock bus owner with a test-only
   `org.a11y.Bus` service: `GetAddress` returns a private accessibility bus;
   `org.a11y.Status` exposes writable `IsEnabled=true` and
   `ScreenReaderEnabled=false` and emits `PropertiesChanged` on changes.
   Start the registry against that bus and verify the adapter sets
   `ScreenReaderEnabled=true`. Record tree roles, names, states and focus events;
   label every result shimmed. Use XTEST only against the verified private
   display. Exercise Tab, held Shift+Tab, Space and Return, including wrap.
6. Repeat on a 700x1000 virtual monitor with a complete valid settings file
   enabling `dyslexic_font`; verify the setting in the tree. Open Settings,
   inspect initial focus, forward/reverse traversal, background reachability,
   Escape and close-button focus, and checkbox activation. Test text entry and
   shortcuts separately, recording exact keys and focus. Do not treat a partial
   settings JSON or an overshot field as a valid font or text-entry test.
7. Tear down the namespace and its processes; signal only owned PIDs. Verify
   the real session values are unchanged and no test processes remain. Preserve
   logs, versions, inputs and observed failures with the results. The network
   namespace is offline, so note any resulting alert or obstructed control.

## Maintainer checklist: native desktops

Run on each intended native desktop, using its normal display backend and real
keyboard; record untested cells rather than inferring them from Linux. Include
1300 px/Inter and 700 px/OpenDyslexic where supported, plus relevant dialogs,
fields and alternate input methods. For each configuration:

- Traverse all controls with Tab and Shift+Tab; inspect visible focus and
  ordering, wrap, Space/Return activation and toggle state.
- Open each modal, check initial focus and that background controls cannot be
  reached, then close via Escape and its close control and check focus return.
- Enter and edit text in location and forecast search fields; check that
  single-letter shortcuts do not interfere with typing or focused controls.
- Inspect the native accessibility tree for names, roles, states, focus and
  events. Separately listen to actual speech: Linux Orca, macOS VoiceOver, and
  Windows Narrator or another named screen reader. Record versions, announced
  labels/roles/states and interaction results, including toggle announcements.
- Capture exact steps and input modality for failures, including fast chords,
  switch or remote input where available; reproduce independently before
  attributing a cause. Record unavailable fixtures and any crashes separately.

A pass requires reachable, labeled controls, a logical order and visible focus,
correct modal focus handling and usable text entry, plus correct spoken names,
roles and states in the named screen reader. Report tree, keyboard and speech
results separately; a partial run cannot establish the full pass.
