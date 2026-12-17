// Copyright 2026 LiveKit, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, Weak,
    },
    time::Duration,
};

use livekit_protocol::semconv::{self, upstream};
use tokio::sync::{mpsc, oneshot};
use tokio::time::{timeout, Instant};

use crate::span::SpanKind;
use crate::DeviceEvent;
use crate::{
    cache::{logged_after, SpillCache},
    destination::{Destinations, ENDPOINT_OVERRIDE_ENV, PROCESS_OWNER},
    device::MAX_CADENCE_FACTOR,
    event::{now_unix_nanos, within_limits, MAX_CUSTOM_ATTRIBUTES},
    exporter::Command,
    exporter::SENSITIVE_SPANS,
    rtc::StatsWindows,
    scope::{Scope, ScopeState},
    span::Spans,
    stats::{Counters, TelemetryStatus},
    store::{QueuedEvent, Store},
    Attribute, AttributeValue, BatchCache, DeviceState, Exporter, FileCache, LogRecord, LogSource,
    MemoryCache, RtcStatsSample, Severity, SpanOutcome, TelemetryEvent, TelemetryStats,
    TelemetryTransport,
};

/// Pipeline configuration: storage and tuning. Where batches go is not configurable — the core
/// derives it from the server URL and token each room hands over ([`Scope::set_server`]).
///
/// Defaults are conservative, sized so a fleet cannot overload the collector: one export and
/// one RTC stats window per minute, OTel's `BatchLogRecordProcessor` queue (2048) and batch (512).
/// The `uniffi(default = …)` literals mirror the `DEFAULT_*` constants, because UniFFI takes only
/// literals there. A value below its floor (1 s for the periods and the timeout, 1 for counts and
/// byte bounds) is raised to it when the pipeline is built.
#[cfg_attr(feature = "uniffi", derive(uniffi::Record))]
#[derive(Debug, Clone)]
pub struct TelemetryConfig {
    /// Resource attributes describing the emitter (`service.name`, `os.name`,
    /// `device.model.identifier`, …). `telemetry.sdk.*` are filled in by the core.
    #[cfg_attr(feature = "uniffi", uniffi(default = []))]
    pub resource: Vec<Attribute>,
    /// Who is reporting, typed; the core owns the semconv keys. Extra attributes go in `resource`.
    #[cfg_attr(feature = "uniffi", uniffi(default))]
    pub sdk: Option<TelemetryResource>,
    /// Directory for the on-disk batch cache (created if missing; its parent must exist).
    /// `None` keeps batches in memory only: they survive failed uploads, not the process.
    /// Supply a dedicated directory: the cache owns it exclusively, and startup and opt-out
    /// delete other files in it. The configured path itself is used, without a child directory.
    #[cfg_attr(feature = "uniffi", uniffi(default))]
    pub storage_dir: Option<String>,
    /// Cap on cached batches, in memory or on disk; the oldest are evicted first.
    #[cfg_attr(feature = "uniffi", uniffi(default = 4194304))]
    pub max_cache_bytes: u64,
    /// Base export cadence; stretched up to 4× under device pressure (`SPEC.md`, Cadence policy).
    #[cfg_attr(feature = "uniffi", uniffi(default = 60000))]
    pub flush_interval_ms: u64,
    /// Events buffered before the oldest are dropped.
    #[cfg_attr(feature = "uniffi", uniffi(default = 2048))]
    pub max_queue_size: u32,
    /// Events per export request.
    #[cfg_attr(feature = "uniffi", uniffi(default = 512))]
    pub max_batch_size: u32,
    /// Bound on a single transport attempt, and on `shutdown`.
    #[cfg_attr(feature = "uniffi", uniffi(default = 10000))]
    pub export_timeout_ms: u64,
    /// RTC stats window: readings pushed with [`Scope::record_stats`] are summarised into one
    /// `lk.rtc.stats.sample` per track and direction every window (stretched like the cadence).
    #[cfg_attr(feature = "uniffi", uniffi(default = 60000))]
    pub stats_window_ms: u64,
    /// Flood guard for discrete events: beyond this many `emit`s per 10 minutes the rest are
    /// dropped and counted as `rate_limited`. RTC windows and self-telemetry are exempt; 0 = off.
    #[cfg_attr(feature = "uniffi", uniffi(default = 300))]
    pub max_events_per_10min: u32,
    /// Cached batches uploaded per tick while a session may be live — bounds how fast a backlog
    /// (offline period, previous launch) replays next to a call: 4 × ~20 KB gzipped per minute
    /// is ~10 kbps. `shutdown` drains without the budget.
    #[cfg_attr(feature = "uniffi", uniffi(default = 4))]
    pub max_batches_per_upload: u32,
    /// Export as soon as the queue holds about this many bytes, without waiting for the tick
    /// (design doc: "flush on the tick or at 256 KB").
    #[cfg_attr(feature = "uniffi", uniffi(default = 262144))]
    pub flush_threshold_bytes: u64,
    /// Cap on one request's payload before compression (design doc: "single POST ≤ 1 MB").
    #[cfg_attr(feature = "uniffi", uniffi(default = 1048576))]
    pub max_batch_bytes: u64,
    /// Lowest severity a plain log record (an event with no name) needs to leave the device.
    /// Events are not subject to it. Design doc: warn.
    /// `None` is `Warn`. (Optional because UniFFI 0.31 cannot default an enum literal.)
    #[cfg_attr(feature = "uniffi", uniffi(default))]
    pub log_severity: Option<Severity>,
    /// Platform instruments not to run; all run by default.
    #[cfg_attr(feature = "uniffi", uniffi(default = []))]
    pub disabled_instruments: Vec<Instrument>,
}

#[cfg(test)]
mod config_tests {
    use super::TelemetryConfig;

    /// The cache's byte bound has the floor every other byte bound has. The floor is one byte,
    /// not the default: a cache that small still keeps only its newest batch.
    #[test]
    fn a_zero_cache_bound_is_raised_to_its_floor() {
        let config = TelemetryConfig { max_cache_bytes: 0, ..Default::default() }.normalized();
        assert_eq!(config.max_cache_bytes, 1);
        assert_eq!(config.clone().normalized().max_cache_bytes, 1, "normalizing twice is the same");
    }
}

/// The platform instruments a config can switch off.
#[cfg_attr(feature = "uniffi", derive(uniffi::Enum))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Instrument {
    /// Thermal, power, memory, network, battery, audio session.
    Device,
    /// Warn/error lines from the SDK, the core and WebRTC.
    Logs,
    /// `getStats` windows per track and subscribe spans.
    Rtc,
    /// Connect, reconnect and publish spans.
    Room,
}

// Defaults, documented on the matching `TelemetryConfig` field.
const DEFAULT_MAX_CACHE_BYTES: u64 = 4 * 1024 * 1024;
const DEFAULT_FLUSH_INTERVAL_MS: u64 = 60_000;
const DEFAULT_MAX_QUEUE_SIZE: u32 = 2048;
const DEFAULT_MAX_BATCH_SIZE: u32 = 512;
const DEFAULT_EXPORT_TIMEOUT_MS: u64 = 10_000;
const DEFAULT_STATS_WINDOW_MS: u64 = 60_000;
const DEFAULT_MAX_EVENTS_PER_10MIN: u32 = 300;
const DEFAULT_MAX_BATCHES_PER_UPLOAD: u32 = 4;
const DEFAULT_FLUSH_THRESHOLD_BYTES: u64 = 256 * 1024;
const DEFAULT_MAX_BATCH_BYTES: u64 = 1024 * 1024;

/// The floor of the flush interval, the stats window and the export timeout: a value of 0 would
/// make the exporter tick, the host poll `getStats()` or every request time out in a tight loop.
const MIN_PERIOD_MS: u64 = 1000;

impl Default for TelemetryConfig {
    fn default() -> Self {
        Self {
            resource: Vec::new(),
            sdk: None,
            storage_dir: None,
            max_cache_bytes: DEFAULT_MAX_CACHE_BYTES,
            flush_interval_ms: DEFAULT_FLUSH_INTERVAL_MS,
            max_queue_size: DEFAULT_MAX_QUEUE_SIZE,
            max_batch_size: DEFAULT_MAX_BATCH_SIZE,
            export_timeout_ms: DEFAULT_EXPORT_TIMEOUT_MS,
            stats_window_ms: DEFAULT_STATS_WINDOW_MS,
            max_events_per_10min: DEFAULT_MAX_EVENTS_PER_10MIN,
            max_batches_per_upload: DEFAULT_MAX_BATCHES_PER_UPLOAD,
            flush_threshold_bytes: DEFAULT_FLUSH_THRESHOLD_BYTES,
            max_batch_bytes: DEFAULT_MAX_BATCH_BYTES,
            log_severity: None,
            disabled_instruments: Vec::new(),
        }
    }
}

impl TelemetryConfig {
    /// Every value at or above its floor; applied once, when the pipeline is built.
    fn normalized(mut self) -> Self {
        self.flush_interval_ms = self.flush_interval_ms.max(MIN_PERIOD_MS);
        self.stats_window_ms = self.stats_window_ms.max(MIN_PERIOD_MS);
        self.export_timeout_ms = self.export_timeout_ms.max(MIN_PERIOD_MS);
        self.max_queue_size = self.max_queue_size.max(1);
        self.max_batch_size = self.max_batch_size.max(1);
        self.max_batches_per_upload = self.max_batches_per_upload.max(1);
        self.flush_threshold_bytes = self.flush_threshold_bytes.max(1);
        self.max_batch_bytes = self.max_batch_bytes.max(1);
        self.max_cache_bytes = self.max_cache_bytes.max(1);
        self
    }

    /// The bound on one transport attempt, on `shutdown` and on the opt-out's wait.
    pub(crate) fn export_timeout(&self) -> Duration {
        Duration::from_millis(self.export_timeout_ms)
    }
}

/// Entry point: the synchronous, never-blocking side SDKs push into.
///
/// Fail-open by design: [`emit`](Self::emit) cannot fail or block — when the queue is full the
/// oldest event is dropped and counted in [`stats`](Self::stats). Cheap to clone; every clone
/// feeds the same pipeline.
///
/// ```
/// # use std::sync::Arc;
/// # use livekit_telemetry::*;
/// # struct Discard;
/// # #[async_trait::async_trait]
/// # impl TelemetryTransport for Discard {
/// #     async fn send(&self, _: ExportRequest) -> Result<ExportResponse, ExportError> {
/// #         Ok(ExportResponse::accepted())
/// #     }
/// # }
/// # #[tokio::main(flavor = "current_thread")] async fn main() {
/// let (telemetry, exporter) = Telemetry::new(TelemetryConfig::default(), Arc::new(Discard));
/// tokio::spawn(exporter.run());
///
/// // One scope per room: the server URL and token route its records to the room's project.
/// let room = telemetry.begin_scope();
/// room.set_server("wss://my-project.livekit.cloud", "<participant token>");
/// room.emit_custom("checkout", vec![Attribute::new("plan", "pro")]);
/// telemetry.emit(TelemetryEvent::new(livekit_protocol::semconv::event::LK_PING));
/// telemetry.shutdown().await;
/// # }
/// ```
#[derive(Clone)]
pub struct Telemetry {
    pub(crate) shared: Arc<Shared>,
    pub(crate) commands: mpsc::UnboundedSender<Command>,
}

/// How much longer than `export_timeout_ms` [`Telemetry::shutdown`] and the opt-out
/// (`global::disable`) wait for an exporter to confirm it stopped.
pub(crate) const SHUTDOWN_GRACE: Duration = Duration::from_secs(1);

