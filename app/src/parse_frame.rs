//! Per-frame orchestration of the shared parse worker and its four consumers
//! (borders, alerts, NHC metadata, a-deck). Plain functions on concrete types
//! so the real drain/admission/recovery path can be tested with `FakeNet`.
//!
//! Ordering rule: *admission closed* only parks payloads; only the drain
//! reaching `Disconnected` triggers cleanup, after every buffered result has
//! been applied.

use crate::adeck_fetch::AdeckFetcher;
use crate::alerts;
use crate::background_work::{
    BackgroundWorkers, ParseAvailability, ParsePayload, ParsePoll, ParseRequest, ParseResult,
    ParseSubmitError, ParseSupervisor, ParseWorkerHealth, ParsedData, RecoveryAction,
};
use crate::borders;
use crate::net_port::NetPort;
use crate::nhc::{NhcFetchState, NhcMetadataBodies, NhcPhase2Input, NhcPoll};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Delay before alerts/NHC retry after a lost generation (matches the
/// supervisor restart cooldown).
pub const LOST_RETRY: Duration = Duration::from_secs(30);

pub type BorderBodies = (String, String, String);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FrameEffect {
    /// A diagnostic line for stderr.
    Log(String),
    /// Show one `Network` toast.
    Toast,
}

pub struct Drained {
    pub results: Vec<ParseResult>,
    pub disconnected: bool,
}

pub struct ParseFrame {
    pub supervisor: ParseSupervisor,
    next_generation: u64,
    pub borders_owner: Option<u64>,
    pub alerts_owner: Option<u64>,
    pub nhc_owner: Option<u64>,
    /// Generation of the in-flight phase-two job, if any.
    pub nhc_phase2_owner: Option<u64>,
    pub pending_borders: Option<BorderBodies>,
    pub pending_alerts: Option<String>,
    pub pending_nhc: Option<NhcMetadataBodies>,
    /// Phase-two input waiting for admission; the flag says it was already
    /// readmitted once after a worker closure.
    pending_nhc_phase2: Option<(Arc<NhcPhase2Input>, bool)>,
    /// The input behind the in-flight job, kept so one closure can readmit
    /// it without a refetch.
    nhc_phase2_inflight: Option<(Arc<NhcPhase2Input>, bool)>,
    /// A second closure with the same input: finish the cycle unparsed.
    nhc_phase2_give_up: bool,
    pub borders_lost_refetch: bool,
    pub alerts_retry_at: f64,
    pub nhc_retry_at: f64,
    /// Earliest monotonic time for the next fetch after an ordinary
    /// (non-lost-generation) Borders/Alerts fetch error.
    pub borders_error_retry_at: Option<f64>,
    pub alerts_error_retry_at: Option<f64>,
    full_logged: [bool; 5],
}

enum Admit {
    Ok(u64),
    Rejected { payload: ParsePayload, full: bool },
}

impl Default for ParseFrame {
    fn default() -> Self {
        Self::new()
    }
}

impl ParseFrame {
    pub fn new() -> Self {
        Self {
            supervisor: ParseSupervisor::default(),
            next_generation: 1,
            borders_owner: None,
            alerts_owner: None,
            nhc_owner: None,
            nhc_phase2_owner: None,
            pending_borders: None,
            pending_alerts: None,
            pending_nhc: None,
            pending_nhc_phase2: None,
            nhc_phase2_inflight: None,
            nhc_phase2_give_up: false,
            borders_lost_refetch: false,
            alerts_retry_at: 0.0,
            nhc_retry_at: 0.0,
            borders_error_retry_at: None,
            alerts_error_retry_at: None,
            full_logged: [false; 5],
        }
    }

    pub fn next_generation(&self) -> u64 {
        self.next_generation
    }

    pub fn availability(&self, bg: &BackgroundWorkers) -> ParseAvailability {
        self.supervisor.availability(bg)
    }

    /// Live check, made immediately before each new HTTP start: the worker
    /// can close after the frame's `avail` snapshot was taken.
    fn accepting_now(&self, bg: &BackgroundWorkers) -> bool {
        self.supervisor.availability(bg) == ParseAvailability::Accepting
    }

    /// Step 2: drain every buffered result. Runs to `Empty`/`Disconnected`.
    pub fn drain(&mut self, bg: &mut BackgroundWorkers) -> Drained {
        let mut results = Vec::new();
        loop {
            match bg.poll_parse_status() {
                ParsePoll::Ready(r) => results.push(r),
                ParsePoll::Empty => {
                    return Drained {
                        results,
                        disconnected: false,
                    };
                }
                ParsePoll::Disconnected => {
                    return Drained {
                        results,
                        disconnected: true,
                    };
                }
            }
        }
    }

    pub fn claim_borders(&mut self, generation: u64) -> bool {
        take_if(&mut self.borders_owner, generation)
    }
    pub fn claim_alerts(&mut self, generation: u64) -> bool {
        take_if(&mut self.alerts_owner, generation)
    }
    pub fn claim_nhc(&mut self, generation: u64) -> bool {
        take_if(&mut self.nhc_owner, generation)
    }

    /// Apply NHC results (metadata and phase two) and their current errors.
    /// Shared by `main.rs` and the tests. Every other result comes back
    /// unchanged. A phase-two result is validated against the fetch cycle
    /// *before* it consumes the owner or the in-flight input, so a stale
    /// result cannot take them from the genuine current one.
    #[allow(clippy::result_large_err)] // hands the unclaimed result back whole
    pub fn apply_nhc(
        &mut self,
        nhc: &mut NhcFetchState,
        net: &mut impl NetPort,
        r: ParseResult,
    ) -> Result<Vec<FrameEffect>, ParseResult> {
        let g = r.generation;
        let age_ms = r.submitted_at.elapsed().as_millis();
        match &r.result {
            Ok(ParsedData::NhcMetadata(_)) => {
                if !self.claim_nhc(g) {
                    return Err(r);
                }
                let Ok(ParsedData::NhcMetadata(metadata)) = r.result else {
                    unreachable!("matched above");
                };
                let log = format!(
                    "startup phase=nhc_metadata_parse generation={g} storms={} elapsed_ms={}",
                    metadata.metas.len(),
                    r.elapsed.as_millis()
                );
                nhc.accept_metadata_with(
                    net,
                    metadata.metas,
                    [
                        metadata.gis_cone,
                        metadata.gis_track,
                        metadata.gis_points,
                        metadata.gis_ww,
                    ],
                );
                Ok(vec![FrameEffect::Log(log)])
            }
            Ok(ParsedData::NhcPhase2(out)) => {
                let current = self.nhc_phase2_owner == Some(g)
                    && out.cycle == nhc.cycle()
                    && nhc.is_awaiting_phase2();
                if !current {
                    let phase = if self.nhc_phase2_owner == Some(g) {
                        "nhc_phase2_drop"
                    } else {
                        "parse_drop"
                    };
                    return Ok(vec![FrameEffect::Log(format!(
                        "startup phase={phase} generation={g} stale=true result_age_ms={age_ms}"
                    ))]);
                }
                self.nhc_phase2_owner = None;
                self.nhc_phase2_inflight = None;
                let Ok(ParsedData::NhcPhase2(out)) = r.result else {
                    unreachable!("matched above");
                };
                let accepted = nhc.accept_phase2(*out);
                Ok(vec![FrameEffect::Log(if accepted {
                    format!(
                        "startup phase=nhc_phase2_parse generation={g} elapsed_ms={}",
                        r.elapsed.as_millis()
                    )
                } else {
                    format!("startup phase=nhc_phase2_drop generation={g} stale=true")
                })])
            }
            Err(error) => {
                if self.nhc_phase2_owner == Some(g) {
                    let cycle = self.nhc_phase2_inflight.as_ref().map(|(i, _)| i.cycle);
                    if cycle != Some(nhc.cycle()) || !nhc.is_awaiting_phase2() {
                        return Ok(vec![FrameEffect::Log(format!(
                            "startup phase=nhc_phase2_drop generation={g} stale=true error={error}"
                        ))]);
                    }
                    self.nhc_phase2_owner = None;
                    self.nhc_phase2_inflight = None;
                    nhc.reject_phase2(nhc.cycle(), error);
                    return Ok(vec![
                        FrameEffect::Log(format!(
                            "Warning: background parse failed generation={g}: {error}"
                        )),
                        FrameEffect::Toast,
                    ]);
                }
                if self.claim_nhc(g) {
                    nhc.reject_metadata(error.clone());
                    return Ok(vec![
                        FrameEffect::Log(format!(
                            "Warning: background parse failed generation={g}: {error}"
                        )),
                        FrameEffect::Toast,
                    ]);
                }
                Err(r)
            }
            Ok(_) => Err(r),
        }
    }

    /// Submit a payload. `next_generation` only advances on success.
    fn admit(&mut self, bg: &BackgroundWorkers, payload: ParsePayload, now: Instant) -> Admit {
        let generation = self.next_generation;
        match bg.try_submit_parse(ParseRequest {
            generation,
            payload,
            submitted_at: now,
        }) {
            Ok(()) => {
                self.next_generation += 1;
                Admit::Ok(generation)
            }
            Err(ParseSubmitError::Full(r)) => Admit::Rejected {
                payload: r.payload,
                full: true,
            },
            Err(ParseSubmitError::Closed(r)) => Admit::Rejected {
                payload: r.payload,
                full: false,
            },
        }
    }

    fn note_full(&mut self, slot: usize, name: &str, effects: &mut Vec<FrameEffect>) {
        if !self.full_logged[slot] {
            self.full_logged[slot] = true;
            effects.push(FrameEffect::Log(format!(
                "Warning: startup phase={name}_parse_queue_full retry=true"
            )));
        }
    }

    /// Steps 2b-3: closure recovery (after results were applied) and restart.
    #[allow(clippy::too_many_arguments)]
    pub fn supervise(
        &mut self,
        disconnected: bool,
        bg: &mut BackgroundWorkers,
        adeck: &mut AdeckFetcher,
        net: &mut impl NetPort,
        nhc_state: &mut NhcFetchState,
        borders_fired: &mut bool,
        alerts_fired: &mut bool,
        nhc_fired: &mut bool,
        now: Instant,
        mono: f64,
    ) -> Vec<FrameEffect> {
        let mut fx = Vec::new();
        if disconnected && self.supervisor.on_disconnected(now).is_some() {
            let mut lost = Vec::new();
            if self.borders_owner.take().is_some() {
                self.borders_lost_refetch = true;
                lost.push("borders");
            }
            if self.alerts_owner.take().is_some() {
                self.alerts_retry_at = mono + LOST_RETRY.as_secs_f64();
                lost.push("alerts");
            }
            if self.nhc_owner.take().is_some() {
                self.pending_nhc = None;
                nhc_state.abandon_cycle_quietly_with(net);
                *nhc_fired = false;
                self.nhc_retry_at = mono + LOST_RETRY.as_secs_f64();
                lost.push("nhc");
            }
            if self.nhc_phase2_owner.take().is_some() {
                // The job died with the worker. Keep the same input once for
                // a readmit after the restart (no refetch); a second closure
                // with it finishes the cycle unparsed.
                match self.nhc_phase2_inflight.take() {
                    Some((input, false)) => {
                        self.pending_nhc_phase2 = Some((input, true));
                        lost.push("nhc_phase2");
                    }
                    Some((_, true)) | None => {
                        self.nhc_phase2_give_up = true;
                        lost.push("nhc_phase2_unparsed");
                    }
                }
            }
            if let Some(g) = adeck.parsing_generation()
                && adeck.abandon_parsing(g).is_some()
            {
                lost.push("adeck");
            }
            fx.push(FrameEffect::Log(format!(
                "Warning: startup phase=parse_worker_closed outstanding={}",
                lost.join(",")
            )));
        }
        match self.supervisor.try_restart(bg, now) {
            RecoveryAction::Restarted => {
                self.full_logged = [false; 5];
                fx.push(FrameEffect::Log(
                    "startup phase=parse_worker_restarted".to_owned(),
                ));
            }
            RecoveryAction::Exhausted { first: true } => {
                for id in [
                    borders::NET_ID_STATES,
                    borders::NET_ID_COAST,
                    borders::NET_ID_COUNTRY,
                ] {
                    net.cancel(id);
                }
                *borders_fired = false;
                self.pending_borders = None;
                net.cancel(alerts::NET_ID);
                *alerts_fired = false;
                self.pending_alerts = None;
                if nhc_state.abandon_cycle_quietly_with(net) {
                    *nhc_fired = false;
                }
                self.pending_nhc = None;
                // `nhc_step` finishes an awaiting cycle unparsed on this
                // terminal edge.
                self.pending_nhc_phase2 = None;
                self.nhc_phase2_inflight = None;
                adeck.enter_parse_terminal(net);
                fx.push(FrameEffect::Log(
                    "Warning: startup phase=parse_worker_failed".to_owned(),
                ));
                fx.push(FrameEffect::Toast);
            }
            RecoveryAction::Exhausted { first: false } | RecoveryAction::Waiting => {}
        }
        fx
    }

    /// Borders: poll, park, admit, then the fire gate.
    #[allow(clippy::too_many_arguments)]
    pub fn borders_step(
        &mut self,
        bg: &BackgroundWorkers,
        net: &mut impl NetPort,
        loaded: bool,
        fired: &mut bool,
        avail: ParseAvailability,
        now: Instant,
        mono: f64,
    ) -> Vec<FrameEffect> {
        let mut fx = Vec::new();
        if *fired && !loaded {
            if avail == ParseAvailability::Terminal {
                for id in [
                    borders::NET_ID_STATES,
                    borders::NET_ID_COAST,
                    borders::NET_ID_COUNTRY,
                ] {
                    net.cancel(id);
                }
                *fired = false;
            } else if let Some(result) = borders::poll_raw_with(net) {
                *fired = false;
                match result {
                    Ok(bodies) => self.pending_borders = Some(bodies),
                    Err(e) => {
                        self.borders_error_retry_at = Some(mono + LOST_RETRY.as_secs_f64());
                        fx.push(FrameEffect::Log(format!(
                            "Warning: border fetch failed: {e}"
                        )));
                        fx.push(FrameEffect::Toast);
                    }
                }
            }
        }
        if avail == ParseAvailability::Terminal {
            self.pending_borders = None;
            self.borders_error_retry_at = None;
        }
        if avail == ParseAvailability::Accepting
            && let Some((states, coast, country)) = self.pending_borders.take()
        {
            let bytes = states.len() + coast.len() + country.len();
            match self.admit(
                bg,
                ParsePayload::Borders {
                    states,
                    coast,
                    country,
                },
                now,
            ) {
                Admit::Ok(g) => {
                    self.borders_owner = Some(g);
                    self.full_logged[0] = false;
                    fx.push(FrameEffect::Log(format!(
                        "startup phase=borders_response generation={g} payload_bytes={bytes}"
                    )));
                }
                Admit::Rejected {
                    payload:
                        ParsePayload::Borders {
                            states,
                            coast,
                            country,
                        },
                    full,
                } => {
                    self.pending_borders = Some((states, coast, country));
                    if full {
                        self.note_full(0, "borders", &mut fx);
                    }
                }
                Admit::Rejected { .. } => unreachable!("payload kind is preserved"),
            }
        }
        if !loaded
            && !*fired
            && self.borders_owner.is_none()
            && self.pending_borders.is_none()
            && avail == ParseAvailability::Accepting
            && self.borders_error_retry_at.is_none_or(|t| mono >= t)
            && self.accepting_now(bg)
        {
            self.borders_error_retry_at = None;
            if self.borders_lost_refetch {
                self.borders_lost_refetch = false;
                fx.push(FrameEffect::Log(
                    "startup phase=borders_refetch_lost".to_owned(),
                ));
            }
            borders::fire_fetch_all_with(net);
            *fired = true;
        }
        fx
    }

    /// Alerts: poll, park, admit, then the fire gate.
    #[allow(clippy::too_many_arguments)]
    pub fn alerts_step(
        &mut self,
        bg: &BackgroundWorkers,
        net: &mut impl NetPort,
        loaded: bool,
        fired: &mut bool,
        last_poll: &mut f64,
        avail: ParseAvailability,
        now: Instant,
        mono: f64,
    ) -> Vec<FrameEffect> {
        let mut fx = Vec::new();
        if *fired {
            if avail == ParseAvailability::Terminal {
                net.cancel(alerts::NET_ID);
                *fired = false;
            } else if let Some(result) = alerts::poll_raw_with(net) {
                *fired = false;
                match result {
                    Ok(body) => self.pending_alerts = Some(body),
                    Err(e) => {
                        self.alerts_error_retry_at = Some(mono + LOST_RETRY.as_secs_f64());
                        fx.push(FrameEffect::Log(format!(
                            "Warning: alert fetch failed: {e}"
                        )));
                        fx.push(FrameEffect::Toast);
                    }
                }
            }
        }
        if avail == ParseAvailability::Terminal {
            self.pending_alerts = None;
            self.alerts_error_retry_at = None;
        }
        if avail == ParseAvailability::Accepting
            && let Some(body) = self.pending_alerts.take()
        {
            let bytes = body.len();
            match self.admit(bg, ParsePayload::Alerts(body), now) {
                Admit::Ok(g) => {
                    self.alerts_owner = Some(g);
                    self.full_logged[1] = false;
                    fx.push(FrameEffect::Log(format!(
                        "startup phase=alerts_response generation={g} payload_bytes={bytes}"
                    )));
                }
                Admit::Rejected {
                    payload: ParsePayload::Alerts(body),
                    full,
                } => {
                    self.pending_alerts = Some(body);
                    if full {
                        self.note_full(1, "alerts", &mut fx);
                    }
                }
                Admit::Rejected { .. } => unreachable!("payload kind is preserved"),
            }
        }
        // After an ordinary error the 30 s minimum applies on top of the
        // loaded poll interval (an unloaded overlay has no interval).
        let error_due = self.alerts_error_retry_at.map(|t| mono >= t);
        if !*fired
            && self.alerts_owner.is_none()
            && self.pending_alerts.is_none()
            && avail == ParseAvailability::Accepting
            && mono >= self.alerts_retry_at
            && error_due != Some(false)
            && (!loaded || mono - *last_poll > alerts::POLL_INTERVAL.as_secs() as f64)
            && self.accepting_now(bg)
        {
            self.alerts_error_retry_at = None;
            alerts::fire_fetch_with(net);
            *fired = true;
            *last_poll = mono;
        }
        fx
    }

    /// NHC: poll the state machine, park metadata, admit, then the fire gate.
    /// Returns a terminal poll (`Complete` bundle or `Err`) for the caller.
    #[allow(clippy::too_many_arguments)]
    pub fn nhc_step(
        &mut self,
        bg: &BackgroundWorkers,
        nhc_state: &mut NhcFetchState,
        net: &mut impl NetPort,
        has_bundle: bool,
        fired: &mut bool,
        last_poll: &mut f64,
        refresh_secs: f64,
        avail: ParseAvailability,
        now: Instant,
        mono: f64,
    ) -> (Vec<FrameEffect>, Option<anyhow::Result<NhcPoll>>) {
        let mut fx = Vec::new();
        let mut out = None;
        if *fired && let Some(result) = nhc_state.poll_with(net) {
            match result {
                Ok(NhcPoll::Metadata(bodies)) => {
                    if avail == ParseAvailability::Terminal {
                        nhc_state.abandon_cycle_quietly_with(net);
                        *fired = false;
                    } else {
                        self.pending_nhc = Some(bodies);
                    }
                }
                // Parked even under Terminal; the finish below handles it.
                Ok(NhcPoll::Phase2(input)) => {
                    self.pending_nhc_phase2 = Some((Arc::new(input), false));
                }
                // The worker is gone for good: the terminal toast already
                // fired once, so a queued cycle error stays quiet. A Phase 2
                // `Complete` must still reach the caller.
                Err(e) if avail == ParseAvailability::Terminal => {
                    *fired = false;
                    fx.push(FrameEffect::Log(format!(
                        "startup phase=nhc_error_suppressed terminal=true error={e}"
                    )));
                }
                other => {
                    *fired = false;
                    out = Some(other);
                }
            }
        }
        if avail == ParseAvailability::Terminal {
            self.pending_nhc = None;
        }
        if avail == ParseAvailability::Accepting
            && let Some(b) = self.pending_nhc.take()
        {
            let bytes = b.storms.len();
            match self.admit(
                bg,
                ParsePayload::NhcMetadata {
                    storms: b.storms,
                    gis_cone: b.gis_cone,
                    gis_track: b.gis_track,
                    gis_points: b.gis_points,
                    gis_ww: b.gis_ww,
                },
                now,
            ) {
                Admit::Ok(g) => {
                    self.nhc_owner = Some(g);
                    self.full_logged[2] = false;
                    fx.push(FrameEffect::Log(format!(
                        "startup phase=nhc_metadata_response generation={g} payload_bytes={bytes}"
                    )));
                }
                Admit::Rejected {
                    payload:
                        ParsePayload::NhcMetadata {
                            storms,
                            gis_cone,
                            gis_track,
                            gis_points,
                            gis_ww,
                        },
                    full,
                } => {
                    self.pending_nhc = Some(NhcMetadataBodies {
                        storms,
                        gis_cone,
                        gis_track,
                        gis_points,
                        gis_ww,
                    });
                    if full {
                        self.note_full(2, "nhc_metadata", &mut fx);
                    }
                }
                Admit::Rejected { .. } => unreachable!("payload kind is preserved"),
            }
        }
        if avail == ParseAvailability::Accepting
            && let Some((input, readmitted)) = self.pending_nhc_phase2.take()
        {
            let bytes = ParsePayload::NhcPhase2(input.clone()).payload_size();
            match self.admit(bg, ParsePayload::NhcPhase2(input.clone()), now) {
                Admit::Ok(g) => {
                    self.nhc_phase2_owner = Some(g);
                    self.nhc_phase2_inflight = Some((input, readmitted));
                    self.full_logged[4] = false;
                    fx.push(FrameEffect::Log(format!(
                        "startup phase=nhc_phase2_response generation={g} payload_bytes={bytes}"
                    )));
                }
                Admit::Rejected { full, .. } => {
                    self.pending_nhc_phase2 = Some((input, readmitted));
                    if full {
                        self.note_full(4, "nhc_phase2", &mut fx);
                    }
                }
            }
        }
        if avail == ParseAvailability::Terminal || self.nhc_phase2_give_up {
            self.pending_nhc_phase2 = None;
            self.nhc_phase2_give_up = false;
            if out.is_none()
                && let Some(bundle) = nhc_state.finish_phase2_unparsed()
            {
                *fired = false;
                fx.push(FrameEffect::Log(
                    "startup phase=nhc_phase2_unparsed terminal=true".to_owned(),
                ));
                out = Some(Ok(NhcPoll::Complete(bundle)));
            }
        }
        // `out` is applied by the caller after this returns (it installs the
        // bundle that `has_bundle` reflects), so a terminal poll defers any
        // refresh to the next frame instead of starting a redundant cycle.
        if !*fired
            && out.is_none()
            && self.nhc_owner.is_none()
            && self.pending_nhc.is_none()
            && self.nhc_phase2_owner.is_none()
            && self.pending_nhc_phase2.is_none()
            && avail == ParseAvailability::Accepting
            && mono >= self.nhc_retry_at
            && (!has_bundle || mono - *last_poll > refresh_secs)
            && self.accepting_now(bg)
        {
            nhc_state.start_with(net);
            *fired = true;
            *last_poll = mono;
        }
        (fx, out)
    }

    /// A-deck: availability-gated tick, then one parse admission.
    #[allow(clippy::too_many_arguments)]
    pub fn adeck_step(
        &mut self,
        bg: &BackgroundWorkers,
        adeck: &mut AdeckFetcher,
        net: &mut impl NetPort,
        active: &[String],
        cutoff: Instant,
        avail: ParseAvailability,
        now: Instant,
    ) -> Vec<FrameEffect> {
        let mut fx = Vec::new();
        let supervisor = &self.supervisor;
        if adeck
            .tick_gated(active, net, cutoff, avail, || {
                supervisor.availability(bg) == ParseAvailability::Accepting
            })
            .show_toast
        {
            fx.push(FrameEffect::Toast);
        }
        if avail == ParseAvailability::Accepting
            && bg.parse_queue_has_capacity()
            && let Some((storm_id, gz)) = adeck.take_parse_job(self.next_generation)
        {
            let generation = self.next_generation;
            let bytes = gz.len();
            match self.admit(
                bg,
                ParsePayload::ADeck {
                    storm_id: storm_id.clone(),
                    gz,
                },
                now,
            ) {
                Admit::Ok(_) => {
                    self.full_logged[3] = false;
                    fx.push(FrameEffect::Log(format!(
                        "startup phase=adeck_response generation={generation} storm={storm_id} payload_bytes={bytes}"
                    )));
                }
                Admit::Rejected {
                    payload: ParsePayload::ADeck { gz, .. },
                    full,
                } => {
                    adeck.return_parse_job(generation, gz);
                    if full {
                        self.note_full(3, "adeck", &mut fx);
                    }
                }
                Admit::Rejected { .. } => unreachable!("payload kind is preserved"),
            }
        }
        fx
    }

    pub fn health(&self) -> ParseWorkerHealth {
        self.supervisor.health()
    }
}

fn take_if(slot: &mut Option<u64>, generation: u64) -> bool {
    if *slot == Some(generation) {
        *slot = None;
        true
    } else {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adeck::{GuidanceStore, InsertOutcome, StormGuidance};
    use crate::adeck_fetch::{self, Clock, SlotStatus};
    use crate::background_work::{NhcMetadata, ParseFn, ParseSink, ParsedData};
    use crate::net_port::{FakeNet, NetPoll};
    use crate::nhc;
    use crate::nhc::{GisMeta, GisPhase1, LayerMiss, NhcBundle};
    use std::cell::Cell;
    use std::io::Write;
    use std::rc::Rc;
    use std::sync::{Arc, Mutex, mpsc};

    /// Shared fake monotonic clock for the a-deck scheduler.
    #[derive(Clone)]
    struct FakeClock(Rc<Cell<Instant>>);
    impl Clock for FakeClock {
        fn now(&self) -> Instant {
            self.0.get()
        }
    }
    impl FakeClock {
        fn advance(&self, d: Duration) {
            self.0.set(self.0.get() + d);
        }
    }

    struct Signal(mpsc::Sender<()>);
    impl Write for Signal {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            let _ = self.0.send(());
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    struct Rig {
        bg: BackgroundWorkers,
        frame: ParseFrame,
        net: FakeNet,
        adeck: AdeckFetcher,
        nhc: NhcFetchState,
        borders_loaded: bool,
        has_bundle: bool,
        bf: bool,
        af: bool,
        nf: bool,
        last_alert: f64,
        last_nhc: f64,
        t0: Instant,
        clock: FakeClock,
        store: GuidanceStore,
        /// Release the phase-two parse job (when gated).
        gate_n: mpsc::Sender<()>,
        /// Release borders/alerts parse jobs (when gated).
        gate_b: mpsc::Sender<()>,
        #[allow(dead_code)] // held so the alerts gate stays open for the rig's life
        gate_a: mpsc::Sender<()>,
        sig: Option<mpsc::Receiver<()>>,
        /// Fires once a gated job holds its gate mutex (so it, and not a
        /// later job, consumes the next release). Tagged "borders"/"a-gate".
        entered: mpsc::Receiver<&'static str>,
        /// Every payload the parse worker actually received, in order.
        seen: Arc<Mutex<Vec<String>>>,
        /// Last field: senders above drop first so gated jobs unblock.
        rt: tokio::runtime::Runtime,
    }

    fn rig(gated: bool) -> Rig {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .build()
            .unwrap();
        let (gate_b, rx_b) = mpsc::channel::<()>();
        let (gate_a, rx_a) = mpsc::channel::<()>();
        let (gate_n, rx_n) = mpsc::channel::<()>();
        let (rx_b, rx_a, rx_n) = (Mutex::new(rx_b), Mutex::new(rx_a), Mutex::new(rx_n));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_in = Arc::clone(&seen);
        let (entered_tx, entered) = mpsc::channel::<&'static str>();
        let entered_tx = Mutex::new(entered_tx);
        let parse_fn: ParseFn = Arc::new(move |p| {
            seen_in.lock().unwrap().push(match &p {
                ParsePayload::Borders { states, .. } => format!("borders:{states}"),
                ParsePayload::Alerts(a) => format!("alerts:{a}"),
                ParsePayload::NhcMetadata { storms, .. } => format!("nhc:{storms}"),
                ParsePayload::NhcPhase2(input) => format!("nhc-phase2:{}", input.cycle),
                ParsePayload::ADeck { storm_id, gz } => format!("adeck:{storm_id}:{gz:?}"),
            });
            if gated {
                match p {
                    ParsePayload::Borders { .. } => {
                        let guard = rx_b.lock().unwrap();
                        let _ = entered_tx.lock().unwrap().send("borders");
                        let _ = guard.recv();
                        return Ok(ParsedData::Borders(Vec::new()));
                    }
                    ParsePayload::NhcPhase2(_) => {
                        let guard = rx_n.lock().unwrap();
                        let _ = entered_tx.lock().unwrap().send("nhc-phase2");
                        let _ = guard.recv();
                    }
                    ParsePayload::Alerts(_) | ParsePayload::ADeck { .. } => {
                        let guard = rx_a.lock().unwrap();
                        let _ = entered_tx.lock().unwrap().send("a-gate");
                        let _ = guard.recv();
                    }
                    _ => {}
                }
            }
            if matches!(p, ParsePayload::NhcPhase2(_)) {
                // The production dispatch, not a canned result.
                return crate::background_work::parse(p);
            }
            Ok(match p {
                ParsePayload::Borders { .. } => ParsedData::Borders(Vec::new()),
                ParsePayload::NhcMetadata { .. } => ParsedData::NhcMetadata(NhcMetadata {
                    metas: Vec::new(),
                    gis_cone: GisMeta::NotSettled,
                    gis_track: GisMeta::NotSettled,
                    gis_points: GisMeta::NotSettled,
                    gis_ww: GisMeta::NotSettled,
                }),
                ParsePayload::ADeck { storm_id, .. } => ParsedData::ADeck(StormGuidance {
                    storm_id,
                    init: 2026100912,
                    has_official: true,
                    tracks: Vec::new(),
                    intensity: Vec::new(),
                    fetched_at_unix: 0,
                }),
                _ => ParsedData::Alerts(Vec::new()),
            })
        });
        let (sig_tx, sig_rx) = mpsc::channel();
        let sink: ParseSink = Arc::new(Mutex::new(Box::new(Signal(sig_tx))));
        let bg = BackgroundWorkers::with_parse_fn(rt.handle(), parse_fn, sink);
        let t0 = Instant::now();
        let clock = FakeClock(Rc::new(Cell::new(t0)));
        Rig {
            rt,
            bg,
            frame: ParseFrame::new(),
            net: FakeNet::default(),
            adeck: AdeckFetcher::with_clock(clock.clone()),
            nhc: NhcFetchState::new(),
            borders_loaded: false,
            has_bundle: false,
            bf: false,
            af: false,
            nf: false,
            last_alert: 0.0,
            last_nhc: 0.0,
            t0,
            clock,
            store: GuidanceStore::default(),
            gate_n,
            gate_b,
            gate_a,
            sig: Some(sig_rx),
            entered,
            seen,
        }
    }

    impl Rig {
        fn avail(&self) -> ParseAvailability {
            self.frame.availability(&self.bg)
        }
        fn borders(&mut self, now: Instant) -> Vec<FrameEffect> {
            self.borders_at(now, 1_000.0)
        }
        fn borders_at(&mut self, now: Instant, mono: f64) -> Vec<FrameEffect> {
            let a = self.avail();
            self.frame.borders_step(
                &self.bg,
                &mut self.net,
                self.borders_loaded,
                &mut self.bf,
                a,
                now,
                mono,
            )
        }
        /// Block until a gated job of `kind` holds its gate.
        fn wait_gate(&self, kind: &str) {
            let got = self
                .entered
                .recv_timeout(Duration::from_secs(10))
                .expect("gated job never entered its gate");
            assert_eq!(got, kind);
        }
        fn alerts(&mut self, now: Instant, mono: f64) -> Vec<FrameEffect> {
            let a = self.avail();
            self.frame.alerts_step(
                &self.bg,
                &mut self.net,
                false,
                &mut self.af,
                &mut self.last_alert,
                a,
                now,
                mono,
            )
        }
        fn nhc(
            &mut self,
            now: Instant,
            mono: f64,
        ) -> (Vec<FrameEffect>, Option<anyhow::Result<NhcPoll>>) {
            let a = self.avail();
            self.frame.nhc_step(
                &self.bg,
                &mut self.nhc,
                &mut self.net,
                self.has_bundle,
                &mut self.nf,
                &mut self.last_nhc,
                300.0,
                a,
                now,
                mono,
            )
        }
        /// One production-order NHC frame: drain, apply, supervise, step.
        fn nhc_frame(
            &mut self,
            now: Instant,
            mono: f64,
        ) -> (Vec<FrameEffect>, Option<anyhow::Result<NhcPoll>>) {
            let d = self.frame.drain(&mut self.bg);
            let mut fx = Vec::new();
            for result in d.results {
                if let Ok(f) = self.frame.apply_nhc(&mut self.nhc, &mut self.net, result) {
                    fx.extend(f);
                }
            }
            fx.extend(self.frame.supervise(
                d.disconnected,
                &mut self.bg,
                &mut self.adeck,
                &mut self.net,
                &mut self.nhc,
                &mut self.bf,
                &mut self.af,
                &mut self.nf,
                now,
                mono,
            ));
            let (f, out) = self.nhc(now, mono);
            fx.extend(f);
            (fx, out)
        }
        /// Pump frames (bounded) until the cycle completes.
        fn nhc_until_complete(&mut self, now: Instant, mono: f64) -> (Vec<FrameEffect>, NhcBundle) {
            let mut all = Vec::new();
            for frame in 0..2_000 {
                let (fx, out) = self.nhc_frame(now, mono);
                all.extend(fx);
                match out {
                    Some(Ok(NhcPoll::Complete(bundle))) => return (all, bundle),
                    Some(_) => panic!("unexpected poll on frame {frame}"),
                    None => std::thread::sleep(Duration::from_millis(5)),
                }
            }
            panic!("NHC cycle never completed");
        }
        fn respond_borders(&mut self) {
            for id in [
                borders::NET_ID_STATES,
                borders::NET_ID_COAST,
                borders::NET_ID_COUNTRY,
            ] {
                self.net.respond(id, NetPoll::Done(Ok(b"{}".to_vec())));
            }
        }
        /// Drain, then supervise (the production order for steps 2-3).
        fn supervise(&mut self, now: Instant, mono: f64) -> (Drained, Vec<FrameEffect>) {
            self.supervise_apply(now, mono, |_, _| {})
        }
        /// Production order: drain, apply every result, then recover.
        fn supervise_apply(
            &mut self,
            now: Instant,
            mono: f64,
            apply: impl FnOnce(&mut ParseFrame, &Drained),
        ) -> (Drained, Vec<FrameEffect>) {
            let d = self.frame.drain(&mut self.bg);
            apply(&mut self.frame, &d);
            let fx = self.frame.supervise(
                d.disconnected,
                &mut self.bg,
                &mut self.adeck,
                &mut self.net,
                &mut self.nhc,
                &mut self.bf,
                &mut self.af,
                &mut self.nf,
                now,
                mono,
            );
            (d, fx)
        }
        fn kill_and_supervise(&mut self, now: Instant) -> Vec<FrameEffect> {
            self.bg.kill_parse_worker_for_test();
            self.supervise(now, 0.0).1
        }
        fn fired(&self) -> usize {
            self.net.fired.len()
        }
    }

    fn logs(fx: &[FrameEffect]) -> String {
        fx.iter()
            .filter_map(|e| match e {
                FrameEffect::Log(s) => Some(s.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("|")
    }

    #[test]
    fn close_race_applies_last_reply_then_recovers_only_lost_owner() {
        let mut r = rig(true);
        let now = r.t0;
        r.borders(now);
        r.respond_borders();
        r.borders(now);
        assert_eq!(r.frame.borders_owner, Some(1));
        r.alerts(now, 100.0);
        r.net
            .respond(alerts::NET_ID, NetPoll::Done(Ok(b"{}".to_vec())));
        r.alerts(now, 100.0);
        assert_eq!(r.frame.alerts_owner, Some(2));
        // NHC is the third eligible consumer: real phase-one transport.
        r.nhc(now, 100.0);
        r.net.respond(
            nhc::NET_ID_CURRENT_STORMS,
            NetPoll::Done(Ok(b"{\"activeStorms\":[1]}".to_vec())),
        );
        // Frame F: drain sees Empty.
        let (d, _) = r.supervise(now, 100.0);
        assert!(d.results.is_empty() && !d.disconnected);
        // Gate after the open check: release N, await publication, kill.
        let join = r.bg.take_parse_join_for_test();
        let handle = r.rt.handle().clone();
        let gate = r.gate_b.clone();
        let sig = r.sig.take().unwrap();
        r.bg.set_pre_submit_hook(Box::new(move || {
            gate.send(()).unwrap();
            sig.recv_timeout(std::time::Duration::from_secs(10))
                .unwrap();
            join.abort();
            assert!(handle.block_on(join).unwrap_err().is_cancelled());
        }));
        let fired_before = r.fired();
        let (fx, out) = r.nhc(now, 100.0);
        assert!(out.is_none());
        assert!(fx.is_empty(), "Closed must park silently: {fx:?}");
        assert!(r.frame.pending_nhc.is_some());
        assert_eq!(r.frame.nhc_owner, None);
        assert_eq!(
            r.frame.next_generation(),
            3,
            "failed submit burns no number"
        );
        assert_eq!(r.frame.health(), ParseWorkerHealth::Healthy);
        // Frame F+1: N is applied before recovery; only N+1 (alerts) is lost.
        let (d, fx) = r.supervise_apply(now, 100.0, |frame, d| {
            assert_eq!(d.results.len(), 1);
            assert_eq!(d.results[0].generation, 1);
            assert!(matches!(d.results[0].result, Ok(ParsedData::Borders(_))));
            assert!(frame.claim_borders(1), "N applied before recovery");
            assert_eq!(frame.alerts_owner, Some(2), "N+1 still owned");
        });
        assert!(d.disconnected);
        assert_eq!(r.frame.borders_owner, None);
        r.borders_loaded = true; // N applied: borders are loaded
        assert!(logs(&fx).contains("outstanding=alerts"), "{}", logs(&fx));
        assert!(logs(&fx).contains("parse_worker_restarted"));
        assert!(!r.frame.borders_lost_refetch);
        assert!(r.frame.alerts_retry_at > 100.0);
        // Parked NHC payload is admitted on the restarted worker, no refetch.
        r.nhc(now, 101.0);
        assert_eq!(r.frame.nhc_owner, Some(3));
        assert!(r.borders(now).is_empty(), "applied borders never refetch");
        r.alerts(now, 101.0);
        assert_eq!(r.fired(), fired_before, "no network re-fire");
        // The restarted worker parses the exact parked bytes and returns a
        // typed NHC result for generation 3.
        let mut got = Vec::new();
        for _ in 0..500 {
            got.extend(r.frame.drain(&mut r.bg).results);
            if !got.is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].generation, 3);
        assert!(matches!(got[0].result, Ok(ParsedData::NhcMetadata(_))));
        assert_eq!(
            r.seen.lock().unwrap().last().map(String::as_str),
            Some("nhc:{\"activeStorms\":[1]}")
        );
        assert!(r.frame.claim_nhc(3));
    }

    #[test]
    fn lost_borders_generation_refetches_once_cancel_first() {
        // Gated: the job is parked inside the worker, so no result is ever
        // buffered; the loss is genuinely of an in-flight generation.
        let mut r = rig(true);
        let now = r.t0;
        r.borders(now);
        r.respond_borders();
        r.borders(now);
        assert_eq!(r.frame.borders_owner, Some(1));
        assert_eq!(r.fired(), 3);
        r.wait_gate("borders");
        r.bg.kill_parse_worker_for_test();
        let (d, fx) = r.supervise(now, 0.0);
        assert!(d.disconnected && d.results.is_empty(), "no buffered result");
        assert!(logs(&fx).contains("outstanding=borders"));
        assert!(r.frame.borders_lost_refetch);
        // Gate: if the overlay somehow loaded, nothing is lost to refetch.
        r.borders_loaded = true;
        assert!(r.borders(now).is_empty());
        assert_eq!(r.fired(), 3);
        r.borders_loaded = false;
        let fx = r.borders(now);
        assert!(logs(&fx).contains("borders_refetch_lost"));
        assert_eq!(
            r.net.cancelled,
            [
                borders::NET_ID_STATES,
                borders::NET_ID_COAST,
                borders::NET_ID_COUNTRY
            ]
        );
        assert!(r.net.ignored.is_empty());
        assert_eq!(r.fired(), 6);
        // The fresh entries do not serve the lost generation's cached reply.
        assert!(r.bf);
        r.borders(now);
        assert!(r.frame.pending_borders.is_none());
        assert_eq!(r.frame.borders_owner, None);
        assert_eq!(r.fired(), 6);
    }

    #[test]
    fn waiting_parks_in_flight_reply_without_refetch_then_admits() {
        let mut r = rig(false);
        let t0 = r.t0;
        r.kill_and_supervise(t0); // first closure restarts at once
        assert_eq!(r.avail(), ParseAvailability::Accepting);
        r.borders(t0);
        assert_eq!(r.fired(), 3);
        r.bg.kill_parse_worker_for_test();
        let t5 = t0 + std::time::Duration::from_secs(5);
        r.supervise(t5, 0.0); // within cooldown: Waiting
        assert_eq!(r.avail(), ParseAvailability::Unavailable);
        r.respond_borders();
        for _ in 0..1000 {
            r.borders(t5);
            r.alerts(t5, 1.0);
            r.nhc(t5, 1.0);
            r.supervise(t5, 0.0);
        }
        assert_eq!(r.fired(), 3, "no fire while waiting");
        assert!(r.frame.pending_borders.is_some());
        assert_eq!(r.frame.next_generation(), 1);
        let t31 = t0 + std::time::Duration::from_secs(31);
        let (_, fx) = r.supervise(t31, 0.0);
        assert!(logs(&fx).contains("restarted"));
        r.borders(t31);
        assert_eq!(r.frame.borders_owner, Some(1));
        assert_eq!(r.fired(), 3, "parked bytes admitted; no second fetch");
    }

    fn exhaust(r: &mut Rig) -> Vec<FrameEffect> {
        let mut t = r.t0;
        for _ in 0..3 {
            let fx = r.kill_and_supervise(t);
            assert!(logs(&fx).contains("restarted"));
            t += std::time::Duration::from_secs(31);
        }
        r.nhc(t, 1.0); // phase one starts on the last good worker
        assert!(r.nf);
        r.net.respond(
            nhc::NET_ID_CURRENT_STORMS,
            NetPoll::Done(Ok(b"{}".to_vec())),
        );
        r.kill_and_supervise(t)
    }

    #[test]
    fn exhaustion_in_phase_one_resets_quietly_and_stays_terminal() {
        let mut r = rig(false);
        let mut t = r.t0;
        for _ in 0..3 {
            r.kill_and_supervise(t);
            t += std::time::Duration::from_secs(31);
        }
        r.nhc(t, 1.0);
        assert!(r.nf);
        r.net.respond(
            nhc::NET_ID_CURRENT_STORMS,
            NetPoll::Done(Ok(b"{}".to_vec())),
        );
        let fx = r.kill_and_supervise(t);
        assert_eq!(fx.iter().filter(|e| **e == FrameEffect::Toast).count(), 1);
        assert!(logs(&fx).contains("parse_worker_failed"));
        assert_eq!(r.avail(), ParseAvailability::Terminal);
        assert!(!r.nf && !r.nhc.is_fetching());
        for id in nhc::phase_one_net_ids() {
            assert!(r.net.cancelled.contains(&id), "{id}");
        }
        let fired = r.fired();
        for i in 0..1000 {
            let (fx, out) = r.nhc(t, 1000.0 + i as f64);
            assert!(fx.is_empty() && out.is_none());
            assert!(r.borders(t).is_empty() && r.alerts(t, 9e9).is_empty());
            let (_, fx) = r.supervise(t, 0.0);
            assert!(fx.is_empty(), "failed/toast fire once only");
        }
        assert_eq!(r.fired(), fired);
        assert!(!r.nhc.is_fetching());
    }

    #[test]
    fn exhaustion_leaves_phase_two_to_finish_on_real_transport() {
        let mut r = rig(false);
        let t = r.t0;
        let fx = {
            let mut tt = t;
            for _ in 0..3 {
                r.kill_and_supervise(tt);
                tt += std::time::Duration::from_secs(31);
            }
            // Real phase one -> parked Metadata -> admitted on the worker.
            r.nhc(tt, 1.0);
            r.net.respond(
                nhc::NET_ID_CURRENT_STORMS,
                NetPoll::Done(Ok(b"{}".to_vec())),
            );
            r.nhc(tt, 1.0);
            assert_eq!(r.frame.nhc_owner, Some(1));
            // The parse result arrives: the real state machine enters Phase2.
            assert!(r.frame.claim_nhc(1));
            r.nhc.accept_metadata_with(
                &mut r.net,
                vec![],
                // Layer 7 still in flight keeps Phase2 running.
                [
                    GisMeta::NotSettled,
                    GisMeta::Settled(LayerMiss::NotFound),
                    GisMeta::Settled(LayerMiss::NotFound),
                    GisMeta::Settled(LayerMiss::NotFound),
                ],
            );
            assert!(r.nhc.is_fetching());
            let cancelled_before = r.net.cancelled.len();
            let fx = r.kill_and_supervise(tt);
            assert_eq!(
                r.net.cancelled.len(),
                cancelled_before,
                "phase two keeps its ids"
            );
            fx
        };
        assert!(logs(&fx).contains("parse_worker_failed"));
        assert_eq!(r.avail(), ParseAvailability::Terminal);
        assert!(r.nf, "cycle still owns fired until Complete");
        r.net
            .respond("nhc-gis-7", NetPoll::Done(Ok(b"{}".to_vec())));
        let mut done = None;
        for _ in 0..5 {
            if let (_, Some(out)) = r.nhc(t, 1.0) {
                done = Some(out);
                break;
            }
        }
        assert!(matches!(done, Some(Ok(NhcPoll::Complete(_)))));
        assert!(!r.nf);
        let fired = r.fired();
        for i in 0..1000 {
            assert!(r.nhc(t, 1e6 + i as f64).1.is_none());
        }
        assert_eq!(r.fired(), fired, "no refresh after terminal");
    }

    /// Drive NHC to a real `Complete` poll on a healthy worker.
    fn nhc_to_complete(r: &mut Rig, t: Instant) {
        r.nhc(t, 1.0);
        r.net.respond(
            nhc::NET_ID_CURRENT_STORMS,
            NetPoll::Done(Ok(b"{}".to_vec())),
        );
        r.nhc(t, 1.0);
        assert_eq!(r.frame.nhc_owner, Some(1));
        assert!(r.frame.claim_nhc(1));
        r.nhc.accept_metadata_with(
            &mut r.net,
            vec![],
            [
                GisMeta::Settled(LayerMiss::NotFound),
                GisMeta::Settled(LayerMiss::NotFound),
                GisMeta::Settled(LayerMiss::NotFound),
                GisMeta::Settled(LayerMiss::NotFound),
            ],
        );
    }

    #[test]
    fn nhc_complete_is_applied_before_any_refresh_fires() {
        let mut r = rig(false);
        let t = r.t0;
        nhc_to_complete(&mut r, t);
        let fired = r.fired();
        // The caller has not installed the bundle yet (`has_bundle` false):
        // the Complete frame must hand it over without starting a new cycle.
        // Phase two now runs on the real worker first.
        let (_, bundle) = r.nhc_until_complete(t, 2.0);
        assert!(r.seen.lock().unwrap().iter().any(|s| s == "nhc-phase2:1"));
        assert_eq!(
            bundle.layer_state.gis.outcome,
            crate::nhc::LayerOutcome::Absent
        );
        assert!(r.frame.nhc_phase2_owner.is_none() && r.frame.nhc_phase2_inflight.is_none());
        assert!(!r.nf);
        assert_eq!(r.fired(), fired, "no redundant metadata request");
        assert!(!r.nhc.is_fetching());
        // Once the bundle is installed and fresh, no refresh follows either.
        r.has_bundle = true;
        let (_, out) = r.nhc(t, 3.0);
        assert!(out.is_none());
        assert_eq!(r.fired(), fired);
    }

    /// Gated rig driven to an admitted, in-flight phase-two job.
    fn phase2_in_flight(r: &mut Rig, t: Instant) {
        nhc_to_complete(r, t);
        let (fx, out) = r.nhc(t, 2.0);
        assert!(out.is_none());
        assert!(logs(&fx).contains("nhc_phase2_response"), "{}", logs(&fx));
        assert!(r.frame.nhc_phase2_owner.is_some());
        assert!(r.nhc.is_awaiting_phase2());
        r.wait_gate("nhc-phase2");
    }

    #[test]
    fn stale_cycle_result_cannot_consume_the_current_owner() {
        let mut r = rig(true);
        let t = r.t0;
        phase2_in_flight(&mut r, t);
        let owner = r.frame.nhc_phase2_owner.unwrap();
        let stale = ParseResult {
            generation: owner,
            result: Ok(ParsedData::NhcPhase2(Box::new(
                crate::nhc::NhcPhase2Output {
                    cycle: r.nhc.cycle() + 7,
                    ..Default::default()
                },
            ))),
            submitted_at: Instant::now(),
            elapsed: Duration::ZERO,
        };
        let fx = r
            .frame
            .apply_nhc(&mut r.nhc, &mut r.net, stale)
            .ok()
            .expect("handled");
        assert!(logs(&fx).contains("nhc_phase2_drop"), "{}", logs(&fx));
        assert_eq!(r.frame.nhc_phase2_owner, Some(owner), "owner kept");
        assert!(r.frame.nhc_phase2_inflight.is_some(), "input kept");
        assert!(r.nhc.is_awaiting_phase2());
        // A result from a generation nobody owns is also dropped untouched.
        let foreign = ParseResult {
            generation: owner + 100,
            result: Ok(ParsedData::NhcPhase2(Box::default())),
            submitted_at: Instant::now(),
            elapsed: Duration::ZERO,
        };
        let fx = r
            .frame
            .apply_nhc(&mut r.nhc, &mut r.net, foreign)
            .ok()
            .unwrap();
        assert!(logs(&fx).contains("parse_drop"), "{}", logs(&fx));
        assert_eq!(r.frame.nhc_phase2_owner, Some(owner));
        // The genuine result still completes.
        r.gate_n.send(()).unwrap();
        let (fx, bundle) = r.nhc_until_complete(t, 3.0);
        assert!(logs(&fx).contains("nhc_phase2_parse"), "{}", logs(&fx));
        assert_eq!(
            bundle.layer_state.gis.outcome,
            crate::nhc::LayerOutcome::Absent
        );
        assert!(r.frame.nhc_phase2_owner.is_none() && r.frame.nhc_phase2_inflight.is_none());
    }

    #[test]
    fn current_worker_error_completes_from_known_facts_with_one_toast() {
        let mut r = rig(true);
        let t = r.t0;
        phase2_in_flight(&mut r, t);
        let owner = r.frame.nhc_phase2_owner.unwrap();
        let failed = ParseResult {
            generation: owner,
            result: Err("boom".into()),
            submitted_at: Instant::now(),
            elapsed: Duration::ZERO,
        };
        let fx = r
            .frame
            .apply_nhc(&mut r.nhc, &mut r.net, failed)
            .ok()
            .unwrap();
        assert_eq!(fx.iter().filter(|e| **e == FrameEffect::Toast).count(), 1);
        let fired = r.fired();
        let (_, out) = r.nhc(t, 3.0);
        assert!(matches!(out, Some(Ok(NhcPoll::Complete(_)))));
        assert_eq!(r.fired(), fired, "no refetch and no resubmit");
        assert!(r.frame.nhc_phase2_owner.is_none() && !r.nf);
        r.gate_n.send(()).unwrap();
    }

    #[test]
    fn closure_readmits_the_same_input_once_then_finishes_unparsed() {
        let mut r = rig(true);
        let mut t = r.t0;
        phase2_in_flight(&mut r, t);
        let first = Arc::clone(&r.frame.nhc_phase2_inflight.as_ref().unwrap().0);
        let (fired, cycle) = (r.fired(), r.nhc.cycle());
        // First closure: parked, then readmitted after the restart.
        let fx = r.kill_and_supervise(t);
        assert!(
            logs(&fx).contains("outstanding=nhc_phase2"),
            "{}",
            logs(&fx)
        );
        assert!(r.frame.nhc_phase2_owner.is_none());
        t += Duration::from_secs(31);
        let mut readmitted = false;
        for _ in 0..50 {
            let (_, out) = r.nhc_frame(t, 40.0);
            assert!(out.is_none(), "must not finish on the first closure");
            if r.frame.nhc_phase2_owner.is_some() {
                readmitted = true;
                break;
            }
            t += Duration::from_secs(31);
        }
        assert!(readmitted, "same input never readmitted");
        let (second, was_readmitted) = r.frame.nhc_phase2_inflight.clone().unwrap();
        assert!(Arc::ptr_eq(&first, &second), "same input, no refetch");
        assert!(was_readmitted);
        assert_eq!((r.fired(), r.nhc.cycle()), (fired, cycle));
        // Second closure with that input: finish unparsed, never a third try.
        let fx = r.kill_and_supervise(t);
        assert!(logs(&fx).contains("nhc_phase2_unparsed"), "{}", logs(&fx));
        t += Duration::from_secs(31);
        let (_, bundle) = r.nhc_until_complete(t, 50.0);
        assert!(r.frame.pending_nhc_phase2.is_none() && !r.frame.nhc_phase2_give_up);
        assert_eq!(r.nhc.cycle(), cycle);
        assert_eq!(r.fired(), fired, "no refetch");
        assert_eq!(
            bundle.layer_state.gis.outcome,
            crate::nhc::LayerOutcome::Absent
        );
        for _ in 0..3 {
            let _ = r.gate_n.send(());
        }
    }

    /// Start a refresh cycle at `mono` and hand it the settled metadata.
    fn refresh_to_phase2_ready(r: &mut Rig, t: Instant, mono: f64) {
        r.nhc(t, mono);
        r.net.respond(
            nhc::NET_ID_CURRENT_STORMS,
            NetPoll::Done(Ok(b"{}".to_vec())),
        );
        r.nhc(t, mono);
        let g = r.frame.nhc_owner.expect("metadata admitted");
        assert!(r.frame.claim_nhc(g));
        r.nhc.accept_metadata_with(
            &mut r.net,
            vec![],
            [
                GisMeta::Settled(LayerMiss::NotFound),
                GisMeta::Settled(LayerMiss::NotFound),
                GisMeta::Settled(LayerMiss::NotFound),
                GisMeta::Settled(LayerMiss::NotFound),
            ],
        );
    }

    fn count_seen(r: &Rig, prefix: &str) -> usize {
        r.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|s| s.starts_with(prefix))
            .count()
    }

    #[test]
    fn gated_phase2_parse_never_blocks_frames_and_old_bundle_stays_until_applied() {
        let mut r = rig(true);
        let t = r.t0;
        // First cycle (gate pre-released) yields the bundle that is installed.
        r.gate_n.send(()).unwrap();
        nhc_to_complete(&mut r, t);
        r.nhc(t, 2.0);
        r.wait_gate("nhc-phase2");
        let (_, mut old) = r.nhc_until_complete(t, 3.0);
        old.text_products = vec![("old".to_owned(), Vec::new())];
        let mut slot = None;
        nhc::install_bundle(&mut slot, old);
        r.has_bundle = true;
        // Refresh: the real production path admits phase two, which then
        // holds the worker at its gate.
        refresh_to_phase2_ready(&mut r, t, 1_000.0);
        let (fx, out) = r.nhc(t, 1_001.0);
        assert!(out.is_none());
        assert!(logs(&fx).contains("nhc_phase2_response"), "{}", logs(&fx));
        r.wait_gate("nhc-phase2");
        let fired = r.fired();
        let started = Instant::now();
        for _ in 0..1_000 {
            let (_, out) = r.nhc_frame(t, 1_002.0);
            assert!(out.is_none(), "nothing completes while the parse is gated");
        }
        assert!(started.elapsed() < Duration::from_secs(5), "frames blocked");
        assert_eq!(slot.as_ref().unwrap().text_products[0].0, "old");
        assert!(r.nhc.is_awaiting_phase2() && r.nf);
        assert_eq!(r.fired(), fired, "no refetch while parsing");
        // Release and apply exactly once; only now does the bundle change.
        r.gate_n.send(()).unwrap();
        let (fx, bundle) = r.nhc_until_complete(t, 1_003.0);
        assert_eq!(logs(&fx).matches("nhc_phase2_parse ").count(), 1);
        nhc::install_bundle(&mut slot, bundle);
        assert!(slot.as_ref().unwrap().text_products.is_empty());
        assert_eq!(count_seen(&r, "nhc-phase2:"), 2, "one parse per cycle");
        assert_eq!(r.fired(), fired);
        let _ = r.gate_n.send(());
    }

    #[test]
    fn buffered_phase2_result_is_applied_once_on_the_disconnect_edge() {
        let mut r = rig(true);
        let t = r.t0;
        nhc_to_complete(&mut r, t);
        let fired = r.fired();
        // The worker is sequential, so once phase two holds its gate every
        // earlier job's sink writes are done: drop them, then the first write
        // after release is made after phase two's result was sent.
        let sig = r.sig.take().unwrap();
        r.nhc(t, 2.0);
        r.wait_gate("nhc-phase2");
        while sig.try_recv().is_ok() {}
        r.gate_n.send(()).unwrap();
        sig.recv_timeout(Duration::from_secs(10))
            .expect("worker never published");
        r.bg.kill_parse_worker_for_test();
        {
            let d = r.frame.drain(&mut r.bg);
            assert!(d.disconnected, "buffered results come with the edge");
            let phase2 = d
                .results
                .iter()
                .filter(|p| matches!(p.result, Ok(ParsedData::NhcPhase2(_))))
                .count();
            assert_eq!(phase2, 1);
            let mut fx = Vec::new();
            for p in d.results {
                if let Ok(f) = r.frame.apply_nhc(&mut r.nhc, &mut r.net, p) {
                    fx.extend(f);
                }
            }
            // Recovery runs after the apply and must not readmit the input.
            let sup = r.frame.supervise(
                true,
                &mut r.bg,
                &mut r.adeck,
                &mut r.net,
                &mut r.nhc,
                &mut r.bf,
                &mut r.af,
                &mut r.nf,
                t,
                2.0,
            );
            assert!(!logs(&sup).contains("nhc_phase2"), "{}", logs(&sup));
            let _ = fx;
        }
        assert!(r.frame.nhc_phase2_owner.is_none() && r.frame.nhc_phase2_inflight.is_none());
        assert!(r.frame.pending_nhc_phase2.is_none());
        let (_, bundle) = r.nhc_until_complete(t, 3.0);
        assert_eq!(
            bundle.layer_state.gis.outcome,
            crate::nhc::LayerOutcome::Absent
        );
        assert_eq!(
            count_seen(&r, "nhc-phase2:"),
            1,
            "applied, never readmitted"
        );
        assert_eq!(r.fired(), fired);
        assert!(!r.nf);
    }

    #[test]
    fn full_queue_parks_the_same_phase2_input_then_admits_it_once() {
        let mut r = rig(true);
        let t = r.t0;
        r.gate_n.send(()).unwrap();
        nhc_to_complete(&mut r, t);
        let fired = r.fired();
        let now = r.t0;
        let req = |g: u64, n: usize| ParseRequest {
            generation: g,
            payload: ParsePayload::Alerts(format!("fill{n}")),
            submitted_at: now,
        };
        // The metadata job has already run; the first filler holds the worker.
        r.wait_seen(1);
        assert!(r.bg.try_submit_parse(req(900, 0)).is_ok());
        r.wait_gate("a-gate");
        let mut filler = 1usize;
        loop {
            match r.bg.try_submit_parse(req(900 + filler as u64, filler)) {
                Ok(()) => filler += 1,
                Err(ParseSubmitError::Full(_)) => break,
                Err(ParseSubmitError::Closed(_)) => panic!("worker closed"),
            }
            assert!(filler < 20);
        }
        let (fx, out) = r.nhc(t, 2.0);
        assert!(out.is_none());
        assert!(logs(&fx).contains("nhc_phase2_parse_queue_full"));
        let (parked, readmitted) = r.frame.pending_nhc_phase2.clone().expect("parked");
        assert!(!readmitted && r.frame.nhc_phase2_owner.is_none());
        for _ in 0..10 {
            let (fx, _) = r.nhc(t, 2.0);
            assert!(fx.is_empty(), "repeat Full is silent: {fx:?}");
        }
        assert_eq!(count_seen(&r, "nhc-phase2:"), 0);
        assert_eq!(r.fired(), fired, "no refetch while Full");
        for _ in 0..filler + 2 {
            r.gate_a.send(()).unwrap();
        }
        let mut admitted = false;
        for _ in 0..2_000 {
            let (_, out) = r.nhc_frame(t, 3.0);
            assert!(out.is_none() || admitted);
            if r.frame.nhc_phase2_owner.is_some() {
                admitted = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(admitted, "parked input never admitted");
        let (inflight, _) = r.frame.nhc_phase2_inflight.clone().unwrap();
        assert!(Arc::ptr_eq(&parked, &inflight), "exact same payload");
        let (_, _) = r.nhc_until_complete(t, 4.0);
        assert_eq!(count_seen(&r, "nhc-phase2:"), 1, "admitted exactly once");
        assert_eq!(r.fired(), fired);
    }

    #[test]
    fn closed_between_availability_and_submit_reparks_the_same_phase2_input() {
        let mut r = rig(true);
        let t = r.t0;
        r.gate_n.send(()).unwrap();
        nhc_to_complete(&mut r, t);
        let (fired, cycle) = (r.fired(), r.nhc.cycle());
        let join = r.bg.take_parse_join_for_test();
        let handle = r.rt.handle().clone();
        r.bg.set_pre_submit_hook(Box::new(move || {
            join.abort();
            assert!(handle.block_on(join).unwrap_err().is_cancelled());
        }));
        // Availability says Accepting; the submit then finds the worker closed.
        let (fx, out) = r.nhc(t, 2.0);
        assert!(out.is_none());
        assert!(fx.is_empty(), "Closed parks silently: {fx:?}");
        assert!(r.frame.nhc_phase2_owner.is_none());
        let (parked, readmitted) = r.frame.pending_nhc_phase2.clone().expect("parked");
        assert!(!readmitted, "never admitted, so not a closure retry");
        let mut tt = t;
        let mut toasts = 0;
        let mut admitted = false;
        for i in 0..50 {
            let (fx, out) = r.nhc_frame(tt, 3.0 + f64::from(i));
            toasts += fx.iter().filter(|e| **e == FrameEffect::Toast).count();
            assert!(out.is_none(), "must not finish unparsed");
            if r.frame.nhc_phase2_owner.is_some() {
                admitted = true;
                break;
            }
            tt += Duration::from_secs(31);
        }
        assert!(admitted, "parked input never admitted after restart");
        let (inflight, _) = r.frame.nhc_phase2_inflight.clone().unwrap();
        assert!(Arc::ptr_eq(&parked, &inflight), "exact same payload");
        assert_eq!((r.fired(), r.nhc.cycle()), (fired, cycle));
        let (fx, _) = r.nhc_until_complete(tt, 100.0);
        toasts += fx.iter().filter(|e| **e == FrameEffect::Toast).count();
        assert_eq!(toasts, 0);
        assert_eq!(count_seen(&r, "nhc-phase2:"), 1, "parsed exactly once");
        assert_eq!(r.fired(), fired);
    }

    /// Burn the restart budget, then run phase one on the last good worker.
    fn burn_restarts(r: &mut Rig) -> Instant {
        let mut tt = r.t0;
        for _ in 0..3 {
            let fx = r.kill_and_supervise(tt);
            assert!(logs(&fx).contains("restarted"));
            tt += Duration::from_secs(31);
        }
        tt
    }

    fn assert_terminal_settles_once(r: &mut Rig, tt: Instant, kill_fx: Vec<FrameEffect>) {
        let fired = r.fired();
        assert!(logs(&kill_fx).contains("parse_worker_failed"));
        assert_eq!(r.avail(), ParseAvailability::Terminal);
        let mut toasts = kill_fx.iter().filter(|e| **e == FrameEffect::Toast).count();
        let (fx, bundle) = r.nhc_until_complete(tt, 2.0);
        toasts += fx.iter().filter(|e| **e == FrameEffect::Toast).count();
        assert_eq!(toasts, 1, "exactly one terminal toast");
        assert_eq!(
            bundle.layer_state.gis.outcome,
            crate::nhc::LayerOutcome::Absent
        );
        assert!(!r.nf && !r.nhc.is_fetching());
        assert!(r.frame.nhc_phase2_owner.is_none() && r.frame.pending_nhc_phase2.is_none());
        for i in 0..1_000 {
            let (fx, out) = r.nhc_frame(tt, 1e6 + f64::from(i));
            assert!(out.is_none() && !fx.contains(&FrameEffect::Toast));
        }
        assert_eq!(r.fired(), fired, "terminal never refetches");
    }

    #[test]
    fn terminal_with_parked_phase2_input_settles_once_without_parsing() {
        let mut r = rig(true);
        let tt = burn_restarts(&mut r);
        nhc_to_complete(&mut r, tt);
        let fx = r.kill_and_supervise(tt);
        assert_terminal_settles_once(&mut r, tt, fx);
        assert_eq!(count_seen(&r, "nhc-phase2:"), 0, "never parsed");
        let _ = r.gate_n.send(());
    }

    #[test]
    fn terminal_with_inflight_phase2_input_settles_once_without_refetch() {
        let mut r = rig(true);
        let tt = burn_restarts(&mut r);
        phase2_in_flight(&mut r, tt);
        let fx = r.kill_and_supervise(tt);
        assert_terminal_settles_once(&mut r, tt, fx);
        assert_eq!(count_seen(&r, "nhc-phase2:"), 1, "never resubmitted");
        for _ in 0..3 {
            let _ = r.gate_n.send(());
        }
    }

    #[test]
    fn terminal_queued_nhc_error_is_quiet_single_toast() {
        let mut r = rig(false);
        let mut t = r.t0;
        for _ in 0..3 {
            r.kill_and_supervise(t);
            t += std::time::Duration::from_secs(31);
        }
        r.nhc(t, 1.0);
        r.net.respond(
            nhc::NET_ID_CURRENT_STORMS,
            NetPoll::Done(Ok(b"{}".to_vec())),
        );
        r.nhc(t, 1.0);
        assert_eq!(r.frame.nhc_owner, Some(1));
        // The parse failure is queued on the state machine, then the worker
        // is exhausted in the same frame.
        assert!(r.frame.claim_nhc(1));
        r.nhc.reject_metadata("boom".into());
        let fx = r.kill_and_supervise(t);
        assert_eq!(fx.iter().filter(|e| **e == FrameEffect::Toast).count(), 1);
        assert!(r.nf, "queued error is still owned by the cycle");
        let (fx, out) = r.nhc(t, 2.0);
        assert!(out.is_none(), "no second Err/toast for the caller");
        assert!(logs(&fx).contains("nhc_error_suppressed"), "{}", logs(&fx));
        assert!(!r.nf && !r.nhc.is_fetching());
        let fired = r.fired();
        assert!(r.nhc(t, 1e6).1.is_none());
        assert_eq!(r.fired(), fired);
    }

    const AL: &str = "al092026";
    const AL_ID: &str = "nhc-adeck-al092026";

    fn ids(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    /// What the production drain loop in `main.rs` would apply.
    #[derive(Default, Debug)]
    struct Applied {
        borders: Vec<u64>,
        alerts: Vec<u64>,
        nhc: Vec<u64>,
        adeck: Vec<(u64, InsertOutcome)>,
        stale: Vec<u64>,
    }

    impl Rig {
        fn adeck_frame(&mut self, active: &[String]) -> Vec<FrameEffect> {
            let a = self.avail();
            let now = self.clock.now();
            self.frame.adeck_step(
                &self.bg,
                &mut self.adeck,
                &mut self.net,
                active,
                now,
                a,
                now,
            )
        }
        /// Claim/apply exactly as the `main.rs` match arms do.
        fn apply(&mut self, results: Vec<ParseResult>) -> Applied {
            let mut out = Applied::default();
            for p in results {
                let g = p.generation;
                match p.result {
                    Ok(ParsedData::Borders(_)) if self.frame.claim_borders(g) => {
                        out.borders.push(g)
                    }
                    Ok(ParsedData::Alerts(_)) if self.frame.claim_alerts(g) => out.alerts.push(g),
                    Ok(ParsedData::NhcMetadata(_)) if self.frame.claim_nhc(g) => out.nhc.push(g),
                    Ok(ParsedData::ADeck(guidance)) => {
                        match adeck_fetch::apply_parse_result(
                            &mut self.adeck,
                            &mut self.store,
                            g,
                            guidance,
                            1_000,
                        ) {
                            Some(o) => out.adeck.push((g, o)),
                            None => out.stale.push(g),
                        }
                    }
                    _ => out.stale.push(g),
                }
            }
            out
        }
        fn drain_n(&mut self, n: usize) -> Vec<ParseResult> {
            let mut got = Vec::new();
            for _ in 0..500 {
                got.extend(self.frame.drain(&mut self.bg).results);
                if got.len() >= n {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            got
        }
        fn wait_seen(&self, n: usize) {
            for _ in 0..500 {
                if self.seen.lock().unwrap().len() >= n {
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!("worker never saw {n} payloads");
        }
    }

    fn respond_text(r: &mut Rig, id: &str, body: &str) {
        r.net
            .respond(id, NetPoll::Done(Ok(body.as_bytes().to_vec())));
    }

    #[test]
    fn healthy_full_queue_keeps_every_payload_then_admits_the_same_bytes_once() {
        let mut r = rig(true);
        let now = r.t0;
        let active = ids(&[AL]);
        let req = |g: u64, n: usize| ParseRequest {
            generation: g,
            payload: ParsePayload::Alerts(format!("fill{n}")),
            submitted_at: now,
        };
        // The gated first filler occupies the worker; the rest fill the queue.
        assert!(r.bg.try_submit_parse(req(900, 0)).is_ok());
        r.wait_seen(1);
        let mut filler = 1usize;
        loop {
            match r.bg.try_submit_parse(req(900 + filler as u64, filler)) {
                Ok(()) => filler += 1,
                Err(ParseSubmitError::Full(_)) => break,
                Err(ParseSubmitError::Closed(_)) => panic!("worker closed"),
            }
            assert!(filler < 20);
        }
        assert!(!r.bg.parse_queue_has_capacity());
        assert_eq!(r.avail(), ParseAvailability::Accepting);

        r.borders(now);
        for (id, body) in [
            (borders::NET_ID_STATES, "S1"),
            (borders::NET_ID_COAST, "C1"),
            (borders::NET_ID_COUNTRY, "K1"),
        ] {
            respond_text(&mut r, id, body);
        }
        let fx = r.borders(now);
        assert!(logs(&fx).contains("borders_parse_queue_full"));
        r.alerts(now, 100.0);
        respond_text(&mut r, alerts::NET_ID, "A1");
        let fx = r.alerts(now, 100.0);
        assert!(logs(&fx).contains("alerts_parse_queue_full"));
        r.nhc(now, 100.0);
        respond_text(&mut r, nhc::NET_ID_CURRENT_STORMS, "{\"activeStorms\":[7]}");
        let (fx, out) = r.nhc(now, 100.0);
        assert!(out.is_none());
        assert!(logs(&fx).contains("nhc_metadata_parse_queue_full"));
        r.adeck_frame(&active);
        r.net.respond(AL_ID, NetPoll::Done(Ok(vec![1, 2, 3])));
        r.adeck_frame(&active);
        assert_eq!(r.adeck.status(AL), SlotStatus::Parsing, "Downloaded, held");
        assert!(!r.adeck.has_parsing());
        let parked_fired = r.fired();
        assert!(r.frame.pending_borders.is_some());
        assert!(r.frame.pending_alerts.is_some());
        assert!(r.frame.pending_nhc.is_some());
        for _ in 0..100 {
            let mut all = r.borders(now);
            all.extend(r.alerts(now, 100.0));
            all.extend(r.nhc(now, 100.0).0);
            all.extend(r.adeck_frame(&active));
            assert!(all.is_empty(), "repeat Full is silent: {all:?}");
        }
        assert_eq!(r.fired(), parked_fired, "no refetch while Full");
        assert_eq!(r.frame.next_generation(), 1, "Full burns no number");
        assert!(r.frame.borders_owner.is_none() && r.frame.alerts_owner.is_none());
        assert!(r.frame.nhc_owner.is_none());
        assert_eq!(r.adeck.parsing_generation(), None);
        assert_eq!(r.frame.health(), ParseWorkerHealth::Healthy);

        // Open the gates: fillers + alerts + a-deck share one, borders the other.
        for _ in 0..filler + 2 {
            r.gate_a.send(()).unwrap();
        }
        r.gate_b.send(()).unwrap();
        let mut got = Vec::new();
        for _ in 0..500 {
            got.extend(r.frame.drain(&mut r.bg).results);
            r.borders(now);
            r.alerts(now, 100.0);
            r.nhc(now, 100.0);
            r.adeck_frame(&active);
            if got.len() >= filler + 4 {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(got.len(), filler + 4);
        assert!(r.frame.pending_borders.is_none());
        assert!(r.frame.pending_alerts.is_none());
        assert!(r.frame.pending_nhc.is_none());
        assert_eq!(r.fired(), parked_fired, "admitted without any refetch");
        let seen = r.seen.lock().unwrap().clone();
        for want in [
            "borders:S1",
            "alerts:A1",
            "nhc:{\"activeStorms\":[7]}",
            "adeck:al092026:[1, 2, 3]",
        ] {
            assert_eq!(seen.iter().filter(|s| *s == want).count(), 1, "{want}");
        }
        let owners = (
            r.frame.borders_owner.unwrap(),
            r.frame.alerts_owner.unwrap(),
            r.frame.nhc_owner.unwrap(),
        );
        let applied = r.apply(got);
        assert_eq!(applied.borders, [owners.0]);
        assert_eq!(applied.alerts, [owners.1]);
        assert_eq!(applied.nhc, [owners.2]);
        assert_eq!(applied.adeck.len(), 1);
        assert_eq!(applied.adeck[0].1, InsertOutcome::Replaced);
        assert_eq!(applied.stale.len(), filler, "fillers are stale");
    }

    #[test]
    fn adeck_closed_admission_rolls_back_download_then_admits_same_bytes() {
        let mut r = rig(false);
        let active = ids(&[AL]);
        r.adeck_frame(&active);
        assert_eq!(r.fired(), 1);
        r.net.respond(AL_ID, NetPoll::Done(Ok(vec![1, 2, 3])));
        // Close the worker after the open check, right before `try_send`.
        let join = r.bg.take_parse_join_for_test();
        let handle = r.rt.handle().clone();
        r.bg.set_pre_submit_hook(Box::new(move || {
            join.abort();
            assert!(handle.block_on(join).unwrap_err().is_cancelled());
        }));
        let fx = r.adeck_frame(&active);
        assert!(fx.is_empty(), "Closed rolls back silently: {fx:?}");
        assert!(!r.adeck.has_parsing());
        assert_eq!(r.adeck.status(AL), SlotStatus::Parsing, "bytes retained");
        assert_eq!(r.frame.next_generation(), 1);
        assert_eq!(r.frame.health(), ParseWorkerHealth::Healthy);
        assert!(r.seen.lock().unwrap().is_empty());
        // Nothing is outstanding, so recovery restarts without blaming a-deck.
        let (d, fx) = r.supervise(r.clock.now(), 100.0);
        assert!(d.disconnected);
        assert!(logs(&fx).contains("outstanding="), "{}", logs(&fx));
        assert!(!logs(&fx).contains("adeck"), "{}", logs(&fx));
        assert!(logs(&fx).contains("parse_worker_restarted"));
        let fx = r.adeck_frame(&active);
        assert!(logs(&fx).contains("adeck_response generation=1"));
        assert_eq!(r.fired(), 1, "no second download");
        let got = r.drain_n(1);
        let applied = r.apply(got);
        assert_eq!(applied.adeck, [(1, InsertOutcome::Replaced)]);
        assert_eq!(
            r.seen.lock().unwrap().as_slice(),
            ["adeck:al092026:[1, 2, 3]"]
        );
    }

    #[test]
    fn adeck_loss_before_watchdog_backs_off_exactly_and_isolates_old_worker() {
        let mut r = rig(true);
        let active = ids(&[AL]);
        let old = StormGuidance {
            storm_id: AL.to_owned(),
            init: 2026100900,
            has_official: true,
            tracks: Vec::new(),
            intensity: Vec::new(),
            fetched_at_unix: 5,
        };
        assert_eq!(r.store.insert(old.clone(), 5), InsertOutcome::Replaced);
        let rev = r.store.revision();
        r.adeck_frame(&active);
        r.net.respond(AL_ID, NetPoll::Done(Ok(vec![1, 2, 3])));
        r.adeck_frame(&active);
        assert_eq!(r.adeck.parsing_generation(), Some(1));
        r.wait_gate("a-gate");

        // Lost 10 s into a 60 s watchdog window.
        r.clock.advance(Duration::from_secs(10));
        r.bg.kill_parse_worker_for_test();
        let (d, fx) = r.supervise(r.clock.now(), 100.0);
        assert!(d.disconnected && d.results.is_empty());
        assert!(logs(&fx).contains("outstanding=adeck"), "{}", logs(&fx));
        assert!(!fx.contains(&FrameEffect::Toast), "loss is quiet");
        let retry = Duration::from_secs_f64(adeck_fetch::backoff_secs(1));
        assert!(retry < Duration::from_secs_f64(adeck_fetch::PARSE_TIMEOUT_SECS));
        assert_eq!(
            r.adeck.status(AL),
            SlotStatus::Retrying {
                in_secs: retry.as_secs_f64().ceil() as u32
            }
        );
        assert_eq!(r.store.get(AL), Some(&old), "last good guidance kept");
        assert_eq!(r.store.revision(), rev);

        // Exactly at the deadline, not before, and never twice.
        r.clock.advance(retry - Duration::from_millis(1));
        for _ in 0..100 {
            assert!(r.adeck_frame(&active).is_empty());
        }
        assert_eq!(r.fired(), 1, "no fetch before the deadline");
        r.clock.advance(Duration::from_millis(1));
        for _ in 0..100 {
            assert!(r.adeck_frame(&active).is_empty());
        }
        assert_eq!(r.fired(), 2, "exactly one retry fetch");
        // Past the old watchdog horizon the lost generation changes nothing.
        // The reply is already available, so the poll wins over any timeout.
        r.net.respond(AL_ID, NetPoll::Done(Ok(vec![9])));
        r.clock.advance(Duration::from_secs(120));
        r.adeck_frame(&active);
        assert_eq!(r.fired(), 2);

        // The old worker's blocked job finishes into a dead channel.
        assert_eq!(r.adeck.parsing_generation(), Some(2));
        r.gate_a.send(()).unwrap();
        for _ in 0..30 {
            let d = r.frame.drain(&mut r.bg);
            assert!(d.results.is_empty() && !d.disconnected, "old worker leaked");
            std::thread::sleep(Duration::from_millis(10));
        }
        let ghost = StormGuidance {
            init: 2026100999,
            ..old.clone()
        };
        assert!(
            adeck_fetch::apply_parse_result(&mut r.adeck, &mut r.store, 1, ghost, 9).is_none(),
            "old generation is not owned"
        );
        assert_eq!(r.store.get(AL), Some(&old));
        r.gate_a.send(()).unwrap();
        let got = r.drain_n(1);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].generation, 2);
        let applied = r.apply(got);
        assert_eq!(applied.adeck, [(2, InsertOutcome::Replaced)]);
        assert_eq!(r.store.get(AL).unwrap().init, 2026100912);
    }

    #[test]
    fn healthy_foreign_and_disabled_generations_never_claim() {
        let mut r = rig(false);
        let now = r.t0;
        let active = ids(&[AL]);
        r.borders(now);
        r.respond_borders();
        r.borders(now);
        r.alerts(now, 100.0);
        respond_text(&mut r, alerts::NET_ID, "{}");
        r.alerts(now, 100.0);
        r.adeck_frame(&active);
        r.net.respond(AL_ID, NetPoll::Done(Ok(vec![4])));
        r.adeck_frame(&active);
        assert_eq!(r.frame.borders_owner, Some(1));
        assert_eq!(r.frame.alerts_owner, Some(2));
        assert_eq!(r.adeck.parsing_generation(), Some(3));
        let mut got = Vec::new();
        for (g, payload) in [
            (77, ParsePayload::Alerts("x".into())),
            (
                78,
                ParsePayload::Borders {
                    states: "a".into(),
                    coast: "b".into(),
                    country: "c".into(),
                },
            ),
            (
                79,
                ParsePayload::NhcMetadata {
                    storms: "{}".into(),
                    gis_cone: GisPhase1::NotSettled,
                    gis_track: GisPhase1::NotSettled,
                    gis_points: GisPhase1::NotSettled,
                    gis_ww: GisPhase1::NotSettled,
                },
            ),
        ] {
            let mut req = ParseRequest {
                generation: g,
                payload,
                submitted_at: now,
            };
            // The earlier jobs may still occupy the bounded queue.
            for _ in 0..500 {
                match r.bg.try_submit_parse(req) {
                    Ok(()) => break,
                    Err(ParseSubmitError::Full(back)) => {
                        req = back;
                        got.extend(r.frame.drain(&mut r.bg).results);
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(ParseSubmitError::Closed(_)) => panic!("worker closed"),
                }
            }
        }
        // Overlay switched off while the a-deck parse is outstanding.
        r.adeck.disable(&mut r.net);
        got.extend(r.drain_n(6 - got.len()));
        assert_eq!(got.len(), 6);
        let applied = r.apply(got);
        assert_eq!(applied.borders, [1]);
        assert_eq!(applied.alerts, [2]);
        assert!(applied.nhc.is_empty() && applied.adeck.is_empty());
        let mut stale = applied.stale.clone();
        stale.sort_unstable();
        assert_eq!(stale, [3, 77, 78, 79]);
        assert!(r.store.is_empty(), "disabled overlay stores nothing");
        assert!(r.frame.borders_owner.is_none() && r.frame.alerts_owner.is_none());
        // Re-enabling fetches fresh under a new generation.
        r.adeck_frame(&active);
        assert_eq!(r.fired(), 3 + 1 + 1 + 1);
    }

    #[test]
    fn terminal_edge_drops_same_frame_replies_and_never_fetches_again() {
        let mut r = rig(false);
        let mut t = r.t0;
        for _ in 0..3 {
            r.kill_and_supervise(t);
            t += Duration::from_secs(31);
        }
        let two = ids(&[AL, "ep182026"]);
        r.borders(t);
        r.alerts(t, 1.0);
        let a = r.avail();
        let now = r.clock.now();
        r.adeck
            .tick_after_parse_drain_with_availability(&two, &mut r.net, now, a);
        r.net.respond(AL_ID, NetPoll::Done(Ok(vec![1])));
        r.adeck
            .tick_after_parse_drain_with_availability(&two, &mut r.net, now, a);
        assert_eq!(r.adeck.status(AL), SlotStatus::Parsing, "Downloaded");
        assert_eq!(r.adeck.status("ep182026"), SlotStatus::Downloading);
        r.respond_borders();
        respond_text(&mut r, alerts::NET_ID, "{}");
        let fx = r.kill_and_supervise(t);
        assert_eq!(fx.iter().filter(|e| **e == FrameEffect::Toast).count(), 1);
        assert_eq!(r.avail(), ParseAvailability::Terminal);
        for id in [
            borders::NET_ID_STATES,
            borders::NET_ID_COAST,
            borders::NET_ID_COUNTRY,
            alerts::NET_ID,
            "nhc-adeck-ep182026",
        ] {
            assert!(r.net.cancelled.contains(&id.to_owned()), "{id}");
        }
        assert!(!r.bf && !r.af);
        let fired = r.fired();
        for i in 0..1000 {
            let mono = 1e6 + f64::from(i);
            for id in [
                borders::NET_ID_STATES,
                borders::NET_ID_COAST,
                borders::NET_ID_COUNTRY,
                alerts::NET_ID,
                AL_ID,
            ] {
                respond_text(&mut r, id, "late");
            }
            assert!(r.borders(t).is_empty() && r.alerts(t, mono).is_empty());
            assert!(r.adeck_frame(&two).is_empty());
            assert!(r.frame.pending_borders.is_none() && r.frame.pending_alerts.is_none());
            assert!(!r.adeck.has_parsing());
        }
        assert_eq!(r.fired(), fired, "no fetch after the terminal edge");
        assert_eq!(r.adeck.status(AL), SlotStatus::Unavailable);
        assert_eq!(r.adeck.status("ep182026"), SlotStatus::Unavailable);
        assert_eq!(r.frame.next_generation(), 1);
    }

    #[test]
    fn lost_alerts_generation_retries_at_exact_deadline_once() {
        let mut r = rig(true);
        let now = r.t0;
        r.alerts(now, 100.0);
        respond_text(&mut r, alerts::NET_ID, "{}");
        r.alerts(now, 100.0);
        assert_eq!(r.frame.alerts_owner, Some(1));
        r.wait_gate("a-gate");
        r.bg.kill_parse_worker_for_test();
        let (_, fx) = r.supervise(now, 100.0);
        assert!(logs(&fx).contains("outstanding=alerts"));
        assert!(!fx.contains(&FrameEffect::Toast));
        assert_eq!(r.frame.alerts_retry_at, 100.0 + LOST_RETRY.as_secs_f64());
        let fired = r.fired();
        for _ in 0..100 {
            assert!(r.alerts(now, 129.999).is_empty());
        }
        assert_eq!(r.fired(), fired, "quiet until the deadline");
        for _ in 0..100 {
            assert!(r.alerts(now, 130.0).is_empty(), "no toast");
        }
        assert_eq!(r.fired(), fired + 1, "one retry, then in flight");
    }

    /// Worker closed after the frame's availability snapshot: every step is
    /// handed the stale `Accepting` value but must not start new HTTP.
    #[test]
    fn mid_frame_close_starts_no_http_and_never_refires_after_restart() {
        let mut r = rig(false);
        let now = r.t0;
        let active = ids(&[AL]);
        r.bg.kill_parse_worker_for_test();
        assert_eq!(r.avail(), ParseAvailability::Unavailable);
        let stale = ParseAvailability::Accepting;
        r.frame
            .borders_step(&r.bg, &mut r.net, false, &mut r.bf, stale, now, 1_000.0);
        r.frame.alerts_step(
            &r.bg,
            &mut r.net,
            false,
            &mut r.af,
            &mut r.last_alert,
            stale,
            now,
            1_000.0,
        );
        r.frame.nhc_step(
            &r.bg,
            &mut r.nhc,
            &mut r.net,
            false,
            &mut r.nf,
            &mut r.last_nhc,
            300.0,
            stale,
            now,
            1_000.0,
        );
        r.frame
            .adeck_step(&r.bg, &mut r.adeck, &mut r.net, &active, now, stale, now);
        assert_eq!(r.fired(), 0, "no request started: {:?}", r.net.fired);
        assert!(!r.bf && !r.af && !r.nf);
        assert_eq!(r.adeck.status(AL), SlotStatus::Idle);
        // After recovery each consumer starts exactly once and never again.
        r.supervise(now, 1_000.0);
        assert_eq!(r.avail(), ParseAvailability::Accepting);
        for _ in 0..5 {
            r.borders(now);
            r.alerts(now, 1_000.0);
            r.nhc(now, 1_000.0);
            r.adeck_frame(&active);
        }
        let mut ids: Vec<&str> = r.net.fired.iter().map(|(id, _)| id.as_str()).collect();
        let started = ids.len();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), started, "one start each: {ids:?}");
        for want in [borders::NET_ID_STATES, alerts::NET_ID, AL_ID] {
            assert!(ids.contains(&want), "{want} started: {ids:?}");
        }
    }

    #[test]
    fn a_deck_in_flight_poll_continues_when_worker_closes_mid_frame() {
        let mut r = rig(false);
        let active = ids(&[AL]);
        r.adeck_frame(&active);
        assert_eq!(r.fired(), 1);
        r.bg.kill_parse_worker_for_test();
        r.net.respond(AL_ID, NetPoll::Done(Ok(vec![7])));
        let now = r.clock.now();
        r.frame.adeck_step(
            &r.bg,
            &mut r.adeck,
            &mut r.net,
            &active,
            now,
            ParseAvailability::Accepting,
            now,
        );
        assert_eq!(r.adeck.status(AL), SlotStatus::Parsing, "reply still taken");
        assert_eq!(r.fired(), 1);
    }

    #[test]
    fn borders_fetch_error_retries_every_thirty_seconds_but_initial_is_immediate() {
        let mut r = rig(false);
        let now = r.t0;
        r.borders_at(now, 5.0);
        assert_eq!(r.fired(), 3, "initial fetch is immediate");
        for id in [
            borders::NET_ID_STATES,
            borders::NET_ID_COAST,
            borders::NET_ID_COUNTRY,
        ] {
            r.net.respond(id, NetPoll::Done(Err("boom".to_owned())));
        }
        let fx = r.borders_at(now, 6.0);
        assert!(logs(&fx).contains("border fetch failed"));
        assert!(fx.contains(&FrameEffect::Toast));
        assert!(!r.bf);
        assert_eq!(r.fired(), 3, "not refired the same frame");
        for _ in 0..100 {
            assert!(r.borders_at(now, 35.999).is_empty());
        }
        assert_eq!(r.fired(), 3, "paced");
        r.borders_at(now, 36.0);
        assert_eq!(r.fired(), 6, "exactly one retry at +30 s");
        assert!(r.bf);
        for _ in 0..100 {
            r.borders_at(now, 36.0);
        }
        assert_eq!(r.fired(), 6);
    }

    #[test]
    fn lost_borders_refetch_stays_immediate_despite_error_pacing() {
        let mut r = rig(true);
        let now = r.t0;
        r.borders_at(now, 5.0);
        r.respond_borders();
        r.borders_at(now, 5.0);
        r.wait_gate("borders");
        r.bg.kill_parse_worker_for_test();
        r.supervise(now, 5.0);
        let fired = r.fired();
        let fx = r.borders_at(now, 5.0);
        assert!(logs(&fx).contains("borders_refetch_lost"));
        assert_eq!(r.fired(), fired + 3, "one immediate refetch");
        assert!(r.frame.borders_error_retry_at.is_none());
    }

    #[test]
    fn alerts_fetch_error_retries_30s_unloaded_but_loaded_keeps_120s_cadence() {
        for loaded in [false, true] {
            let mut r = rig(false);
            let now = r.t0;
            let step = |r: &mut Rig, mono: f64| {
                let a = r.avail();
                r.frame.alerts_step(
                    &r.bg,
                    &mut r.net,
                    loaded,
                    &mut r.af,
                    &mut r.last_alert,
                    a,
                    now,
                    mono,
                )
            };
            // A loaded overlay's first poll waits out the interval.
            let start = if loaded { 500.0 } else { 5.0 };
            step(&mut r, start);
            assert_eq!(r.fired(), 1, "loaded={loaded}: first fetch");
            r.net
                .respond(alerts::NET_ID, NetPoll::Done(Err("boom".to_owned())));
            let fx = step(&mut r, start + 1.0);
            assert!(logs(&fx).contains("alert fetch failed"));
            assert!(fx.contains(&FrameEffect::Toast));
            // Unloaded retries at +31 s; loaded waits the full interval
            // (measured from the failed fetch's start).
            let wait = if loaded {
                alerts::POLL_INTERVAL.as_secs_f64() + 0.001
            } else {
                31.0
            };
            for _ in 0..100 {
                step(&mut r, start + wait - 0.002);
            }
            assert_eq!(r.fired(), 1, "loaded={loaded}: paced");
            for _ in 0..100 {
                step(&mut r, start + wait);
            }
            assert_eq!(r.fired(), 2, "loaded={loaded}: exactly one retry");
        }
    }

    #[test]
    fn exhaust_helper_is_consistent() {
        let mut r = rig(false);
        let fx = exhaust(&mut r);
        assert!(logs(&fx).contains("parse_worker_failed"));
    }
}
