//! Per-storm a-deck download scheduler for the spaghetti-models overlay.
//!
//! Ply `net` ignores `get` for an id that still has an entry and keeps a
//! finished result (including an `Err`) for 60 frames; it also has no request
//! timeout (`docs/reviews/windows-stability-review.md` C2/C3). Each storm
//! uses one stable id, and the scheduler calls `cancel()` after every result
//! and on an app-side deadline, which frees the id for the retry. Failures
//! back off exponentially, and each storm's own failure streak independently
//! decides whether its own failures ask for a toast. Each storm has its own
//! slot, so a hung download never blocks another storm or any other NHC
//! data.
//!
//! All of this scheduler's own notion of time — the 60s per-attempt
//! deadline, backoff/`next_due` scheduling, and the retry countdown shown in
//! the UI — is driven by a monotonic clock (`std::time::Instant`), never by
//! a wall clock (review S6). A wall clock can jump on sleep/resume or an
//! NTP/manual clock step: forward, every in-flight slot would time out at
//! once and a persistent backward step would stall every storm's refresh
//! for the size of the step. Neither can happen here, because the scheduler
//! never reads wall-clock time at all. `tick` also polls the transport
//! before checking the deadline, so a response that finished this frame is
//! always processed, never thrown away because the deadline also elapsed
//! this frame. The app also drains parse results before calling `tick`, so a
//! parse reply available at its watchdog deadline wins.
//!
//! `NetPort` is the transport boundary: the planned app-owned HTTP module
//! can replace `PlyNet` without touching the parser, renderer, or scheduler.

use crate::adeck::{GuidanceStore, InsertOutcome, StormGuidance, adeck_url};
use crate::background_work::ParseAvailability;
use std::collections::BTreeMap;
use std::io::Write;
use std::time::{Duration, Instant};

/// Refresh period while the overlay is on. A-decks fill in over hours; the
/// research asks for no faster than every 10-15 min.
pub const REFRESH_SECS: f64 = 900.0;
/// App-side deadline per attempt, measured against a monotonic clock (see
/// module docs). Ply net sets no HTTP timeout (review C3); a 350 KB file
/// normally lands in a few seconds.
pub const ATTEMPT_TIMEOUT_SECS: f64 = 60.0;
/// Defensive deadline for a submitted parse whose worker reply is lost.
pub const PARSE_TIMEOUT_SECS: f64 = 60.0;
/// First retry delay; doubles per consecutive failure.
pub const BACKOFF_BASE_SECS: f64 = 30.0;
/// Cap for exponential backoff after a real (non-404) transport or parse
/// failure. Lower than `REFRESH_SECS`: a storm that keeps failing shouldn't
/// wait as long between checks as a healthy one's normal refresh (L4).
pub const BACKOFF_CAP_SECS: f64 = 300.0;
/// Flat retry delay for a storm with no a-deck published yet (HTTP 404).
/// Deliberately not exponential: a brand-new invest isn't going to get an
/// a-deck sooner by backing off harder, and the normal cap would still make
/// it wait longer than necessary between checks (L4).
pub const NOT_FOUND_RETRY_SECS: f64 = 600.0;

/// How far `jitter_secs` may push a storm's refresh away from `REFRESH_SECS`,
/// as a fraction of it (review S9): every storm succeeding on the same
/// cadence would otherwise refresh in lockstep, which feeds the S2
/// parse-queue-contention risk when several storms' downloads land in the
/// same frame.
const JITTER_FRACTION: f64 = 0.10;

/// A small, deterministic per-storm offset in
/// `-JITTER_FRACTION * REFRESH_SECS ..= +JITTER_FRACTION * REFRESH_SECS`
/// seconds, derived from a cheap FNV-1a hash of `storm_id`. This isn't real
/// randomness, and it doesn't need to be: the actual goal is only to keep
/// different storms' refresh times from landing in the same frame, and a
/// stable per-storm offset staggers them apart just as well as true
/// randomness would, while staying deterministic (easy to test, no `rand`
/// dependency — the branch takes on no new crates for this).
pub fn jitter_secs(storm_id: &str) -> f64 {
    let mut hash: u64 = 0xcbf29ce484222325; // FNV-1a basis
    for b in storm_id.as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x100000001b3); // FNV-1a prime
    }
    let span = REFRESH_SECS * JITTER_FRACTION * 2.0;
    let unit = (hash % 1_000_000) as f64 / 1_000_000.0; // [0, 1)
    unit * span - (span / 2.0)
}

/// Delay before the next attempt after `failures` consecutive non-404
/// failures. 404s use `NOT_FOUND_RETRY_SECS` instead; see `record_failure`.
pub fn backoff_secs(failures: u32) -> f64 {
    if failures == 0 {
        return 0.0;
    }
    let exp = (failures - 1).min(5);
    (BACKOFF_BASE_SECS * f64::from(1u32 << exp)).min(BACKOFF_CAP_SECS)
}

/// Stable per-storm request id. Reusable because every result is cancelled.
pub fn adeck_net_id(storm_id: &str) -> String {
    format!("nhc-adeck-{storm_id}")
}

/// Detects an HTTP 404 from ply-engine's ureq-backed error text. ureq 3.x
/// formats a 4xx/5xx response as exactly `"http status: {code}"` — matching
/// that precise format, rather than a loose substring, means a URL or body
/// snippet that happens to contain "404" elsewhere in an error string can't
/// be misread as this storm having no a-deck published. Getting the actual
/// typed status code out of ply-engine instead of parsing its error string
/// isn't possible without patching that dependency: ureq treats a 4xx/5xx
/// response as an `Err` before `PlyNet` ever sees a `Response`, and
/// ply-engine's own request thread collapses it to a plain `String` before
/// the status code crosses into our `Result<Vec<u8>, String>` (review L4).
fn is_not_found(error: &str) -> bool {
    error == "http status: 404"
}

/// Result of polling one request id.
pub enum NetPoll {
    Pending,
    Done(Result<Vec<u8>, String>),
    /// No such id: Ply evicted it or it was never fired.
    Missing,
}

/// Transport boundary for a-deck downloads. `PlyNet` implements it today; the
/// planned app-owned HTTP module replaces it later. Contract: after `cancel`,
/// the id is free and a new `get` with it starts a fresh request.
pub trait NetPort {
    fn get(&mut self, id: &str, url: &str);
    fn poll(&mut self, id: &str) -> NetPoll;
    fn cancel(&mut self, id: &str);
}

/// `NetPort` over Ply 1.1 `net`. The only Ply-specific code in the feature.
pub struct PlyNet;

impl NetPort for PlyNet {
    fn get(&mut self, id: &str, url: &str) {
        use ply_engine::prelude::net;
        // The scheduler only fires from Idle, so any entry still under this id
        // is stale; free it, or Ply would silently ignore this `get`.
        if let Some(req) = net::request(id) {
            req.cancel();
        }
        net::get(id, url, |c| c.header("User-Agent", "rustywx/0.3"));
    }

    fn poll(&mut self, id: &str) -> NetPoll {
        use ply_engine::prelude::net;
        match net::request(id) {
            None => NetPoll::Missing,
            Some(req) => match req.response() {
                None => NetPoll::Pending,
                Some(Ok(resp)) => NetPoll::Done(Ok(resp.bytes().to_vec())),
                Some(Err(e)) => NetPoll::Done(Err(e)),
            },
        }
    }

    /// Removes Ply's entry and frees the id. A hung ureq thread keeps running
    /// until the socket dies, but its result goes to a dropped channel.
    fn cancel(&mut self, id: &str) {
        use ply_engine::prelude::net;
        if let Some(req) = net::request(id) {
            req.cancel();
        }
    }
}

/// Monotonic time source for every timing decision this scheduler makes
/// (review S6): the attempt deadline, backoff/`next_due` scheduling, and the
/// retry countdown shown in the UI. `SystemClock` is the real source; tests
/// substitute a fake to control elapsed time deterministically, without a
/// real sleep.
trait Clock {
    fn now(&self) -> Instant;
}

struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
}

/// What the NHC panel shows for a storm with no (or refreshing) guidance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SlotStatus {
    Unavailable,
    Idle,
    OlderCycleReturned,
    Downloading,
    Parsing,
    Retrying {
        in_secs: u32,
    },
    /// No a-deck has ever been published for this storm (404). Distinct
    /// from `Retrying` because it isn't a failure in the usual sense and
    /// uses its own flat retry cadence (L4).
    WaitingForGuidance {
        in_secs: u32,
    },
}

