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

//! Client telemetry for LiveKit Cloud.
//!
//! The `telemetry` feature only compiles the reporting into [`Room`](crate::Room). Nothing is
//! collected until the application calls [`start`], once per process and before it connects a
//! room. A room that connects earlier reports nothing for its whole life.
//!
//! Records go to the LiveKit Cloud project of each room, authorized by the room's token. A room
//! on a self-hosted server sends nothing.
//!
//! Uploads use the process-wide HTTP client of the `livekit-net` crate. With the `native`
//! feature, that is its built-in client. Without it, the host registers its own client with
//! `livekit_net::set_http_client` before it calls [`start`]. Until then, [`start`] fails with
//! [`StartError::NoHttpClient`].
//!
//! ```
//! # #[tokio::main]
//! # async fn main() -> Result<(), livekit::telemetry::StartError> {
//! # // Without `native`, a client of the host that is offline stands in.
//! # #[cfg(not(feature = "native"))]
//! # {
//! #     use livekit_net::{Header, HttpMethod, HttpResponse, TransportError};
//! #     struct Host;
//! #     #[async_trait::async_trait]
//! #     impl livekit_net::HttpClient for Host {
//! #         async fn request(
//! #             &self,
//! #             _: HttpMethod,
//! #             _: String,
//! #             _: Vec<Header>,
//! #             _: Option<Vec<u8>>,
//! #         ) -> Result<HttpResponse, TransportError> {
//! #             Err(TransportError::Other("offline".into()))
//! #         }
//! #     }
//! #     livekit_net::set_http_client(std::sync::Arc::new(Host));
//! # }
//! let telemetry = livekit::telemetry::start(Default::default())?;
//! // Connect and use rooms here.
//! telemetry.shutdown().await;
//! # Ok(())
//! # }
//! ```

use std::{
    future::Future,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, Weak,
    },
    time::Duration,
};

use livekit_telemetry::{
    global::{self, NotInstalled, TelemetryInstrument},
    Exporter, NetTransport, Sdk, Telemetry, TelemetryConfig, TelemetryResource,
};
use thiserror::Error;
use tokio::sync::oneshot;

use crate::room::telemetry::{Session, SessionCell};

/// What [`start`] needs from the application.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct TelemetryOptions {
    /// A directory that keeps the batches a failed upload left behind, so the next launch can
    /// send them. Its parent must exist. Give telemetry a directory that nothing else uses:
    /// telemetry deletes the files in it that are not its batches, and [`disable`] deletes
    /// every file in it.
    ///
    /// A start owns the directory from the moment it finds no other pipeline running, also if
    /// it fails after that. A start that fails with [`StartError::NoHttpClient`] or
    /// [`StartError::NoRuntime`] does not open the directory, but a later [`disable`] in this
    /// process still deletes its files. A start that fails with
    /// [`StartError::AlreadyStarted`] found the slot occupied, by another pipeline or by the
    /// upload task of the previous one, and never owns the directory. After [`disable`], a start
    /// deletes the files at once and fails with [`StartError::Disabled`].
    ///
    /// Defaults to `None`: such batches stay in memory and end with the process.
    pub storage_dir: Option<String>,
}

/// Why [`start`] did not start telemetry.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum StartError {
    /// Telemetry already runs in this process, or the upload task of the previous
    /// [`TelemetryHandle`] has not stopped yet.
    #[error("telemetry is already started")]
    AlreadyStarted,
    /// [`disable`] opted this process out.
    #[error("telemetry is disabled for this process")]
    Disabled,
    /// No thread, or no runtime on it, could be started for the upload task.
    #[error("no runtime is available for the telemetry upload task")]
    NoRuntime,
    /// `livekit-net` has no HTTP client: build with the `native` feature, or register the client
    /// of the host with `livekit_net::set_http_client` first.
    #[error("no HTTP client is available for telemetry uploads")]
    NoHttpClient,
}

/// The pipeline that [`start`] installed, until its handle stops it. Rooms report only to it: a
/// pipeline that another caller installed through the core gets no room.
static STARTED: Mutex<Option<Arc<Started>>> = Mutex::new(None);

