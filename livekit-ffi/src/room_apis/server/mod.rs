// Copyright 2025 LiveKit, Inc.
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
    error::Error,
    ffi::OsStr,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    thread,
    time::Duration,
};

use dashmap::{mapref::one::MappedRef, DashMap};
use downcast_rs::{impl_downcast, Downcast};
use livekit::prelude::DisconnectReason;
use livekit::webrtc::{
    native::apm::AudioProcessingModule, native::audio_resampler::AudioResampler, prelude::*,
};
use parking_lot::{deadlock, Mutex};
use tokio::{sync::oneshot, task::JoinHandle};

use crate::{proto, proto::FfiEvent, FfiError, FfiHandleId, FfiResult, INVALID_HANDLE};

pub mod audio_plugin;
pub mod audio_source;
pub mod audio_stream;
pub mod callback_stats;
#[cfg(feature = "capture")]
pub mod capture;
pub mod colorcvt;
pub mod data_stream;
pub mod data_track;
pub mod logger;
pub mod participant;
pub mod platform_audio;
pub mod requests;
pub mod resampler;
pub mod room;
mod utils;
pub mod video_source;
pub mod video_stream;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod audio_filter_tests;

#[derive(Clone)]
pub struct FfiConfig {
    pub callback_fn: Arc<dyn Fn(FfiEvent) + Send + Sync>,
    pub capture_logs: bool,
    pub sdk: String,
    pub sdk_version: String,
}

/// To make sure we use the right types, only types that implement this trait
/// can be stored inside the FfiServer.
pub trait FfiHandle: Downcast + Send + Sync {}
impl_downcast!(FfiHandle);

#[derive(Clone)]
pub struct FfiDataBuffer {
    pub handle: FfiHandleId,
    pub data: Arc<Vec<u8>>,
}

impl FfiHandle for FfiDataBuffer {}
impl FfiHandle for Arc<Mutex<AudioResampler>> {}
impl FfiHandle for Arc<Mutex<AudioProcessingModule>> {}
impl FfiHandle for Arc<Mutex<resampler::SoxResampler>> {}
impl FfiHandle for Arc<AudioFrame<'static>> {}
impl FfiHandle for BoxVideoBuffer {}
impl FfiHandle for Arc<colorcvt::FrameBuffer> {}
impl FfiHandle for () {}

pub struct FfiServer {
    /// Store all Ffi handles inside an HashMap, if this isn't efficient enough
    /// We can still use Box::into_raw & Box::from_raw in the future (but keep it safe for now)
    ffi_handles: DashMap<FfiHandleId, Box<dyn FfiHandle>>,
    pub async_runtime: tokio::runtime::Runtime,
    /// Dedicated runtime for audio capture to reduce scheduling delays
    pub audio_runtime: tokio::runtime::Runtime,
    /// Delivers incoming audio and video frames, away from [`Self::async_runtime`].
    ///
    /// Frames are the overwhelming majority of what crosses to the client — 3,000 of the
    /// 3,085 callbacks in a six-second session with five `AudioStream`s — and
    /// [`Self::send_event`] runs the client's callback inline, so on a shared runtime they
    /// are what the room's own tasks end up queued behind.
    ///
    /// What this removes is that direct competition: delivering a frame no longer occupies
    /// a worker the room needs. It does not make the room independent of a slow client. A
    /// media callback holding the GIL, or any other lock the host serializes on, still
    /// delays a control callback that wants the same thing — measurably so, since
    /// delivery sat at 49% whatever this runtime was sized to once the client stopped
    /// releasing the GIL. Separate runtimes end the queueing, not the contention.
    pub(crate) media_runtime: tokio::runtime::Runtime,

    next_id: AtomicU64,
    config: Mutex<Option<FfiConfig>>,
    logger: &'static logger::FfiLogger,
    handle_dropped_txs: DashMap<FfiHandleId, Vec<oneshot::Sender<()>>>,
    /// The URL and task of each prepare request, so that [`Self::dispose`] can undo them: a
    /// prepare leaves a region refresh running that no room or handle owns.
    prepared_connections: Mutex<Vec<(String, JoinHandle<()>)>>,
    /// How [`Self::async_runtime`] was sized, reported by [`Self::setup`].
    workers: WorkerThreads,
    /// A media worker override that could not be used, reported by [`Self::setup`].
    media_warning: Option<String>,
}