/// Everything the synchronous side ([`Telemetry`]) and the exporter actor share.
pub(crate) struct Shared {
    pub store: Store,
    pub config: TelemetryConfig,
    pub cache: Arc<dyn BatchCache>,
    pub counters: Arc<Counters>,
    /// Read synchronously by the exporter, so a state pushed right before `emit` already governs
    /// the flush that follows.
    pub device: Mutex<Option<DeviceState>>,
    pub windows: Mutex<StatsWindows>,
    pub spans: Mutex<Spans>,
    /// The pipeline's own session: whatever is emitted outside a room session.
    pub process: Arc<ScopeState>,
    /// Pipeline-wide attributes, added at export to every record and span lacking the key.
    pub global: Mutex<Vec<Attribute>>,
    /// Where each session's batches go, and with which token.
    pub destinations: Mutex<Destinations>,
    pub status: Mutex<TelemetryStatus>,
    /// Every room session, for the subscribe deadlines the exporter enforces.
    pub scopes: Mutex<Vec<Weak<ScopeState>>>,
    /// The flood guard for discrete events, and a second one for plain log records: a burst of
    /// events never silences warnings, and a warning loop is bounded on its own.
    pub guard: Mutex<FloodGuard>,
    pub log_guard: Mutex<FloodGuard>,
    /// The queue crossed `flush_threshold_bytes` since the exporter last looked: export now.
    pub overflowed: AtomicBool,
    /// A destination, a token or a hold changed: re-evaluate what waits (nothing is encoded).
    pub released: AtomicBool,
    /// Test-only: runs after a capture's early opt-out check, before it takes the lock it commits
    /// under (to hold a producer exactly where a racing purge could slip in).
    #[cfg(test)]
    pub pause: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    /// Test-only: runs inside credential retirement, between its snapshot of the live sessions
    /// and the prune that applies it.
    #[cfg(test)]
    pub retiring: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    /// Upload passes started, for tests that must see the exporter stay idle.
    #[cfg(test)]
    pub passes: std::sync::atomic::AtomicU64,
    /// Coalesced wake-ups for the exporter (see [`Exporter`]): notifications never queue up.
    pub wake: tokio::sync::Notify,
    /// The app went to the background since the exporter last looked.
    pub backgrounded: AtomicBool,
    /// The app opted out ([`Telemetry::purge`]). One-way: checked before anything is captured,
    /// written or sent, so a request still in flight cannot bring anything back. Set through
    /// [`Shared::revoke`].
    pub revoked: Arc<AtomicBool>,
    /// The opt-out's barrier for requests: [`Shared::revoke`] holds it for writing, a request's
    /// start (its consent check and first poll) for reading, so no request starts once `revoke`
    /// has returned.
    pub admission: std::sync::RwLock<()>,
    /// Stops the exporter without another upload and deletes everything it holds, whether it
    /// runs or drains (see [`Shared::purge`]).
    pub cancel: tokio::sync::Notify,
    /// Closed once the exporter is gone: it holds the sender, dropped with it.
    pub exporter_alive: tokio::sync::watch::Receiver<()>,
    /// Serializes [`Shared::clear`], so purges racing each other count what went once.
    purging: Mutex<()>,
}

impl Shared {
    /// The test hook between a capture's early check and its commit; nothing in production.
    fn before_commit(&self) {
        #[cfg(test)]
        {
            let pause = self.pause.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if let Some(pause) = pause {
                pause();
            }
        }
    }

    /// The queue crossed its threshold: wake the exporter to export now.
    pub fn overflow(&self) {
        self.overflowed.store(true, Ordering::SeqCst);
        self.wake.notify_one();
    }

    /// Something that held batches back changed: wake the exporter to re-evaluate.
    pub fn release(&self) {
        self.released.store(true, Ordering::SeqCst);
        self.wake.notify_one();
    }

    /// Record a checkpoint inside an open span (`ws_open`, `join_recv`, …), stamped now.
    pub fn add_span_event(&self, span: u64, name: &str) {
        if self.revoked() {
            return;
        }
        logged_after(|| self.spans.lock().unwrap_or_else(|e| e.into_inner()).add_event(span, name));
    }

    /// End a span with its outcome; `error_type` becomes `error.type` when the span failed, and
    /// `dropped_attributes` counts what its handle could not keep. The span is exported with the
    /// next batch. Ending twice, or an unknown handle, is a no-op. Ending the last open
    /// `lk.connect` / `lk.reconnect` lifts the hold on uploads at once.
    pub fn end_span(
        &self,
        span: u64,
        outcome: SpanOutcome,
        error_type: Option<String>,
        attributes: Vec<Attribute>,
        dropped_attributes: u32,
    ) {
        if self.revoked() {
            return;
        }
        // The registry's warnings are logged once its lock is released.
        let lifted = logged_after(|| {
            let mut spans = self.spans.lock().unwrap_or_else(|e| e.into_inner());
            let held = spans.any_open(SENSITIVE_SPANS);
            spans.add_dropped_attributes(span, dropped_attributes);
            spans.end(span, outcome, error_type, attributes);
            held && !spans.any_open(SENSITIVE_SPANS)
        });
        if lifted {
            self.release();
        }
    }

    /// End every Room's pending subscribes (shutdown) or just forget them (opt-out): nothing
    /// is left referencing a span once the pipeline stops.
    pub fn end_pending_subscribes(&self, export: bool) {
        let scopes: Vec<Arc<ScopeState>> = {
            let scopes = self.scopes.lock().unwrap_or_else(|e| e.into_inner());
            scopes.iter().filter_map(|s| s.upgrade()).collect()
        };
        for scope in scopes {
            scope.end_subscribes(export);
        }
    }

    /// Device pressure, doubled again while WebRTC reports the encoder CPU-limited; capped at
    /// [`MAX_CADENCE_FACTOR`].
    pub fn cadence_factor(&self) -> u32 {
        /// A CPU-limited encoder doubles the cadence, like serious thermal pressure.
        const CPU_LIMITED_FACTOR: u32 = 2;
        let device = self.device.lock().unwrap_or_else(|e| e.into_inner()).unwrap_or_default();
        let cpu = self.windows.lock().unwrap_or_else(|e| e.into_inner()).cpu_limited();
        let cpu = if cpu { CPU_LIMITED_FACTOR } else { 1 };
        (device.cadence_factor() * cpu).min(MAX_CADENCE_FACTOR)
    }

    /// Whether the app opted out.
    pub fn revoked(&self) -> bool {
        self.revoked.load(Ordering::SeqCst)
    }

    /// The opt-out, in effect when this returns: no capture, cache write or request starts
    /// afterwards (a request already started is cancelled by [`purge`](Self::purge)).
    pub fn revoke(&self) {
        let _admission = self.admission.write().unwrap_or_else(|e| e.into_inner());
        self.revoked.store(true, Ordering::SeqCst);
    }

    /// Opt-out: revoke, delete everything held, stop the exporter (running or draining) without
    /// another upload and wait for it, then delete what it wrote meanwhile. Returns `false` when
    /// the storage refused to delete something.
    pub async fn purge(&self) -> bool {
        self.revoke();
        // A failure here is logged; the last attempt below tries every file again.
        self.clear();
        self.cancel.notify_one();
        let mut alive = self.exporter_alive.clone();
        let _ = timeout(self.config.export_timeout() + SHUTDOWN_GRACE, alive.changed()).await;
        // Whatever an upload in flight put back while the exporter wound down, and whatever the
        // first attempt left: what this attempt leaves is what stays.
        self.clear()
    }

    /// Drop every record and batch, in memory and on disk, counted as `purged`. `false` when
    /// the storage refused to delete something: that data is still on disk.
    pub fn clear(&self) -> bool {
        let _purging = self.purging.lock().unwrap_or_else(|e| e.into_inner());
        self.end_pending_subscribes(false);
        let queued = self.store.clear();
        let spans = self.spans.lock().unwrap_or_else(|e| e.into_inner()).clear();
        let windows = self.windows.lock().unwrap_or_else(|e| e.into_inner()).clear();
        // Count what really went, once: what was there before and is gone after (an
        // unreadable directory lists nothing, so nothing is counted for it).
        let before = self.cache.pending();
        let deleted = self.cache.clear();
        let after: std::collections::HashSet<String> = self.cache.pending().into_iter().collect();
        let cached: u64 = before
            .iter()
            .filter(|id| !after.contains(*id))
            .map(|id| crate::exporter::events_in(id))
            .sum();
        if let Err(err) = &deleted {
            log::warn!("opt-out: cached telemetry could not all be deleted ({err})");
        }
        Counters::add(&self.counters.purged, queued + spans + windows + cached);
        deleted.is_ok()
    }
}

/// Fixed-window cap on records (the design doc's ~300 per 10 min).
pub(crate) struct FloodGuard {
    max: u32,
    window_start: Instant,
    count: u32,
    /// The first drop of a window logs; the rest are counted.
    warned: bool,
}

/// What [`FloodGuard::admit`] decided.
enum Admission {
    Admitted,
    /// Over the cap; `first` when this is the window's first drop (the caller warns).
    Dropped {
        first: bool,
    },
}

impl FloodGuard {
    const WINDOW: Duration = Duration::from_secs(10 * 60);

    fn new(max: u32) -> Self {
        Self { max, window_start: Instant::now(), count: 0, warned: false }
    }

    fn admit(&mut self) -> Admission {
        if self.max == 0 {
            return Admission::Admitted;
        }
        let now = Instant::now();
        if now.duration_since(self.window_start) >= Self::WINDOW {
            self.window_start = now;
            self.count = 0;
            self.warned = false;
        }
        if self.count >= self.max {
            return Admission::Dropped { first: !std::mem::replace(&mut self.warned, true) };
        }
        self.count += 1;
        Admission::Admitted
    }
}

impl Telemetry {
    /// Build the pipeline with the cache the config asks for: a [`FileCache`] in `storage_dir`,
    /// or a [`MemoryCache`] when unset — or when the directory is unusable (logged, never an
    /// error). Spawn the returned [`Exporter`] with `exporter.run()` on your runtime.
    ///
    /// With a `storage_dir` this opens the directory, recovers an interrupted split and prunes
    /// it, synchronously on the calling thread (disk I/O): call it off the UI thread.
    pub fn new(
        config: TelemetryConfig,
        transport: Arc<dyn TelemetryTransport>,
    ) -> (Self, Exporter) {
        // Before the cache is built: it takes its bound from the config.
        let config = config.normalized();
        let mut fell_back = false;
        let cache: Arc<dyn BatchCache> = match config.storage_dir.as_deref() {
            Some(dir) => match FileCache::open(dir, config.max_cache_bytes) {
                Ok(cache) => Arc::new(cache),
                Err(err) => {
                    log::warn!("cannot use storage dir {dir}: {err}; caching in memory");
                    fell_back = true;
                    Arc::new(MemoryCache::new(config.max_cache_bytes))
                }
            },
            None => Arc::new(MemoryCache::new(config.max_cache_bytes)),
        };
        let (telemetry, exporter) = Self::build(config, transport, cache);
        if fell_back {
            // Reported like any other refused write: batches survive failures, not the process.
            Counters::add(&telemetry.shared.counters.cache_write_errors, 1);
        }
        (telemetry, exporter)
    }

    /// Build the pipeline around a caller-provided [`BatchCache`] (`storage_dir` is ignored). The
    /// opt-out deletes what `cache` holds while this pipeline lives. The caller owns what it holds
    /// afterwards.
    pub fn with_cache(
        mut config: TelemetryConfig,
        transport: Arc<dyn TelemetryTransport>,
        cache: Arc<dyn BatchCache>,
    ) -> (Self, Exporter) {
        // The ignored configuration path is not registered for later erasure.
        config.storage_dir = None;
        Self::build(config, transport, cache)
    }

    /// The pipeline around `cache`. `config.storage_dir` is the directory that the opt-out erases,
    /// whether the pipeline is alive or gone: the one `new` was asked to cache in, never a caller
    /// cache's.
    fn build(
        config: TelemetryConfig,
        transport: Arc<dyn TelemetryTransport>,
        cache: Arc<dyn BatchCache>,
    ) -> (Self, Exporter) {
        let mut config = config.normalized();
        add_sdk_resource(&mut config.resource, config.sdk.as_ref());
        let counters = Arc::new(Counters::default());
        let revoked = Arc::new(AtomicBool::new(false));
        let cache: Arc<dyn BatchCache> = Arc::new(SpillCache::new(
            cache,
            config.max_cache_bytes,
            counters.clone(),
            revoked.clone(),
        ));
        // Batches the cache evicted while opening (past the age or size limit) are lost too.
        let evicted: u64 =
            cache.take_evicted().iter().map(|id| crate::exporter::events_in(id)).sum();
        Counters::add(&counters.cache_full, evicted);
        let endpoint_override = std::env::var(ENDPOINT_OVERRIDE_ENV).ok();
        if let Some(endpoint) = endpoint_override.as_deref().filter(|e| !e.is_empty()) {
            log::info!("{ENDPOINT_OVERRIDE_ENV} set: every upload goes to {endpoint}");
        }
        // Unbounded, but only request/response commands travel here (flush, shutdown, purge),
        // each with a caller awaiting its answer: the queue is bounded by the callers waiting.
        // Notifications go through the coalescing `Shared::wake` instead.
        let (commands, receiver) = mpsc::unbounded_channel();
        let (alive, exporter_alive) = tokio::sync::watch::channel(());
        let shared = Arc::new(Shared {
            store: Store::new(
                config.max_queue_size as usize,
                usize::try_from(config.flush_threshold_bytes).unwrap_or(usize::MAX),
                counters.clone(),
            )
            .with_consent(revoked.clone()),
            cache,
            counters,
            device: Mutex::new(None),
            windows: Mutex::new(StatsWindows::with_consent(revoked.clone())),
            spans: Mutex::new(
                Spans::new(config.max_queue_size as usize).with_consent(revoked.clone()),
            ),
            // One pipeline per process; sessions (rooms) carry their own trace ids. This is the
            // pipeline's own session, for everything emitted outside a room.
            process: ScopeState::new(),
            global: Mutex::new(Vec::new()),
            destinations: Mutex::new(Destinations::new(endpoint_override.as_deref())),
            status: Mutex::new(TelemetryStatus::Ok),
            scopes: Mutex::new(Vec::new()),
            guard: Mutex::new(FloodGuard::new(config.max_events_per_10min)),
            log_guard: Mutex::new(FloodGuard::new(config.max_events_per_10min)),
            revoked,
            admission: std::sync::RwLock::new(()),
            cancel: tokio::sync::Notify::new(),
            exporter_alive,
            purging: Mutex::new(()),
            #[cfg(test)]
            passes: Default::default(),
            #[cfg(test)]
            pause: Mutex::new(None),
            #[cfg(test)]
            retiring: Mutex::new(None),
            wake: tokio::sync::Notify::new(),
            overflowed: AtomicBool::new(false),
            released: AtomicBool::new(false),
            backgrounded: AtomicBool::new(false),
            config,
        });
        let exporter = Exporter::new(shared.clone(), transport, receiver, alive);
        (Self { shared, commands }, exporter)
    }