/// What [`start`] started: the pipeline and the rooms that report to it.
struct Started {
    telemetry: Telemetry,
    rooms: Arc<Rooms>,
}

/// The sessions of the rooms that joined a pipeline, and `None` once it retired. Weak: a room
/// owns its session, and the entry of a room that is gone goes at the next join.
struct Rooms(Mutex<Option<Vec<Weak<SessionCell>>>>);

impl Rooms {
    /// Lets go of the session of every room, and takes no room from now on. A room that stays
    /// idle would otherwise hold its session, and with it its pipeline, until its next hook.
    fn release(&self) {
        let rooms = self.0.lock().unwrap_or_else(|e| e.into_inner()).take();
        for room in rooms.into_iter().flatten().filter_map(|room| room.upgrade()) {
            // Dropped outside both locks: the session can be the last owner of the pipeline.
            let released = room.lock().take();
            drop(released);
        }
    }
}

/// Installed with the pipeline, so the core retires the rooms whenever the pipeline leaves its
/// slot: at the shutdown or the drop of its handle, and at an opt-out, also one that another
/// caller makes through `livekit_telemetry::global::disable`. The core calls `stop` on the
/// thread of that caller, so the rooms need neither the upload task nor a hook of their own.
impl TelemetryInstrument for Rooms {
    fn start(&self) {}

    fn stop(&self) {
        self.release();
    }
}

/// The session of a room that connects to `url` now: empty unless the pipeline that [`start`]
/// started runs. That pipeline empties it again when it retires.
pub(crate) fn enroll(url: &str) -> Arc<SessionCell> {
    let cell = Arc::new(SessionCell::default());
    let Some(started) = STARTED.lock().unwrap_or_else(|e| e.into_inner()).clone() else {
        return cell;
    };
    let scope = started.telemetry.begin_scope();
    if !scope.is_live() {
        return cell;
    }
    let mut rooms = started.rooms.0.lock().unwrap_or_else(|e| e.into_inner());
    // Retired meanwhile, so the room joins nothing.
    let Some(rooms) = rooms.as_mut() else { return cell };
    rooms.retain(|room| room.strong_count() > 0);
    rooms.push(Arc::downgrade(&cell));
    // Filled under the lock of the list, so a retirement that comes now finds it.
    *cell.lock() = Some(Session::new(scope, url));
    cell
}

/// Whether the upload task of a started pipeline still runs. That task owns
/// [`TelemetryOptions::storage_dir`], so no other pipeline starts until it stops.
static EXPORTING: AtomicBool = AtomicBool::new(false);

/// Clears [`EXPORTING`] when the upload task ends, also when it is aborted or its runtime
/// shuts down. No record leaves after that, so the rooms let their sessions go as well.
struct Exporting(Weak<Started>);

impl Drop for Exporting {
    fn drop(&mut self) {
        if let Some(started) = self.0.upgrade() {
            started.rooms.release();
        }
        EXPORTING.store(false, Ordering::SeqCst);
    }
}

/// Starts telemetry for every [`Room`](crate::Room) that this process connects from now on.
///
/// Call it from any thread, where a short block is acceptable: the first call can load the
/// system root certificates, and it opens [`TelemetryOptions::storage_dir`]. The upload task
/// runs on a thread of its own, with a runtime of its own, so it never waits for a runtime of
/// the application.
///
/// After [`disable`], this deletes the batches that `storage_dir` keeps from an earlier launch
/// and fails.
pub fn start(options: TelemetryOptions) -> Result<TelemetryHandle, StartError> {
    start_with(options, TelemetryConfig::default())
}

