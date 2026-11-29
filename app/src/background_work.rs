//! CPU-bound startup work kept off the Macroquad render thread.
//!
//! Requests and results contain owned, `Send` data only.  The bounded queues
//! provide back-pressure and generations let the UI discard superseded work
//! without ever waiting for a worker to finish.

use crate::alerts::{self, Alert};
use crate::borders::{self, Ring};
use crate::model::{Product, SweepData};
use crate::nhc::{self, StormMeta};
use crate::scope::{self, QcConfig, QcReport};
use std::collections::BTreeMap;
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::runtime::Handle;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

pub const FRAME_BUDGET: Duration = Duration::from_millis(16);
const BACKGROUND_WARN: Duration = Duration::from_millis(250);
const QUEUE_CAPACITY: usize = 4;

#[derive(Debug)]
pub enum SubmitError {
    Full,
    Closed,
}

/// Payload-preserving admission for the next consumer migration stage.
pub enum ParseSubmitError {
    Full(ParseRequest),
    Closed(ParseRequest),
}

/// Results are drained before disconnection is reported.
pub enum ParsePoll {
    Ready(ParseResult),
    Empty,
    Disconnected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParseWorkerHealth {
    Healthy,
    Waiting,
    Failed,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParseAvailability {
    Accepting,
    Unavailable,
    Terminal,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClosureEdge;
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryAction {
    Waiting,
    Restarted,
    Exhausted { first: bool },
}

const MAX_PARSE_RESTARTS: u32 = 3;
const PARSE_RESTART_MIN_INTERVAL: Duration = Duration::from_secs(30);

/// Deterministic supervisor; call `on_disconnected` only after draining.
pub struct ParseSupervisor {
    health: ParseWorkerHealth,
    restarts: u32,
    last_restart_at: Option<Instant>,
    episode_open: bool,
}

impl Default for ParseSupervisor {
    fn default() -> Self {
        Self {
            health: ParseWorkerHealth::Healthy,
            restarts: 0,
            last_restart_at: None,
            episode_open: false,
        }
    }
}

impl ParseSupervisor {
    pub fn health(&self) -> ParseWorkerHealth {
        self.health
    }

    pub fn on_disconnected(&mut self, _now: Instant) -> Option<ClosureEdge> {
        if self.episode_open || self.health == ParseWorkerHealth::Failed {
            return None;
        }
        self.episode_open = true;
        self.health = ParseWorkerHealth::Waiting;
        Some(ClosureEdge)
    }

    /// Restart only after the old result receiver has reported disconnection.
    pub fn try_restart(&mut self, workers: &mut BackgroundWorkers, now: Instant) -> RecoveryAction {
        if self.health == ParseWorkerHealth::Failed {
            return RecoveryAction::Exhausted { first: false };
        }
        if self.health != ParseWorkerHealth::Waiting {
            return RecoveryAction::Waiting;
        }
        if self.restarts >= MAX_PARSE_RESTARTS {
            self.health = ParseWorkerHealth::Failed;
            return RecoveryAction::Exhausted { first: true };
        }
        if self
            .last_restart_at
            .is_some_and(|t| now.saturating_duration_since(t) < PARSE_RESTART_MIN_INTERVAL)
        {
            return RecoveryAction::Waiting;
        }
        workers.restart_parse_worker();
        self.restarts += 1;
        self.last_restart_at = Some(now);
        self.health = ParseWorkerHealth::Healthy;
        self.episode_open = false;
        RecoveryAction::Restarted
    }

    pub fn availability(&self, workers: &BackgroundWorkers) -> ParseAvailability {
        match self.health {
            ParseWorkerHealth::Failed => ParseAvailability::Terminal,
            ParseWorkerHealth::Healthy if !workers.parse_admission_closed() => {
                ParseAvailability::Accepting
            }
            _ => ParseAvailability::Unavailable,
        }
    }
}

pub enum ImageSubmitError {
    Full(ImageDecodeRequest),
    Closed(ImageDecodeRequest),
}

fn map_submit<T>(error: mpsc::error::TrySendError<T>) -> SubmitError {
    match error {
        mpsc::error::TrySendError::Full(_) => SubmitError::Full,
        mpsc::error::TrySendError::Closed(_) => SubmitError::Closed,
    }
}

pub enum ParsePayload {
    Borders {
        states: String,
        coast: String,
        country: String,
    },
    Alerts(String),
    NhcMetadata {
        storms: String,
        gis_cone: nhc::GisPhase1,
        gis_track: nhc::GisPhase1,
        gis_points: nhc::GisPhase1,
        gis_ww: nhc::GisPhase1,
    },
    /// One whole NHC phase-two batch: raw KMZ and GIS bytes with provenance.
    NhcPhase2(Arc<nhc::NhcPhase2Input>),
    /// Gzipped ATCF a-deck body for one storm (spaghetti-models overlay).
    ADeck {
        storm_id: String,
        gz: Vec<u8>,
    },
}

impl ParsePayload {
    fn phase(&self) -> &'static str {
        match self {
            Self::Borders { .. } => "borders_parse",
            Self::Alerts(_) => "alerts_parse",
            Self::NhcMetadata { .. } => "nhc_metadata_parse",
            Self::NhcPhase2(_) => "nhc_phase2_parse",
            Self::ADeck { .. } => "adeck_parse",
        }
    }

    pub(crate) fn payload_size(&self) -> usize {
        match self {
            Self::Borders {
                states,
                coast,
                country,
            } => states.len() + coast.len() + country.len(),
            Self::Alerts(body) => body.len(),
            Self::NhcMetadata {
                storms,
                gis_cone,
                gis_track,
                gis_points,
                gis_ww,
            } => {
                let body = |g: &nhc::GisPhase1| match g {
                    nhc::GisPhase1::Body(body) => body.len(),
                    _ => 0,
                };
                storms.len() + body(gis_cone) + body(gis_track) + body(gis_points) + body(gis_ww)
            }
            Self::NhcPhase2(input) => {
                let gis: usize = input
                    .gis
                    .iter()
                    .map(|g| match g {
                        nhc::GisInput::Raw(bytes) => bytes.len(),
                        _ => 0,
                    })
                    .sum();
                let kmz: usize = input
                    .kmz
                    .iter()
                    .map(|(_, bytes)| bytes.as_ref().map_or(0, crate::net_port::NetBody::len))
                    .sum();
                gis + kmz
            }
            Self::ADeck { gz, .. } => gz.len(),
        }
    }
}

pub struct ParseRequest {
    pub generation: u64,
    pub payload: ParsePayload,
    pub submitted_at: Instant,
}

pub struct NhcMetadata {
    pub metas: Vec<StormMeta>,
    pub gis_cone: nhc::GisMeta,
    pub gis_track: nhc::GisMeta,
    pub gis_points: nhc::GisMeta,
    pub gis_ww: nhc::GisMeta,
}

pub enum ParsedData {
    Borders(Vec<Ring>),
    Alerts(Vec<Alert>),
    NhcMetadata(NhcMetadata),
    NhcPhase2(Box<nhc::NhcPhase2Output>),
    ADeck(crate::adeck::StormGuidance),
}

pub struct ParseResult {
    pub generation: u64,
    pub result: Result<ParsedData, String>,
    pub submitted_at: Instant,
    pub elapsed: Duration,
}

#[derive(Clone)]
pub struct OwnedQcConfig {
    pub tdbz_kernel_size: usize,
    pub cc_sweep: Option<SweepData>,
    pub cc_gate_enabled: bool,
    pub cc_gate_threshold: f32,
    pub refl_floor_enabled: bool,
    pub refl_floor_dbz: f32,
    pub vel_dealias_enabled: bool,
    pub vel_sd_censor_enabled: bool,
    pub vel_sd_threshold: f32,
    pub zdr_sweep: Option<SweepData>,
    pub phidp_sweep: Option<SweepData>,
    pub nonmet_fuzzy_enabled: bool,
    pub nonmet_threshold: f32,
    pub refl_gap_fill_enabled: bool,
    pub multi_scale_texture_enabled: bool,
    pub sun_spike_removal_enabled: bool,
}

impl OwnedQcConfig {
    fn as_borrowed(&self) -> QcConfig<'_> {
        QcConfig {
            tdbz_kernel_size: self.tdbz_kernel_size,
            cc_sweep: self.cc_sweep.as_ref(),
            cc_gate_enabled: self.cc_gate_enabled,
            cc_gate_threshold: self.cc_gate_threshold,
            refl_floor_enabled: self.refl_floor_enabled,
            refl_floor_dbz: self.refl_floor_dbz,
            vel_dealias_enabled: self.vel_dealias_enabled,
            vel_sd_censor_enabled: self.vel_sd_censor_enabled,
            vel_sd_threshold: self.vel_sd_threshold,
            zdr_sweep: self.zdr_sweep.as_ref(),
            phidp_sweep: self.phidp_sweep.as_ref(),
            nonmet_fuzzy_enabled: self.nonmet_fuzzy_enabled,
            nonmet_threshold: self.nonmet_threshold,
            refl_gap_fill_enabled: self.refl_gap_fill_enabled,
            multi_scale_texture_enabled: self.multi_scale_texture_enabled,
            sun_spike_removal_enabled: self.sun_spike_removal_enabled,
        }
    }
}

pub struct RasterRequest {
    pub generation: u64,
    pub site: String,
    pub product: Product,
    pub sweep: SweepData,
    pub qc: OwnedQcConfig,
    pub size_px: usize,
    pub max_range_km: f32,
    pub submitted_at: Instant,
}

pub struct RasterResult {
    pub generation: u64,
    pub site: String,
    pub product: Product,
    pub result: Result<(Vec<u8>, QcReport), String>,
    pub submitted_at: Instant,
    pub elapsed: Duration,
}

pub fn raster_result_is_current(
    result: &RasterResult,
    generation: u64,
    site: &str,
    product: Product,
    dirty: bool,
) -> bool {
    !dirty && result.generation == generation && result.site == site && result.product == product
}

pub struct ImageDecodeRequest {
    pub generation: u64,
    pub sequence: usize,
    pub key: String,
    pub bytes: Vec<u8>,
    pub submitted_at: Instant,
}

#[derive(Debug)]
pub struct DecodedImage {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

pub struct ImageDecodeResult {
    pub generation: u64,
    pub sequence: usize,
    pub key: String,
    pub result: Result<DecodedImage, String>,
    pub submitted_at: Instant,
    pub elapsed: Duration,
}

pub(crate) type ParseFn = Arc<dyn Fn(ParsePayload) -> Result<ParsedData, String> + Send + Sync>;
pub(crate) type ParseSink = Arc<Mutex<Box<dyn Write + Send>>>;

struct ParseWorkerParts {
    tx: mpsc::Sender<ParseRequest>,
    rx: mpsc::Receiver<ParseResult>,
    join: JoinHandle<()>,
}

pub struct BackgroundWorkers {
    handle: Handle,
    parse_fn: ParseFn,
    parse_sink: ParseSink,
    parse_join: JoinHandle<()>,
    parse_tx: mpsc::Sender<ParseRequest>,
    parse_rx: mpsc::Receiver<ParseResult>,
    #[cfg(test)]
    pre_submit_hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    raster_tx: mpsc::Sender<RasterRequest>,
    raster_rx: mpsc::Receiver<RasterResult>,
    image_tx: mpsc::Sender<ImageDecodeRequest>,
    image_rx: mpsc::Receiver<ImageDecodeResult>,
}

fn spawn_parse_worker(handle: &Handle, parse_fn: ParseFn, sink: ParseSink) -> ParseWorkerParts {
    let (parse_tx, mut parse_requests) = mpsc::channel::<ParseRequest>(QUEUE_CAPACITY);
    let (parse_results, parse_rx) = mpsc::channel(QUEUE_CAPACITY);
    let join = handle.spawn(async move {
        while let Some(request) = parse_requests.recv().await {
            let started = Instant::now();
            let generation = request.generation;
            let submitted_at = request.submitted_at;
            let phase = request.payload.phase();
            let payload_bytes = request.payload.payload_size();
            let parse_fn = Arc::clone(&parse_fn);
            let result = tokio::task::spawn_blocking(move || parse_fn(request.payload))
                .await
                .map_err(|e| format!("parse worker join: {e}"))
                .and_then(|r| r);
            let elapsed = started.elapsed();
            let _ = parse_results
                .send(ParseResult {
                    generation,
                    result,
                    submitted_at,
                    elapsed,
                })
                .await;
            if let Ok(mut sink) = sink.lock() {
                log_background(&mut *sink, phase, generation, elapsed, Some(payload_bytes));
            }
        }
    });

    ParseWorkerParts {
        tx: parse_tx,
        rx: parse_rx,
        join,
    }
}

impl BackgroundWorkers {
    pub fn new(handle: &Handle) -> Self {
        Self::with_parse_fn(
            handle,
            Arc::new(parse),
            Arc::new(Mutex::new(Box::new(std::io::stderr()))),
        )
    }