    /// Route a room's records: its server URL names the project (LiveKit Cloud only), its token
    /// authorizes the upload. Called at connect and again with every refreshed token; cheap and
    /// idempotent. Everything cached for the project starts uploading once the token allows.
    pub(crate) fn set_server(&self, session: &ScopeState, url: &str, token: &str) {
        // The registry's diagnostics wait until both locks are released: a host logger may call
        // back into the pipeline.
        let routed = logged_after(|| {
            // One change at a time per session: the pair is remembered only once its destination
            // and route are in place, so a racing change cannot leave the pair of one change
            // and the route of the other (and the next hand-over taken for a no-op).
            let _transition = session.transition.lock().unwrap_or_else(|e| e.into_inner());
            if session.same_server(url, token) {
                // A reconnect with the same pair still retries an ingest that answered 404 — one
                // map lookup, no parsing.
                let route = session.route();
                let revived = route.is_some_and(|host| {
                    self.shared.destinations.lock().unwrap_or_else(|e| e.into_inner()).revive(&host)
                });
                if revived {
                    self.shared.release();
                }
                return None;
            }
            self.shared.before_commit();
            // A revoked generation keeps no new credential: an opt-out does not wait for the
            // rooms that still hold its sessions. Checked and committed under the opt-out's
            // barrier, so no credential lands once `revoke` has returned.
            let _admission = self.shared.admission.read().unwrap_or_else(|e| e.into_inner());
            if self.shared.revoked() {
                return None;
            }
            let host = self.shared.destinations.lock().unwrap_or_else(|e| e.into_inner()).set(
                url,
                token,
                session.hex(),
            );
            if let Some(host) = &host {
                // A project change closes the session's RTC windows first: a window belongs to
                // one project. Compared under the windows lock, so a concurrent change cannot
                // slip between.
                self.with_windows_split(
                    session,
                    || session.route().as_deref() != Some(host.as_str()),
                    || session.set_route(host.clone()),
                );
            }
            session.remember_server(url, token, host.is_some());
            Some(host.is_some())
        });
        let Some(routed) = routed else { return };
        if !routed {
            log::warn!("server url has no host; this session's telemetry stays cached");
            return;
        }
        // A new route or a new token may release what waits in the cache.
        self.shared.release();
    }

    /// The RTC stats window right now: `stats_window_ms` stretched by device pressure and a
    /// CPU-limited encoder (at most [`MAX_CADENCE_FACTOR`]×).
    pub(crate) fn stats_window_ms(&self) -> u64 {
        self.shared.config.stats_window_ms * u64::from(self.shared.cadence_factor())
    }

    /// An app handed over something over the limits (a custom event or attribute).
    pub(crate) fn count_invalid(&self) {
        Counters::add(&self.shared.counters.invalid, 1);
    }

    /// Nudge the exporter to re-read its deadlines (a subscribe started).
    pub(crate) fn wake(&self) {
        self.shared.wake.notify_one();
    }

    /// Start a session — one room, one call — with its own trace id and attributes on this
    /// pipeline. Sessions do not need ending: a room's last record is simply its last.
    pub fn begin_scope(&self) -> Scope {
        let state = ScopeState::new();
        let mut scopes = self.shared.scopes.lock().unwrap_or_else(|e| e.into_inner());
        scopes.retain(|scope| scope.strong_count() > 0);
        scopes.push(Arc::downgrade(&state));
        Scope { telemetry: self.clone(), state }
    }

    /// Something happened to the device mid-call (audio route, interruption, a denied permission):
    /// a process-level record with a display body, built here so every platform files it alike.
    pub fn device_event(&self, event: DeviceEvent) {
        self.emit_in(event.into(), &self.shared.process);
    }

    /// A captured log line. WebRTC only counts at error; the SDK and the core at the configured
    /// floor; the core's own telemetry module never (a rejected batch that produced a record that
    /// produced a batch would never end).
    pub fn log(&self, record: LogRecord) {
        if let Some(event) = self.log_event(record) {
            self.emit(event);
        }
    }

    /// The record as an event, or nothing when it is below the floor (WebRTC: error only) or is
    /// telemetry's own.
    pub(crate) fn log_event(&self, record: LogRecord) -> Option<TelemetryEvent> {
        let floor = match record.source {
            LogSource::WebRtc => self.log_severity().max(Severity::Error),
            _ => self.log_severity(),
        };
        if record.severity < floor {
            return None;
        }
        if record.source == LogSource::Ffi
            && record.logger.as_deref().is_some_and(|l| l.starts_with("livekit_telemetry"))
        {
            return None;
        }
        Some(record.into())
    }

    /// Queue an event or log record for export, filed under the session of the span it names
    /// (`span_id`), else under the pipeline's own process session. Stamped with the current time
    /// unless it carries one.
    ///
    /// A record with an empty `name` is a plain log line: only one at or above `log_severity`
    /// (default `Warn`) leaves the device. Discrete events and plain log lines each have a flood
    /// guard (`max_events_per_10min`); what they drop is counted as `rate_limited`.
    pub fn emit(&self, mut event: TelemetryEvent) {
        // A record emitted inside a room's span belongs to that room's session; anything else
        // is the process's own.
        let room = event.span_id.and_then(|id| {
            self.shared.spans.lock().unwrap_or_else(|e| e.into_inner()).scope_of(id)
        });
        // A span this pipeline cannot place (unknown, or long gone) is no link: the record goes
        // to the process session without it, never pointing at a span of another trace.
        if room.is_none() {
            event.span_id = None;
        }
        let session = room.unwrap_or_else(|| self.shared.process.clone());
        self.emit_in(event, &session);
    }

    fn log_severity(&self) -> Severity {
        self.shared.config.log_severity.unwrap_or(Severity::Warn)
    }

    pub(crate) fn emit_in(&self, event: TelemetryEvent, session: &Arc<ScopeState>) {
        if event.name.is_empty() && event.severity < self.log_severity() {
            return;
        }
        if self.shared.revoked() {
            return;
        }
        if !self.collects(session) {
            Counters::add(&self.shared.counters.disabled, 1);
            return;
        }
        let guard = if event.name.is_empty() { &self.shared.log_guard } else { &self.shared.guard };
        let admission = guard.lock().unwrap_or_else(|e| e.into_inner()).admit();
        if let Admission::Dropped { first } = admission {
            // Logged after the guard, and after any outer lock the caller holds (a line of a
            // connection is queued under the session's transition): a log line may call into
            // the host.
            if first {
                let max = self.shared.config.max_events_per_10min;
                crate::cache::diagnostic(
                    log::Level::Warn,
                    format!("flood: {max} records in 10 min; dropping until the window moves"),
                );
            }
            Counters::add(&self.shared.counters.rate_limited, 1);
            return;
        }
        if self.shared.store.push(QueuedEvent::new(event, session.clone())) {
            self.shared.overflow();
        }
    }

    /// Set a pipeline-wide attribute: SDK metadata, not an app API (app attributes are
    /// room-scoped, [`Scope::set_attribute`]). It is added at export to every record and span of
    /// every session unless the record — or its session — already carries the key, so records
    /// queued before the call get it too. `None` removes it. Rejected and counted as `invalid`
    /// when the key is empty or over 128 bytes, a string value is over 1024 bytes, the key is one
    /// the core sets on every record or span (`session.id`, `error.type`, `lk.outcome`), or 64
    /// keys are already set.
    pub fn set_attribute(&self, key: &str, value: Option<AttributeValue>) {
        let core_owned =
            matches!(key, upstream::SESSION_ID | upstream::ERROR_TYPE | semconv::LK_OUTCOME);
        if core_owned || !within_limits(key, value.as_ref()) {
            return self.count_invalid();
        }
        let mut global = self.shared.global.lock().unwrap_or_else(|e| e.into_inner());
        let full = global.len() >= MAX_CUSTOM_ATTRIBUTES && !global.iter().any(|a| a.key == key);
        if value.is_some() && full {
            drop(global);
            return self.count_invalid();
        }
        global.retain(|a| a.key != key);
        if let Some(value) = value {
            global.push(Attribute::new(key, value));
        }
    }

    pub(crate) fn begin_span_in(
        &self,
        name: &str,
        kind: SpanKind,
        parent: Option<u64>,
        session: &Arc<ScopeState>,
    ) -> u64 {
        // After the opt-out nothing opens: 0 is never a span id, so the span is detached.
        if self.shared.revoked() {
            return 0;
        }
        self.shared.before_commit();
        logged_after(|| {
            self.shared.spans.lock().unwrap_or_else(|e| e.into_inner()).begin_in(
                name,
                kind,
                parent,
                session.clone(),
            )
        })
    }

    /// Window one report's `getStats()` readings under `session`, under one windows lock, so
    /// nothing ends a poll between its layers. Readings never count against the flood guard.
    pub(crate) fn record_stats_in(&self, samples: Vec<RtcStatsSample>, session: &Arc<ScopeState>) {
        if samples.is_empty() || self.shared.revoked() || !self.collects(session) {
            return;
        }
        self.shared.before_commit();
        // One capture time for the report's unstamped samples: its layers are one poll.
        self.shared
            .windows
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .record_batch_in(samples, session);
    }

    /// Whether a log line of `severity` from `session` can still be queued. A caller asks before
    /// it formats the line, and [`emit_in`](Self::emit_in) decides again when it queues the
    /// record. A line that the project of `session` cannot receive counts as `disabled`.
    #[cfg(feature = "context")]
    pub(crate) fn admits_log(&self, severity: Severity, session: &ScopeState) -> bool {
        if severity < self.log_severity() || self.shared.revoked() {
            return false;
        }
        let collects = self.collects(session);
        if !collects {
            Counters::add(&self.shared.counters.disabled, 1);
        }
        collects
    }

    /// Whether `session` still collects: not once its project is known to receive nothing
    /// (self-hosted server, no observability grant, disabled by the collector) — its records are
    /// dropped at the door, never written to the cache.
    fn collects(&self, session: &ScopeState) -> bool {
        let route = session.route();
        let owner = if session.trace_id == self.shared.process.trace_id {
            PROCESS_OWNER
        } else {
            session.hex()
        };
        let destinations = self.shared.destinations.lock().unwrap_or_else(|e| e.into_inner());
        destinations.alive(route.as_deref(), Some(owner))
    }

    /// Change something a session's RTC windows captured when they opened (its correlation
    /// attributes, its project), atomically with respect to readings, which record under the same
    /// lock: under the windows lock, check the change is `accept`ed, close the session's open
    /// windows, then `apply` it. Returns whether it was accepted.
    pub(crate) fn with_windows_split(
        &self,
        session: &ScopeState,
        accept: impl FnOnce() -> bool,
        apply: impl FnOnce(),
    ) -> bool {
        let closed = {
            let mut windows = self.shared.windows.lock().unwrap_or_else(|e| e.into_inner());
            if !accept() {
                return false;
            }
            let closed = windows.split(session);
            apply();
            closed
        };
        for window in closed {
            if self.shared.store.push(window) {
                self.shared.overflow();
            }
        }
        true
    }

    /// Close and forget the RTC windows of one track (or, with `None`, of the whole session):
    /// the last partial window is queued now instead of at the next tick.
    pub(crate) fn retire_stats(&self, session: &Arc<ScopeState>, track_id: Option<&str>) {
        let closed =
            self.shared.windows.lock().unwrap_or_else(|e| e.into_inner()).retire(session, track_id);
        for window in closed {
            // Windows bypass the flood guard: they are the pipeline's own, bounded output.
            if self.shared.store.push(window) {
                self.shared.overflow();
            }
        }
    }