/// [`start`] on top of `config`, which a test shortens.
fn start_with(
    options: TelemetryOptions,
    config: TelemetryConfig,
) -> Result<TelemetryHandle, StartError> {
    // One start at a time, so two callers cannot both find no pipeline.
    static STARTING: Mutex<()> = Mutex::new(());
    let _starting = STARTING.lock().unwrap_or_else(|e| e.into_inner());

    let storage_dir = options.storage_dir.as_deref();
    if global::is_disabled() {
        // Erases what the directory kept, or retains it for the next opt-out.
        global::refuse_configuration(storage_dir);
        return Err(StartError::Disabled);
    }
    // A start that a running pipeline rejects never owns its directory: nothing opens or
    // registers it, so no later opt-out erases it.
    if EXPORTING.load(Ordering::SeqCst) || global::is_installed() {
        return Err(StartError::AlreadyStarted);
    }
    #[cfg(test)]
    tests::after_the_vacancy_check();
    // A start that fails from here on still names a directory that an earlier launch can have
    // left batches in. The core reads the slot again under its lock: an opt-out that came
    // meanwhile erases the directory now, a vacant slot keeps it known to the next opt-out, and
    // a pipeline that took the slot meanwhile keeps it out.
    let unstartable = |error: StartError| {
        if global::refuse_configuration(storage_dir) {
            StartError::Disabled
        } else {
            error
        }
    };
    let transport =
        NetTransport::from_registry().ok_or_else(|| unstartable(StartError::NoHttpClient))?;
    // Started before the install, so that no start fails once it owns the slot.
    let (runner, deliver) = Runner::spawn().map_err(|_| unstartable(StartError::NoRuntime))?;

    let os = os_info::get();
    let config = TelemetryConfig {
        sdk: Some(TelemetryResource {
            sdk: Sdk::Rust,
            sdk_version: env!("CARGO_PKG_VERSION").to_owned(),
            os_name: os.os_type().to_string(),
            os_version: os.version().to_string(),
            device_model: device_info::device_info().ok().map(|info| info.model),
        }),
        storage_dir: options.storage_dir.clone(),
        ..config
    };
    // Built only once the slot is won, as one step with the install: the pipeline opens its
    // directory and deletes other files in it, which a start that loses the slot must not do.
    let transport = Arc::new(transport);
    #[cfg(test)]
    let transport_probe = Arc::downgrade(&transport);
    let build = || Telemetry::new(config, transport);
    let rooms = Arc::new(Rooms(Mutex::new(Some(Vec::new()))));
    let (telemetry, exporter) = match global::install_new_if_vacant(build, vec![rooms.clone()]) {
        Ok(built) => built,
        Err(reason) => {
            // The thread ends at once without its exporter.
            drop(deliver);
            runner.join();
            return Err(match reason {
                NotInstalled::Disabled => {
                    global::refuse_configuration(storage_dir);
                    StartError::Disabled
                }
                NotInstalled::Occupied => StartError::AlreadyStarted,
            });
        }
    };
    // Installed before its exporter runs, so no exporter runs for a start that failed.
    let started = Arc::new(Started { telemetry, rooms });
    EXPORTING.store(true, Ordering::SeqCst);
    // The thread waits for this, so the send fails only if the thread is gone: then the
    // exporter and the guard drop here, and the pipeline retires as at the end of its task.
    let _ = deliver.send((exporter, Exporting(Arc::downgrade(&started))));
    *STARTED.lock().unwrap_or_else(|e| e.into_inner()) = Some(started.clone());
    Ok(TelemetryHandle {
        started,
        runner: Some(runner),
        #[cfg(test)]
        transport_probe,
    })
}

/// How long the runtime of the upload task waits for its other tasks, such as those of the HTTP
/// client, once the upload task ended.
const RUNTIME_GRACE: Duration = Duration::from_millis(500);

/// How long [`TelemetryHandle::shutdown`] waits for the thread of the upload task to end, once
/// it told the task to stop. Longer than [`RUNTIME_GRACE`], so that a thread whose runtime
/// waits for other tasks still counts.
const JOIN_GRACE: Duration = Duration::from_secs(1);

/// The thread of the upload task, with a runtime of its own. The task needs no runtime of the
/// application to upload or to stop, and [`TelemetryHandle::shutdown`] joins the thread.
struct Runner {
    /// Dropped to stop the task without its last upload.
    stop: Option<oneshot::Sender<()>>,
    /// Resolves once the thread dropped the task, the runtime and the [`Exporting`] guard.
    stopped: oneshot::Receiver<()>,
    thread: std::thread::JoinHandle<()>,
}