/// Overrides the worker count of the general-purpose runtime.
pub const WORKER_THREADS_ENV: &str = "LIVEKIT_FFI_WORKER_THREADS";

/// Overrides the worker count of the media runtime.
pub(crate) const MEDIA_WORKER_THREADS_ENV: &str = "LIVEKIT_FFI_MEDIA_WORKER_THREADS";

/// Workers delivering incoming frames.
///
/// Not one per media kind: tokio steals work across its whole pool, so this is the number
/// of callbacks that can be in flight at once, not an assignment of audio to one worker
/// and video to another. Callbacks are serialized by the client anyway in the bindings
/// this exists for, so more workers buy no throughput — what they buy is that a stream
/// whose callback is slow does not hold up every other stream behind it.
const MEDIA_WORKER_THREADS: usize = 4;

/// Tokio's own override, read by `Builder::build` whenever the builder leaves the worker
/// count unset. Honoured as-is so that deployments already relying on it keep the count
/// they asked for, including counts below [`MIN_WORKER_THREADS`].
pub(crate) const TOKIO_WORKER_THREADS_ENV: &str = "TOKIO_WORKER_THREADS";

/// The fewest workers the general-purpose runtime starts with when nothing overrides it.
///
/// [`FfiServer::send_event`] calls the client's callback inline, so a worker stays blocked
/// for as long as the foreign language takes to return. The worker count therefore bounds
/// how much head-of-line blocking the room's own tasks — signalling, negotiation, log
/// forwarding — can suffer while callbacks are slow. Sizing the runtime from
/// `available_parallelism()` alone leaves a CPU-quota container with a single worker, where
/// one slow callback stalls the whole room.
///
/// Measured against a local SFU with an agent holding ten `AudioStream`s open while the
/// embedder blocked inside the callback for 6 s, timing the publish callback:
///
/// | workers | median | worst  |
/// |---------|--------|--------|
/// | 2       | 2,029 ms | 4,038 ms |
/// | 3       | 58 ms  | 59 ms  |
/// | 4       | 23 ms  | 1,166 ms |
/// | 8       | 7 ms   | 20 ms  |
/// | 16      | 6 ms   | 51 ms  |
///
/// Returns flatten at eight: sixteen is no better, which follows from the callbacks being
/// serialized on the embedder's side anyway — extra workers do not run more of them at
/// once, they only keep a worker free for the room's own tasks. Eight costs about six
/// threads over four, with no resident-size difference outside the noise.
///
/// It buys headroom, it does not remove the coupling: a callback that blocks long enough
/// still stalls the room at any count. The fix for that is to stop blocking a room worker
/// at all.
const MIN_WORKER_THREADS: usize = 8;

/// How the general-purpose runtime's worker count was chosen.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct WorkerThreads {
    /// `None` leaves the builder unset, so tokio applies its own `TOKIO_WORKER_THREADS`
    /// handling — including the panic it raises on a value that is not a positive integer.
    count: Option<usize>,
    source: &'static str,
    /// Emitted once the logger exists, which is only after the runtime it describes.
    warning: Option<String>,
}

/// Resolves the worker count from the two overrides and the host's parallelism.
///
/// `LIVEKIT_FFI_WORKER_THREADS` wins; a value it cannot use is reported and ignored rather
/// than silently becoming one worker. `TOKIO_WORKER_THREADS` comes next and is deferred to
/// rather than reinterpreted, so tokio's documented behaviour is unchanged for anyone
/// already setting it. Otherwise the host's parallelism applies, with
/// [`MIN_WORKER_THREADS`] as a floor.
///
/// Both arrive as `OsStr`: reading them as `String` would turn a value that is not valid
/// unicode into an absent one, which for tokio's variable is the difference between the
/// startup failure it raises today and a silent default.
fn resolve_worker_threads(
    livekit: Option<&OsStr>,
    tokio_env: Option<&OsStr>,
    available: usize,
) -> WorkerThreads {
    let invalid = |raw: &OsStr, why: &str| {
        Some(format!(
            "{WORKER_THREADS_ENV}={raw:?} is ignored: {why}. \
             Falling back to the usual worker count."
        ))
    };
    let warning = match livekit.map(|raw| (raw, raw.to_str())) {
        Some((raw, None)) => invalid(raw, "it is not valid unicode"),
        // Blank is how deployment tooling spells "unset", so it is not a misconfiguration.
        Some((_, Some(text))) if text.trim().is_empty() => None,
        Some((raw, Some(text))) => match text.trim().parse::<usize>() {
            Ok(0) => invalid(raw, "it must be greater than 0"),
            Ok(count) => {
                return WorkerThreads {
                    count: Some(count),
                    source: WORKER_THREADS_ENV,
                    warning: None,
                }
            }
            Err(err) => invalid(raw, &err.to_string()),
        },
        None => None,
    };

    // Presence alone defers, whatever the value: tokio reads and validates this itself,
    // and refuses to start on one it cannot use. Leaving the count unset is what lets it,
    // and skipping the deferral for a value that merely looks unusable here — blank, or
    // not unicode — would quietly turn that startup failure into a default.
    if tokio_env.is_some() {
        return WorkerThreads { count: None, source: TOKIO_WORKER_THREADS_ENV, warning };
    }

    let count = available.max(MIN_WORKER_THREADS);
    let source = if count > available {
        "available_parallelism, raised to the floor"
    } else {
        "available_parallelism"
    };
    WorkerThreads { count: Some(count), source, warning }
}

