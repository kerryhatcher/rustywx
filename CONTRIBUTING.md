# Contributing to rustywx

This is a reference for working on rustywx's code: building, testing, the
module layout, the invariants worth knowing before you touch something, and
how to extend it. For what the app *does* from a user's perspective, see
[`USER_GUIDE.md`](USER_GUIDE.md).

## Prerequisites

- Stable Rust for development. The minimum supported Rust version (MSRV) is
  **1.88.0**, declared in the workspace manifest and checked in CI.
- Network access for the live-network test and for actually running the app
  — no credentials needed, the NEXRAD archive bucket is public.

## Building and running

```
cd app
cargo build --locked                    # debug build
cargo run --locked --release            # run the app; release mode matters, see below
just run                       # alias for `cargo run --locked --release`
```

Debug builds are fine for `cargo check`/`cargo test`, but running the actual
app in debug mode makes rasterizing a sweep (see [`src/scope.rs`](app/src/scope.rs))
noticeably slow. Always use `--release` when running the app interactively.

Dependency updates must keep the MSRV CI jobs green. Raising the MSRV is a
deliberate, reviewed change. Use the committed lockfile for builds and tests;
run `just msrv` with the baseline toolchain installed to test it locally.

## Testing

```
cd app
cargo test --locked                                         # unit tests — no network required
cargo test --locked --test network -- --ignored             # live NEXRAD fetch/decode
cargo test --locked --test borders_network -- --ignored     # live TIGERweb state-border fetch
```

The unit test suite (`src/*.rs`, inline `#[cfg(test)]` modules) covers
geometry math, color banding, scan-model conversion, and rasterization, all
using synthetic data built from `nexrad-model`'s public constructors — no
network access needed, and they run in milliseconds.

[`app/tests/network.rs`](app/tests/network.rs) is `#[ignore]`d by default because it
downloads and decodes a real volume from S3. Run it explicitly when you
change anything in [`src/data.rs`](app/src/data.rs)'s fetch path, or after
bumping the `nexrad-data`/`nexrad-model` dependency versions.

Offline integration fixtures are documented in [`app/tests/fixtures/README.md`](app/tests/fixtures/README.md). Keep them small and deterministic, and record the source and capture date for captured data. Live tests are ignored by default, opt-in only, and never required. `cargo --offline` prevents dependency downloads but does not isolate test sockets; verified network namespaces can enforce that isolation on Linux. Other platforms run the same deterministic fixtures without that Linux enforcement. `just test-live` runs both live tests from the repository root.

### Platform workflow and startup probes

[`.github/workflows/platform.yml`](.github/workflows/platform.yml) is a
standalone workflow, so changes to `ci.yml` do not conflict with it. It emits
`test (linux-x86_64)`, `test (linux-aarch64)`, `test (macos-aarch64)` and
`test (windows-x86_64)`. Each leg checks that `rustc`'s host is the target,
links the lib, bin and every test binary (`--locked --no-run`), runs the same
offline selection, builds the app and runs a startup probe. Doctests stay in
`ci.yml`; the existing `cargo test` job is unchanged until #44 settles the
required checks.

- **Network isolation is Linux x86_64 only.** `scripts/netns-exec.sh` runs the
  tests in a fresh network namespace. Before the command starts it requires
  `ip` to enumerate successfully and show loopback as the only interface and
  empty IPv4 and IPv6 route tables. Any failed or ambiguous check stops the
  run, and there is no un-isolated fallback. The runner needs `iproute2` and
  `util-linux` (the workflow installs both). Other legs run the same
  deterministic fixtures without a namespace. Setup downloads happen before
  the namespace and are outside the guarantee. Locally: `just test-offline`.
- **Startup probes** (`scripts/startup-smoke.sh`, `scripts/startup-smoke.ps1`)
  start the binary with a fresh storage root (`XDG_*` on Linux, `HOME` on macOS,
  `APPDATA` on Windows), wait up to 10 s for `startup phase=storage_ready` and
  `startup phase=settings_ready`, require the process to be alive and stderr to
  have no `panicked`, then terminate that exact process and delete the storage.
  A pass means the app entered the frame loop and loaded settings. It does not
  mean a frame rendered, and it does not depend on any feed endpoint.
  Exit codes: `0` pass, `77` graphics advisory, `1` failure. Self-tests:
  `just startup-smoke-selftest` and `just netns-selftest`.