    pub(crate) fn with_parse_fn(handle: &Handle, parse_fn: ParseFn, parse_sink: ParseSink) -> Self {
        let ParseWorkerParts {
            tx: parse_tx,
            rx: parse_rx,
            join: parse_join,
        } = spawn_parse_worker(handle, Arc::clone(&parse_fn), Arc::clone(&parse_sink));

        let (raster_tx, mut raster_requests) = mpsc::channel::<RasterRequest>(QUEUE_CAPACITY);
        let (raster_results, raster_rx) = mpsc::channel(QUEUE_CAPACITY);
        handle.spawn(async move {
            while let Some(request) = raster_requests.recv().await {
                let started = Instant::now();
                let generation = request.generation;
                let submitted_at = request.submitted_at;
                let site = request.site.clone();
                let product = request.product;
                let _ = writeln!(std::io::stderr(), "startup phase=radar_raster_start generation={generation} site={site} product={product:?}");
                let result = tokio::task::spawn_blocking(move || {
                    Ok(scope::rasterize_with_report(
                        &request.sweep,
                        request.product,
                        request.size_px,
                        request.max_range_km,
                        &request.qc.as_borrowed(),
                    ))
                })
                .await
                .map_err(|e| format!("raster worker join: {e}"))
                .and_then(|r: Result<_, String>| r);
                let elapsed = started.elapsed();
                log_background(&mut std::io::stderr(), "radar_raster_finish", generation, elapsed, None);
                let _ = raster_results.send(RasterResult {
                    generation, site, product, result, submitted_at, elapsed,
                }).await;
            }
        });

        let (image_tx, mut image_requests) = mpsc::channel::<ImageDecodeRequest>(QUEUE_CAPACITY);
        let (image_results, image_rx) = mpsc::channel(QUEUE_CAPACITY);
        handle.spawn(async move {
            while let Some(request) = image_requests.recv().await {
                let started = Instant::now();
                let generation = request.generation;
                let sequence = request.sequence;
                let key = request.key.clone();
                let submitted_at = request.submitted_at;
                let result = tokio::task::spawn_blocking(move || decode_image(&request.bytes))
                    .await
                    .map_err(|e| format!("image worker join: {e}"))
                    .and_then(|r| r);
                let elapsed = started.elapsed();
                log_background(
                    &mut std::io::stderr(),
                    "nhc_image_decode",
                    generation,
                    elapsed,
                    None,
                );
                let _ = image_results
                    .send(ImageDecodeResult {
                        generation,
                        sequence,
                        key,
                        result,
                        submitted_at,
                        elapsed,
                    })
                    .await;
            }
        });

        Self {
            handle: handle.clone(),
            parse_fn,
            parse_sink,
            parse_join,
            parse_tx,
            parse_rx,
            #[cfg(test)]
            pre_submit_hook: Mutex::new(None),
            raster_tx,
            raster_rx,
            image_tx,
            image_rx,
        }
    }

