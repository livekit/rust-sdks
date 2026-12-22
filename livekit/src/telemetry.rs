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
//! The upload task polls the futures of that client on a thread of its own. As every future
//! must, each poll has to return promptly, whether the request is done or not. A poll that
//! blocks, for example on a synchronous call into the host, holds that thread until it returns:
//! nothing can stop it from outside. [`TelemetryHandle::shutdown`] then returns at its bound
//! without that thread, which ends once the poll returns, and [`start`] fails with
//! [`StartError::AlreadyStarted`] until then. Telemetry joins that thread on a thread of its own,
//! so no further call is needed for that.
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
    global::{self, FailedConfiguration, NotInstalled, TelemetryInstrument},
    Exporter, NetTransport, Sdk, Telemetry, TelemetryConfig, TelemetryResource, TelemetryTransport,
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
    /// Telemetry keeps a list of the directories that [`disable`] erases:
    ///
    /// - A start that succeeds adds its directory.
    /// - A start that fails with [`StartError::NoHttpClient`] or [`StartError::NoRuntime`] does
    ///   not open its directory, but adds it as well.
    /// - A start that fails with [`StartError::AlreadyStarted`] adds nothing, also when it
    ///   lacked a prerequisite too. It found the slot occupied, by another pipeline or by the
    ///   upload task of the previous one. Its directory is erased only if it is in the list
    ///   already, for example because a pipeline of this process uses or used it.
    /// - After [`disable`], a start deletes the files and fails with [`StartError::Disabled`].
    ///
    /// A directory whose files could not all be deleted stays in the list, and the next call to
    /// [`disable`] tries again.
    ///
    /// Defaults to `None`: such batches stay in memory and end with the process.
    pub storage_dir: Option<String>,
}

/// Why [`start`] did not start telemetry.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum StartError {
    /// Telemetry already runs in this process, or the upload task of the previous
    /// [`TelemetryHandle`] has not stopped yet. Also reported when a prerequisite was missing
    /// and another pipeline took the slot meanwhile.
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

/// Whether the thread of an upload task still runs: from before its start installs the pipeline
/// until its [`Keeper`] joined it. That task owns [`TelemetryOptions::storage_dir`], so no other
/// pipeline starts until then.
static EXPORTING: AtomicBool = AtomicBool::new(false);

/// Lets the rooms go when the upload task ends, also when it is aborted or its runtime shuts
/// down: no record leaves after that.
struct TaskEnd {
    started: Weak<Started>,
    /// Keeps the commands of the exporter open while the task runs. A drop of the handle stops
    /// the task and then lets the last other handle go: an exporter that saw the second first,
    /// in the middle of a poll, would drain, with a last upload.
    _pipeline: Telemetry,
}