- **Process contract.** The probe owns one process: the app PID it launched.
  It sends that PID SIGTERM then SIGKILL (POSIX) or `Stop-Process -Force`
  (Windows) on every exit path, and reports a failure if that PID survives.
  It does not kill a process tree, because tree cleanup is not portable. An app
  that spawns long-lived children must clean them up itself.
- **Linux** runs the probe under `xvfb-run` with `RUSTYWX_LINUX_BACKEND=x11` and
  asserts the log says `X11Only`. Wayland stays in `native Wayland smoke test`.
- **macOS and Windows** launch the real binary. The advisory (exit 77, shown
  as a `startup advisory` warning) applies only when the process exited before
  both startup phases and its stderr ends in a known terminal graphics
  diagnostic (for example a `WGL:` panic or a failure to open a display). A
  timeout, an unrelated panic, a graphics-looking line that is not the
  terminal error, or any other early exit fails the job. The native link and
  offline tests stay required on every leg. Hosted macOS also passes
  `--allow-macos-gl-advisory`, which accepts one more signature: a single panic
  from `miniquad-ply` `native/macos.rs` with `assertion failed:
  !glpixelformat_obj.is_null()` (no GL pixel format on the runner). Both the
  location and the assertion must be in the same panic, and any other panic
  still fails. This is a startup advisory only: the native link and the real
  offline tests ran and passed on that leg before the probe. Hosted Windows
  likewise passes `-AllowWindowsWglAdvisory` for one paired signature: a panic
  from `miniquad-ply` `native/windows/wgl.rs` with `WGL_ARB_pixel_format is
  required`. The broad `WGL: ` match is not enough on its own for that message.
  If a runner proves to support
  graphics, drop `--allow-graphics-advisory` / `-AllowGraphicsAdvisory` for
  that leg.

## Linting and formatting

```
cd app
cargo fmt
cargo clippy --locked
```

Run both before committing; CI enforces formatting and clippy.

## Architecture

Data flows in one direction, from network to pixels:

```
S3 archive bucket
      │  poll every 2 min (src/data.rs, background thread + tokio runtime)
      ▼
nexrad-data / nexrad-model (raw decode)
      │  ScanData::from_nexrad (src/model.rs)
      ▼
ScanData (rustywx's own thin model)
      │  mpsc channel → UI thread
      ▼
game loop (src/main.rs) + AppState (src/state.rs) — picks product + tilt, tracks what needs redrawing
      │  scope::rasterize (src/scope.rs)
      ▼
pixel buffer → scope::draw_scope (overlays: rings, spokes, cities, borders, legend)
```

| Module | Responsibility |
|---|---|
| [`src/data.rs`](app/src/data.rs) | Background worker thread: polls S3 for the latest volume, downloads, decodes, reports status/errors/new scans over an `mpsc` channel. Owns retry/backoff. |
| [`src/model.rs`](app/src/model.rs) | `ScanData` — a thin, rendering-oriented model built from `nexrad-model`'s `Scan`. Converts raw moment values into `Option<f32>` gates and splits/sorts/dedups sweeps per product. |
| [`src/scope.rs`](app/src/scope.rs) | Rasterizes one sweep into an RGBA `ColorImage` (inverse polar mapping — for each pixel, find its azimuth/range and look up the nearest radial/gate), and paints all overlays (rings, spokes, city markers, legend, timestamp). |
| [`src/colors.rs`](app/src/colors.rs) | NWS-style stepped color tables for dBZ and velocity, plus the lookup functions the rasterizer calls per-gate. |
| [`src/geo.rs`](app/src/geo.rs) | Great-circle range/bearing (haversine) and polar-to-screen-pixel projection. Also holds the KJGX coordinates and the city list. |
| [`src/borders.rs`](app/src/borders.rs) | Loads US state boundary lines for the scope overlay: checks `~/.rustywx/state_borders.geojson`, fetching it from the Census TIGERweb REST API on first run if missing, then reports parsed rings to the UI over its own one-shot channel. |
| [`src/main.rs`](app/src/main.rs) | Ply-engine entry + async game loop: drains worker messages, polls caches/overlays, draws the scope and UI each frame. |
| [`src/state.rs`](app/src/state.rs) | `AppState`: selected product/tilt/site, overlay toggles, settings, animation state, and the `needs_reraster` flag. |
| [`src/cities.rs`](app/src/cities.rs) | City markers for the scope overlay (loaded from bundled GeoJSON). |

### Why a separate `ScanData` model instead of using `nexrad-model` directly