    /// Tell the pipeline what the device looks like. Emits the `lk.device.*.changed` events for
    /// whatever differs from the last state (everything, the first time) and re-tunes the
    /// pipeline (`SPEC.md`, Cadence policy): pressure stretches the cadence up to 4×, a
    /// constrained network or a nearly empty battery holds uploads, and entering the background
    /// flushes once right away.
    pub fn set_device_state(&self, state: DeviceState) {
        // The change events are made and stamped under the device lock, so two concurrent
        // updates report their changes at the times they were applied; they are emitted once
        // it is released, since capturing them may log, and a log line may call into the host.
        let (events, before) = {
            let mut previous = self.shared.device.lock().unwrap_or_else(|e| e.into_inner());
            let mut events = state.change_events(previous.as_ref());
            for event in &mut events {
                event.timestamp_ns.get_or_insert_with(now_unix_nanos);
            }
            (events, previous.replace(state).unwrap_or_default())
        };
        for event in events {
            self.emit(event);
        }
        // Only three things are worth a wake-up: entering the background (export now, the app
        // may be suspended), a hold changing (re-evaluate; nothing new is encoded for it) and the
        // cadence changing (the pending tick is re-derived: relief brings it forward).
        let offline = |s: &DeviceState| s.network == crate::NetworkType::Unavailable;
        if state.app_state == crate::AppState::Background && before.app_state != state.app_state {
            self.shared.backgrounded.store(true, Ordering::SeqCst);
            self.shared.wake.notify_one();
        } else if before.holds_uploads() != state.holds_uploads()
            || offline(&before) != offline(&state)
        {
            self.shared.release();
        } else if before.cadence_factor() != state.cadence_factor() {
            self.shared.wake.notify_one();
        }
    }

    /// Cache everything queued and upload the whole cache — no per-pass budget — as far as the
    /// holds and pauses in force allow. Returns when that pass is over.
    pub async fn flush(&self) {
        self.command(Command::Flush).await;
    }

    /// Flush, then stop the exporter, and return once it has stopped. The exporter gives the
    /// network `export_timeout_ms`, then cancels the request in flight and exits; what did not
    /// go out stays cached (with a [`FileCache`], for the next launch). Events emitted afterwards
    /// are never exported. If the exporter is not running at all, this gives up after
    /// [`shutdown_bound`](Self::shutdown_bound).
    pub async fn shutdown(&self) {
        let _ = timeout(self.shutdown_bound(), self.command(Command::Shutdown)).await;
    }

    /// The longest [`shutdown`](Self::shutdown) waits: the export timeout (1 s at least) plus 1 s.
    pub fn shutdown_bound(&self) -> Duration {
        self.shared.config.export_timeout() + SHUTDOWN_GRACE
    }

    /// Pipeline health: drops by reason, uploads, cached batches. The same numbers ride to the
    /// backend as `lk.telemetry.report` events whenever something went wrong. Counts the cached
    /// batches by listing the cache synchronously (a directory listing with a [`FileCache`]).
    pub fn stats(&self) -> TelemetryStats {
        TelemetryStats::new(
            self.shared.counters.snapshot(),
            self.shared.cache.pending().len() as u64,
            *self.shared.status.lock().unwrap_or_else(|e| e.into_inner()),
        )
    }

    /// Opt-out: stop the exporter without another upload and delete everything it holds — the
    /// queue, open and finished spans, RTC windows and every cached batch, on disk included.
    /// Events emitted afterwards go nowhere. Returns `false` when the storage refused to delete
    /// something (it is logged; the files stay until a later purge or configure succeeds).
    /// Waits for the exporter to stop: if the returned [`Exporter`] is still held but was never
    /// spawned, that wait lasts `export_timeout_ms` (1 s at least) plus 1 s; once it is dropped
    /// the wait ends at once, as for [`shutdown`](Self::shutdown).
    pub async fn purge(&self) -> bool {
        self.shared.purge().await
    }

    async fn command(&self, make: impl FnOnce(oneshot::Sender<()>) -> Command) {
        let (done, wait) = oneshot::channel();
        if self.commands.send(make(done)).is_ok() {
            let _ = wait.await;
        }
    }
}

/// Which LiveKit client SDK is reporting: `service.name` becomes `livekit-client-<sdk>`.
#[cfg_attr(feature = "uniffi", derive(uniffi::Enum))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sdk {
    /// `client-sdk-swift`.
    Swift,
    /// `client-sdk-android`.
    Android,
    /// `client-sdk-flutter`.
    Flutter,
    /// `client-sdk-react-native`.
    ReactNative,
    /// `client-sdk-unity`.
    Unity,
    /// The Rust SDK.
    Rust,
}

impl Sdk {
    fn as_str(self) -> &'static str {
        match self {
            Self::Swift => "swift",
            Self::Android => "android",
            Self::Flutter => "flutter",
            Self::ReactNative => "react-native",
            Self::Unity => "unity",
            Self::Rust => "rust",
        }
    }
}

/// The reporting SDK and the device it runs on. Lowered to semconv: `service.name`,
/// `service.version`, `os.name`, `os.version`, `device.model.identifier`.
#[cfg_attr(feature = "uniffi", derive(uniffi::Record))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TelemetryResource {
    /// The reporting SDK (`service.name`).
    pub sdk: Sdk,
    /// Its version (`service.version`).
    pub sdk_version: String,
    /// The OS name (`os.name`, e.g. `iOS`).
    pub os_name: String,
    /// The OS version (`os.version`).
    pub os_version: String,
    /// The device model (`device.model.identifier`, e.g. `iPhone15,2`), when known.
    #[cfg_attr(feature = "uniffi", uniffi(default))]
    pub device_model: Option<String>,
}

impl TelemetryResource {
    pub(crate) fn attributes(&self) -> Vec<Attribute> {
        let mut out = vec![
            Attribute::new(upstream::SERVICE_NAME, format!("livekit-client-{}", self.sdk.as_str())),
            Attribute::new(upstream::SERVICE_VERSION, self.sdk_version.as_str()),
            Attribute::new(upstream::OS_NAME, self.os_name.as_str()),
            Attribute::new(upstream::OS_VERSION, self.os_version.as_str()),
        ];
        if let Some(model) = &self.device_model {
            out.push(Attribute::new(upstream::DEVICE_MODEL_IDENTIFIER, model.as_str()));
        }
        out
    }
}