impl Runner {
    /// Starts the thread, which runs the exporter that it receives through the returned sender.
    /// Without one, the thread ends at once.
    fn spawn() -> std::io::Result<(Self, oneshot::Sender<(Exporter, Exporting)>)> {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        let (deliver, delivered) = oneshot::channel::<(Exporter, Exporting)>();
        let (stop, stopping) = oneshot::channel::<()>();
        let (done, stopped) = oneshot::channel();
        let thread =
            std::thread::Builder::new().name("livekit-telemetry".to_owned()).spawn(move || {
                let exporting = runtime.block_on(async move {
                    let (exporter, exporting) = delivered.await.ok()?;
                    tokio::select! {
                        () = exporter.run() => {}
                        _ = stopping => {}
                    }
                    Some(exporting)
                });
                // Also drops what the HTTP client spawned. A blocking call, such as a DNS
                // lookup, can outlast this on a thread of the runtime.
                runtime.shutdown_timeout(RUNTIME_GRACE);
                drop(exporting);
                let _ = done.send(());
            })?;
        Ok((Self { stop: Some(stop), stopped, thread }, deliver))
    }

    /// Whether the upload task already ended, for example after an opt-out.
    fn is_finished(&self) -> bool {
        self.thread.is_finished()
    }

    /// Stops the task, and waits up to [`JOIN_GRACE`] for the thread. A thread that takes
    /// longer is left to end by itself.
    async fn stop(mut self) {
        drop(self.stop.take());
        // An error means that the thread panicked, so it ended too.
        if tokio::time::timeout(JOIN_GRACE, &mut self.stopped).await.is_err() {
            return;
        }
        // The thread ends right after it signalled.
        let _ = self.thread.join();
    }

    /// Stops the task and waits for the thread, which must end at once.
    fn join(mut self) {
        drop(self.stop.take());
        let _ = self.thread.join();
    }
}

/// Runs `work` on a thread of its own, with a Tokio timer. `work` waits on Tokio timers, which
/// the executor of the caller may not drive, and its own thread also keeps it from waiting on
/// a runtime that does not run. The returned future resolves on any executor, to `None` when
/// the thread or its runtime could not start.
fn on_own_runtime<T: Send + 'static>(
    thread: &str,
    work: impl Future<Output = T> + Send + 'static,
) -> impl Future<Output = Option<T>> + Send + 'static {
    let (done, result) = tokio::sync::oneshot::channel();
    let spawned = std::thread::Builder::new().name(thread.to_owned()).spawn(move || {
        match tokio::runtime::Builder::new_current_thread().enable_time().build() {
            Ok(runtime) => {
                let _ = done.send(runtime.block_on(work));
            }
            Err(err) => log::warn!("telemetry: no runtime for its cleanup ({err})"),
        }
    });
    if let Err(err) = spawned {
        log::warn!("telemetry: no thread for its cleanup ({err})");
    }
    async move { result.await.ok() }
}

/// Opts this process out of telemetry for good: it stops collecting at once, and [`start`]
/// fails from now on.
///
/// It also starts to delete what was collected and not sent yet, on a thread of its own, so the
/// caller needs no runtime. The returned future resolves once that is done, to `false` when some
/// of it could not be deleted. Await it on any executor, or drop it.
pub fn disable() -> impl Future<Output = bool> + Send + 'static {
    // No record of a room leaves from here on, and the core retires the rooms in this call.
    let purge = global::disable();
    let deleted = on_own_runtime("livekit-telemetry-disable", purge);
    async move { deleted.await.unwrap_or(false) }
}

/// The running telemetry of this process, returned by [`start`].
///
/// Dropping it stops telemetry without the last upload. Call [`shutdown`](Self::shutdown) to
/// send what is pending first.
#[must_use = "dropping the handle stops telemetry"]
pub struct TelemetryHandle {
    started: Arc<Started>,
    /// The thread of the upload task, until [`shutdown`](Self::shutdown) joins it.
    runner: Option<Runner>,
    /// Dies with the exporter, which alone holds the transport.
    #[cfg(test)]
    transport_probe: Weak<NetTransport>,
}