`nexrad-model`'s `Scan`/`Sweep`/`Radial` types are decode-oriented and carry
every moment (reflectivity, velocity, spectrum width, etc.) together, with
raw threshold/range-folding semantics baked into `MomentValue`. Rendering
code wants something flatter: "give me this product's sweeps, and each gate
is either a plain `f32` or nothing to draw." `ScanData` does that conversion
once, in `ScanData::from_nexrad`, so `scope.rs` never has to know about
`MomentValue` variants or which accessor method corresponds to which
product.

## Invariants worth knowing before you change things

These aren't enforced by types, so it's easy to break them silently:

- **`None` gates are drawn transparent, not zero.** A gate is `None` for two
  different reasons — below the minimum detectable threshold, or range-folded
  (ambiguous return) — and both are treated identically at render time
  (transparent). If you ever need to distinguish them visually, that
  distinction needs to be threaded through from `model.rs`.
- **Split cuts produce near-duplicate elevations.** VCP scans often sample
  the same elevation angle twice in a row (e.g. reflectivity-only, then
  velocity-only) as separate NEXRAD "sweeps." `ScanData::from_sweeps`
  dedups any two sweeps within 0.2° of each other for a given product,
  keeping the first. If a new VCP pattern has legitimately close (but
  distinct) elevations, this threshold may need revisiting.
- **The topmost tilt is silently absent.** `Sweep::from_radials` in the
  underlying `nexrad-model` decode step drops the final elevation group.
  This is an accepted limitation, not a bug to "fix" locally — it would need
  to be addressed upstream in `nexrad-model` or by decoding radials directly.
- **`Identifier` sorts by name, and name embeds the timestamp** — this is
  why `fetch_latest_scan` can just call `.max()` on the file listing to get
  the newest volume, with no separate timestamp parsing/sorting step. Don't
  reintroduce manual date comparison here; it's redundant and a source of
  subtle bugs if the two ever disagree.
- **The projection is azimuthal equidistant, not a true map projection.**
  Acceptable and visually indistinguishable from correct at the app's
  230 km max display range; do not extend `MAX_RANGE_KM` significantly
  without reassessing whether a proper projection is needed.
- **Retry backoff**: 0 errors → normal 2-minute poll; each consecutive
  failure doubles the delay starting at 30s, capped at 600s. Resets to the
  normal interval on the next success. See `retry_delay` in `app/src/data.rs`.

## How to extend

**Add a new radar product (e.g. Spectrum Width):**
1. Add a variant to `Product` in `app/src/model.rs` and give it a `label()`.
2. Add a field to `ScanData` and populate it in `from_sweeps`, following the
   `reflectivity`/`velocity` pattern (pull the right accessor off `Radial`).
3. Update `ScanData::sweeps()` to match the new variant.
4. Add a color table to `app/src/colors.rs` and wire it into the `color_of`
   match in `scope::rasterize` and the `legend`/`unit` match in
   `scope::draw_scope`.
5. Add a button for it in `app/src/main.rs`'s control bar.
6. Add unit tests mirroring the existing ones in `model.rs`/`colors.rs`.

**Add a new city marker:**
Add an entry to `CITIES` in `app/src/geo.rs` — `(name, lat, lon)`. That's it;
`scope::draw_scope` iterates the list and computes range/bearing
automatically, skipping anything beyond `MAX_RANGE_KM`.

**Change the color legend or add a band:**
Edit `DBZ_LEGEND` / `VELOCITY_LEGEND` in `app/src/colors.rs`. Keep entries sorted
ascending by threshold — `banded()` and the `legends_are_ascending` test both
assume this.

**Change the poll interval:**
Adjust `POLL_INTERVAL` in `app/src/data.rs`. Consider whether `retry_delay`'s cap
(600s) still makes sense relative to a much shorter or longer interval.

**Point at a different radar site:**
Change `SITE` in `app/src/data.rs` and `KJGX_LAT`/`KJGX_LON` in `app/src/geo.rs`
(and probably the window title in `app/src/main.rs`, and the `CITIES` list).

## Commit and PR conventions

- Use [Conventional Commits](https://www.conventionalcommits.org/) (`feat:`,
  `fix:`, `docs:`, `style:`, `refactor:`, `chore:`) — see `git log` for the
  established pattern.
- Run `cargo fmt`, `cargo clippy`, and `cargo test` before opening a PR.
  If your change touches `src/data.rs`'s fetch/decode path, also run the
  ignored network test.
- Design history (the original architecture spec and the TDD implementation
  plan this project was built from) lives under
  [`docs/superpowers/`](docs/superpowers/) if you want background on why
  certain choices were made.