/// Builds the general-purpose runtime from the environment, and reports how its worker
/// count was chosen.
///
/// Separate from [`FfiServer::default`] so that a test can exercise the environment it
/// reads in a child process, where setting a variable is safe and tokio's refusal to start
/// is observable as an exit status.
fn build_general_runtime() -> (tokio::runtime::Runtime, WorkerThreads) {
    let workers = resolve_worker_threads(
        std::env::var_os(WORKER_THREADS_ENV).as_deref(),
        std::env::var_os(TOKIO_WORKER_THREADS_ENV).as_deref(),
        std::thread::available_parallelism().map_or(1, |n| n.get()),
    );
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    if let Some(count) = workers.count {
        builder.worker_threads(count);
    }
    (builder.enable_all().build().unwrap(), workers)
}

/// The media runtime's worker count, from [`MEDIA_WORKER_THREADS_ENV`]. A value that is
/// not a positive integer leaves the default in place; unlike the general runtime's
/// count, nothing downstream validates this one, so there is nothing to defer to.
fn media_worker_threads(raw: Option<&OsStr>) -> (usize, Option<String>) {
    let Some(raw) = raw else { return (MEDIA_WORKER_THREADS, None) };
    let text = raw.to_str().map(str::trim);
    if text.is_some_and(str::is_empty) {
        // Blank is how deployment tooling spells "unset".
        return (MEDIA_WORKER_THREADS, None);
    }
    match text.and_then(|text| text.parse::<usize>().ok()).filter(|count| *count > 0) {
        Some(count) => (count, None),
        // Reported rather than silently defaulted, for the same reason the room runtime's
        // override is: a count that was asked for and not applied must not be invisible.
        None => (
            MEDIA_WORKER_THREADS,
            Some(format!(
                "{MEDIA_WORKER_THREADS_ENV}={raw:?} is ignored: it must be an integer \
                 greater than 0. Using {MEDIA_WORKER_THREADS} workers."
            )),
        ),
    }
}

impl Default for FfiServer {
    fn default() -> Self {
        let (async_runtime, workers) = build_general_runtime();

        // Dedicated single-threaded runtime for audio capture
        // This ensures audio tasks never compete with other operations
        let audio_runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("livekit-audio")
            .enable_all()
            .build()
            .unwrap();

        let (media_workers, media_warning) =
            media_worker_threads(std::env::var_os(MEDIA_WORKER_THREADS_ENV).as_deref());
        let media_runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(media_workers)
            .thread_name("livekit-media")
            .enable_all()
            .build()
            .unwrap();

        let logger = Box::leak(Box::new(logger::FfiLogger::new(async_runtime.handle().clone())));
        log::set_logger(logger).unwrap();
        log::set_max_level(log::LevelFilter::Trace);

        #[cfg(feature = "tracing")]
        console_subscriber::init();

        // Create a background thread which checks for deadlocks every 10s
        thread::spawn(move || loop {
            thread::sleep(Duration::from_secs(10));
            let deadlocks = deadlock::check_deadlock();
            if deadlocks.is_empty() {
                continue;
            }

            log::error!("{} deadlocks detected", deadlocks.len());
            for (i, threads) in deadlocks.iter().enumerate() {
                log::error!("Deadlock #{}", i);
                for t in threads {
                    log::error!("Thread Id {:#?}: \n{:#?}", t.thread_id(), t.backtrace());
                }
            }
        });

        Self {
            ffi_handles: Default::default(),
            next_id: AtomicU64::new(1), // 0 is invalid
            async_runtime,
            audio_runtime,
            media_runtime,
            config: Default::default(),
            logger,
            handle_dropped_txs: Default::default(),
            prepared_connections: Default::default(),
            workers,
            media_warning,
        }
    }
}