impl Drop for TaskEnd {
    fn drop(&mut self) {
        if let Some(started) = self.started.upgrade() {
            started.rooms.release();
        }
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
    let starting = STARTING.lock().unwrap_or_else(|e| e.into_inner());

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
    // a pipeline that took the slot meanwhile keeps it out, as for any start that it rejects.
    let unstartable = |error: StartError| match global::admit_failed_configuration(storage_dir) {
        FailedConfiguration::Disabled => StartError::Disabled,
        FailedConfiguration::Admitted => error,
        FailedConfiguration::Occupied => StartError::AlreadyStarted,
    };
    let transport =
        NetTransport::from_registry().ok_or_else(|| unstartable(StartError::NoHttpClient))?;
    // Started before the install, so that no start fails once it owns the slot.
    let (runner, keeper, deliver) = match Runner::spawn() {
        Ok(spawned) => spawned,
        Err(warning) => {
            let error = unstartable(StartError::NoRuntime);
            // Logged once other starts can come in: the host logger can start telemetry from
            // this thread.
            drop(starting);
            log::warn!("telemetry: {warning}");
            return Err(error);
        }
    };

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
    let transport: Arc<dyn TelemetryTransport> = Arc::new(transport);
    #[cfg(test)]
    let transport = tests::transport().unwrap_or(transport);
    #[cfg(test)]
    let transport_probe = Arc::downgrade(&transport);
    let build = || Telemetry::new(config, transport);
    let rooms = Arc::new(Rooms(Mutex::new(Some(Vec::new()))));
    let (telemetry, exporter) = match global::install_new_if_vacant(build, vec![rooms.clone()]) {
        Ok(built) => built,
        Err(reason) => {
            // The thread ends at once without its exporter.
            drop((deliver, runner));
            keeper.join();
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
    // The thread waits for this, so the send fails only if the thread is gone: then the
    // exporter and the guard drop here, and the pipeline retires as at the end of its task.
    let ended = TaskEnd { started: Arc::downgrade(&started), _pipeline: started.telemetry.clone() };
    let _ = deliver.send((exporter, ended));
    *STARTED.lock().unwrap_or_else(|e| e.into_inner()) = Some(started.clone());
    Ok(TelemetryHandle {
        started,
        runner: Some(runner),
        keeper: Some(keeper),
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

/// The upload task, which runs on a thread of its own, with a runtime of its own. The task
/// needs no runtime of the application to upload or to stop.
struct Runner {
    /// Dropped to stop the task without its last upload.
    stop: Option<oneshot::Sender<()>>,
    /// Resolves once the [`Keeper`] joined the thread of the task.
    exited: oneshot::Receiver<()>,
}

/// The owner of the thread of an upload task, on a thread of its own. It joins that thread
/// whenever it ends, whether a shutdown waits for it or not, then clears [`EXPORTING`]. It
/// also joins the thread that a shutdown waits on, when that thread was handed over by then.
///
/// Only a start that failed joins the keeper. Otherwise nothing does, as anything that joined
/// it would need an owner in turn: its handle is dropped, and the system reclaims the thread
/// when it returns. It runs none of the code of the host, and returns right after the threads
/// that it owns ended. It waits for no handle: after an opt-out, it ends while the handle lives.
struct Keeper {
    thread: std::thread::JoinHandle<()>,
    /// Where a shutdown hands over its thread.
    handover: Arc<Mutex<Handover>>,
}

/// The thread of a shutdown, on its way to the [`Keeper`]. A shutdown starts that thread and
/// hands it over under the lock on which the keeper closes this. So either the keeper joins it,
/// or the keeper already joined the thread of the task, and the shutdown starts no thread, as
/// nothing is left to wait for.
enum Handover {
    /// No shutdown handed its thread over.
    Open,
    /// The thread of a shutdown, for the keeper to join.
    Handed(std::thread::JoinHandle<()>),
    /// The thread of the task ended, and the keeper took what was handed over.
    Closed,
}

/// What [`Runner::spawn`] starts: the runner, the keeper of its thread, and the sender that
/// hands the thread its exporter.
type Spawned = (Runner, Keeper, oneshot::Sender<(Exporter, TaskEnd)>);

impl Runner {
    /// Starts the thread, which runs the exporter that it receives through the returned sender,
    /// and its [`Keeper`]. Without an exporter, the thread ends at once. When a thread or the
    /// runtime could not start, it returns a warning for the caller to log.
    fn spawn() -> Result<Spawned, String> {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build();
        #[cfg(test)]
        let runtime = runtime.and_then(tests::built);
        let runtime = runtime.map_err(|err| format!("no runtime for its upload task ({err})"))?;
        let (deliver, delivered) = oneshot::channel::<(Exporter, TaskEnd)>();
        let (stop, stopping) = oneshot::channel::<()>();
        let upload = spawn_with("livekit-telemetry", (runtime, delivered, stopping), |input| {
            let (runtime, delivered, stopping) = input;
            let ended = runtime.block_on(async move {
                let (exporter, ended) = delivered.await.ok()?;
                tokio::select! {
                    () = exporter.run() => {}
                    _ = stopping => {}
                }
                Some(ended)
            });
            // Also drops what the HTTP client spawned. A blocking call, such as a DNS lookup,
            // can outlast this on a thread of the runtime.
            runtime.shutdown_timeout(RUNTIME_GRACE);
            drop(ended);
        });
        let upload = match upload {
            Ok(upload) => upload,
            Err(((runtime, ..), warning)) => {
                runtime.shutdown_background();
                return Err(warning);
            }
        };

        let (exit, exited) = oneshot::channel();
        let handover = Arc::new(Mutex::new(Handover::Open));
        let handed = handover.clone();
        let keeper = spawn_with("livekit-telemetry-keeper", (upload, exit), move |input| {
            let (upload, exit) = input;
            let _ = upload.join();
            EXPORTING.store(false, Ordering::SeqCst);
            let _ = exit.send(());
            let handed = {
                let mut handed = handed.lock().unwrap_or_else(|e| e.into_inner());
                std::mem::replace(&mut *handed, Handover::Closed)
            };
            if let Handover::Handed(cleanup) = handed {
                let _ = cleanup.join();
            }
            #[cfg(any(test, feature = "__lk-e2e-test"))]
            KEEPERS.fetch_sub(1, Ordering::SeqCst);
        });
        let keeper = match keeper {
            Ok(keeper) => keeper,
            Err(((upload, _), warning)) => {
                // Ends at once without its exporter, and ran none of the code of the host.
                drop(deliver);
                let _ = upload.join();
                return Err(warning);
            }
        };
        #[cfg(any(test, feature = "__lk-e2e-test"))]
        KEEPERS.fetch_add(1, Ordering::SeqCst);
        // Cleared by the keeper, which cannot join the thread before the exporter is delivered
        // or its sender dropped.
        EXPORTING.store(true, Ordering::SeqCst);
        Ok((Self { stop: Some(stop), exited }, Keeper { thread: keeper, handover }, deliver))
    }

    /// Whether the thread of the task already ended, for example after an opt-out.
    fn has_exited(&mut self) -> bool {
        !matches!(self.exited.try_recv(), Err(oneshot::error::TryRecvError::Empty))
    }

    /// Stops the task, and waits up to [`JOIN_GRACE`] for its thread to end. Returns whether it
    /// did: a thread that takes longer stays with its [`Keeper`].
    async fn stop(mut self) -> bool {
        drop(self.stop.take());
        // Already seen by `has_exited`, which a second wait must not poll again.
        if self.exited.is_terminated() {
            return true;
        }
        // An error means that the keeper is gone, which it is only once the thread ended.
        tokio::time::timeout(JOIN_GRACE, &mut self.exited).await.is_ok()
    }
}

impl Keeper {
    /// Waits for the keeper, once the thread of the task ends at once, for a start that failed.
    fn join(self) {
        let _ = self.thread.join();
    }
}

/// The keepers that run, for the tests to see that every thread of telemetry ended.
#[cfg(any(test, feature = "__lk-e2e-test"))]
static KEEPERS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Test-only: how many keepers of upload threads still run. Each of them runs until the threads
/// of its pipeline ended, so `0` means that every thread that telemetry started ended.
#[cfg(feature = "__lk-e2e-test")]
#[doc(hidden)]
pub fn running_keepers() -> usize {
    KEEPERS.load(Ordering::SeqCst)
}

/// Starts a thread named `name` that calls `run` with `input`. The input reaches the thread only
/// once it runs, and comes back when it does not, so the caller can shut down a runtime in it
/// without waiting, which a caller inside a runtime could not do otherwise. It comes back with a
/// warning, which the caller logs once it holds no lock: the host logger can call telemetry.
fn spawn_with<T: Send + 'static>(
    name: &str,
    input: T,
    run: impl FnOnce(T) + Send + 'static,
) -> Result<std::thread::JoinHandle<()>, (T, String)> {
    let (hand, handed) = std::sync::mpsc::channel();
    let spawned = std::thread::Builder::new().name(name.to_owned()).spawn(move || {
        if let Ok(input) = handed.recv() {
            run(input);
        }
    });
    #[cfg(test)]
    let spawned = spawned.and_then(tests::spawned);
    let thread = match spawned {
        Ok(thread) => thread,
        Err(err) => return Err((input, format!("no thread for {name} ({err})"))),
    };
    // The thread waits for this, and is gone only once it panicked.
    if let Err(std::sync::mpsc::SendError(input)) = hand.send(input) {
        return Err((input, format!("{name} ended before it ran")));
    }
    Ok(thread)
}

/// Runs `work(input)` on a thread of its own, with a Tokio timer. The work waits on Tokio
/// timers, which the executor of the caller may not drive, and its own thread also keeps it
/// from waiting on a runtime that does not run. The returned future resolves on any executor,
/// to `None` only when the work panicked. The thread sends that result last, after its runtime
/// shut down. When the thread or its runtime cannot start, `input` comes back instead, with a
/// warning to log as for [`spawn_with`].
fn on_own_runtime<T, F>(
    thread: &str,
    input: T,
    work: impl FnOnce(T) -> F + Send + 'static,
) -> Result<
    (impl Future<Output = Option<F::Output>> + Send + 'static, std::thread::JoinHandle<()>),
    (T, String),
>
where
    T: Send + 'static,
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    let runtime = match tokio::runtime::Builder::new_current_thread().enable_time().build() {
        Ok(runtime) => runtime,
        Err(err) => return Err((input, format!("no runtime for {thread} ({err})"))),
    };
    let (done, result) = oneshot::channel();
    let spawned = spawn_with(thread, (runtime, input), move |(runtime, input)| {
        let output = runtime.block_on(work(input));
        runtime.shutdown_background();
        let _ = done.send(output);
    });
    match spawned {
        Ok(thread) => Ok((async move { result.await.ok() }, thread)),
        Err(((runtime, input), warning)) => {
            runtime.shutdown_background();
            Err((input, warning))
        }
    }
}

/// Opts this process out of telemetry for good: it stops collecting at once, and [`start`]
/// fails from now on.
///
/// It also starts to delete what was collected and not sent yet, on a thread of its own, so the
/// caller needs no runtime. The returned future resolves once that is done, to `false` when some
/// of it could not be deleted, or when no thread could start for it. The next call deletes what
/// is left. Await it on any executor, or drop it.
pub fn disable() -> impl Future<Output = bool> + Send + 'static {
    // No record of a room leaves from here on, and the core retires the rooms in this call.
    let purge = global::disable();
    let deleted = on_own_runtime("livekit-telemetry-disable", purge, |purge| purge).map_err(
        |(purge, warning)| {
            log::warn!("telemetry: {warning}");
            purge
        },
    );
    async move {
        match deleted {
            Ok((deleted, thread)) => {
                let deleted = deleted.await.unwrap_or(false);
                // The thread sent the result last, so this returns at once. Dropped before, the
                // future leaves the thread to end by itself, once its purge reached its bound.
                let _ = thread.join();
                deleted
            }
            // The core keeps what is left for the next opt-out.
            Err(_purge) => false,
        }
    }
}

/// The running telemetry of this process, returned by [`start`].
///
/// Dropping it stops telemetry without the last upload. Call [`shutdown`](Self::shutdown) to
/// send what is pending first.
#[must_use = "dropping the handle stops telemetry"]
pub struct TelemetryHandle {
    started: Arc<Started>,
    /// The upload task, until [`shutdown`](Self::shutdown) or the drop stops it.
    runner: Option<Runner>,
    /// The owner of the thread of that task, until a shutdown hands it its own thread.
    keeper: Option<Keeper>,
    /// Dies with the exporter, which alone holds the transport.
    #[cfg(test)]
    transport_probe: Weak<dyn TelemetryTransport>,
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
    /// This returns once the upload task, its runtime and its thread are gone, and a new
    /// [`start`] can succeed at once. One exception: work that blocks the thread of the task can
    /// keep it past one more second of grace. Such work is a slow cache write, a poll of the
    /// HTTP client that does not return promptly, or a destructor of a thread-local value of the
    /// host that waits. Nothing can stop that work from outside. This then returns without the
    /// thread, which telemetry joins once it ends, and [`start`] fails with
    /// [`StartError::AlreadyStarted`] until then.
    ///
    /// When no thread can start for the wait, this returns at once, and the task stops without
    /// its last upload, as when the handle is dropped.
    pub async fn shutdown(mut self) {
        self.retire();
        let (Some(runner), Some(keeper)) = (self.runner.take(), self.keeper.take()) else {
            return;
        };
        let telemetry = self.started.telemetry.clone();
        let stopping = {
            // Held until the keeper has the thread of the wait: the keeper takes it under this
            // lock once the thread of the task ended. A keeper that did so already joined that
            // thread. While the handle holds the runner, only an opt-out or a panic ends it, and
            // either left no exporter to drain and nothing to wait for.
            let mut handover = keeper.handover.lock().unwrap_or_else(|e| e.into_inner());
            if matches!(*handover, Handover::Closed) {
                return;
            }
            // Dropped once the wait ended, also when it panicked.
            let (stopped, returns) = oneshot::channel::<()>();
            let stopping = on_own_runtime("livekit-telemetry-shutdown", runner, |mut runner| {
                async move {
                    // An opt-out already stopped the exporter, and a drain would wait for it in
                    // vain.
                    if !runner.has_exited() {
                        telemetry.shutdown().await;
                    }
                    let ended = runner.stop().await;
                    // The caller returns first, and nothing of the pipeline is held: the host
                    // logger can block.
                    drop((stopped, telemetry));
                    if !ended {
                        log::warn!("telemetry: its upload task did not stop within {JOIN_GRACE:?}");
                    }
                }
            });
            // The keeper joins this thread too, also when the caller drops this future.
            stopping.map(|(_, thread)| {
                *handover = Handover::Handed(thread);
                returns
            })
        };
        // Without a thread for the wait, the runner drops with the error, which stops the task,
        // as at a drop of the handle. Nothing is logged: the host logger can block, and the
        // caller would then wait for it, with the retired pipeline.
        if let Ok(returns) = stopping {
            drop(returns.await);
        }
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
        // Stops the task without waiting for its thread, which an async caller must not do. The
        // keeper joins the thread once it ends, and [`start`] fails until then.
        drop(self.runner.take());
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::{
        pin::pin,
        task::{Context, Poll, Wake},
        time::Duration,
    };

    use livekit_protocol as proto;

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

    thread_local! {
        /// The transport of the next start on this thread, in place of the HTTP client.
        static TRANSPORT: std::cell::RefCell<Option<Arc<dyn TelemetryTransport>>> =
            const { std::cell::RefCell::new(None) };
        /// How many more of the threads that telemetry starts from this thread start, if not all.
        static THREADS_LEFT: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
        /// While set, the runtime of the upload task of a start on this thread fails to build.
        static NO_RUNTIME: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        /// Runs once, from inside the next warning that this thread logs, as a host logger can.
        static ON_WARNING: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
            const { std::cell::RefCell::new(None) };
    }

    pub(super) fn transport() -> Option<Arc<dyn TelemetryTransport>> {
        TRANSPORT.take()
    }

    /// `runtime`, or the failure to build one while [`NO_RUNTIME`] is set.
    pub(super) fn built(
        runtime: tokio::runtime::Runtime,
    ) -> std::io::Result<tokio::runtime::Runtime> {
        if NO_RUNTIME.get() {
            return Err(std::io::Error::other("no runtime, for the test"));
        }
        Ok(runtime)
    }

    /// A text, and what runs from inside the next warning that contains it.
    type TextHook = (&'static str, Box<dyn FnOnce() + Send>);
    /// Runs once, from inside the next warning with its text that any thread logs.
    static ON_TEXT: Mutex<Option<TextHook>> = Mutex::new(None);

    /// The host logger of these tests. It logs nothing, and runs [`ON_WARNING`] and [`ON_TEXT`].
    struct HostLogger;

    impl log::Log for HostLogger {
        fn enabled(&self, metadata: &log::Metadata) -> bool {
            metadata.level() <= log::Level::Warn
        }

        fn log(&self, record: &log::Record) {
            if !self.enabled(record.metadata()) {
                return;
            }
            if let Some(hook) = ON_WARNING.take() {
                hook();
            }
            let text = record.args().to_string();
            let mut on_text = ON_TEXT.lock().unwrap_or_else(|e| e.into_inner());
            let hook = on_text.take_if(|(wanted, _)| text.contains(*wanted));
            drop(on_text);
            if let Some((_, hook)) = hook {
                hook();
            }
        }

        fn flush(&self) {}
    }

    fn install_the_host_logger() {
        static INSTALL: std::sync::Once = std::sync::Once::new();
        INSTALL.call_once(|| {
            log::set_logger(&HostLogger).expect("the only logger of these tests");
            log::set_max_level(log::LevelFilter::Warn);
        });
    }

    /// Has `hook` run once, from inside the next warning that this thread logs.
    fn on_the_next_warning(hook: impl FnOnce() + 'static) {
        install_the_host_logger();
        ON_WARNING.set(Some(Box::new(hook)));
    }

    /// Has `hook` run once, from inside the next warning with `text` that any thread logs.
    fn on_the_next_warning_with(text: &'static str, hook: impl FnOnce() + Send + 'static) {
        install_the_host_logger();
        *ON_TEXT.lock().unwrap_or_else(|e| e.into_inner()) = Some((text, Box::new(hook)));
    }

    /// `thread`, or the failure to start one once [`THREADS_LEFT`] ran out. The thread then gets
    /// nothing to run, and ends at once.
    pub(super) fn spawned(
        thread: std::thread::JoinHandle<()>,
    ) -> std::io::Result<std::thread::JoinHandle<()>> {
        match THREADS_LEFT.get() {
            Some(0) => Err(std::io::Error::other("no thread, for the test")),
            left => {
                THREADS_LEFT.set(left.map(|left| left - 1));
                Ok(thread)
            }
        }
    }

    /// Without `native`, the host registers the HTTP client. This one is offline, and answers
    /// at once.
    pub(crate) fn http_client() {
        #[cfg(not(feature = "native"))]
        {
            use livekit_net::{Header, HttpMethod, HttpResponse, TransportError};
            struct Offline;
            #[async_trait::async_trait]
            impl livekit_net::HttpClient for Offline {
                async fn request(
                    &self,
                    _: HttpMethod,
                    _: String,
                    _: Vec<Header>,
                    _: Option<Vec<u8>>,
                ) -> Result<HttpResponse, TransportError> {
                    Err(TransportError::Other("offline".into()))
                }
            }
            livekit_net::set_http_client(Arc::new(Offline));
        }
    }

    /// A transport whose poll blocks its thread until the test releases it, against the
    /// contract of a future. Once the test dropped its sender, a poll returns at once.
    struct Blocking {
        entered: Mutex<std::sync::mpsc::Sender<()>>,
        released: Mutex<std::sync::mpsc::Receiver<()>>,
    }

    #[async_trait::async_trait]
    impl TelemetryTransport for Blocking {
        async fn send(
            &self,
            _: livekit_telemetry::ExportRequest,
        ) -> Result<livekit_telemetry::ExportResponse, livekit_telemetry::ExportError> {
            let _ = self.entered.lock().expect("lock").send(());
            let _ = self.released.lock().expect("lock").recv();
            Err(livekit_telemetry::ExportError::Retryable {
                reason: "released".into(),
                retry_after_ms: None,
            })
        }
    }

    /// A collector on a local port. It keeps each connection open after its answer, as an
    /// HTTP/1.1 server does, and records each request line with the number of its connection.
    /// It owns its threads: [`KeepAlive::stop`] ends and joins each of them, also from the drop
    /// of the collector when a test panics.
    #[cfg(feature = "native")]
    struct KeepAlive {
        origin: String,
        address: std::net::SocketAddr,
        requests: Arc<Mutex<Vec<(usize, String)>>>,
        stopping: Arc<AtomicBool>,
        /// The thread that answers each connection that the collector accepted.
        connections: Arc<Mutex<Vec<std::thread::JoinHandle<()>>>>,
        /// How many threads of the collector run.
        running: Arc<std::sync::atomic::AtomicUsize>,
        /// The thread that accepts the connections, until the stop joined it.
        accept: Option<std::thread::JoinHandle<()>>,
    }

    /// Reads a connection that does not block, and reads its end once the collector stops.
    /// Windows does not wake a blocked read when another thread shuts the connection down.
    #[cfg(feature = "native")]
    struct Polled<'a> {
        stream: &'a std::net::TcpStream,
        stopping: &'a AtomicBool,
    }

    #[cfg(feature = "native")]
    impl std::io::Read for Polled<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            loop {
                match std::io::Read::read(&mut self.stream, buf) {
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        if self.stopping.load(Ordering::SeqCst) {
                            return Ok(0);
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    read => return read,
                }
            }
        }
    }

    /// Counts a thread of a collector until it ends, also by a panic.
    #[cfg(feature = "native")]
    struct Running(Arc<std::sync::atomic::AtomicUsize>);

    #[cfg(feature = "native")]
    impl Running {
        fn count(running: &Arc<std::sync::atomic::AtomicUsize>) -> Self {
            running.fetch_add(1, Ordering::SeqCst);
            Self(running.clone())
        }
    }

    #[cfg(feature = "native")]
    impl Drop for Running {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }

    #[cfg(feature = "native")]
    impl KeepAlive {
        fn start() -> Self {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a local port");
            let address = listener.local_addr().expect("its address");
            let requests = Arc::new(Mutex::new(Vec::new()));
            let stopping = Arc::new(AtomicBool::new(false));
            let connections = Arc::new(Mutex::new(Vec::new()));
            let running = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let accept = {
                let (requests, stopping) = (requests.clone(), stopping.clone());
                let (connections, running) = (connections.clone(), running.clone());
                let counted = Running::count(&running);
                std::thread::spawn(move || {
                    let _counted = counted;
                    for (connection, stream) in listener.incoming().enumerate() {
                        // The stop wakes this accept with a connection of its own.
                        if stopping.load(Ordering::SeqCst) {
                            return;
                        }
                        let Ok(stream) = stream else { return };
                        let (requests, stopping) = (requests.clone(), stopping.clone());
                        let counted = Running::count(&running);
                        let answering = std::thread::spawn(move || {
                            let _counted = counted;
                            Self::answer(connection, stream, &requests, &stopping);
                        });
                        let mut connections = connections.lock().unwrap_or_else(|e| e.into_inner());
                        connections.push(answering);
                    }
                })
            };
            Self {
                origin: format!("http://{address}"),
                address,
                requests,
                stopping,
                connections,
                running,
                accept: Some(accept),
            }
        }

        /// Answers each request on `stream` with an empty `200`, until the connection closes or
        /// the collector stops. The connection closes when this returns.
        fn answer(
            connection: usize,
            stream: std::net::TcpStream,
            recorded: &Mutex<Vec<(usize, String)>>,
            stopping: &AtomicBool,
        ) {
            use std::io::{BufRead, Read, Write};
            let Ok(()) = stream.set_nonblocking(true) else { return };
            let mut reader = std::io::BufReader::new(Polled { stream: &stream, stopping });
            // ponytail: an answer this short fits the empty send buffer, so the write does not
            // block. Retry on `WouldBlock` too if a test ever answers with a large body.
            let mut writer = &stream;
            loop {
                let mut request = String::new();
                if reader.read_line(&mut request).unwrap_or(0) == 0 {
                    return;
                }
                let mut length = 0;
                loop {
                    let mut header = String::new();
                    if reader.read_line(&mut header).unwrap_or(0) == 0 {
                        return;
                    }
                    let header = header.trim_end();
                    if header.is_empty() {
                        break;
                    }
                    if let Some((name, value)) = header.split_once(':') {
                        if name.eq_ignore_ascii_case("content-length") {
                            length = value.trim().parse().unwrap_or(0);
                        }
                    }
                }
                let mut body = vec![0; length];
                if reader.read_exact(&mut body).is_err() {
                    return;
                }
                let line = request.trim_end().to_owned();
                recorded.lock().unwrap_or_else(|e| e.into_inner()).push((connection, line));
                let answered = writer.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n");
                if answered.is_err() {
                    return;
                }
            }
        }

        fn requests(&self) -> Vec<(usize, String)> {
            self.requests.lock().unwrap_or_else(|e| e.into_inner()).clone()
        }

        /// How many connections the collector accepted.
        fn accepted(&self) -> usize {
            self.connections.lock().unwrap_or_else(|e| e.into_inner()).len()
        }

        /// Ends the threads of the collector and joins them. Its port then refuses connections,
        /// and each connection that it accepted is closed. Returns how many connection threads
        /// it joined: none once it stopped.
        fn stop(&mut self) -> usize {
            let Some(accept) = self.accept.take() else { return 0 };
            self.stopping.store(true, Ordering::SeqCst);
            // Wakes the accept. Once the accept thread ended by itself, nothing listens, and
            // the connect fails.
            drop(std::net::TcpStream::connect(self.address));
            let _ = accept.join();
            // The accept thread registered each connection before it accepted the next one.
            let connections = {
                let mut connections = self.connections.lock().unwrap_or_else(|e| e.into_inner());
                std::mem::take(&mut *connections)
            };
            let joined = connections.len();
            // Each thread sees the stop at its next read, and closes its connection as it ends.
            for answering in connections {
                let _ = answering.join();
            }
            joined
        }
    }

    #[cfg(feature = "native")]
    impl Drop for KeepAlive {
        fn drop(&mut self) {
            self.stop();
        }
    }

    /// Three connections to `collector` that stay open and idle: one that sent nothing, one that
    /// sent part of its request headers, and one whose request was answered. The collector
    /// accepted each of them, and each of its threads waits in a read.
    #[cfg(feature = "native")]
    fn idle_connections(collector: &KeepAlive) -> Vec<std::net::TcpStream> {
        use std::io::{Read, Write};
        let connect = || std::net::TcpStream::connect(collector.address).expect("a connection");
        let silent = connect();
        let mut partial = connect();
        partial.write_all(b"GET /partial HTTP/1.1\r\nhost: collector\r\n").expect("a write");
        let mut answered = connect();
        answered.write_all(b"GET /answered HTTP/1.1\r\n\r\n").expect("a write");
        answered.set_read_timeout(Some(Duration::from_secs(5))).expect("a read timeout");
        let mut answer = Vec::new();
        while !answer.ends_with(b"\r\n\r\n") {
            let mut byte = [0; 1];
            assert_eq!(answered.read(&mut byte).expect("the answer"), 1, "the answer ended");
            answer.push(byte[0]);
        }
        assert!(answer.starts_with(b"HTTP/1.1 200"), "{}", String::from_utf8_lossy(&answer));
        wait_until("the collector did not accept the three connections", || {
            collector.accepted() == 3
        });
        vec![silent, partial, answered]
    }

    /// Fails unless nothing listens on `address`, and each of `connections` reads its end.
    #[cfg(feature = "native")]
    fn assert_closed(address: std::net::SocketAddr, connections: Vec<std::net::TcpStream>) {
        use std::io::Read;
        let connected = std::net::TcpStream::connect_timeout(&address, Duration::from_secs(1));
        assert!(connected.is_err(), "the port of the stopped collector accepts connections");
        for (i, mut connection) in connections.into_iter().enumerate() {
            connection.set_read_timeout(Some(Duration::from_secs(2))).expect("a read timeout");
            let read = connection.read(&mut [0; 1]);
            let waited = read.as_ref().is_err_and(|e| {
                matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut)
            });
            assert!(!waited && !matches!(read, Ok(1..)), "connection {i} stays open: {read:?}");
        }
    }

    /// Waits until `done` holds, for at most five seconds, and fails with `what` after that. It
    /// calls nothing of telemetry, so telemetry must get there by itself.
    fn wait_until(what: &str, done: impl Fn() -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !done() {
            assert!(std::time::Instant::now() < deadline, "{what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// A token that grants uploads, so that the records of its room leave.
    fn uploading_token() -> String {
        let mut grants = livekit_token::ObservabilityGrants::default();
        grants.write = true;
        livekit_token::AccessToken::with_api_key("key", "secret")
            .with_observability_grants(grants)
            .to_jwt()
            .expect("token")
    }

    /// Whether every thread that telemetry started ended: a keeper ends after the threads that
    /// it owns.
    fn threads_ended() -> bool {
        !EXPORTING.load(Ordering::SeqCst) && KEEPERS.load(Ordering::SeqCst) == 0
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

    /// The collector of the tests stops every thread that it started, with connections that
    /// stay open and idle, and also from its drop when a test panics. Its port then refuses
    /// connections, and each client reads the end of its connection, while the process runs on.
    #[cfg(feature = "native")]
    #[test]
    fn a_keep_alive_collector_joins_its_threads_and_closes_its_connections() {
        on_a_thread("the collector that stops", || {
            let mut collector = KeepAlive::start();
            let (address, running) = (collector.address, collector.running.clone());
            let connections = idle_connections(&collector);
            assert_eq!(running.load(Ordering::SeqCst), 4, "the accept and three connections");
            let began = std::time::Instant::now();
            assert_eq!(collector.stop(), 3, "the stop joined each connection thread");
            assert!(began.elapsed() < Duration::from_secs(2), "{:?}", began.elapsed());
            assert_eq!(running.load(Ordering::SeqCst), 0, "a thread of the collector runs");
            assert_closed(address, connections);
            assert_eq!(collector.stop(), 0, "a second stop has nothing to join");
            drop(collector);
        });

        on_a_thread("the collector of a test that panics", || {
            let mut kept = None;
            let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let collector = KeepAlive::start();
                let connections = idle_connections(&collector);
                kept = Some((collector.address, collector.running.clone(), connections));
                panic!("an assertion of the test fails");
            }));
            assert!(unwound.is_err(), "the test panicked");
            let (address, running, connections) = kept.expect("the collector started");
            assert_eq!(running.load(Ordering::SeqCst), 0, "the drop left a thread running");
            assert_closed(address, connections);
        });
    }

    /// One test, because the pipeline is one per process and the opt-out cannot be undone.
    /// The current-thread runtime runs an aborted task only when the test yields.
    #[tokio::test]
    async fn start_owns_the_pipeline_until_its_upload_task_stops() {
        http_client();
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
        // Its keeper joins the thread, with no further call.
        drop(start(TelemetryOptions::default()).expect("start after shutdown"));
        assert!(!global::is_installed(), "a dropped handle removes the pipeline");
        wait_until("the keeper joined the thread of the dropped handle", threads_ended);
        let restarted = start(TelemetryOptions::default()).expect("start after the drop");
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

        // No thread starts for the upload task, and a pipeline that another caller installs
        // meanwhile wins the slot. The start reports the occupied slot, not the missing thread,
        // and the file survives the opt-out further down.
        let (occupied, occupied_kept) = dir_with_a_file("occupied");
        let transport = NetTransport::from_registry().expect("an HTTP client");
        let (rival, rival_exporter) = Telemetry::new(Default::default(), Arc::new(transport));
        let installing = rival.clone();
        *AFTER_THE_VACANCY_CHECK.lock().expect("lock") = Some(Box::new(move || {
            assert!(global::install(installing, Vec::new()).is_none(), "the slot was vacant");
        }));
        THREADS_LEFT.set(Some(0));
        let lost = start(TelemetryOptions { storage_dir: Some(occupied.clone()) });
        assert!(already_started(lost), "the slot that another pipeline took");
        assert!(global::uninstall_if_current(&rival).is_some(), "the rival stays installed");
        drop(rival_exporter);
        // Without that rival, the start owns its directory: the opt-out further down deletes
        // the file.
        let (owned, owned_deleted) = dir_with_a_file("no-runtime");
        let failed = start(TelemetryOptions { storage_dir: Some(owned.clone()) });
        assert!(matches!(failed, Err(StartError::NoRuntime)), "{failed:?}");
        // The upload thread starts, but its keeper does not: the start joins the thread itself.
        THREADS_LEFT.set(Some(1));
        let failed = start(TelemetryOptions { storage_dir: Some(owned.clone()) });
        assert!(matches!(failed, Err(StartError::NoRuntime)), "{failed:?}");
        assert!(threads_ended(), "the start left no thread behind");
        THREADS_LEFT.set(None);
        assert!(occupied_kept.exists() && owned_deleted.exists(), "no start opened them");
        assert!(!global::is_installed() && !EXPORTING.load(Ordering::SeqCst));

        // A start that fails logs a warning, and the host logger can start telemetry from inside
        // it, on the same thread. The start lets other starts in before it logs: when no runtime
        // builds for its upload task, when no thread starts for that task, and when none starts
        // for its keeper.
        on_a_thread("a start from inside the warning of a failed start", || {
            for (no_runtime, threads) in [(true, None), (false, Some(0)), (false, Some(1))] {
                NO_RUNTIME.set(no_runtime);
                THREADS_LEFT.set(threads);
                let nested = std::rc::Rc::new(std::cell::Cell::new(None));
                on_the_next_warning({
                    let nested = nested.clone();
                    move || nested.set(Some(start(TelemetryOptions::default()).map(drop)))
                });
                let failed = start(TelemetryOptions::default());
                assert!(matches!(failed, Err(StartError::NoRuntime)), "{failed:?}");
                // Fails as well: the runtime or the thread that it needs is still missing.
                let nested = nested.take().expect("the failed start logged a warning");
                assert!(matches!(nested, Err(StartError::NoRuntime)), "{nested:?}");
                assert!(threads_ended(), "the starts left no thread behind");
            }
            NO_RUNTIME.set(false);
            THREADS_LEFT.set(None);
        });
        assert!(!global::is_installed() && !EXPORTING.load(Ordering::SeqCst));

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

        // The application looked up its region on a current-thread runtime, and then stopped
        // driving it. The native client keeps that connection open for later requests, and the
        // connection runs on that runtime. The upload goes to the same origin, and must not wait
        // for that connection: the shutdown would give up on the batch, which in-memory storage
        // then loses.
        #[cfg(feature = "native")]
        on_a_thread("an upload to the origin of a connection on a parked runtime", || {
            wait_until("the threads of the earlier pipelines did not end", threads_ended);
            let collector = KeepAlive::start();
            let parked = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("a current-thread runtime");
            parked.block_on(async {
                let client = livekit_net::http_client().expect("the native client");
                let url = format!("{}/settings/regions", collector.origin);
                let lookup = client.request(livekit_net::HttpMethod::Get, url, Vec::new(), None);
                assert_eq!(lookup.await.expect("the lookup").status, 200);
                // The application drives its runtime a little longer, and then stops.
                tokio::time::sleep(Duration::from_millis(50)).await;
            });
            std::env::set_var(livekit_telemetry::ENDPOINT_OVERRIDE_ENV, &collector.origin);
            let config = TelemetryConfig { export_timeout_ms: 1000, ..Default::default() };
            let started = start_with(TelemetryOptions::default(), config);
            std::env::remove_var(livekit_telemetry::ENDPOINT_OVERRIDE_ENV);
            let telemetry = started.expect("start");
            RoomTelemetry::new("wss://a.livekit.cloud", &uploading_token())
                .disconnected(proto::DisconnectReason::ClientInitiated);
            block_on(telemetry.shutdown());
            let requests = collector.requests();
            let connections_of = |method: &str| -> Vec<usize> {
                let sent = requests.iter().filter(|(_, request)| request.starts_with(method));
                sent.map(|(connection, _)| *connection).collect()
            };
            let (lookups, uploads) = (connections_of("GET "), connections_of("POST "));
            assert_eq!(lookups.len(), 1, "one lookup: {requests:?}");
            assert!(!uploads.is_empty(), "the collector did not receive the batch: {requests:?}");
            assert!(
                uploads.iter().all(|upload| !lookups.contains(upload)),
                "an upload used the connection of the lookup: {requests:?}"
            );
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

        // No thread starts for the wait of a shutdown. It returns at once, and the task stops
        // without its last upload, as at a drop. It logs nothing, so a host logger that blocks
        // holds neither the caller nor the retired pipeline. The keeper joins the thread of the
        // task, with no further call.
        let telemetry = start(TelemetryOptions::default()).expect("start");
        let exporter = telemetry.transport_probe.clone();
        let retired = Arc::downgrade(&telemetry.started);
        let (entered, logging) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let (done, returned) = std::sync::mpsc::channel();
        let caller = std::thread::spawn(move || {
            // The host logger blocks the next warning of this thread until the test releases it.
            on_the_next_warning(move || {
                let _ = entered.send(());
                let _ = released.recv();
            });
            THREADS_LEFT.set(Some(0));
            block_on(telemetry.shutdown());
            let _ = done.send(());
        });
        let returned = returned.recv_timeout(Duration::from_secs(5)).is_ok();
        let expired = retired.upgrade().is_none();
        let logged = logging.try_recv().is_ok();
        // The logger returns only now, also when the shutdown waits for it.
        drop(release);
        caller.join().expect("the thread that awaited the shutdown");
        assert!(returned, "the shutdown waited for the host logger");
        assert!(!logged, "the shutdown logged on the thread of its caller");
        assert!(expired, "the shutdown kept the retired pipeline");
        assert!(!global::is_installed(), "the shutdown removed the pipeline");
        wait_until("the keeper joined the thread that the shutdown stopped", threads_ended);
        assert!(exporter.upgrade().is_none(), "the thread dropped the exporter");
        let restarted = start(TelemetryOptions::default()).expect("start after the shutdown");
        bounded("the shutdown after the restart", restarted.shutdown()).await;

        // A poll of the transport blocks the upload task. Nothing stops it from outside: the
        // shutdown returns at its bound without the thread, which holds the storage until the
        // poll returns. A start fails until then. The keeper joins the thread once the poll
        // returned, with no further call.
        on_a_thread("a poll that blocks the upload task", || {
            wait_until("the threads of the earlier pipelines did not end", threads_ended);
            let (entered, uploading) = std::sync::mpsc::channel();
            let (release, released) = std::sync::mpsc::channel();
            let blocking =
                Blocking { entered: Mutex::new(entered), released: Mutex::new(released) };
            TRANSPORT.set(Some(Arc::new(blocking)));
            let config = TelemetryConfig { export_timeout_ms: 1000, ..Default::default() };
            let telemetry = start_with(TelemetryOptions::default(), config).expect("start");
            let exporter = telemetry.transport_probe.clone();
            let bound = telemetry.started.telemetry.shutdown_bound() + JOIN_GRACE;
            RoomTelemetry::new("wss://a.livekit.cloud", &uploading_token())
                .disconnected(proto::DisconnectReason::ClientInitiated);

            let began = std::time::Instant::now();
            block_on(telemetry.shutdown());
            let took = began.elapsed();
            assert!(uploading.try_recv().is_ok(), "the drain polled the transport");
            assert!(took >= JOIN_GRACE && took < bound + Duration::from_secs(2), "{took:?}");
            assert!(!global::is_installed(), "the shutdown removed the pipeline");
            assert!(EXPORTING.load(Ordering::SeqCst), "the blocked thread holds the storage");
            assert_eq!(KEEPERS.load(Ordering::SeqCst), 1, "the keeper waits for the thread");
            assert!(already_started(start(TelemetryOptions::default())));

            // Dropped as well, so that a later upload, such as the retry of this one, does not
            // block the thread again.
            release.send(()).expect("the poll waits");
            drop(release);
            wait_until("the keeper joined the thread once the poll returned", threads_ended);
            assert!(exporter.upgrade().is_none(), "the thread dropped the exporter");
            let restarted = start(TelemetryOptions::default()).expect("start once the poll ended");
            block_on(restarted.shutdown());
        });

        // The same blocked poll, and a host logger that blocks on the warning that the thread
        // did not stop in time. The shutdown still returns at its bound, while the logger
        // blocks. Once the poll returns, the thread ends and a start succeeds, also while the
        // logger blocks. Once the logger returns, every thread ends, with no further call.
        on_a_thread("a host logger that blocks on the warning of the shutdown", || {
            wait_until("the threads of the earlier pipelines did not end", threads_ended);
            let (entered, uploading) = std::sync::mpsc::channel();
            let (release_poll, poll_released) = std::sync::mpsc::channel();
            let blocking =
                Blocking { entered: Mutex::new(entered), released: Mutex::new(poll_released) };
            TRANSPORT.set(Some(Arc::new(blocking)));
            let config = TelemetryConfig { export_timeout_ms: 1000, ..Default::default() };
            let telemetry = start_with(TelemetryOptions::default(), config).expect("start");
            let bound = telemetry.started.telemetry.shutdown_bound() + JOIN_GRACE;
            RoomTelemetry::new("wss://a.livekit.cloud", &uploading_token())
                .disconnected(proto::DisconnectReason::ClientInitiated);
            let (logging, logs) = std::sync::mpsc::channel();
            let (release_logger, logger_released) = std::sync::mpsc::channel::<()>();
            on_the_next_warning_with("did not stop within", move || {
                let _ = logging.send(());
                let _ = logger_released.recv();
            });

            let (done, returned) = std::sync::mpsc::channel();
            let waiter = std::thread::spawn(move || {
                block_on(telemetry.shutdown());
                let _ = done.send(());
            });
            let returned = returned.recv_timeout(bound + Duration::from_secs(2));
            assert!(returned.is_ok(), "the shutdown waited for the host logger");
            waiter.join().expect("the thread that awaited the shutdown");
            logs.recv_timeout(Duration::from_secs(5)).expect("the warning reached the logger");
            assert!(uploading.try_recv().is_ok(), "the drain polled the transport");
            assert!(already_started(start(TelemetryOptions::default())));

            release_poll.send(()).expect("the poll waits");
            drop(release_poll);
            wait_until("the thread did not end once the poll returned", || {
                !EXPORTING.load(Ordering::SeqCst)
            });
            let restarted =
                start(TelemetryOptions::default()).expect("start while the logger blocks");
            block_on(restarted.shutdown());
            release_logger.send(()).expect("the logger waits");
            wait_until("the keeper joined the threads once the logger returned", threads_ended);
        });

        // A dropped handle stops its task without the last upload, and so does a shutdown that
        // gets no thread for its wait. An open connect holds every upload but that of a drain,
        // so a request reaches the transport only from a drain: a shutdown sends the record that
        // waits, and the other two stops do not. Their keepers join the threads by themselves.
        // A drain after those two needs an exporter in the middle of a poll, so they repeat.
        on_a_thread("the last upload of each stop", || {
            let token = uploading_token();
            let stops = [("shutdown", 1), ("drop", 25), ("shutdown without a thread", 25)];
            for stop in
                stops.into_iter().flat_map(|(stop, rounds)| std::iter::repeat_n(stop, rounds))
            {
                wait_until("the threads of the earlier pipelines did not end", threads_ended);
                let (entered, polled) = std::sync::mpsc::channel();
                let (release, released) = std::sync::mpsc::channel();
                // A poll returns at once.
                drop(release);
                let quick =
                    Blocking { entered: Mutex::new(entered), released: Mutex::new(released) };
                TRANSPORT.set(Some(Arc::new(quick)));
                let config = TelemetryConfig { export_timeout_ms: 1000, ..Default::default() };
                let telemetry = start_with(TelemetryOptions::default(), config).expect("start");
                let connecting = RoomTelemetry::new("wss://a.livekit.cloud", &token);
                let connect = connecting.connect_span();
                RoomTelemetry::new("wss://a.livekit.cloud", &token)
                    .disconnected(proto::DisconnectReason::ClientInitiated);
                match stop {
                    "shutdown" => block_on(telemetry.shutdown()),
                    "drop" => drop(telemetry),
                    _ => {
                        THREADS_LEFT.set(Some(0));
                        block_on(telemetry.shutdown());
                        THREADS_LEFT.set(None);
                    }
                }
                wait_until("the keeper joined the thread of the stopped task", threads_ended);
                assert_eq!(polled.try_recv().is_ok(), stop == "shutdown", "uploaded at {stop}");
                drop(connect);
            }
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

            // Without a thread for its purge, the opt-out of this crate reports that it did not
            // delete everything, and the next call deletes what is left.
            THREADS_LEFT.set(Some(0));
            assert!(!block_on(disable()), "no thread deleted anything");
            THREADS_LEFT.set(None);
            // The opt-out of this crate needs no runtime. It finishes the purge that the core
            // call above left, in its bound.
            assert!(tokio::runtime::Handle::try_current().is_err());
            assert!(block_on(disable()), "the purge is complete");
            assert!(!global::is_installed() && !enrolled());

            // The opted-out upload task ends by itself, with the runtime of `start` still
            // parked, so the shutdown of the handle has nothing to drain.
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while EXPORTING.load(Ordering::SeqCst) {
                assert!(std::time::Instant::now() < deadline, "the opted-out task did not stop");
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(exporter.upgrade().is_none(), "the opt-out destroyed the exporter");
            // Its keeper ends too, while the handle lives, with no call of the handle.
            wait_until("the keeper of the opted-out task ended while its handle lives", || {
                KEEPERS.load(Ordering::SeqCst) == 0
            });
            let began = std::time::Instant::now();
            block_on(telemetry.shutdown());
            assert!(began.elapsed() < JOIN_GRACE, "the shutdown found nothing to wait for");
            drop(parked);
        });
        wait_until("a thread of telemetry did not end", threads_ended);
        assert!(kept.exists(), "the opt-out left the directory of the rejected starts alone");
        assert!(raced_kept.exists(), "the opt-out left the directory of the lost slot alone");
        assert!(occupied_kept.exists(), "the opt-out left the directory of the taken slot alone");
        assert!(!owned_deleted.exists(), "the opt-out deleted the file of the failed start");
        for dir in [&unowned, &raced, &occupied, &owned] {
            let _ = std::fs::remove_dir_all(dir);
        }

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
