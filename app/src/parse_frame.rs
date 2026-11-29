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
    ParseSubmitError, ParseSupervisor, ParseWorkerHealth, RecoveryAction,
};
use crate::borders;
use crate::net_port::NetPort;
use crate::nhc::{NhcFetchState, NhcMetadataBodies, NhcPoll};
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
    pub pending_borders: Option<BorderBodies>,
    pub pending_alerts: Option<String>,
    pub pending_nhc: Option<NhcMetadataBodies>,
    pub borders_lost_refetch: bool,
    pub alerts_retry_at: f64,
    pub nhc_retry_at: f64,
    full_logged: [bool; 4],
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
            pending_borders: None,
            pending_alerts: None,
            pending_nhc: None,
            borders_lost_refetch: false,
            alerts_retry_at: 0.0,
            nhc_retry_at: 0.0,
            full_logged: [false; 4],
        }
    }

    pub fn next_generation(&self) -> u64 {
        self.next_generation
    }

    pub fn availability(&self, bg: &BackgroundWorkers) -> ParseAvailability {
        self.supervisor.availability(bg)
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
                self.full_logged = [false; 4];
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
    pub fn borders_step(
        &mut self,
        bg: &BackgroundWorkers,
        net: &mut impl NetPort,
        loaded: bool,
        fired: &mut bool,
        avail: ParseAvailability,
        now: Instant,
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
        {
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
        if !*fired
            && self.alerts_owner.is_none()
            && self.pending_alerts.is_none()
            && avail == ParseAvailability::Accepting
            && mono >= self.alerts_retry_at
            && (!loaded || mono - *last_poll > alerts::POLL_INTERVAL.as_secs() as f64)
        {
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
        if !*fired
            && self.nhc_owner.is_none()
            && self.pending_nhc.is_none()
            && avail == ParseAvailability::Accepting
            && mono >= self.nhc_retry_at
            && (!has_bundle || mono - *last_poll > refresh_secs)
        {
            nhc_state.start_with(net);
            *fired = true;
            *last_poll = mono;
        }
        (fx, out)
    }

    /// A-deck: availability-gated tick, then one parse admission.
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
        if adeck
            .tick_after_parse_drain_with_availability(active, net, cutoff, avail)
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