pub fn status_message(status: &SlotStatus) -> String {
    match status {
        SlotStatus::Unavailable => "Model guidance unavailable this session".to_string(),
        SlotStatus::OlderCycleReturned => {
            "Older cycle returned; showing last accepted cycle".to_string()
        }
        SlotStatus::Idle => "No model guidance yet".to_string(),
        SlotStatus::Downloading => "Downloading model guidance\u{2026}".to_string(),
        SlotStatus::Parsing => "Processing model guidance\u{2026}".to_string(),
        SlotStatus::Retrying { in_secs } => {
            format!("Model guidance unavailable, retrying in {in_secs} s")
        }
        SlotStatus::WaitingForGuidance { in_secs } => {
            format!("Waiting for model guidance, checking again in {in_secs} s")
        }
    }
}

#[derive(Default)]
pub struct TickReport {
    /// Caller should `show_toast(.., ErrorKind::Network)`.
    pub show_toast: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParseResult {
    Accepted,
    Unchanged,
    RejectedOlder,
    Failed,
}

#[derive(Debug, PartialEq)]
pub struct ParseOutcome {
    pub storm_id: String,
    pub show_toast: bool,
}

enum Phase {
    Idle,
    InFlight {
        started_at: Instant,
    },
    Downloaded(Vec<u8>),
    Parsing {
        generation: u64,
        submitted_at: Instant,
    },
}

struct Slot {
    url: String,
    net_id: String,
    phase: Phase,
    /// Monotonic instant at which this slot becomes due again. Always
    /// derived from the scheduler's `Clock`, never a wall clock (S6).
    next_due: Instant,
    failures: u32,
    /// Per-storm toast streak (review S7): only the first failure of THIS
    /// storm's own streak toasts. A different storm's success or failure
    /// never touches this flag.
    toast_shown_in_streak: bool,
    /// True once this storm's a-deck has come back 404 (not published yet).
    /// Drives the flat `NOT_FOUND_RETRY_SECS` cadence and the
    /// `WaitingForGuidance` status instead of the normal backoff (L4).
    not_found: bool,
    older_cycle_returned: bool,
}

/// Schedule a retry and report whether to toast. A 404 resets the real
/// failure streak and uses its own quiet, flat retry cadence. Other quiet
/// failures do not arm the toast latch. `now` is the monotonic scheduler time.
fn record_failure(slot: &mut Slot, now: Instant, quiet: bool, not_found: bool) -> bool {
    if not_found {
        slot.failures = 0;
        slot.toast_shown_in_streak = false;
    } else {
        slot.failures = slot.failures.saturating_add(1);
    }
    slot.not_found = not_found;
    slot.next_due = now
        + Duration::from_secs_f64(if not_found {
            NOT_FOUND_RETRY_SECS
        } else {
            backoff_secs(slot.failures)
        });
    slot.phase = Phase::Idle;
    if quiet || slot.toast_shown_in_streak {
        return false;
    }
    slot.toast_shown_in_streak = true;
    true
}

pub struct AdeckFetcher {
    slots: BTreeMap<String, Slot>,
    clock: Box<dyn Clock>,
    parse_terminal: bool,
}

impl Default for AdeckFetcher {
    fn default() -> Self {
        Self::new()
    }
}

impl AdeckFetcher {
    pub fn new() -> Self {
        Self {
            slots: BTreeMap::new(),
            clock: Box::new(SystemClock),
            parse_terminal: false,
        }
    }

    /// Test-only seam for the monotonic clock (review S6): lets tests
    /// control elapsed time for every timing decision deterministically,
    /// without a real sleep.
    #[cfg(test)]
    fn with_clock(clock: impl Clock + 'static) -> Self {
        Self {
            slots: BTreeMap::new(),
            clock: Box::new(clock),
            parse_terminal: false,
        }
    }

    /// Per-frame driver. `active` are `CurrentStorms.json` ids; unsupported
    /// ids are ignored. Never blocks: it only fires, polls, and cancels.
    pub fn tick(&mut self, active: &[String], net: &mut impl NetPort) -> TickReport {
        let cutoff = self.clock.now();
        self.tick_after_parse_drain(active, net, cutoff)
    }

    /// Use the pre-drain instant only for parse watchdog expiry.
    pub fn tick_after_parse_drain(
        &mut self,
        active: &[String],
        net: &mut impl NetPort,
        parse_cutoff: Instant,
    ) -> TickReport {
        self.tick_after_parse_drain_with_availability(
            active,
            net,
            parse_cutoff,
            ParseAvailability::Accepting,
        )
    }

    /// Drive downloads using the parse supervisor's current availability.
    pub fn tick_after_parse_drain_with_availability(
        &mut self,
        active: &[String],
        net: &mut impl NetPort,
        parse_cutoff: Instant,
        availability: ParseAvailability,
    ) -> TickReport {
        if availability == ParseAvailability::Terminal {
            self.enter_parse_terminal(net);
        }
        let mut report = TickReport::default();
        let now = self.clock.now();
        let wanted: Vec<(String, String)> = active
            .iter()
            .filter_map(|id| {
                let id = id.trim().to_ascii_lowercase();
                adeck_url(&id).map(|url| (id, url))
            })
            .collect();

        // Storms that left CurrentStorms.json: cancel and forget.
        let gone: Vec<String> = self
            .slots
            .keys()
            .filter(|k| !wanted.iter().any(|(id, _)| id == *k))
            .cloned()
            .collect();
        for id in gone {
            if let Some(slot) = self.slots.remove(&id)
                && matches!(slot.phase, Phase::InFlight { .. })
            {
                net.cancel(&slot.net_id);
            }
        }
        for (id, url) in wanted {
            let net_id = adeck_net_id(&id);
            self.slots.entry(id).or_insert(Slot {
                url,
                net_id,
                phase: Phase::Idle,
                next_due: now,
                failures: 0,
                toast_shown_in_streak: false,
                not_found: false,
                older_cycle_returned: false,
            });
        }

        for (storm_id, slot) in self.slots.iter_mut() {
            if self.parse_terminal {
                if matches!(slot.phase, Phase::InFlight { .. }) {
                    net.cancel(&slot.net_id);
                }
                slot.phase = Phase::Idle;
                continue;
            }
            match slot.phase {
                Phase::Idle
                    if availability == ParseAvailability::Accepting && now >= slot.next_due =>
                {
                    net.get(&slot.net_id, &slot.url);
                    slot.phase = Phase::InFlight { started_at: now };
                }
                Phase::InFlight { started_at } => {
                    // Poll the transport FIRST (review S6): a response that
                    // finished this frame must always be processed, never
                    // cancelled and discarded because the deadline also
                    // elapsed this frame. Every exit path cancels, so the id
                    // is free for the retry and a cached Err is never
                    // re-read (review C2).
                    let outcome = match net.poll(&slot.net_id) {
                        NetPoll::Pending => {
                            let elapsed = now.saturating_duration_since(started_at);
                            if elapsed.as_secs_f64() >= ATTEMPT_TIMEOUT_SECS {
                                net.cancel(&slot.net_id);
                                Some(Err(format!("timed out after {ATTEMPT_TIMEOUT_SECS} s")))
                            } else {
                                None
                            }
                        }
                        NetPoll::Done(result) => {
                            net.cancel(&slot.net_id);
                            Some(result)
                        }
                        NetPoll::Missing => Some(Err("request handle evicted".to_owned())),
                    };
                    match outcome {
                        None => {}
                        Some(Ok(bytes)) => slot.phase = Phase::Downloaded(bytes),
                        Some(Err(e)) => {
                            eprintln!("Warning: a-deck download failed storm={storm_id}: {e}");
                            let not_found = is_not_found(&e);
                            if record_failure(slot, now, not_found, not_found) {
                                report.show_toast = true;
                            }
                        }
                    }
                }
                Phase::Parsing {
                    generation,
                    submitted_at,
                } if parse_cutoff
                    .saturating_duration_since(submitted_at)
                    .as_secs_f64()
                    >= PARSE_TIMEOUT_SECS =>
                {
                    let _ = writeln!(
                        std::io::stderr(),
                        "Warning: a-deck parse timed out storm={storm_id} generation={generation} after {PARSE_TIMEOUT_SECS} s"
                    );
                    record_failure(slot, now, true, false);
                }
                _ => {}
            }
        }
        report
    }