    fn restart_parse_worker(&mut self) {
        let parts = spawn_parse_worker(
            &self.handle,
            Arc::clone(&self.parse_fn),
            Arc::clone(&self.parse_sink),
        );
        self.parse_tx = parts.tx;
        self.parse_rx = parts.rx;
        self.parse_join = parts.join;
    }

    /// Run `hook` once, right before the next `try_send` (after callers'
    /// availability checks have passed).
    #[cfg(test)]
    pub(crate) fn set_pre_submit_hook(&self, hook: Box<dyn FnOnce() + Send>) {
        *self.pre_submit_hook.lock().unwrap() = Some(hook);
    }

    /// Take the parse loop's join handle so a hook can abort and await it.
    #[cfg(test)]
    pub(crate) fn take_parse_join_for_test(&mut self) -> JoinHandle<()> {
        std::mem::replace(&mut self.parse_join, self.handle.spawn(async {}))
    }

    #[cfg(test)]
    pub(crate) fn kill_parse_worker_for_test(&mut self) {
        self.parse_join.abort();
        let join = std::mem::replace(&mut self.parse_join, self.handle.spawn(async {}));
        assert!(self.handle.block_on(join).unwrap_err().is_cancelled());
    }

    /// Next-stage admission API; returns the original request on failure.
    #[allow(clippy::result_large_err)]
    pub fn try_submit_parse(&self, request: ParseRequest) -> Result<(), ParseSubmitError> {
        #[cfg(test)]
        if let Some(hook) = self.pre_submit_hook.lock().unwrap().take() {
            hook();
        }
        self.parse_tx.try_send(request).map_err(|e| match e {
            mpsc::error::TrySendError::Full(r) => ParseSubmitError::Full(r),
            mpsc::error::TrySendError::Closed(r) => ParseSubmitError::Closed(r),
        })
    }
    /// Next-stage drain API; `Disconnected` follows all buffered results.
    pub fn poll_parse_status(&mut self) -> ParsePoll {
        match self.parse_rx.try_recv() {
            Ok(r) => ParsePoll::Ready(r),
            Err(mpsc::error::TryRecvError::Empty) => ParsePoll::Empty,
            Err(mpsc::error::TryRecvError::Disconnected) => ParsePoll::Disconnected,
        }
    }
    pub fn parse_admission_closed(&self) -> bool {
        self.parse_tx.is_closed()
    }