// Using &'static self inside the implementation, not sure if this is really idiomatic
// It simplifies the code a lot tho. In most cases the server is used until the end of the process
impl FfiServer {
    pub fn setup(&self, config: FfiConfig) {
        *self.config.lock() = Some(config.clone());
        self.logger.set_capture_logs(config.capture_logs);

        log::debug!("initializing ffi server v{}", env!("CARGO_PKG_VERSION")); // TODO: Move this log

        // Not at construction: the runtime, and so its worker count, exists before there is
        // anywhere to forward a record to. Here the client's callback is installed, so this
        // is the first point at which the embedder can actually see it. The count is read
        // back from the runtime, which is right even when tokio was the one to choose it.
        static DESCRIBED: std::sync::Once = std::sync::Once::new();
        DESCRIBED.call_once(|| {
            for warning in [&self.workers.warning, &self.media_warning].into_iter().flatten() {
                log::warn!("{warning}");
            }
            let (room, media, capture) = self.worker_threads();
            log::info!(
                "ffi runtime: {room} room worker threads (from {}), {media} media, {capture} capture",
                self.workers.source,
            );
        });
    }

    /// Returns whether the server has been setup.
    pub fn is_setup(&self) -> bool {
        self.config.lock().is_some()
    }

    /// Snapshot of all currently-stored rooms.
    pub fn list_rooms(&self) -> Vec<room::FfiRoom> {
        self.ffi_handles
            .iter()
            .filter_map(|h| h.value().downcast_ref::<room::FfiRoom>().cloned())
            .collect()
    }

    /// Closes active rooms and releases every resource owned by an FFI handle.
    ///
    /// Clearing the handle map is required even after rooms are closed because
    /// room handles retain their RTC engines and peer connection factories.
    pub async fn dispose(&'static self) {
        log::debug!("disposing ffi server");

        // Close all rooms
        let rooms = self.list_rooms();

        for room in rooms {
            room.close(self, DisconnectReason::ClientInitiated).await;
        }

        self.logger.set_capture_logs(false);

        // Wait for each prepare to finish (its region fetch times out), so that none starts a
        // refresh after this, then stop the refreshes they started. Aborting would not stop
        // one: the tracked handle is the `watch_panic` wrapper, and aborting it only detaches
        // the prepare task. The tasks run in parallel, so this waits for the slowest one.
        let prepared = std::mem::take(&mut *self.prepared_connections.lock());
        for (url, task) in prepared {
            let _ = task.await;
            livekit::Room::cancel_prepared_connection(&url);
        }

        // Closing rooms does not release resources owned by FFI handles.
        // Cancel handle watchers first, then drop handles one by one so Drop
        // impls can call drop_handle without re-entering DashMap::clear().
        *self.config.lock() = None;
        self.handle_dropped_txs.clear();
        let leftover: Vec<_> = self.ffi_handles.iter().map(|entry| *entry.key()).collect();
        for id in leftover {
            let _ = self.ffi_handles.remove(&id);
        }
    }

    /// Records a prepare request, so that [`Self::dispose`] can undo it. Keeps one finished task
    /// per URL.
    pub(crate) fn track_prepared_connection(&self, url: String, task: JoinHandle<()>) {
        let mut prepared = self.prepared_connections.lock();
        prepared.retain(|(prepared_url, task)| *prepared_url != url || !task.is_finished());
        prepared.push((url, task));
    }

    pub fn send_event(&self, message: proto::ffi_event::Message) -> FfiResult<()> {
        let cb = self
            .config
            .lock()
            .as_ref()
            .map_or_else(|| Err(FfiError::NotConfigured), |c| Ok(c.callback_fn.clone()))?;

        // The callback runs inline, on whichever runtime worker got here, and returns only
        // when the client is done with the event. Timing it is the only way to see that a
        // worker is blocked in the client rather than running the room.
        let _in_flight = callback_stats::InFlight::enter(callback_stats::EventKind::of(&message));
        cb(proto::FfiEvent { message: Some(message) });
        Ok(())
    }