    /// Hand the next downloaded body to the parse worker, tagging it with
    /// `generation`. Call only when the caller's own shared parse queue
    /// has capacity (`background::parse_queue_has_capacity()` in
    /// `main.rs`) — that's a resource this type doesn't know about, so it
    /// stays the caller's responsibility. The a-deck-internal "at most one
    /// in flight" cap is enforced here, not by the caller (review N4): a
    /// slot is never taken while `has_parsing()` is already true, so
    /// reverting the old `main.rs`-only `!has_parsing()` check can't
    /// silently regress this — a direct test on this method catches it.
    pub fn take_parse_job(&mut self, generation: u64) -> Option<(String, Vec<u8>)> {
        if self.parse_terminal || self.has_parsing() {
            return None;
        }
        let submitted_at = self.clock.now();
        let (storm_id, slot) = self
            .slots
            .iter_mut()
            .find(|(_, s)| matches!(s.phase, Phase::Downloaded(_)))?;
        match std::mem::replace(
            &mut slot.phase,
            Phase::Parsing {
                generation,
                submitted_at,
            },
        ) {
            Phase::Downloaded(bytes) => Some((storm_id.clone(), bytes)),
            other => {
                slot.phase = other;
                None
            }
        }
    }

    /// Restore an unadmitted payload only if this generation still owns it.
    pub fn return_parse_job(&mut self, generation: u64, bytes: Vec<u8>) -> bool {
        if let Some(slot) = self
            .slots
            .values_mut()
            .find(|s| matches!(s.phase, Phase::Parsing { generation: g, .. } if g == generation))
        {
            slot.phase = Phase::Downloaded(bytes);
            true
        } else {
            false
        }
    }

    /// Quietly back off a lost accepted generation.
    pub fn abandon_parsing(&mut self, generation: u64) -> Option<String> {
        let now = self.clock.now();
        let (id, slot) = self.slots.iter_mut().find(
            |(_, s)| matches!(s.phase, Phase::Parsing { generation: g, .. } if g == generation),
        )?;
        record_failure(slot, now, true, false);
        Some(id.clone())
    }

    /// Permanently stop parse-dependent downloads for this session.
    pub fn enter_parse_terminal(&mut self, net: &mut impl NetPort) {
        self.parse_terminal = true;
        for slot in self.slots.values_mut() {
            if matches!(slot.phase, Phase::InFlight { .. }) {
                net.cancel(&slot.net_id);
            }
            slot.phase = Phase::Idle;
        }
    }

    pub fn owns_generation(&self, generation: u64) -> bool {
        self.slots
            .values()
            .any(|s| matches!(s.phase, Phase::Parsing { generation: g, .. } if g == generation))
    }

    /// True while any slot is in the shared parse queue (`Phase::Parsing`).
    /// The submit loop in `main.rs` uses this to cap a-decks to at most one
    /// in-flight parse job, so they can't fill all of `QUEUE_CAPACITY` and
    /// starve the NHC metadata, alerts, and borders jobs that share it.
    pub fn has_parsing(&self) -> bool {
        self.slots
            .values()
            .any(|s| matches!(s.phase, Phase::Parsing { .. }))
    }

    /// Record a parse result. `None` when the generation isn't ours (storm
    /// removed or overlay disabled meanwhile): the caller drops the result.
    pub fn parse_finished(&mut self, generation: u64, result: ParseResult) -> Option<ParseOutcome> {
        let now = self.clock.now();
        let (storm_id, slot) = self.slots.iter_mut().find(
            |(_, s)| matches!(s.phase, Phase::Parsing { generation: g, .. } if g == generation),
        )?;
        let show_toast = if result != ParseResult::Failed {
            slot.older_cycle_returned = result == ParseResult::RejectedOlder;
            slot.failures = 0;
            slot.not_found = false;
            // Jittered, not a flat REFRESH_SECS, so different storms' next
            // refreshes land in different frames instead of in lockstep
            // (review S9). Applied once here, on success, not on every
            // tick — recomputing it each frame would keep the due time
            // drifting forward.
            slot.next_due = now + Duration::from_secs_f64(REFRESH_SECS + jitter_secs(storm_id));
            slot.phase = Phase::Idle;
            slot.toast_shown_in_streak = false;
            false
        } else {
            // A parse failure is a bad gzip/inflate, or a valid-but-empty
            // a-deck (a brand-new invest with no parseable rows yet) — never
            // a transport problem, so it never toasts as a "Network error"
            // (L4). It also isn't a 404, so it stays on the normal backoff
            // schedule rather than the flat not-found cadence.
            record_failure(slot, now, true, false)
        };
        Some(ParseOutcome {
            storm_id: storm_id.clone(),
            show_toast,
        })
    }

    /// Overlay switched off: cancel downloads and forget all slots, so
    /// switching it back on fetches immediately.
    pub fn disable(&mut self, net: &mut impl NetPort) {
        for slot in self.slots.values() {
            if matches!(slot.phase, Phase::InFlight { .. }) {
                net.cancel(&slot.net_id);
            }
        }
        self.slots.clear();
    }

    pub fn is_active(&self) -> bool {
        !self.slots.is_empty()
    }