impl std::fmt::Debug for TelemetryHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TelemetryHandle").finish_non_exhaustive()
    }
}

impl TelemetryHandle {
    /// Uploads what is pending, then stops telemetry and its upload task.
    ///
    /// The upload has a budget of 10 seconds, and the wait for it one more second of grace.
    /// With a [`storage_dir`](TelemetryOptions::storage_dir), a batch that is still in the cache
    /// can be sent by a later launch. The caller can await this on any executor: the wait runs
    /// on a thread of its own, and no runtime of the application has to run.
    ///
    /// This returns once the upload task, its thread and its runtime are gone, and a new
    /// [`start`] can succeed at once. One exception: work that blocks the thread of the task,
    /// such as a slow cache write, can keep it past one more second of grace. This then returns
    /// without it, and [`start`] fails with [`StartError::AlreadyStarted`] until it ends.
    pub async fn shutdown(mut self) {
        self.retire();
        let Some(runner) = self.runner.take() else { return };
        let telemetry = self.started.telemetry.clone();
        let stopped = on_own_runtime("livekit-telemetry-shutdown", async move {
            // An opt-out already stopped the exporter, and a drain would wait for it in vain.
            if !runner.is_finished() {
                telemetry.shutdown().await;
            }
            runner.stop().await;
        });
        stopped.await;
    }

    /// No room joins this pipeline from now on, no room holds a session of it, and it is no
    /// longer the installed one.
    fn retire(&self) {
        let mut started = STARTED.lock().unwrap_or_else(|e| e.into_inner());
        // A later start can own the slot once this upload task stopped.
        let ours = started.as_ref().is_some_and(|started| Arc::ptr_eq(started, &self.started));
        let retired = if ours { started.take() } else { None };
        drop(started);
        drop(retired);
        // The core retires the rooms of a pipeline that leaves the slot, here or earlier.
        drop(global::uninstall_if_current(&self.started.telemetry));
    }
}

impl Drop for TelemetryHandle {
    fn drop(&mut self) {
        self.retire();
        // Stops the task without waiting for its thread, which an async caller must not do.
        // The thread ends by itself, and [`start`] fails until then.
        drop(self.runner.take());
    }
}

#[cfg(test)]
mod tests {
    use std::{
        pin::pin,
        task::{Context, Poll, Wake},
        time::Duration,
    };

    use super::*;
    use crate::{
        options::TrackPublishOptions,
        prelude::*,
        room::telemetry::RoomTelemetry,
        webrtc::{audio_source::native::NativeAudioSource, prelude::RtcAudioSource},
    };

    /// Polls `future` on this thread, with no runtime.
    fn block_on<F: Future>(future: F) -> F::Output {
        struct Unpark(std::thread::Thread);
        impl Wake for Unpark {
            fn wake(self: Arc<Self>) {
                self.0.unpark();
            }
        }
        let waker = Arc::new(Unpark(std::thread::current())).into();
        let mut future = pin!(future);
        loop {
            if let Poll::Ready(output) = future.as_mut().poll(&mut Context::from_waker(&waker)) {
                return output;
            }
            std::thread::park();
        }
    }

    /// No wait of the test is longer: one that hangs fails the test instead.
    const DEADLINE: Duration = Duration::from_secs(30);

    /// `future`, or a failure that names `what` once it takes longer than [`DEADLINE`].
    async fn bounded<F: Future>(what: &str, future: F) -> F::Output {
        let waited = tokio::time::timeout(DEADLINE, future).await;
        waited.unwrap_or_else(|_| panic!("{what} did not finish within {DEADLINE:?}"))
    }