    /// The worker count of each runtime, for the stats snapshot. Callback durations cover
    /// all of them, so reporting only the room's would describe the wrong pool.
    pub fn worker_threads(&self) -> (usize, usize, usize) {
        (
            self.async_runtime.metrics().num_workers(),
            self.media_runtime.metrics().num_workers(),
            self.audio_runtime.metrics().num_workers(),
        )
    }

    /// Sets the lowest level forwarded to the client.
    pub fn set_forward_log_level(&self, level: log::LevelFilter) {
        self.logger.set_forward_level(level);
    }

    /// A snapshot of the log forwarding path, for the stats snapshot.
    pub fn log_forward_stats(&self) -> logger::LogForwardStats {
        self.logger.stats()
    }

    pub fn next_id(&self) -> FfiHandleId {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    /// Resolves the async_id to use for a request.
    /// Uses the client-provided ID if available, otherwise generates a new one.
    pub fn resolve_async_id(&self, request_async_id: Option<u64>) -> FfiHandleId {
        request_async_id.unwrap_or_else(|| self.next_id())
    }

    pub fn store_handle<T>(&self, id: FfiHandleId, handle: T)
    where
        T: FfiHandle,
    {
        self.ffi_handles.insert(id, Box::new(handle));
    }

    pub fn retrieve_handle<T>(
        &self,
        id: FfiHandleId,
    ) -> FfiResult<MappedRef<'_, u64, Box<dyn FfiHandle>, T>>
    where
        T: FfiHandle,
    {
        if id == INVALID_HANDLE {
            return Err(FfiError::InvalidRequest("handle is invalid".into()));
        }

        let handle =
            self.ffi_handles.get(&id).ok_or(FfiError::InvalidRequest("handle not found".into()))?;

        if !handle.is::<T>() {
            let tyname = std::any::type_name::<T>();
            let msg = format!("handle is not a {}", tyname);
            return Err(FfiError::InvalidRequest(msg.into()));
        }

        let handle = handle.map(|v| v.downcast_ref::<T>().unwrap());
        Ok(handle)
    }

    pub fn take_handle<T>(&self, id: FfiHandleId) -> FfiResult<T>
    where
        T: FfiHandle,
    {
        if id == INVALID_HANDLE {
            return Err(FfiError::InvalidRequest("handle is invalid".into()));
        }

        let (_, handle) = self
            .ffi_handles
            .remove(&id)
            .ok_or(FfiError::InvalidRequest("handle not found".into()))?;

        let handle = handle.downcast::<T>().map_err(|_| {
            let tyname = std::any::type_name::<T>();
            let msg = format!("handle is not a {}", tyname);
            FfiError::InvalidRequest(msg.into())
        })?;
        Ok(*handle)
    }

    pub fn drop_handle(&self, id: FfiHandleId) -> bool {
        let existed = self.ffi_handles.remove(&id).is_some();
        self.handle_dropped_txs.remove(&id);
        if !existed && self.is_setup() {
            log::warn!("Attempted to drop unknown FFI handle: {id}");
        }
        existed
    }

    pub fn watch_handle_dropped(&self, handle: FfiHandleId) -> oneshot::Receiver<()> {
        // Create vec if not exists
        if self.handle_dropped_txs.get(&handle).is_none() {
            self.handle_dropped_txs.insert(handle, Vec::new());
        }
        let (tx, rx) = oneshot::channel::<()>();
        let mut tx_vec = self.handle_dropped_txs.get_mut(&handle).unwrap();
        tx_vec.push(tx);
        return rx;
    }

    pub fn send_panic(&self, err: Box<dyn Error>) {
        let _ = self.send_event(proto::Panic { message: err.as_ref().to_string() }.into());
    }

    pub fn watch_panic<O>(&'static self, handle: JoinHandle<O>) -> JoinHandle<O>
    where
        O: Send + 'static,
    {
        let handle = self.async_runtime.spawn(async move {
            match handle.await {
                Ok(r) => r,
                Err(e) => {
                    // Forward the panic to the client
                    // Recommended behaviour is to exit the process
                    log::error!("task panicked: {:?}", e);
                    self.send_panic(Box::new(e));
                    panic!("watch_panic: task panicked");
                }
            }
        });
        handle
    }
}