    pub fn status(&self, storm_id: &str) -> SlotStatus {
        if self.parse_terminal {
            return SlotStatus::Unavailable;
        }
        let Some(slot) = self.slots.get(&storm_id.to_ascii_lowercase()) else {
            return SlotStatus::Idle;
        };
        let now = self.clock.now();
        match slot.phase {
            Phase::InFlight { .. } => SlotStatus::Downloading,
            Phase::Downloaded(_) | Phase::Parsing { .. } => SlotStatus::Parsing,
            Phase::Idle if slot.not_found => SlotStatus::WaitingForGuidance {
                in_secs: slot
                    .next_due
                    .saturating_duration_since(now)
                    .as_secs_f64()
                    .ceil() as u32,
            },
            Phase::Idle if slot.failures > 0 => SlotStatus::Retrying {
                in_secs: slot
                    .next_due
                    .saturating_duration_since(now)
                    .as_secs_f64()
                    .ceil() as u32,
            },
            Phase::Idle if slot.older_cycle_returned => SlotStatus::OlderCycleReturned,
            Phase::Idle => SlotStatus::Idle,
        }
    }
}

/// Apply a worker reply only while its generation still owns a parse slot.
pub fn apply_parse_result(
    fetcher: &mut AdeckFetcher,
    store: &mut GuidanceStore,
    generation: u64,
    mut guidance: StormGuidance,
    fetched_at_unix: i64,
) -> Option<InsertOutcome> {
    if !fetcher.owns_generation(generation) {
        return None;
    }
    guidance.fetched_at_unix = fetched_at_unix;
    let outcome = store.insert(guidance, fetched_at_unix);
    let result = match outcome {
        InsertOutcome::RejectedOlder => ParseResult::RejectedOlder,
        InsertOutcome::Unchanged => ParseResult::Unchanged,
        InsertOutcome::Replaced => ParseResult::Accepted,
    };
    fetcher.parse_finished(generation, result);
    Some(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::collections::{HashMap, HashSet};
    use std::rc::Rc;

    /// Scripted stand-in for Ply net with its real id semantics.
    #[derive(Default)]
    struct FakeNet {
        /// Ids with an entry (pending or finished, not yet cancelled).
        live: HashSet<String>,
        fired: Vec<(String, String)>,
        /// `get` calls Ply would have silently ignored. Must stay empty.
        ignored: Vec<String>,
        responses: HashMap<String, NetPoll>,
        cancelled: Vec<String>,
    }

    impl FakeNet {
        fn evict(&mut self, id: &str) {
            self.live.remove(id);
        }
        fn respond(&mut self, id: &str, poll: NetPoll) {
            self.responses.insert(id.to_owned(), poll);
        }
    }

    impl NetPort for FakeNet {
        fn get(&mut self, id: &str, url: &str) {
            if !self.live.insert(id.to_owned()) {
                self.ignored.push(id.to_owned());
                return;
            }
            self.fired.push((id.to_owned(), url.to_owned()));
        }
        fn poll(&mut self, id: &str) -> NetPoll {
            if !self.live.contains(id) {
                return NetPoll::Missing;
            }
            self.responses.remove(id).unwrap_or(NetPoll::Pending)
        }
        fn cancel(&mut self, id: &str) {
            self.live.remove(id);
            self.cancelled.push(id.to_owned());
        }
    }

    /// Fake monotonic clock (review S6): shares one `Instant` cell with the
    /// test via `Rc`, so the test can advance it directly to make elapsed
    /// time deterministic, instead of sleeping for real. Every scheduler
    /// test uses this: backoff, refresh, and the 404 cadence are all driven
    /// by the clock now, not by a wall-clock `now` argument.
    #[derive(Clone)]
    struct FakeClock(Rc<Cell<Instant>>);

    impl FakeClock {
        fn new() -> Self {
            Self(Rc::new(Cell::new(Instant::now())))
        }
        fn advance(&self, d: Duration) {
            self.0.set(self.0.get() + d);
        }
    }

    impl Clock for FakeClock {
        fn now(&self) -> Instant {
            self.0.get()
        }
    }

    const AL: &str = "nhc-adeck-al092026";
    const EP: &str = "nhc-adeck-ep182026";

    fn ids(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    fn downloaded_pair() -> (FakeClock, AdeckFetcher, FakeNet, Vec<String>) {
        let clock = FakeClock::new();
        let mut fetcher = AdeckFetcher::with_clock(clock.clone());
        let mut net = FakeNet::default();
        let active = ids(&["al092026", "ep182026"]);
        fetcher.tick(&active, &mut net);
        net.respond(AL, NetPoll::Done(Ok(vec![1])));
        net.respond(EP, NetPoll::Done(Ok(vec![2])));
        fetcher.tick(&active, &mut net);
        (clock, fetcher, net, active)
    }

    #[test]
    fn unavailable_gates_idle_but_drains_in_flight_and_restores_payload() {
        let clock = FakeClock::new();
        let mut f = AdeckFetcher::with_clock(clock.clone());
        let mut net = FakeNet::default();
        let active = ids(&["al092026"]);
        for _ in 0..10 {
            f.tick_after_parse_drain_with_availability(
                &active,
                &mut net,
                clock.now(),
                ParseAvailability::Unavailable,
            );
            clock.advance(Duration::from_secs(60));
        }
        assert_eq!(net.fired.len(), 0);
        f.tick_after_parse_drain_with_availability(
            &active,
            &mut net,
            clock.now(),
            ParseAvailability::Accepting,
        );
        assert_eq!(net.fired.len(), 1);
        net.respond(AL, NetPoll::Done(Ok(vec![1, 2, 3])));
        f.tick_after_parse_drain_with_availability(
            &active,
            &mut net,
            clock.now(),
            ParseAvailability::Unavailable,
        );
        let (_, bytes) = f.take_parse_job(7).unwrap();
        assert!(!f.return_parse_job(8, vec![9]));
        assert!(f.return_parse_job(7, bytes));
        assert_eq!(f.take_parse_job(7).unwrap().1, vec![1, 2, 3]);
        assert_eq!(net.fired.len(), 1);
        assert_eq!(f.abandon_parsing(7).as_deref(), Some("al092026"));
        assert_eq!(f.parse_finished(7, ParseResult::Accepted), None);
        clock.advance(Duration::from_secs(60));
        f.tick_after_parse_drain_with_availability(
            &active,
            &mut net,
            clock.now(),
            ParseAvailability::Unavailable,
        );
        assert_eq!(f.slots["al092026"].failures, 1);
        assert!(!f.slots["al092026"].toast_shown_in_streak);
        assert_eq!(net.fired.len(), 1);
    }

    #[test]
    fn terminal_cancels_and_stays_terminal_across_new_storms_and_toggle() {
        let clock = FakeClock::new();
        let mut f = AdeckFetcher::with_clock(clock.clone());
        let mut net = FakeNet::default();
        let active = ids(&["al092026", "ep182026"]);
        f.tick(&active, &mut net);
        net.respond(EP, NetPoll::Done(Ok(vec![4])));
        f.tick_after_parse_drain_with_availability(
            &active,
            &mut net,
            clock.now(),
            ParseAvailability::Unavailable,
        );
        assert_eq!(net.fired.len(), 2);
        f.enter_parse_terminal(&mut net);
        assert!(net.cancelled.contains(&AL.to_owned()));
        assert!(f.slots.values().all(|s| matches!(s.phase, Phase::Idle)));
        assert_eq!(f.status("al092026"), SlotStatus::Unavailable);
        assert_eq!(
            status_message(&SlotStatus::Unavailable),
            "Model guidance unavailable this session"
        );
        assert_eq!(f.take_parse_job(1), None);
        f.disable(&mut net);
        let newer = ids(&["al092026", "ep182026", "cp012026"]);
        for _ in 0..60 {
            clock.advance(Duration::from_secs(60));
            f.tick_after_parse_drain_with_availability(
                &newer,
                &mut net,
                clock.now(),
                ParseAvailability::Accepting,
            );
        }
        assert_eq!(net.fired.len(), 2);
        assert_eq!(f.status("cp012026"), SlotStatus::Unavailable);
        assert_eq!(f.take_parse_job(2), None);
    }

    #[test]
    fn disable_while_unavailable_cancels_and_forgets_owned_work() {
        let (clock, mut f, mut net, active) = downloaded_pair();
        f.take_parse_job(9).unwrap();
        f.tick_after_parse_drain_with_availability(
            &active,
            &mut net,
            clock.now(),
            ParseAvailability::Unavailable,
        );
        f.disable(&mut net);
        assert_eq!(f.parse_finished(9, ParseResult::Accepted), None);
        assert!(!f.is_active());
        assert_eq!(net.fired.len(), 2);
    }

    #[test]
    fn terminal_drops_owned_parse_and_disable_cancels_waiting_download() {
        let clock = FakeClock::new();
        let mut f = AdeckFetcher::with_clock(clock.clone());
        let mut net = FakeNet::default();
        let active = ids(&["al092026", "ep182026"]);
        f.tick(&active, &mut net);
        net.respond(EP, NetPoll::Done(Ok(vec![8])));
        f.tick_after_parse_drain_with_availability(
            &active,
            &mut net,
            clock.now(),
            ParseAvailability::Unavailable,
        );
        f.take_parse_job(11).unwrap();
        f.enter_parse_terminal(&mut net);
        assert_eq!(f.parse_finished(11, ParseResult::Accepted), None);
        assert!(net.cancelled.contains(&AL.to_owned()));
        assert!(f.slots.values().all(|s| matches!(s.phase, Phase::Idle)));

        let mut f = AdeckFetcher::with_clock(clock.clone());
        let mut net = FakeNet::default();
        f.tick(&active, &mut net);
        f.tick_after_parse_drain_with_availability(
            &active,
            &mut net,
            clock.now(),
            ParseAvailability::Unavailable,
        );
        f.disable(&mut net);
        assert_eq!(net.cancelled.len(), 2);
        assert_eq!(net.fired.len(), 2);
        assert!(!f.is_active());
    }

    #[test]
    fn parse_watchdog_does_not_fire_before_timeout() {
        let (clock, mut f, mut net, active) = downloaded_pair();
        f.take_parse_job(1).unwrap();
        clock.advance(Duration::from_millis(59_999));
        f.tick(&active, &mut net);
        assert!(f.has_parsing() && f.owns_generation(1));
        assert_eq!(f.status("al092026"), SlotStatus::Parsing);
    }

    #[test]
    fn parse_watchdog_expires_at_timeout_quietly() {
        let (clock, mut f, mut net, active) = downloaded_pair();
        f.take_parse_job(1).unwrap();
        clock.advance(Duration::from_secs(60));
        assert!(!f.tick(&active, &mut net).show_toast);
        assert!(!f.has_parsing());
        assert_eq!(f.status("al092026"), SlotStatus::Retrying { in_secs: 30 });
        assert_eq!(f.slots["al092026"].failures, 1);
    }

    #[test]
    fn result_at_deadline_wins_over_watchdog() {
        let (clock, mut f, mut net, active) = downloaded_pair();
        f.take_parse_job(1).unwrap();
        clock.advance(Duration::from_secs(60));
        assert!(f.parse_finished(1, ParseResult::Accepted).is_some());
        f.tick(&active, &mut net);
        assert_eq!(f.slots["al092026"].failures, 0);
        assert!(matches!(f.slots["al092026"].phase, Phase::Idle));
        assert!(f.slots["al092026"].next_due > clock.now());
    }

    #[test]
    fn queued_result_survives_deadline_after_parse_drain() {
        let (clock, mut f, mut net, active) = downloaded_pair();
        f.take_parse_job(1).unwrap();
        clock.advance(Duration::from_millis(59_999));
        let cutoff = clock.now();
        clock.advance(Duration::from_millis(2));
        f.tick_after_parse_drain(&active, &mut net, cutoff);
        assert!(f.owns_generation(1));
        let guidance = StormGuidance {
            storm_id: "al092026".into(),
            init: 2026010100,
            has_official: false,
            tracks: vec![],
            intensity: vec![],
            fetched_at_unix: 0,
        };
        let mut store = GuidanceStore::default();
        assert!(apply_parse_result(&mut f, &mut store, 1, guidance, 20).is_some());
        assert!(store.get("al092026").is_some());
    }

    #[test]
    fn expiry_unblocks_second_storm_and_rejects_late_result() {
        let (clock, mut f, mut net, active) = downloaded_pair();
        f.take_parse_job(1).unwrap();
        clock.advance(Duration::from_secs(60));
        f.tick(&active, &mut net);
        assert!(!f.owns_generation(1));
        assert_eq!(f.take_parse_job(2).unwrap().0, "ep182026");
        assert_eq!(f.parse_finished(1, ParseResult::Accepted), None);
        assert_eq!(f.parse_finished(1, ParseResult::Failed), None);
        assert!(f.parse_finished(2, ParseResult::Accepted).is_some());
        clock.advance(Duration::from_secs(30));
        f.tick(&active, &mut net);
        assert_eq!(net.fired.iter().filter(|(id, _)| id == AL).count(), 2);
        net.respond(AL, NetPoll::Done(Ok(vec![3])));
        f.tick(&active, &mut net);
        assert_eq!(f.take_parse_job(3).unwrap().0, "al092026");
        assert!(f.parse_finished(3, ParseResult::Accepted).is_some());
    }

    #[test]
    fn downloaded_slot_is_never_expired() {
        let (clock, mut f, mut net, active) = downloaded_pair();
        clock.advance(Duration::from_secs(61));
        f.tick(&active, &mut net);
        assert_eq!(f.take_parse_job(1).unwrap().0, "al092026");
    }

    #[test]
    fn expired_result_preserves_displayed_guidance() {
        let (clock, mut f, mut net, active) = downloaded_pair();
        let original = StormGuidance {
            storm_id: "al092026".into(),
            init: 2026010100,
            has_official: false,
            tracks: vec![],
            intensity: vec![],
            fetched_at_unix: 10,
        };
        let mut store = GuidanceStore::default();
        store.insert(original.clone(), 10);
        let revision = store.revision();
        f.take_parse_job(1).unwrap();
        clock.advance(Duration::from_secs(60));
        f.tick(&active, &mut net);
        let mut late = original.clone();
        late.init = 2026010200;
        late.has_official = true;
        assert_eq!(apply_parse_result(&mut f, &mut store, 1, late, 20), None);
        assert_eq!(store.get("al092026"), Some(&original));
        assert_eq!(store.revision(), revision);
    }

    #[test]
    fn fires_once_per_active_storm_with_stable_ids() {
        let clock = FakeClock::new();
        let mut f = AdeckFetcher::with_clock(clock.clone());
        let mut net = FakeNet::default();
        f.tick(&ids(&["al092026", "EP182026"]), &mut net);
        assert_eq!(
            net.fired,
            [
                (
                    AL.to_owned(),
                    "https://ftp.nhc.noaa.gov/atcf/aid_public/aal092026.dat.gz".to_owned()
                ),
                (
                    EP.to_owned(),
                    "https://ftp.nhc.noaa.gov/atcf/aid_public/aep182026.dat.gz".to_owned()
                ),
            ]
        );
        clock.advance(Duration::from_secs(1));
        f.tick(&ids(&["al092026", "ep182026"]), &mut net);
        assert_eq!(net.fired.len(), 2, "no re-fire while in flight");
        assert!(net.ignored.is_empty());
        assert_eq!(f.status("al092026"), SlotStatus::Downloading);
    }

    #[test]
    fn ignores_unsupported_storm_ids() {
        let mut f = AdeckFetcher::new();
        let mut net = FakeNet::default();
        f.tick(&ids(&["wp012026", "al852026", ""]), &mut net);
        assert!(net.fired.is_empty());
        assert!(!f.is_active());
    }

    #[test]
    fn success_cancels_handle_then_refreshes_same_id_later() {
        let clock = FakeClock::new();
        let mut f = AdeckFetcher::with_clock(clock.clone());
        let mut net = FakeNet::default();
        let active = ids(&["al092026"]);
        f.tick(&active, &mut net);
        net.respond(AL, NetPoll::Done(Ok(vec![1, 2, 3])));
        clock.advance(Duration::from_secs(1));
        assert!(!f.tick(&active, &mut net).show_toast);
        assert_eq!(net.cancelled, [AL], "finished entry is released");
        assert_eq!(
            f.take_parse_job(7),
            Some(("al092026".to_owned(), vec![1, 2, 3]))
        );
        assert_eq!(f.take_parse_job(8), None);
        assert!(f.owns_generation(7));
        assert_eq!(f.status("al092026"), SlotStatus::Parsing);
        let outcome = f.parse_finished(7, ParseResult::Accepted).unwrap();
        assert_eq!(outcome.storm_id, "al092026");
        assert!(!outcome.show_toast);
        assert!(!f.owns_generation(7));
        // The next refresh is REFRESH_SECS plus this storm's (deterministic)
        // jitter, not a flat REFRESH_SECS (review S9).
        let due_delta = REFRESH_SECS + jitter_secs("al092026");
        clock.advance(Duration::from_secs_f64(due_delta - 1.0));
        f.tick(&active, &mut net);
        assert_eq!(
            net.fired.len(),
            1,
            "not due before the jittered refresh delay"
        );
        clock.advance(Duration::from_secs(2));
        f.tick(&active, &mut net);
        assert_eq!(net.fired.len(), 2);
        assert_eq!(net.fired[1].0, AL, "same stable id, re-fired after cancel");
        assert!(net.ignored.is_empty());
    }

    #[test]
    fn has_parsing_true_only_while_a_slot_is_in_the_parsing_phase() {
        let clock = FakeClock::new();
        let mut f = AdeckFetcher::with_clock(clock.clone());
        let mut net = FakeNet::default();
        let active = ids(&["al092026"]);
        f.tick(&active, &mut net);
        assert!(!f.has_parsing(), "idle/in-flight slot is not parsing");
        net.respond(AL, NetPoll::Done(Ok(vec![1, 2, 3])));
        clock.advance(Duration::from_secs(1));
        f.tick(&active, &mut net);
        assert!(!f.has_parsing(), "downloaded-but-not-taken is not parsing");
        assert_eq!(
            f.take_parse_job(7),
            Some(("al092026".to_owned(), vec![1, 2, 3]))
        );
        assert!(f.has_parsing(), "take_parse_job moved the slot to Parsing");
        f.parse_finished(7, ParseResult::Accepted);
        assert!(!f.has_parsing(), "parse_finished cleared the Parsing slot");
    }

    #[test]
    fn take_parse_job_refuses_a_second_job_while_one_is_already_parsing() {
        // Review N4: this cap used to live only in main.rs's own
        // `!has_parsing()` check around the call site, so reverting that
        // one line to the old `while` left every test green. It's now
        // enforced inside take_parse_job itself, so a caller that takes
        // every downloaded slot in a loop — the exact old bug shape —
        // still can't get a second job in flight.
        let clock = FakeClock::new();
        let mut f = AdeckFetcher::with_clock(clock.clone());
        let mut net = FakeNet::default();
        let active = ids(&["al092026", "ep182026"]);
        f.tick(&active, &mut net);
        net.respond(AL, NetPoll::Done(Ok(vec![1])));
        net.respond(EP, NetPoll::Done(Ok(vec![2])));
        clock.advance(Duration::from_secs(1));
        f.tick(&active, &mut net);
        assert!(
            !f.has_parsing(),
            "both slots are Downloaded, not yet Parsing"
        );

        let first = f.take_parse_job(1);
        assert!(first.is_some(), "first job is taken normally");
        assert!(f.has_parsing());

        // A caller that ignores has_parsing() and just loops must still
        // get nothing for the second storm while the first is in flight.
        assert_eq!(
            f.take_parse_job(2),
            None,
            "a second job must not be handed out while one is parsing"
        );

        // Once the first finishes, the second becomes takeable again.
        f.parse_finished(1, ParseResult::Accepted);
        assert!(!f.has_parsing());
        let second = f.take_parse_job(2);
        assert!(
            second.is_some(),
            "the untaken slot wasn't stuck or lost, just deferred"
        );
    }

    #[test]
    fn network_error_cancels_then_retries_with_backoff() {
        let clock = FakeClock::new();
        let mut f = AdeckFetcher::with_clock(clock.clone());
        let mut net = FakeNet::default();
        let active = ids(&["al092026"]);
        f.tick(&active, &mut net);
        net.respond(AL, NetPoll::Done(Err("http status: 503".into())));
        clock.advance(Duration::from_secs(1));
        assert!(f.tick(&active, &mut net).show_toast, "first failure toasts");
        assert_eq!(net.cancelled, [AL], "failed entry is released, not re-read");
        assert_eq!(f.status("al092026"), SlotStatus::Retrying { in_secs: 30 });
        clock.advance(Duration::from_secs(29));
        f.tick(&active, &mut net);
        assert_eq!(net.fired.len(), 1);
        clock.advance(Duration::from_secs(2));
        f.tick(&active, &mut net);
        assert_eq!(net.fired.len(), 2, "retry fires after backoff");
        assert!(
            net.ignored.is_empty(),
            "retry was not swallowed by a stale entry"
        );
        net.respond(AL, NetPoll::Done(Err("http status: 503".into())));
        clock.advance(Duration::from_secs(1));
        assert!(
            !f.tick(&active, &mut net).show_toast,
            "one toast per streak"
        );
        assert_eq!(f.status("al092026"), SlotStatus::Retrying { in_secs: 60 });
    }

    #[test]
    fn not_found_retries_quietly_on_its_own_flat_cadence() {
        let clock = FakeClock::new();
        let mut f = AdeckFetcher::with_clock(clock.clone());
        let mut net = FakeNet::default();
        let active = ids(&["al942026"]);
        f.tick(&active, &mut net);
        net.respond(
            "nhc-adeck-al942026",
            NetPoll::Done(Err("http status: 404".into())),
        );
        clock.advance(Duration::from_secs(1));
        assert!(!f.tick(&active, &mut net).show_toast);
        assert_eq!(
            f.status("al942026"),
            SlotStatus::WaitingForGuidance {
                in_secs: NOT_FOUND_RETRY_SECS as u32,
            }
        );
        // The flat cadence does not grow with repeated 404s.
        clock.advance(Duration::from_secs_f64(NOT_FOUND_RETRY_SECS));
        f.tick(&active, &mut net);
        assert_eq!(net.fired.len(), 2);
        net.respond(
            "nhc-adeck-al942026",
            NetPoll::Done(Err("http status: 404".into())),
        );
        clock.advance(Duration::from_secs(1));
        f.tick(&active, &mut net);
        assert_eq!(
            f.status("al942026"),
            SlotStatus::WaitingForGuidance {
                in_secs: NOT_FOUND_RETRY_SECS as u32,
            }
        );
    }

    #[test]
    fn a_long_404_streak_does_not_inflate_backoff_for_the_next_real_failure() {
        // Review N11: record_failure used to bump `slot.failures` on every
        // failure including 404s, even though 404s already get their own
        // flat cadence instead of backoff. After hours of 404s, the first
        // genuine transport error would then jump straight to
        // BACKOFF_CAP_SECS as if it were the Nth consecutive real failure.
        let clock = FakeClock::new();
        let mut f = AdeckFetcher::with_clock(clock.clone());
        let mut net = FakeNet::default();
        let active = ids(&["al942026"]);
        f.tick(&active, &mut net); // fires the first request
        for _ in 0..5 {
            net.respond(
                "nhc-adeck-al942026",
                NetPoll::Done(Err("http status: 404".into())),
            );
            clock.advance(Duration::from_secs(1));
            f.tick(&active, &mut net); // processes the 404
            clock.advance(Duration::from_secs_f64(NOT_FOUND_RETRY_SECS));
            f.tick(&active, &mut net); // due again, refires
        }
        // Now a genuine transport error, the first real failure this slot
        // has ever had.
        net.respond(
            "nhc-adeck-al942026",
            NetPoll::Done(Err("http status: 500".into())),
        );
        clock.advance(Duration::from_secs(1));
        f.tick(&active, &mut net); // processes the 500
        let SlotStatus::Retrying { in_secs } = f.status("al942026") else {
            panic!("expected Retrying after the first real failure");
        };
        assert_eq!(
            in_secs, BACKOFF_BASE_SECS as u32,
            "the 404 streak must not have counted toward backoff"
        );
    }

    #[test]
    fn a_404_after_real_failures_resets_backoff_and_toast_latch() {
        let clock = FakeClock::new();
        let mut f = AdeckFetcher::with_clock(clock.clone());
        let mut net = FakeNet::default();
        let active = ids(&["al092026"]);
        for (i, delay) in [30, 60, 120].into_iter().enumerate() {
            f.tick(&active, &mut net);
            net.respond(AL, NetPoll::Done(Err("http status: 500".into())));
            assert_eq!(f.tick(&active, &mut net).show_toast, i == 0);
            assert_eq!(f.slots["al092026"].failures, (i + 1) as u32);
            clock.advance(Duration::from_secs(delay));
        }
        f.tick(&active, &mut net);
        net.respond(AL, NetPoll::Done(Err("http status: 404".into())));
        assert!(!f.tick(&active, &mut net).show_toast);
        assert_eq!(f.slots["al092026"].failures, 0);
        assert!(!f.slots["al092026"].toast_shown_in_streak);
        assert_eq!(
            f.status("al092026"),
            SlotStatus::WaitingForGuidance {
                in_secs: NOT_FOUND_RETRY_SECS as u32,
            }
        );
        clock.advance(Duration::from_secs_f64(NOT_FOUND_RETRY_SECS));
        f.tick(&active, &mut net);
        net.respond(AL, NetPoll::Done(Err("http status: 500".into())));
        assert!(f.tick(&active, &mut net).show_toast);
        assert_eq!(
            f.status("al092026"),
            SlotStatus::Retrying {
                in_secs: BACKOFF_BASE_SECS as u32,
            }
        );
    }

    #[test]
    fn a_404_keeps_older_cycle_flag_until_accepted() {
        let clock = FakeClock::new();
        let mut f = AdeckFetcher::with_clock(clock.clone());
        let mut net = FakeNet::default();
        let active = ids(&["al092026"]);
        f.tick(&active, &mut net);
        net.respond(AL, NetPoll::Done(Ok(vec![0])));
        f.tick(&active, &mut net);
        f.take_parse_job(1).unwrap();
        f.parse_finished(1, ParseResult::RejectedOlder);
        assert_eq!(f.status("al092026"), SlotStatus::OlderCycleReturned);

        let refresh = Duration::from_secs_f64(REFRESH_SECS + jitter_secs("al092026"));
        clock.advance(refresh);
        f.tick(&active, &mut net);
        net.respond(AL, NetPoll::Done(Err("http status: 404".into())));
        assert!(!f.tick(&active, &mut net).show_toast);
        assert!(f.slots["al092026"].older_cycle_returned);
        assert_eq!(
            f.status("al092026"),
            SlotStatus::WaitingForGuidance {
                in_secs: NOT_FOUND_RETRY_SECS as u32,
            }
        );

        clock.advance(Duration::from_secs_f64(NOT_FOUND_RETRY_SECS));
        f.tick(&active, &mut net);
        net.respond(AL, NetPoll::Done(Ok(vec![0])));
        f.tick(&active, &mut net);
        f.take_parse_job(2).unwrap();
        f.parse_finished(2, ParseResult::RejectedOlder);
        assert_eq!(f.status("al092026"), SlotStatus::OlderCycleReturned);
        clock.advance(refresh);
        f.tick(&active, &mut net);
        net.respond(AL, NetPoll::Done(Ok(vec![0])));
        f.tick(&active, &mut net);
        f.take_parse_job(3).unwrap();
        f.parse_finished(3, ParseResult::Accepted);
        assert_eq!(f.status("al092026"), SlotStatus::Idle);
    }

    #[test]
    fn deadline_cancels_hung_request_and_retries() {
        let clock = FakeClock::new();
        let mut f = AdeckFetcher::with_clock(clock.clone());
        let mut net = FakeNet::default();
        let active = ids(&["al092026"]);
        f.tick(&active, &mut net);
        clock.advance(Duration::from_millis(59_900));
        f.tick(&active, &mut net);
        assert!(net.cancelled.is_empty());
        clock.advance(Duration::from_millis(100));
        assert!(f.tick(&active, &mut net).show_toast);
        assert_eq!(net.cancelled, [AL]);
        clock.advance(Duration::from_secs(30));
        f.tick(&active, &mut net);
        assert_eq!(net.fired.len(), 2);
        assert!(net.ignored.is_empty());
    }

    #[test]
    fn deadline_requires_real_elapsed_time_not_just_more_ticks() {
        let clock = FakeClock::new();
        let mut f = AdeckFetcher::with_clock(clock.clone());
        let mut net = FakeNet::default();
        let active = ids(&["al092026"]);
        f.tick(&active, &mut net);
        // Many ticks (e.g. many UI frames) with no clock advance must not
        // trip the deadline on their own — only real elapsed monotonic time
        // can (review S6: the scheduler has no wall-clock input left to
        // fool).
        for _ in 0..1000 {
            f.tick(&active, &mut net);
        }
        assert!(net.cancelled.is_empty());
        assert_eq!(f.status("al092026"), SlotStatus::Downloading);
        clock.advance(Duration::from_secs_f64(ATTEMPT_TIMEOUT_SECS));
        assert!(f.tick(&active, &mut net).show_toast);
    }

    #[test]
    fn response_arriving_same_tick_as_the_deadline_is_processed_not_cancelled() {
        let clock = FakeClock::new();
        let mut f = AdeckFetcher::with_clock(clock.clone());
        let mut net = FakeNet::default();
        let active = ids(&["al092026"]);
        f.tick(&active, &mut net);
        // The deadline has technically elapsed by this tick...
        clock.advance(Duration::from_secs_f64(ATTEMPT_TIMEOUT_SECS));
        // ...but a real response is sitting ready in the same tick.
        net.respond(AL, NetPoll::Done(Ok(vec![7])));
        assert!(
            !f.tick(&active, &mut net).show_toast,
            "a response that arrived must win over a deadline that also elapsed this tick"
        );
        assert_eq!(
            net.cancelled,
            [AL],
            "success still frees the id for the next refresh"
        );
        assert_eq!(
            f.take_parse_job(1),
            Some(("al092026".to_owned(), vec![7])),
            "the response was handed to the parser, not discarded as a timeout"
        );
    }

    #[test]
    fn evicted_handle_counts_as_failure() {
        let mut f = AdeckFetcher::new();
        let mut net = FakeNet::default();
        let active = ids(&["al092026"]);
        f.tick(&active, &mut net);
        net.evict(AL);
        f.tick(&active, &mut net);
        assert!(matches!(f.status("al092026"), SlotStatus::Retrying { .. }));
    }

    #[test]
    fn older_cycle_status_clears_on_success_and_transport_failure_wins() {
        let clock = FakeClock::new();
        let mut f = AdeckFetcher::with_clock(clock.clone());
        let mut net = FakeNet::default();
        let active = ids(&["al092026"]);
        f.tick(&active, &mut net);
        net.respond(AL, NetPoll::Done(Ok(vec![0])));
        f.tick(&active, &mut net);
        f.take_parse_job(1).unwrap();
        assert!(
            !f.parse_finished(1, ParseResult::RejectedOlder)
                .unwrap()
                .show_toast
        );
        assert_eq!(f.status("al092026"), SlotStatus::OlderCycleReturned);
        assert_eq!(
            status_message(&f.status("al092026")),
            "Older cycle returned; showing last accepted cycle"
        );
        let due = REFRESH_SECS + jitter_secs("al092026");
        assert_eq!(
            f.slots["al092026"].next_due,
            clock.now() + Duration::from_secs_f64(due)
        );
        clock.advance(Duration::from_secs_f64(due + 1.0));
        f.tick(&active, &mut net);
        net.respond(AL, NetPoll::Done(Ok(vec![0])));
        f.tick(&active, &mut net);
        f.take_parse_job(2).unwrap();
        assert!(
            !f.parse_finished(2, ParseResult::Unchanged)
                .unwrap()
                .show_toast
        );
        assert_eq!(f.status("al092026"), SlotStatus::Idle);
        assert_ne!(
            status_message(&f.status("al092026")),
            status_message(&SlotStatus::OlderCycleReturned)
        );
        clock.advance(Duration::from_secs_f64(due + 1.0));
        f.tick(&active, &mut net);
        net.respond(AL, NetPoll::Done(Ok(vec![0])));
        f.tick(&active, &mut net);
        f.take_parse_job(3).unwrap();
        f.parse_finished(3, ParseResult::RejectedOlder);
        clock.advance(Duration::from_secs_f64(due + 1.0));
        f.tick(&active, &mut net);
        net.respond(AL, NetPoll::Done(Err("http status: 500".into())));
        assert!(f.tick(&active, &mut net).show_toast);
        assert!(matches!(f.status("al092026"), SlotStatus::Retrying { .. }));
        assert!(!f.tick(&active, &mut net).show_toast);
    }

    #[test]
    fn parse_failure_is_quiet_and_does_not_spend_the_toast_streak() {
        let clock = FakeClock::new();
        let mut f = AdeckFetcher::with_clock(clock.clone());
        let mut net = FakeNet::default();
        let active = ids(&["al092026"]);
        f.tick(&active, &mut net);
        net.respond(AL, NetPoll::Done(Ok(vec![0])));
        clock.advance(Duration::from_secs(1));
        f.tick(&active, &mut net);
        f.take_parse_job(1).unwrap();
        // A parse failure (bad gzip, or a valid-but-empty a-deck for a
        // brand-new invest) is not a transport problem and must stay quiet,
        // the same as a 404 (L4) — not toast as "Network error".
        assert!(!f.parse_finished(1, ParseResult::Failed).unwrap().show_toast);
        assert!(matches!(f.status("al092026"), SlotStatus::Retrying { .. }));

        // The quiet parse failure must not have armed this storm's toast
        // streak: a later genuine network failure of the SAME storm still
        // toasts.
        clock.advance(Duration::from_secs(31));
        f.tick(&active, &mut net);
        net.respond(AL, NetPoll::Done(Err("http status: 500".into())));
        clock.advance(Duration::from_secs(1));
        assert!(
            f.tick(&active, &mut net).show_toast,
            "a quiet parse failure must not suppress a later real failure's toast"
        );

        // A success afterward resets the streak, so this storm's NEXT
        // failure toasts again too — this must hold for the per-slot streak
        // just as it held for the old fetcher-wide one (fix-round-1
        // follow-up: this was claimed in a comment but never actually
        // checked in the first version of this test).
        clock.advance(Duration::from_secs(60));
        f.tick(&active, &mut net);
        net.respond(AL, NetPoll::Done(Ok(vec![0])));
        clock.advance(Duration::from_secs(1));
        f.tick(&active, &mut net);
        f.take_parse_job(2).unwrap();
        assert!(
            !f.parse_finished(2, ParseResult::Accepted)
                .unwrap()
                .show_toast
        );

        // Jittered, not a flat REFRESH_SECS (review S9): advance past this
        // storm's actual due delta regardless of jitter's sign.
        let due_delta = REFRESH_SECS + jitter_secs("al092026");
        clock.advance(Duration::from_secs_f64(due_delta + 1.0));
        f.tick(&active, &mut net);
        net.respond(AL, NetPoll::Done(Err("http status: 500".into())));
        clock.advance(Duration::from_secs(1));
        assert!(
            f.tick(&active, &mut net).show_toast,
            "a success resets the streak, so the storm's next failure toasts again"
        );
    }

    #[test]
    fn one_storms_success_does_not_reset_another_storms_toast_streak() {
        let clock = FakeClock::new();
        let mut f = AdeckFetcher::with_clock(clock.clone());
        let mut net = FakeNet::default();
        let both = ids(&["al092026", "ep182026"]);
        f.tick(&both, &mut net);
        net.respond(AL, NetPoll::Done(Err("http status: 500".into())));
        clock.advance(Duration::from_secs(1));
        assert!(
            f.tick(&both, &mut net).show_toast,
            "A's first failure toasts"
        );

        // B succeeds. Under the old fetcher-wide flag, any success would
        // clear it and let A's next failure toast again even though
        // nothing about A actually changed (review S7).
        net.respond(EP, NetPoll::Done(Ok(vec![1])));
        clock.advance(Duration::from_secs(1));
        f.tick(&both, &mut net);
        let (storm, _) = f.take_parse_job(1).unwrap();
        assert_eq!(storm, "ep182026");
        assert!(
            !f.parse_finished(1, ParseResult::Accepted)
                .unwrap()
                .show_toast
        );

        // A retries (same ongoing failure streak) and fails again.
        clock.advance(Duration::from_secs(30));
        f.tick(&both, &mut net);
        net.respond(AL, NetPoll::Done(Err("http status: 500".into())));
        clock.advance(Duration::from_secs(1));
        assert!(
            !f.tick(&both, &mut net).show_toast,
            "A's own streak is still active; B's unrelated success must not re-arm it"
        );
    }

    #[test]
    fn another_storms_first_failure_still_toasts_during_an_unrelated_ongoing_failure() {
        let clock = FakeClock::new();
        let mut f = AdeckFetcher::with_clock(clock.clone());
        let mut net = FakeNet::default();
        let both = ids(&["al092026", "ep182026"]);
        f.tick(&both, &mut net);
        net.respond(AL, NetPoll::Done(Err("http status: 500".into())));
        clock.advance(Duration::from_secs(1));
        assert!(
            f.tick(&both, &mut net).show_toast,
            "A's first failure toasts"
        );

        // B's first failure, while A's streak is still ongoing. Under the
        // old fetcher-wide flag this stayed silent because A had already
        // "used up" the one shared toast (review S7): each storm's streak
        // must be independent.
        net.respond(EP, NetPoll::Done(Err("http status: 500".into())));
        clock.advance(Duration::from_secs(1));
        assert!(
            f.tick(&both, &mut net).show_toast,
            "B's own first failure must toast even while A is still failing"
        );
    }

    #[test]
    fn backoff_caps_lower_than_a_healthy_refresh() {
        const _: () = assert!(
            BACKOFF_CAP_SECS < REFRESH_SECS,
            "a failing storm must not wait as long between checks as a healthy one"
        );
        let clock = FakeClock::new();
        let mut f = AdeckFetcher::with_clock(clock.clone());
        let mut net = FakeNet::default();
        let active = ids(&["al092026"]);
        f.tick(&active, &mut net);
        // Fail enough times in a row to climb past where the old 900s cap
        // would have allowed, and confirm it's capped at BACKOFF_CAP_SECS.
        let mut last_retry_in_secs = 0;
        for _ in 0..6 {
            net.respond(AL, NetPoll::Done(Err("http status: 500".into())));
            clock.advance(Duration::from_millis(100));
            f.tick(&active, &mut net);
            let SlotStatus::Retrying { in_secs } = f.status("al092026") else {
                panic!("expected Retrying after a failure");
            };
            last_retry_in_secs = in_secs;
            clock.advance(Duration::from_secs(u64::from(in_secs)) + Duration::from_millis(100));
            f.tick(&active, &mut net);
        }
        assert_eq!(last_retry_in_secs, BACKOFF_CAP_SECS as u32);
    }

    #[test]
    fn removed_storm_cancels_download_and_disowns_parse() {
        let mut f = AdeckFetcher::new();
        let mut net = FakeNet::default();
        let both = ids(&["al092026", "ep182026"]);
        f.tick(&both, &mut net);
        net.respond(EP, NetPoll::Done(Ok(vec![9])));
        f.tick(&both, &mut net);
        let (storm, _) = f.take_parse_job(5).unwrap();
        assert_eq!(storm, "ep182026");
        f.tick(&[], &mut net);
        assert!(net.cancelled.contains(&AL.to_owned()));
        assert!(!f.owns_generation(5), "late parse result must be dropped");
        assert_eq!(f.parse_finished(5, ParseResult::Accepted), None);
        assert_eq!(f.status("al092026"), SlotStatus::Idle);
    }

    #[test]
    fn hung_storm_does_not_block_other_storms() {
        let mut f = AdeckFetcher::new();
        let mut net = FakeNet::default();
        let both = ids(&["al092026", "ep182026"]);
        f.tick(&both, &mut net);
        net.respond(EP, NetPoll::Done(Ok(vec![4])));
        f.tick(&both, &mut net);
        assert_eq!(f.take_parse_job(1), Some(("ep182026".to_owned(), vec![4])));
        assert_eq!(f.status("al092026"), SlotStatus::Downloading);
    }

    #[test]
    fn disable_cancels_and_enable_refires() {
        let mut f = AdeckFetcher::new();
        let mut net = FakeNet::default();
        let active = ids(&["al092026"]);
        f.tick(&active, &mut net);
        f.disable(&mut net);
        assert_eq!(net.cancelled, [AL]);
        assert!(!f.is_active());
        f.tick(&active, &mut net);
        assert_eq!(net.fired.len(), 2);
        assert!(net.ignored.is_empty());
    }

    #[test]
    fn backoff_doubles_then_caps_at_300s() {
        let table: Vec<f64> = (0..=7).map(backoff_secs).collect();
        assert_eq!(table, [0.0, 30.0, 60.0, 120.0, 240.0, 300.0, 300.0, 300.0]);
        assert_eq!(backoff_secs(u32::MAX), BACKOFF_CAP_SECS);
    }

    #[test]
    fn jitter_secs_is_deterministic_for_the_same_storm_id() {
        assert_eq!(jitter_secs("al092026"), jitter_secs("al092026"));
        assert_eq!(jitter_secs("ep182026"), jitter_secs("ep182026"));
    }

    #[test]
    fn jitter_secs_differs_across_storm_ids() {
        // Not a proof of universal uniqueness, just confirming distinct
        // storms land on distinct offsets in practice, which is the whole
        // point: staggering different storms' refreshes apart (review S9).
        let values: Vec<f64> = ["al092026", "ep182026", "cp012026", "al942026", "al012030"]
            .iter()
            .map(|id| jitter_secs(id))
            .collect();
        let mut distinct = values.clone();
        distinct.dedup_by(|a, b| a == b);
        assert_eq!(
            distinct.len(),
            values.len(),
            "expected distinct jitter offsets for distinct storm ids: {values:?}"
        );
    }

    #[test]
    fn jitter_secs_stays_within_ten_percent_of_refresh_secs() {
        let bound = REFRESH_SECS * JITTER_FRACTION;
        for id in [
            "al092026", "ep182026", "cp012026", "al942026", "al012030", "zz999999", "", "a",
        ] {
            let j = jitter_secs(id);
            assert!(
                (-bound..bound).contains(&j),
                "{id:?}: jitter {j} is outside +/-{bound}"
            );
        }
    }

    #[test]
    fn status_messages() {
        assert_eq!(
            status_message(&SlotStatus::Downloading),
            "Downloading model guidance\u{2026}"
        );
        assert_eq!(
            status_message(&SlotStatus::Retrying { in_secs: 30 }),
            "Model guidance unavailable, retrying in 30 s"
        );
        assert_eq!(status_message(&SlotStatus::Idle), "No model guidance yet");
        assert_eq!(
            status_message(&SlotStatus::WaitingForGuidance { in_secs: 600 }),
            "Waiting for model guidance, checking again in 600 s"
        );
    }

    #[test]
    fn is_not_found_matches_ureqs_exact_status_format_only() {
        assert!(is_not_found("http status: 404"));
        assert!(!is_not_found("http status: +404"), "a plus-prefixed status");
        assert!(!is_not_found("http status: 0404"), "a zero-padded status");
        assert!(!is_not_found("http status: 403"), "a different status");
        assert!(!is_not_found("http status: 500"), "a server error");
        assert!(
            !is_not_found("fetching https://example.com/404/a.dat.gz: connection refused"),
            "a bare substring match elsewhere in the error text must not count"
        );
        assert!(
            !is_not_found("timed out after 60 s"),
            "the scheduler's own synthetic timeout message"
        );
        assert!(
            !is_not_found("request handle evicted"),
            "the scheduler's own synthetic eviction message"
        );
    }
}