/// Lower the typed resource, then fill in the `telemetry.sdk.*` attributes and a fallback
/// `service.name`. Attributes already present (the open bag) win.
fn add_sdk_resource(resource: &mut Vec<Attribute>, sdk: Option<&TelemetryResource>) {
    for attribute in sdk.map(TelemetryResource::attributes).unwrap_or_default() {
        if !resource.iter().any(|a| a.key == attribute.key) {
            resource.push(attribute);
        }
    }
    let defaults = [
        (upstream::SERVICE_NAME, "livekit-client"),
        (upstream::TELEMETRY_SDK_NAME, env!("CARGO_PKG_NAME")),
        (upstream::TELEMETRY_SDK_LANGUAGE, upstream::telemetry_sdk_language::RUST),
        (upstream::TELEMETRY_SDK_VERSION, env!("CARGO_PKG_VERSION")),
    ];
    for (key, value) in defaults {
        if !resource.iter().any(|a| a.key == key) {
            resource.push(Attribute::new(key, value));
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::{
        collections::VecDeque,
        fs,
        path::{Path, PathBuf},
        sync::Mutex,
    };

    use prost::Message;

    use super::*;
    use crate::{
        cache::temp_dir,
        proto::opentelemetry::proto::{
            collector::{logs::v1::ExportLogsServiceRequest, trace::v1::ExportTraceServiceRequest},
            common::v1::any_value::Value,
            logs::v1::LogRecord,
            trace::v1::{span, status},
        },
        AppState, ExportError, ExportRequest, ExportResponse, ReconnectReason, RoomIdentity,
        SpanName, SpanOutcome, SpanStep, StreamDirection, ThermalState, TrackKind,
    };

    /// A record built by `log_with` goes to the pipeline it read, even when the builder replaces
    /// the installed pipeline, and is refused when the builder opts out. The builder holds no
    /// global lock, and the pipeline it read is freed once its last handle goes.
    #[tokio::test(start_paused = true)]
    async fn a_record_built_during_a_lifecycle_change_goes_to_its_snapshot_only() {
        let _global = crate::global::TEST_LOCK.lock().await;
        crate::global::reset_for_test();
        fn line(body: &str) -> crate::LogRecord {
            crate::LogRecord {
                severity: Severity::Warn,
                source: LogSource::Sdk,
                body: body.into(),
                logger: None,
                function: None,
                file: None,
                line: None,
                timestamp_ns: None,
                span_id: None,
            }
        }
        let sent = |transport: &FakeTransport, text: &str| {
            transport.sent().iter().any(|request| {
                let body = gunzip(&request.body);
                body.windows(text.len()).any(|w| w == text.as_bytes())
            })
        };
        let (first, second) = (FakeTransport::scripted([]), FakeTransport::scripted([]));
        let read = pipeline(first.clone());
        let freed = Arc::downgrade(&read.shared);
        assert!(crate::global::install(read, Vec::new()).is_none());
        let mut replaced = None;
        crate::global::log_with(|| {
            replaced = crate::global::uninstall();
            assert!(crate::global::install(pipeline(second.clone()), Vec::new()).is_none());
            Some(line("built during the replace"))
        });
        let replaced = replaced.expect("the pipeline the builder read");
        replaced.flush().await;
        crate::global::flush().await;
        assert!(sent(&first, "built during the replace"), "it goes to the pipeline it read");
        assert!(!sent(&second, "built during the replace"), "never to the replacing one");

        let mut purge = None;
        crate::global::log_with(|| {
            purge = Some(crate::global::disable());
            Some(line("built during the opt-out"))
        });
        purge.expect("the purge").await;
        crate::global::flush().await;
        assert!(!sent(&second, "built during the opt-out"), "refused once revoked");

        replaced.shutdown().await;
        drop(replaced);
        tokio::task::yield_now().await;
        assert!(freed.upgrade().is_none(), "the pipeline the builder read is freed");
        crate::global::reset_for_test();
    }

    #[tokio::test(start_paused = true)]
    async fn the_process_pipeline_no_ops_until_installed() {
        let _global = crate::global::TEST_LOCK.lock().await;
        crate::global::reset_for_test();
        /// A warning from the SDK with this body.
        fn line(body: &str) -> crate::LogRecord {
            crate::LogRecord {
                severity: Severity::Warn,
                source: LogSource::Sdk,
                body: body.into(),
                logger: None,
                function: None,
                file: None,
                line: None,
                timestamp_ns: None,
                span_id: None,
            }
        }
        crate::global::log(line("hmm"));
        crate::global::log_with(|| panic!("a record built while no pipeline is installed"));
        assert!(crate::global::scope().is_none());
        assert_eq!(crate::global::diagnostics(), "off");
        struct Counting(std::sync::atomic::AtomicU32, std::sync::atomic::AtomicU32);
        impl crate::global::TelemetryInstrument for Counting {
            fn start(&self) {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                crate::global::log(line("from start"));
            }
            fn stop(&self) {
                self.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let instrument = Arc::new(Counting(Default::default(), Default::default()));
        let transport = FakeTransport::scripted([]);
        let telemetry = pipeline(transport.clone());
        // Observable destruction: nothing global keeps the pipeline once it is shut down.
        let freed = Arc::downgrade(&telemetry.shared);
        assert!(crate::global::install(telemetry, vec![instrument.clone()]).is_none());
        assert_eq!(instrument.0.load(std::sync::atomic::Ordering::SeqCst), 1, "started on install");
        crate::global::log_with(|| Some(line("hmm")));
        crate::global::flush().await;
        assert_eq!(records(&transport.sent()[0]).len(), 2, "the instrument's own line and ours");
        assert!(crate::global::diagnostics().starts_with("ok, sent 1"));
        crate::global::shutdown().await;
        tokio::task::yield_now().await;
        assert!(freed.upgrade().is_none(), "the pipeline is freed");
        assert_eq!(
            instrument.1.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "stopped on shutdown"
        );
        assert!(crate::global::current().is_none());
        crate::global::log(line("hmm"));

        // The opt-out is one-way for the process, so it closes this — the only test that touches
        // the global switch: the installed pipeline is purged and later installs are refused.
        // A pipeline replaced but still draining is revoked too, and installs racing the opt-out
        // are either purged by it or refused.
        let transport = FakeTransport::scripted([]);
        crate::global::install(pipeline(transport.clone()), Vec::new());
        let draining = crate::global::install(pipeline(transport.clone()), Vec::new())
            .expect("the replaced pipeline, handed back to drain");
        let racers: Vec<_> = (0..8)
            .map(|_| {
                let transport = transport.clone();
                std::thread::spawn(move || {
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_time()
                        .build()
                        .expect("runtime");
                    runtime.block_on(async {
                        let _ = crate::global::install(pipeline(transport), Vec::new());
                    })
                })
            })
            .collect();
        crate::global::disable().await;
        for racer in racers {
            racer.join().expect("racer");
        }
        // A generation replaced by a racer before the opt-out may have sent its summary; from
        // here on nothing may be sent.
        let before = transport.sent().len();
        assert!(crate::global::is_disabled() && crate::global::current().is_none());
        assert!(draining.shared.revoked(), "the draining generation is revoked");
        draining.emit(TelemetryEvent::new("lk.ping"));
        draining.shutdown().await;
        let refused = crate::global::install(pipeline(transport.clone()), Vec::new());
        assert!(refused.is_some(), "handed back instead of installed");
        crate::global::log(line("hmm"));
        crate::global::flush().await;
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert_eq!(transport.sent().len(), before, "nothing collected or uploaded after it");
        crate::global::reset_for_test();
    }

    #[tokio::test(start_paused = true)]
    async fn typed_spans_hold_uploads_while_connecting_and_export_when_ended() {
        let transport = FakeTransport::scripted([]);
        let telemetry = pipeline(transport.clone());
        let session = telemetry.begin_scope();
        let span = session
            .start(SpanName::Reconnect { reason: ReconnectReason::SignalDisconnected }, None);
        telemetry.emit(TelemetryEvent::new("lk.ping"));
        telemetry.flush().await;
        assert!(transport.sent().is_empty(), "an open reconnect holds uploads");
        span.step(SpanStep::Attempt { number: 1, full: false });
        span.end(SpanOutcome::Ok, None);
        assert!(span.context().is_some_and(|c| c.trace_id == session.trace_id()));
        telemetry.flush().await;
        assert!(transport.sent().iter().any(|r| r.url.contains("traces")), "the span is exported");
    }

    pub(crate) fn exported_spans(
        transport: &FakeTransport,
    ) -> Vec<crate::proto::opentelemetry::proto::trace::v1::Span> {
        transport
            .sent()
            .iter()
            .filter(|r| r.url.contains("traces"))
            .flat_map(|r| {
                ExportTraceServiceRequest::decode(&gunzip(&r.body)[..])
                    .expect("otlp")
                    .resource_spans
                    .into_iter()
                    .flat_map(|rs| rs.scope_spans.into_iter().flat_map(|ss| ss.spans))
            })
            .collect()
    }

    #[tokio::test(start_paused = true)]
    async fn the_subscribe_span_is_owned_by_the_core() {
        use crate::{SpanTrack, TrackSource};
        let transport = FakeTransport::scripted([]);
        let telemetry = pipeline(transport.clone());
        let session = telemetry.begin_scope();
        let track = |sid: &str| SpanTrack {
            sid: Some(sid.into()),
            kind: TrackKind::Video,
            source: TrackSource::Camera,
            remote_identity: Some("bob".into()),
        };
        // Intent, confirmation, then the first inbound reading with bytes: ok.
        session.subscribe_started(track("TR_a"));
        session.subscribed(track("TR_a"));
        let mut empty = RtcStatsSample::new("TR_a", TrackKind::Video, StreamDirection::Inbound);
        empty.bytes = Some(0);
        session.record_stats(empty);
        let mut media = RtcStatsSample::new("TR_a", TrackKind::Video, StreamDirection::Inbound);
        media.bytes = Some(1_500);
        session.record_stats(media);
        // A second one nobody hears from — not a single reading, no other activity: the core's own
        // clock times it out. A third: unpublished before media.
        session.subscribe_started(track("TR_b"));
        session.subscribe_started(track("TR_c"));
        session.track_ended("TR_c");
        tokio::time::sleep(Scope::SUBSCRIBE_TIMEOUT + Duration::from_secs(1)).await;
        session.subscribe_started(track("TR_d"));
        telemetry.flush().await;

        let spans = exported_spans(&transport);
        let by_sid = |sid: &str| {
            spans
                .iter()
                .find(|s| {
                    s.attributes.iter().any(|kv| {
                        kv.key == "lk.track_id"
                            && kv.value.as_ref().and_then(|v| v.value.clone())
                                == Some(Value::StringValue(sid.into()))
                    })
                })
                .unwrap_or_else(|| panic!("span for {sid}"))
        };
        let ok = by_sid("TR_a");
        assert_eq!(ok.name, "lk.subscribe");
        assert_eq!(
            ok.events.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(),
            ["subscribed", "first_media"]
        );
        assert!(ok.attributes.iter().any(|kv| kv.key == "lk.outcome"
            && kv.value.as_ref().and_then(|v| v.value.clone())
                == Some(Value::StringValue("ok".into()))));
        let timed_out = by_sid("TR_b");
        assert_eq!(
            timed_out.status.as_ref().map(|s| s.code),
            Some(status::StatusCode::Error as i32)
        );
        assert!(timed_out.attributes.iter().any(|kv| kv.key == "error.type"
            && kv.value.as_ref().and_then(|v| v.value.clone())
                == Some(Value::StringValue("timed_out".into()))));
        assert!(
            spans.iter().filter(|s| s.name == "lk.subscribe").count() >= 3,
            "cancelled exports too"
        );
        assert!(
            !spans.iter().any(|s| s.attributes.iter().any(|kv| kv.key == "lk.track_id"
                && kv.value.as_ref().and_then(|v| v.value.clone())
                    == Some(Value::StringValue("TR_d".into())))),
            "still open"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn room_identity_and_resource_are_typed() {
        let transport = FakeTransport::scripted([]);
        let mut config = test_config();
        config.sdk = Some(TelemetryResource {
            sdk: Sdk::Swift,
            sdk_version: "2.16.0".into(),
            os_name: "iOS".into(),
            os_version: "19.0".into(),
            device_model: Some("iPhone17,1".into()),
        });
        let telemetry = start_with_collector(config, transport.clone());
        let session = telemetry.begin_scope();
        session.set_room(RoomIdentity {
            sid: Some("RM_a".into()),
            name: Some("telemetry".into()),
            ..Default::default()
        });
        session.emit(TelemetryEvent::new("lk.ping"));
        telemetry.device_event(DeviceEvent::AudioInterruption { began: true });
        telemetry.flush().await;
        let sent = transport.sent();
        let logs: Vec<LogRecord> = sent.iter().flat_map(records).collect();
        let with_room =
            logs.iter().find(|r| attribute(r, "lk.room_id").is_some()).expect("room record");
        assert_eq!(attribute(with_room, "lk.room_id"), Some(Value::StringValue("RM_a".into())));
        assert!(logs.iter().any(|r| r.body.as_ref().and_then(|b| b.value.clone())
            == Some(Value::StringValue("audio interruption began".into()))));
        let decoded =
            ExportLogsServiceRequest::decode(&gunzip(&sent[0].body)[..]).expect("valid OTLP");
        let resource = decoded.resource_logs[0].resource.as_ref().expect("resource");
        let value = |key: &str| {
            resource
                .attributes
                .iter()
                .find(|kv| kv.key == key)
                .and_then(|kv| kv.value.as_ref())
                .and_then(|v| v.value.clone())
        };
        assert_eq!(value("service.name"), Some(Value::StringValue("livekit-client-swift".into())));
        assert_eq!(value("device.model.identifier"), Some(Value::StringValue("iPhone17,1".into())));
        assert!(value("telemetry.sdk.name").is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn log_records_apply_the_source_floor_and_carry_code_attributes() {
        let transport = FakeTransport::scripted([]);
        let telemetry = pipeline(transport.clone());
        let line = |source, severity, logger: &str| crate::LogRecord {
            severity,
            source,
            body: "boom".into(),
            logger: Some(logger.into()),
            function: Some("connect()".into()),
            file: Some("Room.swift".into()),
            line: Some(42),
            timestamp_ns: None,
            span_id: None,
        };
        telemetry.log(line(LogSource::WebRtc, Severity::Warn, "sctp.cc"));
        telemetry.log(line(LogSource::Sdk, Severity::Info, "Room"));
        telemetry.log(line(LogSource::Ffi, Severity::Error, "livekit_telemetry::exporter"));
        telemetry.log(line(LogSource::Sdk, Severity::Warn, "Room"));
        telemetry.log(line(LogSource::WebRtc, Severity::Error, "sctp.cc"));
        telemetry.flush().await;
        let sent = transport.sent();
        assert_eq!(sent.len(), 1);
        let logs = records(&sent[0]);
        assert_eq!(logs.len(), 2, "sdk warn + webrtc error; not webrtc warn, sdk info, own module");
        let sdk = &logs[0];
        assert_eq!(attribute(sdk, "lk.log.source"), Some(Value::StringValue("sdk".into())));
        assert_eq!(attribute(sdk, "lk.log.logger"), Some(Value::StringValue("Room".into())));
        assert_eq!(
            attribute(sdk, "code.function.name"),
            Some(Value::StringValue("connect()".into()))
        );
        assert_eq!(attribute(sdk, "code.line.number"), Some(Value::IntValue(42)));
        assert_eq!(
            sdk.body.as_ref().and_then(|b| b.value.clone()),
            Some(Value::StringValue("boom".into()))
        );
        assert_eq!(attribute(&logs[1], "lk.log.source"), Some(Value::StringValue("webrtc".into())));
    }

    /// Fail a test wait that could otherwise hang, naming the line that waited. The bound
    /// outlasts one export timeout, which a flush through a hanging transport waits out.
    #[track_caller]
    pub(crate) fn bounded<F: std::future::Future>(
        future: F,
    ) -> impl std::future::Future<Output = F::Output> {
        let caller = std::panic::Location::caller();
        let bound = Duration::from_millis(test_config().export_timeout_ms) + Duration::from_secs(5);
        async move {
            timeout(bound, future).await.unwrap_or_else(|_| panic!("{caller}: hung for {bound:?}"))
        }
    }

    #[derive(Default)]
    pub(crate) struct FakeTransport {
        requests: Mutex<Vec<ExportRequest>>,
        /// When each request arrived.
        times: Mutex<Vec<Instant>>,
        script: Mutex<VecDeque<Result<ExportResponse, ExportError>>>,
        /// A directory whose files are counted at every request, before it is answered.
        watched: Mutex<Option<PathBuf>>,
        files_seen: Mutex<Vec<usize>>,
    }

    impl FakeTransport {
        pub(crate) fn scripted(
            results: impl IntoIterator<Item = Result<ExportResponse, ExportError>>,
        ) -> Arc<Self> {
            Arc::new(Self {
                script: Mutex::new(results.into_iter().collect()),
                ..Default::default()
            })
        }
        pub(crate) fn sent(&self) -> Vec<ExportRequest> {
            self.requests.lock().expect("lock").clone()
        }

        /// When each request arrived, in order.
        pub(crate) fn times(&self) -> Vec<Instant> {
            self.times.lock().expect("lock").clone()
        }

        /// Count the files in `dir` at every request, before it is answered.
        pub(crate) fn watch(&self, dir: &Path) {
            *self.watched.lock().expect("lock") = Some(dir.to_owned());
        }

        /// The file counts [`watch`](Self::watch) saw, one per request.
        pub(crate) fn files_seen(&self) -> Vec<usize> {
            self.files_seen.lock().expect("lock").clone()
        }

        /// Queue more answers.
        pub(crate) fn then(
            &self,
            results: impl IntoIterator<Item = Result<ExportResponse, ExportError>>,
        ) {
            self.script.lock().expect("lock").extend(results);
        }
    }

    #[async_trait::async_trait]
    impl TelemetryTransport for FakeTransport {
        async fn send(&self, request: ExportRequest) -> Result<ExportResponse, ExportError> {
            self.requests.lock().expect("lock").push(request);
            self.times.lock().expect("lock").push(Instant::now());
            let watched = self.watched.lock().expect("lock").clone();
            if let Some(dir) = watched {
                self.files_seen.lock().expect("lock").push(files_in(&dir));
            }
            let scripted = self.script.lock().expect("lock").pop_front();
            scripted.unwrap_or_else(|| Ok(ExportResponse::accepted()))
        }
    }

    /// An HTTP answer with this status, headers and body.
    pub(crate) fn answer(
        status: u16,
        headers: &[(&str, &str)],
        body: &[u8],
    ) -> Result<ExportResponse, ExportError> {
        Ok(ExportResponse {
            status,
            headers: headers.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
            body: body.to_vec(),
        })
    }

    /// The old defaults (1 s export, 15 s windows): the pipeline mechanics tests reason in
    /// those; the conservative production defaults have their own tests.
    pub(crate) fn test_config() -> TelemetryConfig {
        TelemetryConfig { flush_interval_ms: 1000, stats_window_ms: 15_000, ..Default::default() }
    }

    pub(crate) fn gunzip(body: &[u8]) -> Vec<u8> {
        use std::io::Read;
        let mut out = Vec::new();
        flate2::read::GzDecoder::new(body).read_to_end(&mut out).expect("gzip body");
        out
    }

    pub(crate) fn offline() -> Result<ExportResponse, ExportError> {
        Err(ExportError::Retryable { reason: "offline".into(), retry_after_ms: None })
    }

    pub(crate) fn offline_forever() -> impl Iterator<Item = Result<ExportResponse, ExportError>> {
        std::iter::repeat_with(offline).take(64)
    }

    pub(crate) fn pipeline(transport: Arc<FakeTransport>) -> Telemetry {
        start_with_collector(test_config(), transport)
    }

    pub(crate) fn persisted_pipeline(transport: Arc<FakeTransport>, dir: &Path) -> Telemetry {
        let mut config = test_config();
        config.storage_dir = Some(dir.to_string_lossy().into_owned());
        start_with_collector(config, transport)
    }

    /// The process session's view of the pipeline, for tests that need no Room. Production code
    /// goes through a [`Scope`]; these exist only in tests.
    impl Telemetry {
        /// Point every upload at `endpoint`, as [`ENDPOINT_OVERRIDE_ENV`] does.
        pub(crate) fn override_endpoint(&self, endpoint: &str) {
            *self.shared.destinations.lock().expect("lock") = Destinations::new(Some(endpoint));
        }

        /// The process session's trace id.
        pub(crate) fn trace_id(&self) -> String {
            self.shared.process.hex().to_owned()
        }

        /// Window a reading under the process session.
        pub(crate) fn record_stats(&self, sample: RtcStatsSample) {
            self.record_stats_in(vec![sample], &self.shared.process);
        }

        /// An app event under the process session.
        pub(crate) fn emit_custom(&self, name: &str, attributes: Vec<Attribute>) {
            let process = Scope { telemetry: self.clone(), state: self.shared.process.clone() };
            process.emit_custom(name, attributes);
        }
    }

    /// A running pipeline whose uploads all go to `http://collector` (the test override).
    pub(crate) fn start_with_collector(
        config: TelemetryConfig,
        transport: Arc<FakeTransport>,
    ) -> Telemetry {
        let telemetry = start_cloud(config, transport);
        telemetry.override_endpoint("http://collector");
        telemetry
    }

    /// A running pipeline with LiveKit Cloud routing: nothing uploads before `set_server`.
    pub(crate) fn start_cloud(config: TelemetryConfig, transport: Arc<FakeTransport>) -> Telemetry {
        let (telemetry, exporter) = Telemetry::new(config, transport);
        tokio::spawn(exporter.run());
        telemetry
    }

    pub(crate) fn files_in(dir: &Path) -> usize {
        fs::read_dir(dir).map(|d| d.count()).unwrap_or(0)
    }

    pub(crate) fn records(request: &ExportRequest) -> Vec<LogRecord> {
        let decoded =
            ExportLogsServiceRequest::decode(&gunzip(&request.body)[..]).expect("valid OTLP");
        decoded.resource_logs[0].scope_logs[0].log_records.clone()
    }

    pub(crate) fn event_names(request: &ExportRequest) -> Vec<String> {
        records(request).iter().map(|r| r.event_name.clone()).collect()
    }

    pub(crate) fn attribute(record: &LogRecord, key: &str) -> Option<Value> {
        record.attributes.iter().find(|kv| kv.key == key)?.value.as_ref()?.value.clone()
    }

    #[tokio::test(start_paused = true)]
    async fn batches_events_into_one_otlp_request() {
        let transport = FakeTransport::scripted([]);
        let telemetry = pipeline(transport.clone());
        for _ in 0..3 {
            telemetry.emit(TelemetryEvent::new("lk.ping"));
        }
        telemetry.flush().await;

        let sent = transport.sent();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].url, "http://collector/v1/logs");
        assert_eq!(sent[0].headers["Content-Type"], "application/x-protobuf");
        assert_eq!(event_names(&sent[0]), ["lk.ping"; 3]);
        let decoded =
            ExportLogsServiceRequest::decode(&gunzip(&sent[0].body)[..]).expect("valid OTLP");
        let resource = decoded.resource_logs[0].resource.as_ref().expect("resource");
        assert!(resource.attributes.iter().any(|kv| kv.key == "telemetry.sdk.name"));
        assert_eq!(telemetry.stats().dropped, 0);
        assert_eq!(telemetry.stats().uploads_sent, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn failed_upload_waits_in_memory_and_is_retried_after_backoff() {
        let transport = FakeTransport::scripted([offline()]);
        let telemetry = pipeline(transport.clone());
        telemetry.emit(TelemetryEvent::new("lk.ping"));
        telemetry.flush().await;
        assert_eq!(transport.sent().len(), 1, "one attempt: retrying is the backoff's job");
        assert_eq!(telemetry.stats().dropped, 0, "kept in the memory cache, not dropped");
        assert_eq!(telemetry.stats().upload_failures, 1);
        assert_eq!(telemetry.stats().cached_batches, 1);

        telemetry.flush().await;
        assert_eq!(transport.sent().len(), 1, "backoff: no upload right away");

        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(transport.sent().len(), 2, "retried once the backoff elapsed, before the tick");
        assert_eq!(event_names(&transport.sent()[1]), ["lk.ping"]);
        assert_eq!(telemetry.stats().cached_batches, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn self_telemetry_report_rides_along_after_problems() {
        let transport = FakeTransport::scripted([offline(), offline(), offline()]);
        let telemetry = pipeline(transport.clone());
        telemetry.emit(TelemetryEvent::new("lk.ping"));
        telemetry.flush().await;
        tokio::time::sleep(Duration::from_secs(61)).await; // backoff over, batch uploads

        telemetry.emit(TelemetryEvent::new("lk.ping"));
        telemetry.flush().await;
        let sent = transport.sent();
        let last = &sent[sent.len() - 1];
        assert_eq!(event_names(last), ["lk.ping", "lk.telemetry.report"]);
        let report = &records(last)[1];
        assert_eq!(attribute(report, "lk.telemetry.uploads.failed"), Some(Value::IntValue(3)));
        assert_eq!(attribute(report, "lk.telemetry.uploads.sent"), Some(Value::IntValue(1)));
        assert_eq!(attribute(report, "lk.telemetry.cache.batches"), Some(Value::IntValue(0)));
        assert_eq!(attribute(report, "lk.telemetry.dropped.queue_full"), None, "zeros omitted");

        telemetry.emit(TelemetryEvent::new("lk.ping"));
        telemetry.flush().await;
        let sent = transport.sent();
        assert_eq!(event_names(&sent[sent.len() - 1]), ["lk.ping"], "nothing new to report");
    }

    #[tokio::test(start_paused = true)]
    async fn queue_overflow_is_counted_by_reason() {
        let mut config = test_config();
        config.max_queue_size = 1;
        let telemetry = start_with_collector(config, FakeTransport::scripted([]));
        for _ in 0..3 {
            telemetry.emit(TelemetryEvent::new("lk.ping"));
        }
        let stats = telemetry.stats();
        assert_eq!(stats.dropped_queue_full, 2);
        assert_eq!(stats.dropped, 2);
    }

    #[tokio::test(start_paused = true)]
    async fn rejected_batch_is_dropped_without_retry() {
        let transport =
            FakeTransport::scripted([Err(ExportError::Rejected { reason: "400".into() })]);
        let telemetry = pipeline(transport.clone());
        telemetry.emit(TelemetryEvent::new("lk.ping"));
        telemetry.flush().await;

        assert_eq!(transport.sent().len(), 1);
        assert_eq!(telemetry.stats().dropped_rejected, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn batch_is_written_before_upload_and_replayed_on_next_start() {
        let dir = temp_dir("replay");
        let first_transport = FakeTransport::scripted(offline_forever());
        first_transport.watch(&dir);
        let first = persisted_pipeline(first_transport.clone(), &dir);
        first.emit(TelemetryEvent::new("lk.ping"));
        first.flush().await;
        assert_eq!(first_transport.files_seen(), [1], "on disk before the network was tried");
        assert_eq!(first.stats().dropped, 0);
        assert_eq!(files_in(&dir), 1, "kept after the failure");
        // The first pipeline stops before the next one starts, as an app restart would.
        first.shutdown().await;
        drop(first);

        let second_transport = FakeTransport::scripted([]);
        let second = persisted_pipeline(second_transport.clone(), &dir);
        second.flush().await;
        let names: Vec<String> = second_transport.sent().iter().flat_map(event_names).collect();
        assert!(names.contains(&"lk.ping".to_owned()), "replayed on start: {names:?}");
        assert_eq!(files_in(&dir), 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test(start_paused = true)]
    async fn throttling_holds_uploads_and_keeps_collecting() {
        let dir = temp_dir("throttle");
        let transport = FakeTransport::scripted([answer(429, &[("Retry-After", "5")], b"")]);
        let telemetry = persisted_pipeline(transport.clone(), &dir);
        telemetry.emit(TelemetryEvent::new("lk.ping"));
        telemetry.flush().await;
        assert_eq!(transport.sent().len(), 1, "no retries on Retry-After");
        assert_eq!(files_in(&dir), 1, "the throttled batch stays cached");
        assert_eq!(telemetry.stats().dropped, 0);

        // A hold pauses uploads, not collection: what happens during the quiet window is the
        // part an operator most wants afterwards.
        telemetry.emit(TelemetryEvent::new("lk.ping"));
        telemetry.flush().await;
        assert_eq!(files_in(&dir), 2, "events inside the window are cached too");
        assert_eq!(telemetry.stats().dropped, 0, "and nothing is thrown away");

        tokio::time::sleep(Duration::from_secs(6)).await;
        assert_eq!(transport.sent().len(), 3, "both cached batches upload after Retry-After");
        assert_eq!(files_in(&dir), 0);
        let _ = fs::remove_dir_all(&dir);
    }

    /// The cache is the floor under a hold: outlast it and the oldest batches go, counted apart
    /// from an ordinary overflow so the report says *why* the session has a hole.
    #[tokio::test(start_paused = true)]
    async fn a_hold_longer_than_the_cache_reports_what_it_cost() {
        let dir = temp_dir("throttle-overflow");
        let transport = FakeTransport::scripted([answer(429, &[("Retry-After", "60")], b"")]);
        let mut config = test_config();
        config.storage_dir = Some(dir.to_string_lossy().into_owned());
        config.max_cache_bytes = 700; // a couple of batches, so the hold overruns it quickly
        let telemetry = start_with_collector(config, transport.clone());

        telemetry.emit(TelemetryEvent::new("lk.ping"));
        telemetry.flush().await;
        assert_eq!(telemetry.stats().dropped, 0, "the first batch is cached, not dropped");

        for _ in 0..8 {
            telemetry.emit(TelemetryEvent::new("lk.ping"));
            telemetry.flush().await;
        }
        let stats = telemetry.stats();
        assert!(stats.dropped_throttled > 0, "evictions inside a hold are attributed to it");
        assert_eq!(stats.dropped, stats.dropped_throttled, "and to nothing else");
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_offline_keeps_queue_on_disk() {
        let dir = temp_dir("spill");
        let transport = FakeTransport::scripted(offline_forever());
        let telemetry = persisted_pipeline(transport.clone(), &dir);
        telemetry.emit(TelemetryEvent::new("lk.ping"));
        telemetry.shutdown().await;

        // One file, or two when the first tick shipped the ping before shutdown added the summary.
        let files = files_in(&dir);
        assert!(
            (1..=2).contains(&files),
            "cached before the network was tried, kept after: {files}"
        );
        assert_eq!(telemetry.stats().dropped, 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test(start_paused = true)]
    async fn custom_cache_is_used_as_is() {
        let cache = Arc::new(MemoryCache::new(1 << 20));
        let transport = FakeTransport::scripted(offline_forever());
        let (telemetry, exporter) = Telemetry::with_cache(test_config(), transport, cache.clone());
        tokio::spawn(exporter.run());
        telemetry.emit(TelemetryEvent::new("lk.ping"));
        telemetry.flush().await;
        let pending = cache.pending();
        assert_eq!(pending.len(), 1);
        assert!(pending[0].contains("-1-l-"), "id carries count and signal: {}", pending[0]);
    }

    #[tokio::test(start_paused = true)]
    async fn device_state_emits_change_events_and_stretches_cadence() {
        let transport = FakeTransport::scripted([]);
        let telemetry = pipeline(transport.clone());
        telemetry.set_device_state(DeviceState {
            thermal: ThermalState::Critical,
            ..DeviceState::default()
        });
        telemetry.flush().await;
        let sent = transport.sent();
        assert_eq!(sent.len(), 1);
        let names = event_names(&sent[0]);
        assert!(names.contains(&"lk.device.thermal.changed".to_owned()), "{names:?}");
        assert_eq!(
            names.len(),
            4,
            "initial value for every known field (battery, low power unknown)"
        );
        let thermal = records(&sent[0])
            .into_iter()
            .find(|r| r.event_name == "lk.device.thermal.changed")
            .expect("thermal event");
        assert_eq!(
            attribute(&thermal, "lk.device.thermal.state"),
            Some(Value::StringValue("critical".into()))
        );

        // 1 s base interval × 4 under critical thermal pressure.
        telemetry.emit(TelemetryEvent::new("lk.ping"));
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(transport.sent().len(), 1, "not yet: cadence stretched to 4 s");
        tokio::time::sleep(Duration::from_millis(2_500)).await;
        assert_eq!(transport.sent().len(), 2, "exported on the stretched tick");
    }

    #[tokio::test(start_paused = true)]
    async fn requests_are_gzipped_and_low_priority() {
        let transport = FakeTransport::scripted([]);
        let telemetry = pipeline(transport.clone());
        telemetry.emit(TelemetryEvent::new("lk.ping"));
        telemetry.flush().await;
        let sent = transport.sent();
        assert_eq!(sent[0].headers["Content-Encoding"], "gzip");
        assert_eq!(sent[0].headers["Priority"], "u=7");
        assert_eq!(event_names(&sent[0]), ["lk.ping"]);
    }

    #[tokio::test(start_paused = true)]
    async fn uploads_hold_while_connecting_but_never_beyond_the_cap() {
        let transport = FakeTransport::scripted([]);
        let telemetry = pipeline(transport.clone());
        let connect = telemetry.begin_scope().start(SpanName::Connect, None);
        telemetry.emit(TelemetryEvent::new("lk.ping"));
        telemetry.flush().await;
        assert!(transport.sent().is_empty(), "the uplink belongs to signaling and ICE");
        assert_eq!(telemetry.stats().cached_batches, 1, "…but the batch is safely cached");

        tokio::time::sleep(Duration::from_secs(59)).await;
        assert!(transport.sent().is_empty(), "within the 60 s cap");
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(transport.sent().len(), 1, "held 60 s: one batch goes out regardless");
        assert_eq!(telemetry.stats().holds_capped, 1, "…and the starvation is counted");

        telemetry.emit(TelemetryEvent::new("lk.ping"));
        connect.end(SpanOutcome::Ok, None);
        telemetry.flush().await;
        assert_eq!(transport.sent().len(), 3, "connected: the ping and the connect span ship");
    }

    #[tokio::test(start_paused = true)]
    async fn bandwidth_limitation_does_not_hold_uploads() {
        // WebRTC reports `bandwidth` for minutes during ramp-up and for as long as an encoder
        // stalls; holding on it starved a real device of uploads for 8 minutes.
        let transport = FakeTransport::scripted([]);
        let telemetry = pipeline(transport.clone());
        let limited = |ms| RtcStatsSample {
            quality_limitation_bandwidth_ms: Some(ms),
            ..RtcStatsSample::new("TR_1", TrackKind::Video, StreamDirection::Outbound)
        };
        telemetry.record_stats(limited(0));
        telemetry.record_stats(limited(800));
        telemetry.emit(TelemetryEvent::new("lk.ping"));
        telemetry.flush().await;
        assert_eq!(transport.sent().len(), 1, "yielding to media is the transport's job");
    }

    #[tokio::test(start_paused = true)]
    async fn device_holds_uploads_and_a_backlog_replays_within_the_budget() {
        let transport = FakeTransport::scripted([]);
        let mut config = test_config();
        config.max_batches_per_upload = 2;
        let telemetry = start_with_collector(config, transport.clone());
        let call = telemetry.begin_scope();
        call.set_server("wss://p.livekit.cloud", "token"); // the budget applies next to a call
        telemetry.set_device_state(DeviceState { network_constrained: true, ..Default::default() });
        for _ in 0..5 {
            telemetry.emit(TelemetryEvent::new("lk.ping"));
            telemetry.flush().await;
        }
        assert!(transport.sent().is_empty(), "Low Data Mode: record, do not upload");
        assert_eq!(telemetry.stats().cached_batches, 5);

        // Back to normal: the change wakes the exporter, which replays within the budget.
        telemetry.set_device_state(DeviceState::default());
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert_eq!(transport.sent().len(), 2, "two batches per pass next to a live call");
        tokio::time::sleep(Duration::from_millis(1000)).await; // the next tick
        assert_eq!(transport.sent().len(), 4);
        // An explicit flush drains the rest (the change event made a sixth batch).
        telemetry.flush().await;
        assert_eq!(transport.sent().len(), 6, "flush has no per-pass budget");
        telemetry.shutdown().await;
        assert_eq!(transport.sent().len(), 7, "shutdown drains too (+ the summary)");
    }

    struct HangingTransport;

    #[async_trait::async_trait]
    impl TelemetryTransport for HangingTransport {
        async fn send(&self, _: ExportRequest) -> Result<ExportResponse, ExportError> {
            std::future::pending().await
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_full_queue_flushes_before_the_tick() {
        let transport = FakeTransport::scripted([]);
        let mut config = test_config();
        config.flush_interval_ms = 60_000;
        config.flush_threshold_bytes = 10_000;
        let telemetry = start_with_collector(config, transport.clone());
        tokio::time::sleep(Duration::from_millis(1)).await; // the immediate first tick passes
        for _ in 0..3 {
            telemetry.emit(TelemetryEvent::new("big").with_body("x".repeat(4_000)));
        }
        tokio::time::sleep(Duration::from_millis(1)).await; // the wake-up is processed
        let sent = transport.sent();
        assert_eq!(sent.len(), 1, "exported on crossing the byte threshold, a minute early");
        assert_eq!(records(&sent[0]).len(), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn requests_stay_under_the_byte_cap() {
        let transport = FakeTransport::scripted([]);
        let mut config = test_config();
        config.max_batch_bytes = 10_000;
        config.max_batches_per_upload = 10;
        let telemetry = start_with_collector(config, transport.clone());
        for _ in 0..5 {
            telemetry.emit(TelemetryEvent::new("big").with_body("x".repeat(4_000)));
        }
        telemetry.flush().await;
        let sent = transport.sent();
        assert_eq!(sent.len(), 3, "5 × ~4 KB under a 10 KB cap: 2 + 2 + 1");
        assert!(sent.iter().all(|request| records(request).len() <= 2));
    }

    #[tokio::test(start_paused = true)]
    async fn custom_events_are_namespaced() {
        let transport = FakeTransport::scripted([]);
        let telemetry = pipeline(transport.clone());
        telemetry.emit_custom("acme.checkout", vec![Attribute::new("acme.step", 3i64)]);
        telemetry.emit_custom("custom.already", Vec::new());
        telemetry.flush().await;
        let sent = transport.sent();
        assert_eq!(event_names(&sent[0]), ["custom.acme.checkout", "custom.already"]);
        let record = records(&sent[0]).remove(0);
        assert_eq!(attribute(&record, "acme.step"), Some(Value::IntValue(3)));
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_leaves_a_session_summary() {
        let transport = FakeTransport::scripted([]);
        let telemetry = pipeline(transport.clone());
        telemetry.emit(TelemetryEvent::new("lk.ping"));
        telemetry.flush().await;
        telemetry.shutdown().await;
        let sent = transport.sent();
        assert_eq!(sent.len(), 2, "the summary is its own batch when nothing else is queued");
        let report = records(&sent[1]).remove(0);
        assert_eq!(report.event_name, "lk.telemetry.report");
        assert_eq!(attribute(&report, "lk.telemetry.uploads.sent"), Some(Value::IntValue(1)));
        assert!(
            matches!(attribute(&report, "lk.telemetry.uploads.bytes"), Some(Value::IntValue(n)) if n > 0),
            "bytes on the wire are reported"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn cache_eviction_is_counted_as_a_drop() {
        let transport = FakeTransport::scripted([offline(), offline(), offline()]);
        // Room for exactly one batch: a second push evicts the first.
        let (telemetry, exporter) =
            Telemetry::with_cache(test_config(), transport.clone(), Arc::new(MemoryCache::new(1)));
        tokio::spawn(exporter.run());
        telemetry.emit(TelemetryEvent::new("lk.ping"));
        telemetry.flush().await; // fails: cached, upload paused
        telemetry.emit(TelemetryEvent::new("lk.ping"));
        telemetry.flush().await;
        let stats = telemetry.stats();
        assert_eq!(stats.cached_batches, 1);
        assert_eq!(stats.dropped_cache_full, 1, "the evicted ping is counted, not silently lost");
    }

    #[tokio::test(start_paused = true)]
    async fn timeouts_are_counted_apart_from_failures() {
        let (telemetry, exporter) = Telemetry::new(test_config(), Arc::new(HangingTransport));
        telemetry.override_endpoint("http://collector");
        tokio::spawn(exporter.run());
        telemetry.emit(TelemetryEvent::new("lk.ping"));
        bounded(telemetry.flush()).await; // one attempt, bounded by export_timeout in paused time
        let stats = telemetry.stats();
        assert_eq!(stats.upload_timeouts, 1);
        assert_eq!(stats.status, TelemetryStatus::Paused, "backing off");
        assert_eq!(stats.upload_failures, 0);
        assert_eq!(stats.cached_batches, 1, "kept for the next attempt");
    }

    #[tokio::test(start_paused = true)]
    async fn sessions_have_their_own_trace_and_attributes() {
        let transport = FakeTransport::scripted([]);
        let telemetry = pipeline(transport.clone());
        telemetry.set_attribute("acme.tenant", Some("t1".into()));
        let a = telemetry.begin_scope();
        let b = telemetry.begin_scope();
        assert_ne!(a.trace_id(), b.trace_id());
        assert_ne!(a.trace_id(), telemetry.trace_id(), "the process has its own session");
        a.set_room(RoomIdentity { sid: Some("RM_a".into()), ..Default::default() });
        b.set_room(RoomIdentity { sid: Some("RM_b".into()), ..Default::default() });
        let span = a.start(SpanName::Connect, None);
        let span_id = span.context().expect("bound").span_id;
        a.emit(TelemetryEvent::new("lk.ping"));
        b.emit(TelemetryEvent::new("lk.ping"));
        // A warn record from the SDK logger, inside room A's connect: no session handle, just
        // the ambient span id — the core files it under A.
        telemetry.emit(
            TelemetryEvent::new("").with_severity(Severity::Warn).with_body("hmm").in_span(span_id),
        );
        telemetry.emit(TelemetryEvent::new("lk.device.thermal.changed"));
        span.end(SpanOutcome::Ok, None);
        telemetry.flush().await;

        let sent = transport.sent();
        assert_eq!(sent.len(), 4, "a batch per owner: A's span, A's logs, B's, the process's");
        let logs: Vec<LogRecord> =
            sent.iter().filter(|r| r.url.ends_with("logs")).flat_map(records).collect();
        assert_eq!(logs.len(), 4);
        assert_eq!(hex(&logs[0].trace_id), a.trace_id());
        assert_eq!(attribute(&logs[0], "lk.room_id"), Some(Value::StringValue("RM_a".into())));
        assert_eq!(attribute(&logs[0], "session.id"), Some(Value::StringValue(a.trace_id())));
        assert_eq!(hex(&logs[1].trace_id), a.trace_id(), "resolved through the span");
        assert_eq!(hex(&logs[2].trace_id), b.trace_id());
        assert_eq!(attribute(&logs[2], "lk.room_id"), Some(Value::StringValue("RM_b".into())));
        assert_eq!(hex(&logs[3].trace_id), telemetry.trace_id(), "device state: process session");
        assert_eq!(attribute(&logs[3], "lk.room_id"), None);
        assert!(
            logs.iter()
                .all(|r| attribute(r, "acme.tenant") == Some(Value::StringValue("t1".into()))),
            "a pipeline-wide attribute reaches every session"
        );
        let traces_request = sent.iter().find(|r| r.url.ends_with("traces")).expect("traces");
        let traces =
            ExportTraceServiceRequest::decode(&gunzip(&traces_request.body)[..]).expect("otlp");
        let otlp_span = &traces.resource_spans[0].scope_spans[0].spans[0];
        assert_eq!(hex(&otlp_span.trace_id), a.trace_id());
        assert!(otlp_span.attributes.iter().any(|a| a.key == "lk.room_id"));

        // A record that names a span which has already ended — and been exported — is still that
        // session's: the SDK's log path hops threads, the span does not wait for it.
        telemetry.emit(
            TelemetryEvent::new("")
                .with_severity(Severity::Error)
                .with_body("late")
                .in_span(span_id),
        );
        telemetry.flush().await;
        let late = &records(transport.sent().last().expect("sent"))[0];
        assert_eq!(hex(&late.trace_id), a.trace_id(), "filed under the ended span's session");
        assert_eq!(late.span_id, span_id.to_be_bytes().to_vec());
    }

    #[tokio::test(start_paused = true)]
    async fn uploads_wait_for_a_destination() {
        let transport = FakeTransport::scripted([]);
        let telemetry = start_cloud(test_config(), transport.clone());
        telemetry.emit(TelemetryEvent::new("lk.ping"));
        telemetry.flush().await;
        tokio::time::sleep(Duration::from_secs(600)).await;
        assert!(transport.sent().is_empty(), "no destination: nothing leaves, no hold cap either");
        assert_eq!(telemetry.stats().cached_batches, 1);
        assert_eq!(telemetry.stats().status, TelemetryStatus::Waiting);

        let token = crate::destination::tests::granted(3600);
        let session = telemetry.begin_scope();
        session.set_server("wss://x.livekit.cloud", &token);
        tokio::time::sleep(Duration::from_millis(1)).await;
        let sent = transport.sent();
        assert_eq!(sent.len(), 1, "cached batches ship as soon as the destination is known");
        assert_eq!(sent[0].url, "https://x.livekit.cloud/observability/client/logs/otlp/v0");
        assert_eq!(sent[0].headers["Authorization"], format!("Bearer {token}"));
        session.start(SpanName::Publish, None).end(SpanOutcome::Ok, None);
        telemetry.flush().await;
        assert_eq!(
            transport.sent()[1].url,
            "https://x.livekit.cloud/observability/client/traces/otlp/v0"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn debug_and_info_logs_never_leave_the_device() {
        let transport = FakeTransport::scripted([]);
        let telemetry = pipeline(transport.clone());
        telemetry.emit(TelemetryEvent::new("").with_severity(Severity::Info).with_body("noise"));
        telemetry.emit(TelemetryEvent::new("").with_severity(Severity::Error).with_body("boom"));
        telemetry.flush().await;

        let sent = transport.sent();
        let records = records(&sent[0]);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].event_name, "", "a log line, not an event");
        assert_eq!(records[0].severity_text, "ERROR");
        assert_eq!(
            records[0].body.as_ref().and_then(|b| b.value.clone()),
            Some(Value::StringValue("boom".into()))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn flood_guard_caps_events_but_not_stats_windows() {
        let mut config = test_config();
        config.max_events_per_10min = 1;
        config.stats_window_ms = 1_000;
        let transport = FakeTransport::scripted([]);
        let telemetry = start_with_collector(config, transport.clone());
        telemetry.emit(TelemetryEvent::new("lk.ping"));
        telemetry.emit(TelemetryEvent::new("lk.ping"));
        telemetry.record_stats(RtcStatsSample::new(
            "TR_1",
            TrackKind::Audio,
            StreamDirection::Inbound,
        ));
        assert_eq!(telemetry.stats().dropped_rate_limited, 1);

        tokio::time::sleep(Duration::from_millis(1_100)).await; // stats window closes
        telemetry.flush().await;
        let names: Vec<String> = transport.sent().iter().flat_map(event_names).collect();
        assert_eq!(names.iter().filter(|n| *n == "lk.ping").count(), 1);
        assert!(names.contains(&"lk.rtc.stats.sample".to_owned()), "{names:?}");
        assert!(names.contains(&"lk.telemetry.report".to_owned()), "rate limiting is reported");
    }

    #[tokio::test(start_paused = true)]
    async fn stats_readings_are_windowed_into_one_event() {
        let mut config = test_config();
        config.stats_window_ms = 2_000;
        let transport = FakeTransport::scripted([]);
        let telemetry = start_with_collector(config, transport.clone());
        for (bytes, jitter) in [(100, 1.0), (200, 3.0), (300, 2.0)] {
            let mut sample =
                RtcStatsSample::new("TR_1", TrackKind::Video, StreamDirection::Inbound);
            sample.bytes = Some(bytes);
            sample.jitter_ms = Some(jitter);
            sample.codec = Some("video/VP8".into());
            telemetry.record_stats(sample);
        }
        telemetry.flush().await;
        assert!(transport.sent().is_empty(), "windows do not flush early");

        tokio::time::sleep(Duration::from_millis(2_100)).await;
        telemetry.flush().await;
        let sent = transport.sent();
        let window = records(&sent[0])
            .into_iter()
            .find(|r| r.event_name == "lk.rtc.stats.sample")
            .expect("window");
        assert_eq!(attribute(&window, "lk.track.kind"), Some(Value::StringValue("video".into())));
        assert_eq!(
            attribute(&window, "lk.rtc.codec"),
            Some(Value::StringValue("video/VP8".into()))
        );
        assert_eq!(attribute(&window, "lk.rtc.bytes"), Some(Value::IntValue(300)));
        assert_eq!(attribute(&window, "lk.rtc.samples"), Some(Value::IntValue(3)));
        assert_eq!(attribute(&window, "lk.rtc.jitter_ms.avg"), Some(Value::DoubleValue(2.0)));
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_closes_open_stats_windows() {
        let transport = FakeTransport::scripted([]);
        let telemetry = pipeline(transport.clone());
        telemetry.record_stats(RtcStatsSample::new(
            "TR_1",
            TrackKind::Audio,
            StreamDirection::Outbound,
        ));
        telemetry.shutdown().await;
        let names: Vec<String> = transport.sent().iter().flat_map(event_names).collect();
        assert_eq!(
            names,
            ["lk.rtc.stats.sample", "lk.telemetry.report"],
            "window + shutdown summary"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn session_attributes_are_attached_to_every_record() {
        let transport = FakeTransport::scripted([]);
        let telemetry = pipeline(transport.clone());
        telemetry.set_attribute("lk.room_id", Some("RM_1".into()));
        telemetry.emit(TelemetryEvent::new("lk.ping"));
        telemetry.emit(TelemetryEvent::new("lk.ping").with_attribute("lk.room_id", "RM_override"));
        telemetry.flush().await;
        let first = records(&transport.sent()[0]);
        assert_eq!(attribute(&first[0], "lk.room_id"), Some(Value::StringValue("RM_1".into())));
        assert_eq!(
            attribute(&first[1], "lk.room_id"),
            Some(Value::StringValue("RM_override".into())),
            "an explicit attribute wins"
        );
        telemetry.set_attribute("lk.room_id", None);
        telemetry.emit(TelemetryEvent::new("lk.ping"));
        telemetry.flush().await;
        assert_eq!(attribute(&records(&transport.sent()[1])[0], "lk.room_id"), None);
    }

    #[tokio::test(start_paused = true)]
    async fn spans_export_as_traces_under_the_session_trace_id() {
        let transport = FakeTransport::scripted([]);
        let telemetry = start_with_collector(test_config(), transport.clone());
        telemetry.override_endpoint("http://c/observability/client/logs/otlp/v0");
        let room = telemetry.begin_scope();
        let span = room.start(SpanName::Connect, None);
        span.step(SpanStep::WsOpen);
        let connect = span.context().expect("bound").span_id;
        telemetry.emit(
            TelemetryEvent::new("")
                .with_severity(Severity::Error)
                .with_body("boom")
                .in_span(connect),
        );
        span.fail("timeout".into());
        telemetry.flush().await;

        let sent = transport.sent();
        assert_eq!(sent.len(), 2, "one logs batch, one traces batch");
        let traces =
            sent.iter().find(|r| r.url.ends_with("/traces/otlp/v0")).expect("traces request");
        assert_eq!(
            traces.url, "http://c/observability/client/traces/otlp/v0",
            "derived from logs endpoint"
        );
        let decoded =
            ExportTraceServiceRequest::decode(&gunzip(&traces.body)[..]).expect("valid OTLP");
        let otlp_span = &decoded.resource_spans[0].scope_spans[0].spans[0];
        assert_eq!(otlp_span.name, "lk.connect");
        assert_eq!(otlp_span.kind, span::SpanKind::Client as i32);
        assert_eq!(hex(&otlp_span.trace_id), room.trace_id());
        assert_eq!(otlp_span.span_id, connect.to_be_bytes().to_vec());
        assert!(otlp_span.parent_span_id.is_empty());
        assert!(otlp_span.end_time_unix_nano >= otlp_span.start_time_unix_nano);
        assert_eq!(otlp_span.events[0].name, "ws_open");
        assert_eq!(
            otlp_span.status.as_ref().map(|s| s.code),
            Some(status::StatusCode::Error as i32)
        );
        let message = otlp_span.status.as_ref().map(|s| s.message.as_str());
        assert_eq!(message, Some(""), "`error.type` already says what failed");
        let attr = |key: &str| {
            otlp_span
                .attributes
                .iter()
                .find(|kv| kv.key == key)
                .and_then(|kv| kv.value.as_ref()?.value.clone())
        };
        assert_eq!(attr("lk.outcome"), Some(Value::StringValue("error".into())));
        assert_eq!(attr("error.type"), Some(Value::StringValue("timeout".into())));
        assert_eq!(attr("lk.connect.attempt"), Some(Value::IntValue(1)));

        let logs = sent.iter().find(|r| r.url.ends_with("/logs/otlp/v0")).expect("logs request");
        let record = &records(logs)[0];
        assert_eq!(hex(&record.trace_id), room.trace_id(), "every record carries the trace");
        assert_eq!(
            record.span_id,
            connect.to_be_bytes().to_vec(),
            "and the span it was emitted in"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn cancelled_spans_keep_status_unset() {
        let transport = FakeTransport::scripted([]);
        let telemetry = pipeline(transport.clone());
        telemetry.begin_scope().start(SpanName::Publish, None).cancel();
        telemetry.flush().await;
        let sent = transport.sent();
        assert_eq!(sent[0].url, "http://collector/v1/traces");
        let decoded =
            ExportTraceServiceRequest::decode(&gunzip(&sent[0].body)[..]).expect("valid OTLP");
        let otlp_span = &decoded.resource_spans[0].scope_spans[0].spans[0];
        assert_eq!(
            otlp_span.status.as_ref().map(|s| s.code),
            Some(status::StatusCode::Unset as i32)
        );
        let outcome = otlp_span
            .attributes
            .iter()
            .find(|kv| kv.key == "lk.outcome")
            .and_then(|kv| kv.value.as_ref()?.value.clone());
        assert_eq!(outcome, Some(Value::StringValue("cancelled".into())));
    }

    pub(crate) fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[tokio::test(start_paused = true)]
    async fn background_transition_flushes_while_foreground_waits_for_the_tick() {
        assert_eq!(DeviceState::default().app_state, AppState::Foreground);
        assert_eq!(TelemetryConfig::default().flush_interval_ms, 60_000);
        for app_state in [AppState::Foreground, AppState::Background] {
            let transport = FakeTransport::scripted([]);
            let telemetry = start_with_collector(TelemetryConfig::default(), transport.clone());
            telemetry.set_device_state(DeviceState::default());
            telemetry.flush().await;
            tokio::time::sleep(Duration::from_millis(10)).await;
            let initial = transport.sent().len();
            let background = app_state == AppState::Background;
            let names = || transport.sent().iter().flat_map(event_names).collect::<Vec<_>>();

            telemetry.emit(TelemetryEvent::new("lk.ping"));
            telemetry.set_device_state(DeviceState { app_state, ..Default::default() });
            tokio::time::sleep(Duration::from_millis(10)).await;
            assert_eq!(transport.sent().len(), initial + usize::from(background), "{app_state:?}");
            assert_eq!(names().contains(&"lk.ping".to_owned()), background, "{app_state:?}");

            telemetry.emit(TelemetryEvent::new("lk.next"));
            telemetry.set_device_state(DeviceState { app_state, ..Default::default() });
            tokio::time::sleep(Duration::from_secs(59)).await;
            assert!(!names().contains(&"lk.next".to_owned()), "{app_state:?}: before the tick");
            tokio::time::sleep(Duration::from_secs(2)).await;
            assert!(names().contains(&"lk.ping".to_owned()), "{app_state:?}");
            assert_eq!(
                names().contains(&"lk.next".to_owned()),
                !background,
                "{app_state:?}: the background cadence is doubled"
            );
            tokio::time::sleep(Duration::from_secs(60)).await;
            assert!(names().contains(&"lk.next".to_owned()), "{app_state:?}: periodic flush");
            telemetry.shutdown().await;
        }
    }

    /// More finished spans than one batch holds all reach the cache (and the wire) at shutdown;
    /// none stay behind in memory uncounted.
    #[tokio::test(start_paused = true)]
    async fn shutdown_drains_every_finished_span_batch() {
        let transport = FakeTransport::scripted([]);
        let mut config = test_config();
        config.max_batch_size = 2;
        let telemetry = start_with_collector(config, transport.clone());
        tokio::time::sleep(Duration::from_millis(10)).await; // the start-up tick is behind us
        let session = telemetry.begin_scope();
        for _ in 0..5 {
            session.start(SpanName::Publish, None).end(SpanOutcome::Ok, None);
        }
        telemetry.shutdown().await;
        assert_eq!(exported_spans(&transport).len(), 5, "three batches: 2 + 2 + 1");
        assert_eq!(telemetry.stats().dropped, 0);
    }
}