    pub fn submit_parse(&self, request: ParseRequest) -> Result<(), SubmitError> {
        self.parse_tx.try_send(request).map_err(map_submit)
    }
    pub fn poll_parse(&mut self) -> Option<ParseResult> {
        self.parse_rx.try_recv().ok()
    }
    /// True when `submit_parse` will not fail with `Full`. The UI thread is
    /// the only sender, so capacity can't vanish between this check and the
    /// send. Mirrors `image_queue_has_capacity`.
    pub fn parse_queue_has_capacity(&self) -> bool {
        !self.parse_tx.is_closed() && self.parse_tx.capacity() > 0
    }
    pub fn submit_raster(&self, request: RasterRequest) -> Result<(), SubmitError> {
        self.raster_tx.try_send(request).map_err(map_submit)
    }
    pub fn poll_raster(&mut self) -> Option<RasterResult> {
        self.raster_rx.try_recv().ok()
    }
    pub fn submit_image(&self, request: ImageDecodeRequest) -> Result<(), ImageSubmitError> {
        self.image_tx
            .try_send(request)
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(request) => ImageSubmitError::Full(request),
                mpsc::error::TrySendError::Closed(request) => ImageSubmitError::Closed(request),
            })
    }
    pub fn image_queue_has_capacity(&self) -> bool {
        self.image_tx.capacity() > 0
    }
    pub fn poll_image(&mut self) -> Option<ImageDecodeResult> {
        self.image_rx.try_recv().ok()
    }
}

pub(crate) fn parse(payload: ParsePayload) -> Result<ParsedData, String> {
    match payload {
        ParsePayload::Borders {
            states,
            coast,
            country,
        } => borders::parse_and_merge(&states, &coast, &country)
            .map(ParsedData::Borders)
            .map_err(|e| format!("{e:#}")),
        ParsePayload::Alerts(body) => alerts::parse_alerts(&body)
            .map(ParsedData::Alerts)
            .map_err(|e| format!("{e:#}")),
        ParsePayload::NhcMetadata {
            storms,
            gis_cone,
            gis_track,
            gis_points,
            gis_ww,
        } => {
            // A body that is not a FeatureCollection is a settled failure. It
            // is never refetched or parsed a second time on the frame.
            let parse_gis = |g: nhc::GisPhase1| match g {
                nhc::GisPhase1::Body(body) => match nhc::parse_gis_layer(&body)
                    .map_err(|e| format!("{e:#}"))
                    .and_then(nhc::gis_feature_collection)
                {
                    Ok(value) => nhc::GisMeta::Parsed(value),
                    Err(why) => nhc::GisMeta::Settled(nhc::LayerMiss::Failed(why)),
                },
                nhc::GisPhase1::Settled(miss) => nhc::GisMeta::Settled(miss),
                nhc::GisPhase1::NotSettled => nhc::GisMeta::NotSettled,
            };
            nhc::parse_current_storms(&storms)
                .map(|metas| {
                    ParsedData::NhcMetadata(NhcMetadata {
                        metas,
                        gis_cone: parse_gis(gis_cone),
                        gis_track: parse_gis(gis_track),
                        gis_points: parse_gis(gis_points),
                        gis_ww: parse_gis(gis_ww),
                    })
                })
                .map_err(|e| format!("{e:#}"))
        }
        ParsePayload::NhcPhase2(input) => {
            Ok(ParsedData::NhcPhase2(Box::new(nhc::parse_phase2(&input))))
        }
        ParsePayload::ADeck { storm_id, gz } => {
            crate::adeck::guidance_from_gzip(&storm_id, &gz, chrono::Utc::now().timestamp())
                .map(ParsedData::ADeck)
                .map_err(|e| format!("{e:#}"))
        }
    }
}

fn decode_image(bytes: &[u8]) -> Result<DecodedImage, String> {
    let rgba = image::load_from_memory(bytes)
        .map_err(|e| format!("decoding NHC image: {e}"))?
        .to_rgba8();
    let (width, height) = rgba.dimensions();
    Ok(DecodedImage {
        width,
        height,
        rgba: rgba.into_raw(),
    })
}