    /// Runs `work` on a plain thread, and fails once it takes longer than [`DEADLINE`].
    fn on_a_thread(what: &str, work: impl FnOnce() + Send + 'static) {
        let (done, returned) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            work();
            let _ = done.send(());
        });
        // A thread that panicked drops its sender, and the join below reports the panic.
        if let Err(std::sync::mpsc::RecvTimeoutError::Timeout) = returned.recv_timeout(DEADLINE) {
            panic!("{what} did not finish within {DEADLINE:?}");
        }
        thread.join().expect(what);
    }

    fn already_started(result: Result<TelemetryHandle, StartError>) -> bool {
        matches!(result, Err(StartError::AlreadyStarted))
    }

    /// Runs once, inside the next [`start`], right after it found the slot vacant.
    static AFTER_THE_VACANCY_CHECK: Mutex<Option<Box<dyn FnOnce() + Send>>> = Mutex::new(None);

    pub(super) fn after_the_vacancy_check() {
        let hook = AFTER_THE_VACANCY_CHECK.lock().expect("lock").take();
        if let Some(hook) = hook {
            hook();
        }
    }

    /// A directory with one file that is not a batch: a pipeline that opens it deletes the file.
    fn dir_with_a_file(tag: &str) -> (String, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("lk-telemetry-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let kept = dir.join("kept");
        std::fs::write(&kept, b"not telemetry").expect("file");
        (dir.to_string_lossy().into_owned(), kept)
    }

    /// Whether a room that connects now reports.
    fn enrolled() -> bool {
        RoomTelemetry::new("wss://a.livekit.cloud", "token").enrolled()
    }

    /// The records that a connect with `tracks` join-time tracks leaves, once its pipeline
    /// drained. The connect fails: nothing listens on the port.
    async fn records_of_a_failed_connect(tracks: usize) -> u64 {
        let telemetry = start(TelemetryOptions::default()).expect("start");
        let pipeline = STARTED.lock().expect("lock").clone().expect("started").telemetry.clone();
        let mut options = RoomOptions { join_retries: 0, ..Default::default() };
        for i in 0..tracks {
            let source = NativeAudioSource::new(Default::default(), 48_000, 1, 1000);
            let track = LocalAudioTrack::create_audio_track(
                &format!("join-{i}"),
                RtcAudioSource::Native(source),
            );
            options.publish_tracks.push((LocalTrack::Audio(track), TrackPublishOptions::default()));
        }
        let connect = Room::connect("ws://127.0.0.1:1", "token", options);
        let connected = tokio::time::timeout(Duration::from_secs(10), connect)
            .await
            .expect("the connect did not fail within ten seconds");
        assert!(connected.is_err(), "nothing listens on the port");
        bounded("the shutdown after the failed connect", telemetry.shutdown()).await;
        // A room on a self-hosted server sends nothing, so each record is dropped.
        pipeline.stats().dropped
    }

    /// One test, because the pipeline is one per process and the opt-out cannot be undone.
    /// The current-thread runtime runs an aborted task only when the test yields.
    #[tokio::test]
    async fn start_owns_the_pipeline_until_its_upload_task_stops() {
        assert!(!global::is_installed(), "nothing reports before start");
        assert!(!enrolled(), "no room reports before start");

        let telemetry = start(TelemetryOptions::default()).expect("first start");
        assert!(global::is_installed());
        assert!(enrolled(), "a room reports once telemetry started");
        // A start that a running pipeline rejects does not own its directory: the opt-out
        // further down leaves it alone.
        let (unowned, kept) = dir_with_a_file("unowned");
        let rejected = || start(TelemetryOptions { storage_dir: Some(unowned.clone()) });
        assert!(already_started(rejected()));
        bounded("the first shutdown", telemetry.shutdown()).await;
        assert!(!global::is_installed(), "shutdown removes the pipeline");
        assert!(!enrolled(), "no room reports after the shutdown");

        // The join request carries the join-time publishes, so their spans start before it is
        // sent, and a connect that fails ends each of them.
        let without = records_of_a_failed_connect(0).await;
        assert_eq!(records_of_a_failed_connect(2).await, without + 2, "one span per track");

        // A dropped handle uninstalls at once, and its upload task stops by itself soon after.
        drop(start(TelemetryOptions::default()).expect("start after shutdown"));
        assert!(!global::is_installed(), "a dropped handle removes the pipeline");
        let restarted = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                tokio::time::sleep(Duration::from_millis(10)).await;
                if let Ok(telemetry) = start(TelemetryOptions::default()) {
                    return telemetry;
                }
            }
        })
        .await
        .expect("the stopped upload task did not release the pipeline");
        // An idle room holds its session only until its pipeline retires. No hook of the room
        // runs here, and what the session owned is destroyed.
        let idle = RoomTelemetry::new("wss://a.livekit.cloud", "token");
        let session = idle.session_probe().expect("the room joined the pipeline");
        bounded("the shutdown with an idle room", restarted.shutdown()).await;
        assert!(session.upgrade().is_none(), "a shutdown released the session of the idle room");
        let dropped = start(TelemetryOptions::default()).expect("start for the dropped handle");
        let idle = RoomTelemetry::new("wss://a.livekit.cloud", "token");
        let session = idle.session_probe().expect("the room joined the pipeline");
        drop(dropped);
        assert!(session.upgrade().is_none(), "a dropped handle released the session too");
        tokio::time::timeout(Duration::from_secs(5), async {
            while EXPORTING.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the stopped upload task did not end");

        // A pipeline that another caller installed through the core is not replaced, and the
        // refused start leaves nothing behind.
        let transport = NetTransport::from_registry().expect("an HTTP client");
        let (other, other_exporter) = Telemetry::new(Default::default(), Arc::new(transport));
        assert!(global::install(other.clone(), Vec::new()).is_none());
        assert!(already_started(rejected()));
        assert!(!EXPORTING.load(Ordering::SeqCst), "the refused start spawned no upload task");
        assert!(!enrolled(), "a pipeline that start did not install gets no room");
        assert!(global::uninstall_if_current(&other).is_some(), "the other pipeline stays");
        // The opt-out below would wait for an exporter that is held but never runs.
        drop(other_exporter);

        // A pipeline that another caller installs right after `start` found the slot vacant
        // wins the slot. The start that lost it never opens or registers its directory, so the
        // file survives the start, and the opt-out further down.
        let (raced, raced_kept) = dir_with_a_file("raced");
        let transport = NetTransport::from_registry().expect("an HTTP client");
        let (rival, rival_exporter) = Telemetry::new(Default::default(), Arc::new(transport));
        let installing = rival.clone();
        *AFTER_THE_VACANCY_CHECK.lock().expect("lock") = Some(Box::new(move || {
            assert!(global::install(installing, Vec::new()).is_none(), "the slot was vacant");
        }));
        assert!(already_started(start(TelemetryOptions { storage_dir: Some(raced.clone()) })));
        assert!(raced_kept.exists(), "the start that lost the slot opened its directory");
        assert!(!EXPORTING.load(Ordering::SeqCst), "the start that lost spawned no upload task");
        assert!(global::uninstall_if_current(&rival).is_some(), "the rival stays installed");
        drop(rival_exporter);

        // Started inside a current-thread runtime that nothing drives afterwards. The upload
        // task runs on its own thread, so a shutdown that another thread awaits destroys it,
        // and telemetry starts again at once, while that runtime stays parked.
        on_a_thread("the shutdown beside a parked runtime", || {
            let parked = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("a current-thread runtime");
            let config = TelemetryConfig { export_timeout_ms: 1000, ..Default::default() };
            let telemetry = parked
                .block_on(async { start_with(TelemetryOptions::default(), config) })
                .expect("start inside block_on");
            let exporter = telemetry.transport_probe.clone();
            assert!(exporter.upgrade().is_some(), "the exporter runs");
            let bound = telemetry.started.telemetry.shutdown_bound() + JOIN_GRACE;
            let (done, returned) = std::sync::mpsc::channel();
            let waiter = std::thread::spawn(move || {
                block_on(telemetry.shutdown());
                let _ = done.send(());
            });
            returned
                .recv_timeout(bound + Duration::from_secs(5))
                .expect("the shutdown did not return while the runtime of start stays parked");
            waiter.join().expect("the thread that awaited the shutdown");
            assert!(!global::is_installed(), "the shutdown removed the pipeline");
            assert!(exporter.upgrade().is_none(), "the shutdown destroyed the exporter");
            assert!(!EXPORTING.load(Ordering::SeqCst), "the upload task released the storage");
            let restarted = start(TelemetryOptions::default())
                .expect("a start right after the shutdown, while the old runtime stays parked");
            let exporter = restarted.transport_probe.clone();
            block_on(restarted.shutdown());
            assert!(exporter.upgrade().is_none() && !EXPORTING.load(Ordering::SeqCst));
            drop(parked);
        });

        // Outside any runtime, telemetry shuts down on any executor.
        on_a_thread("the start on a plain thread", || {
            assert!(tokio::runtime::Handle::try_current().is_err());
            let telemetry = start(TelemetryOptions::default()).expect("start on a plain thread");
            assert!(global::is_installed());
            block_on(telemetry.shutdown());
            assert!(!global::is_installed() && !EXPORTING.load(Ordering::SeqCst));
        });

        // The runtime that called `start` goes away under a held handle. The upload task does
        // not depend on it: the room keeps its session until the handle shuts down.
        on_a_thread("the runtime dropped under a held handle", || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("a current-thread runtime");
            let telemetry = runtime
                .block_on(async { start(TelemetryOptions::default()) })
                .expect("start inside block_on");
            let idle = RoomTelemetry::new("wss://a.livekit.cloud", "token");
            let session = idle.session_probe().expect("the room joined the pipeline");
            drop(runtime);
            assert!(session.upgrade().is_some() && EXPORTING.load(Ordering::SeqCst));
            block_on(telemetry.shutdown());
            assert!(session.upgrade().is_none(), "the shutdown released the session");
        });

        // An opt-out that another caller makes through the core, while the runtime of `start`
        // is parked and the handle is held. No hook of the room runs, and the idle room still
        // lets its session go, within that call.
        on_a_thread("the opt-out beside a parked runtime", || {
            let parked = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("a current-thread runtime");
            let config = TelemetryConfig { export_timeout_ms: 1000, ..Default::default() };
            let telemetry = parked
                .block_on(async { start_with(TelemetryOptions::default(), config) })
                .expect("start inside block_on");
            let exporter = telemetry.transport_probe.clone();
            let idle = RoomTelemetry::new("wss://a.livekit.cloud", "token");
            let session = idle.session_probe().expect("the room joined the pipeline");
            let purge = global::disable();
            assert!(session.upgrade().is_none(), "the core opt-out released the idle session");
            drop(purge);

            // The opt-out of this crate needs no runtime. It finishes the purge that the core
            // call above left, in its bound.
            assert!(tokio::runtime::Handle::try_current().is_err());
            assert!(block_on(disable()), "nothing to delete, so the purge is complete");
            assert!(!global::is_installed() && !enrolled());

            // The opted-out upload task ends by itself, with the runtime of `start` still
            // parked, so the shutdown of the handle has nothing to drain.
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while EXPORTING.load(Ordering::SeqCst) {
                assert!(std::time::Instant::now() < deadline, "the opted-out task did not stop");
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(exporter.upgrade().is_none(), "the opt-out destroyed the exporter");
            block_on(telemetry.shutdown());
            drop(parked);
        });
        assert!(kept.exists(), "the opt-out left the directory of the rejected starts alone");
        assert!(raced_kept.exists(), "the opt-out left the directory of the lost slot alone");
        let _ = std::fs::remove_dir_all(&unowned);
        let _ = std::fs::remove_dir_all(&raced);

        // An opt-out that came first still erases what an earlier launch left in the storage.
        let dir = std::env::temp_dir().join(format!("lk-telemetry-start-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("storage dir");
        let cached = dir.join("batch");
        std::fs::write(&cached, b"from an earlier launch").expect("cached batch");
        let options = TelemetryOptions { storage_dir: Some(dir.to_string_lossy().into_owned()) };
        assert!(matches!(start(options), Err(StartError::Disabled)));
        assert!(!cached.exists(), "the opt-out erased the earlier launch's batch");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