fn background_log_line(
    phase: &str,
    generation: u64,
    elapsed: Duration,
    payload_bytes: Option<usize>,
) -> String {
    let ms = elapsed.as_millis();
    let payload = payload_bytes.map_or_else(String::new, |bytes| format!(" payload_bytes={bytes}"));
    if elapsed > BACKGROUND_WARN {
        format!(
            "Warning: startup phase={phase} generation={generation}{payload} elapsed_ms={ms} background_threshold_ms={}",
            BACKGROUND_WARN.as_millis()
        )
    } else {
        format!("startup phase={phase} generation={generation}{payload} elapsed_ms={ms}")
    }
}

fn log_background(
    sink: &mut impl Write,
    phase: &str,
    generation: u64,
    elapsed: Duration,
    payload_bytes: Option<usize>,
) {
    let _ = writeln!(
        sink,
        "{}",
        background_log_line(phase, generation, elapsed, payload_bytes)
    );
}

/// Reorders independently completed decodes and yields one item per caller
/// invocation, which lets the render loop upload at most one texture/frame.
pub struct OrderedImageResults {
    generation: u64,
    next_sequence: usize,
    pending: BTreeMap<usize, ImageDecodeResult>,
}

impl OrderedImageResults {
    pub fn new(generation: u64) -> Self {
        Self {
            generation,
            next_sequence: 0,
            pending: BTreeMap::new(),
        }
    }
    pub fn reset(&mut self, generation: u64) {
        self.generation = generation;
        self.next_sequence = 0;
        self.pending.clear();
    }
    pub fn push(&mut self, result: ImageDecodeResult) -> bool {
        if result.generation != self.generation {
            return false;
        }
        self.pending.insert(result.sequence, result);
        true
    }
    pub fn pop_next(&mut self) -> Option<ImageDecodeResult> {
        let result = self.pending.remove(&self.next_sequence)?;
        self.next_sequence += 1;
        Some(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(generation: u64) -> ParseRequest {
        ParseRequest {
            generation,
            payload: ParsePayload::Alerts("body".into()),
            submitted_at: Instant::now(),
        }
    }

    fn test_workers(
        runtime: &tokio::runtime::Runtime,
        parse_fn: ParseFn,
        sink: impl Write + Send + 'static,
    ) -> BackgroundWorkers {
        BackgroundWorkers::with_parse_fn(
            runtime.handle(),
            parse_fn,
            Arc::new(Mutex::new(Box::new(sink))),
        )
    }

    fn receive(
        runtime: &tokio::runtime::Runtime,
        workers: &mut BackgroundWorkers,
    ) -> Option<ParseResult> {
        runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(10), workers.parse_rx.recv())
                .await
                .expect("worker timed out")
        })
    }

    fn assert_request(request: ParseRequest, generation: u64, submitted_at: Instant) {
        assert_eq!(request.generation, generation);
        assert_eq!(request.submitted_at, submitted_at);
        assert!(matches!(request.payload, ParsePayload::Alerts(body) if body == "body"));
    }

    #[test]
    fn parse_admission_distinguishes_full_and_closed_and_returns_request() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_time()
            .build()
            .unwrap();
        let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = Mutex::new(release_rx);
        let parse_fn: ParseFn = Arc::new(move |_| {
            if entered_tx.try_send(()).is_ok() {
                let _ = release_rx.lock().unwrap().recv();
            }
            Ok(ParsedData::Alerts(Vec::new()))
        });
        let mut workers = test_workers(&runtime, parse_fn, std::io::sink());
        workers.try_submit_parse(request(0)).ok().unwrap();
        entered_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        for n in 1..=QUEUE_CAPACITY {
            workers.try_submit_parse(request(n as u64)).ok().unwrap();
        }
        let rejected = request(42);
        let submitted_at = rejected.submitted_at;
        match workers.try_submit_parse(rejected) {
            Err(ParseSubmitError::Full(r)) => assert_request(r, 42, submitted_at),
            _ => panic!("expected full"),
        }
        assert!(!workers.parse_admission_closed());
        assert!(!workers.parse_queue_has_capacity());
        assert!(matches!(workers.poll_parse_status(), ParsePoll::Empty));
        drop(release_tx);
        for generation in 0..=QUEUE_CAPACITY {
            let result = receive(&runtime, &mut workers).unwrap();
            assert_eq!(result.generation, generation as u64);
            assert!(result.result.is_ok());
        }
        workers.kill_parse_worker_for_test();
        assert!(workers.parse_admission_closed());
        assert!(!workers.parse_queue_has_capacity());
        assert!(matches!(
            workers.poll_parse_status(),
            ParsePoll::Disconnected
        ));
        let rejected = request(43);
        let submitted_at = rejected.submitted_at;
        match workers.try_submit_parse(rejected) {
            Err(ParseSubmitError::Closed(r)) => assert_request(r, 43, submitted_at),
            _ => panic!("expected closed"),
        }
    }

    #[test]
    fn parse_drain_delivers_buffered_results_before_disconnected() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .build()
            .unwrap();
        let mut workers = BackgroundWorkers::new(runtime.handle());
        let (tx, rx) = mpsc::channel(1);
        tx.try_send(ParseResult {
            generation: 5,
            result: Err("test".into()),
            submitted_at: Instant::now(),
            elapsed: Duration::ZERO,
        })
        .ok()
        .unwrap();
        drop(tx);
        workers.parse_rx = rx;
        assert!(matches!(workers.poll_parse_status(), ParsePoll::Ready(r) if r.generation == 5));
        assert!(matches!(
            workers.poll_parse_status(),
            ParsePoll::Disconnected
        ));
    }

    #[test]
    fn parse_worker_survives_failing_telemetry() {
        struct Broken;
        impl Write for Broken {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("broken"))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_time()
            .build()
            .unwrap();
        let parse_fn: ParseFn = Arc::new(|_| Ok(ParsedData::Alerts(Vec::new())));
        let mut workers = test_workers(&runtime, parse_fn, Broken);
        for generation in 0..2 {
            workers.try_submit_parse(request(generation)).ok().unwrap();
            let result = receive(&runtime, &mut workers).unwrap();
            assert_eq!(result.generation, generation);
            assert!(result.result.is_ok());
        }
    }

    #[test]
    fn panicking_telemetry_delivers_result_before_disconnect_and_replacement_works() {
        struct PanicOnce(bool);
        impl Write for PanicOnce {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                if self.0 {
                    self.0 = false;
                    panic!("sink panic");
                }
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_time()
            .build()
            .unwrap();
        let parse_fn: ParseFn = Arc::new(parse);
        let mut workers = test_workers(&runtime, parse_fn, PanicOnce(true));
        let valid_request = |generation| ParseRequest {
            generation,
            payload: ParsePayload::Alerts(r#"{"type":"FeatureCollection","features":[]}"#.into()),
            submitted_at: Instant::now(),
        };
        workers.try_submit_parse(valid_request(7)).ok().unwrap();
        let result = receive(&runtime, &mut workers).unwrap();
        assert_eq!(result.generation, 7);
        assert!(result.result.is_ok());
        assert!(receive(&runtime, &mut workers).is_none());
        assert!(
            runtime
                .block_on(&mut workers.parse_join)
                .unwrap_err()
                .is_panic()
        );
        let mut supervisor = ParseSupervisor::default();
        let now = Instant::now();
        assert!(supervisor.on_disconnected(now).is_some());
        assert_eq!(
            supervisor.try_restart(&mut workers, now),
            RecoveryAction::Restarted
        );
        workers.try_submit_parse(valid_request(8)).ok().unwrap();
        let result = receive(&runtime, &mut workers).unwrap();
        assert_eq!(result.generation, 8);
        assert!(result.result.is_ok());
    }

    fn kmz_bytes(kml: &str) -> Vec<u8> {
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut w = zip::ZipWriter::new(&mut buf);
            w.start_file("a.kml", zip::write::SimpleFileOptions::default())
                .unwrap();
            std::io::Write::write_all(&mut w, kml.as_bytes()).unwrap();
            w.finish().unwrap();
        }
        buf.into_inner()
    }

    fn phase2_source(product: nhc::NhcProduct) -> nhc::LayerSource {
        nhc::LayerSource {
            product,
            scope: nhc::LayerScope::Storm {
                id: "al022026".into(),
            },
            url: "https://example.test/al022026.kmz".into(),
            advisory: Some("5".into()),
            issued: Some("2026-09-01T15:00:00Z".into()),
        }
    }

    #[test]
    fn metadata_parse_keeps_each_gis_outcome_typed() {
        let Ok(ParsedData::NhcMetadata(meta)) = parse(ParsePayload::NhcMetadata {
            storms: r#"{"activeStorms":[]}"#.into(),
            gis_cone: nhc::GisPhase1::Body(r#"{"type":"FeatureCollection","features":[]}"#.into()),
            gis_track: nhc::GisPhase1::Body(r#"{"error":{"code":400}}"#.into()),
            gis_points: nhc::GisPhase1::Settled(nhc::LayerMiss::NotFound),
            gis_ww: nhc::GisPhase1::NotSettled,
        }) else {
            panic!("metadata parse failed");
        };
        assert!(matches!(meta.gis_cone, nhc::GisMeta::Parsed(_)));
        assert!(matches!(
            meta.gis_track,
            nhc::GisMeta::Settled(nhc::LayerMiss::Failed(_))
        ));
        assert!(matches!(
            meta.gis_points,
            nhc::GisMeta::Settled(nhc::LayerMiss::NotFound)
        ));
        assert!(matches!(meta.gis_ww, nhc::GisMeta::NotSettled));
    }

    #[test]
    fn parse_worker_runs_nhc_phase2_on_the_real_dispatch() {
        const PM: &str = "<Placemark><name>5-10%</name><LineString><coordinates>-80,25 -81,26</coordinates></LineString></Placemark>";
        let cone = r#"{"type":"FeatureCollection","features":[{"properties":{"stormname":"Beryl","stormtype":"HU","basin":"AT","stormnum":2,"binnumber":"AT2","advisnum":"5","idp_filedate":1000},"geometry":{"type":"Polygon","coordinates":[[[-80,25],[-81,26],[-80.5,27],[-80,25]]]}}]}"#;
        let deep = format!("<kml>{PM}{}{}</kml>", "<x>".repeat(128), "</x>".repeat(128));
        let input = nhc::NhcPhase2Input {
            cycle: 9,
            metas: Vec::new(),
            gis: [
                nhc::GisInput::Raw(cone.as_bytes().to_vec().into()),
                nhc::GisInput::Settled(nhc::LayerMiss::NotFound),
                nhc::GisInput::Raw(b"null".to_vec().into()),
                nhc::GisInput::Settled(nhc::LayerMiss::Failed("timeout".into())),
            ],
            kmz: vec![
                (
                    phase2_source(nhc::NhcProduct::WindProb34),
                    Ok(kmz_bytes(&format!("<kml>{PM}</kml>")).into()),
                ),
                (
                    phase2_source(nhc::NhcProduct::WindProb50),
                    Ok(kmz_bytes(&format!("<kml>{PM}<Placemark>")).into()),
                ),
                (
                    phase2_source(nhc::NhcProduct::WindProb64),
                    Ok(kmz_bytes(&format!("<!DOCTYPE kml><kml>{PM}</kml>")).into()),
                ),
                (
                    phase2_source(nhc::NhcProduct::EarliestArrival),
                    Ok(kmz_bytes(&deep).into()),
                ),
                (
                    phase2_source(nhc::NhcProduct::MostLikelyArrival),
                    Ok(kmz_bytes("<html/>").into()),
                ),
            ],
        };
        let payload = ParsePayload::NhcPhase2(Arc::new(input));
        assert_eq!(payload.phase(), "nhc_phase2_parse");
        assert!(payload.payload_size() > cone.len());
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_time()
            .build()
            .unwrap();
        let mut workers = test_workers(&runtime, Arc::new(parse), std::io::sink());
        workers
            .try_submit_parse(ParseRequest {
                generation: 4,
                payload,
                submitted_at: Instant::now(),
            })
            .ok()
            .unwrap();
        let result = receive(&runtime, &mut workers).unwrap();
        assert_eq!(result.generation, 4);
        let Ok(ParsedData::NhcPhase2(out)) = result.result else {
            panic!("expected a phase-two result");
        };
        assert_eq!(out.cycle, 9);
        let s = &out.state;
        assert!(matches!(
            s.wind_probs_34kt.outcome,
            nhc::LayerOutcome::Fresh(_)
        ));
        assert_eq!(out.wind_probs_34kt.len(), 1);
        for failed in [
            &s.wind_probs_50kt,
            &s.wind_probs_64kt,
            &s.earliest_arrival,
            &s.most_likely_arrival,
        ] {
            assert!(matches!(failed.outcome, nhc::LayerOutcome::Failed { .. }));
            assert!(failed.data_source.is_none());
        }
        assert!(out.wind_probs_50kt.is_empty() && out.earliest_arrival.is_empty());
        assert!(matches!(s.gis.outcome, nhc::LayerOutcome::Fresh(_)));
        assert_eq!(out.gis_storms.len(), 1);
        assert_eq!(out.gis_storms[0].name, "Beryl");
        assert_eq!(out.gis_storms[0].cone.len(), 1);
    }

    #[test]
    fn supervisor_restarts_with_persistent_cooldown_and_terminal_edge() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .build()
            .unwrap();
        let mut workers = BackgroundWorkers::new(runtime.handle());
        let mut supervisor = ParseSupervisor::default();
        let now = Instant::now();
        for n in 0..MAX_PARSE_RESTARTS {
            workers.kill_parse_worker_for_test();
            assert!(matches!(
                workers.poll_parse_status(),
                ParsePoll::Disconnected
            ));
            let at = now + PARSE_RESTART_MIN_INTERVAL * n;
            assert!(supervisor.on_disconnected(at).is_some());
            assert!(supervisor.on_disconnected(at).is_none());
            if n > 0 {
                assert_eq!(
                    supervisor.try_restart(&mut workers, at - Duration::from_secs(1)),
                    RecoveryAction::Waiting
                );
            }
            assert_eq!(
                supervisor.try_restart(&mut workers, at),
                RecoveryAction::Restarted
            );
            assert_eq!(
                supervisor.availability(&workers),
                ParseAvailability::Accepting
            );
        }
        workers.kill_parse_worker_for_test();
        assert!(supervisor.on_disconnected(now).is_some());
        assert_eq!(
            supervisor.try_restart(&mut workers, now),
            RecoveryAction::Exhausted { first: true }
        );
        assert_eq!(
            supervisor.try_restart(&mut workers, now),
            RecoveryAction::Exhausted { first: false }
        );
        assert_eq!(
            supervisor.availability(&workers),
            ParseAvailability::Terminal
        );
    }

    #[test]
    fn image_decode_propagates_errors() {
        assert!(
            decode_image(b"not an image")
                .unwrap_err()
                .contains("decoding NHC image")
        );
    }

    #[test]
    fn image_worker_preserves_request_identity_and_dimensions() {
        use std::io::Cursor;

        let mut encoded = Cursor::new(Vec::new());
        image::DynamicImage::new_rgba8(2, 1)
            .write_to(&mut encoded, image::ImageFormat::Png)
            .unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _guard = runtime.enter();
        let mut workers = BackgroundWorkers::new(runtime.handle());
        workers
            .submit_image(ImageDecodeRequest {
                generation: 14,
                sequence: 3,
                key: "storm:cone".to_owned(),
                bytes: encoded.into_inner(),
                submitted_at: Instant::now(),
            })
            .map_err(|_| "image request rejected")
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let Some(result) = workers.poll_image() {
                assert_eq!(result.generation, 14);
                assert_eq!(result.sequence, 3);
                assert_eq!(result.key, "storm:cone");
                let image = result.result.unwrap();
                assert_eq!((image.width, image.height), (2, 1));
                break;
            }
            assert!(Instant::now() < deadline, "image worker timed out");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn stale_and_out_of_order_images_are_deterministic() {
        fn result(generation: u64, sequence: usize) -> ImageDecodeResult {
            ImageDecodeResult {
                generation,
                sequence,
                key: sequence.to_string(),
                result: Err("x".into()),
                submitted_at: Instant::now(),
                elapsed: Duration::ZERO,
            }
        }
        let mut ordered = OrderedImageResults::new(2);
        assert!(!ordered.push(result(1, 0)));
        assert!(ordered.push(result(2, 1)));
        assert!(ordered.pop_next().is_none());
        assert!(ordered.push(result(2, 0)));
        assert_eq!(ordered.pop_next().unwrap().sequence, 0);
        assert_eq!(ordered.pop_next().unwrap().sequence, 1);
    }

    #[test]
    fn parse_worker_is_polled_without_blocking_the_render_caller() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _guard = runtime.enter();
        let mut workers = BackgroundWorkers::new(runtime.handle());
        workers
            .submit_parse(ParseRequest {
                generation: 7,
                payload: ParsePayload::Alerts(r#"{"features":[]}"#.to_owned()),
                submitted_at: Instant::now(),
            })
            .unwrap();

        let poll_started = Instant::now();
        let _ = workers.poll_parse();
        assert!(poll_started.elapsed() < FRAME_BUDGET);

        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let Some(result) = workers.poll_parse() {
                assert_eq!(result.generation, 7);
                assert!(
                    matches!(result.result, Ok(ParsedData::Alerts(alerts)) if alerts.is_empty())
                );
                break;
            }
            assert!(Instant::now() < deadline, "parse worker timed out");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn raster_worker_converts_owned_request_to_result() {
        use crate::model::RadialData;
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _guard = runtime.enter();
        let mut workers = BackgroundWorkers::new(runtime.handle());
        workers
            .submit_raster(RasterRequest {
                generation: 9,
                site: "TEST".to_owned(),
                product: Product::Reflectivity,
                sweep: SweepData {
                    elevation_deg: 0.5,
                    radials: vec![RadialData {
                        azimuth_deg: 0.0,
                        gates: vec![Some(10.0)],
                        range_folded: vec![false],
                    }],
                    first_gate_km: 0.0,
                    gate_spacing_km: 1.0,
                    nyquist_ms: 0.0,
                },
                qc: OwnedQcConfig {
                    tdbz_kernel_size: 3,
                    cc_sweep: None,
                    cc_gate_enabled: false,
                    cc_gate_threshold: 0.8,
                    refl_floor_enabled: false,
                    refl_floor_dbz: 0.0,
                    vel_dealias_enabled: false,
                    vel_sd_censor_enabled: false,
                    vel_sd_threshold: 0.0,
                    zdr_sweep: None,
                    phidp_sweep: None,
                    nonmet_fuzzy_enabled: false,
                    nonmet_threshold: 0.5,
                    refl_gap_fill_enabled: false,
                    multi_scale_texture_enabled: false,
                    sun_spike_removal_enabled: false,
                },
                size_px: 8,
                max_range_km: 4.0,
                submitted_at: Instant::now(),
            })
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let Some(result) = workers.poll_raster() {
                assert_eq!(result.generation, 9);
                assert_eq!(result.result.unwrap().0.len(), 8 * 8 * 4);
                break;
            }
            assert!(Instant::now() < deadline, "raster worker timed out");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn timing_log_contains_required_fields() {
        let line = background_log_line("alerts_parse", 12, Duration::from_millis(4), Some(2048));
        assert!(line.contains("phase=alerts_parse"));
        assert!(line.contains("generation=12"));
        assert!(line.contains("elapsed_ms=4"));
        assert!(line.contains("payload_bytes=2048"));
    }

    #[test]
    fn changed_site_or_product_rejects_completed_raster() {
        let result = RasterResult {
            generation: 3,
            site: "KFFC".to_owned(),
            product: Product::Reflectivity,
            result: Err("unused".to_owned()),
            submitted_at: Instant::now(),
            elapsed: Duration::ZERO,
        };
        assert!(raster_result_is_current(
            &result,
            3,
            "KFFC",
            Product::Reflectivity,
            false
        ));
        assert!(!raster_result_is_current(
            &result,
            3,
            "KTLX",
            Product::Reflectivity,
            false
        ));
        assert!(!raster_result_is_current(
            &result,
            3,
            "KFFC",
            Product::Velocity,
            false
        ));
        assert!(!raster_result_is_current(
            &result,
            4,
            "KFFC",
            Product::Reflectivity,
            false
        ));
        assert!(!raster_result_is_current(
            &result,
            3,
            "KFFC",
            Product::Reflectivity,
            true
        ));
    }

    fn gzip_fixture() -> Vec<u8> {
        use std::io::Write;
        let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(include_str!("testdata/aal092026_sample.dat").as_bytes())
            .unwrap();
        enc.finish().unwrap()
    }

    fn run_adeck_parse(gz: Vec<u8>) -> ParseResult {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _guard = runtime.enter();
        let mut workers = BackgroundWorkers::new(runtime.handle());
        assert!(workers.parse_queue_has_capacity());
        workers
            .submit_parse(ParseRequest {
                generation: 21,
                payload: ParsePayload::ADeck {
                    storm_id: "al092026".to_owned(),
                    gz,
                },
                submitted_at: Instant::now(),
            })
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(result) = workers.poll_parse() {
                return result;
            }
            assert!(Instant::now() < deadline, "parse worker timed out");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn parse_worker_turns_adeck_gzip_into_guidance() {
        let result = run_adeck_parse(gzip_fixture());
        assert_eq!(result.generation, 21);
        match result.result {
            Ok(ParsedData::ADeck(g)) => {
                assert_eq!(g.storm_id, "al092026");
                assert_eq!(g.init, 2026100912);
            }
            Ok(_) => panic!("wrong ParsedData variant"),
            Err(e) => panic!("parse failed: {e}"),
        }
    }

    #[test]
    fn parse_worker_reports_bad_adeck_body_as_error() {
        let result = run_adeck_parse(b"<html>oops</html>".to_vec());
        match result.result {
            Err(e) => assert!(e.contains("not gzip"), "{e}"),
            Ok(_) => panic!("non-gzip body must fail"),
        }
    }
}
