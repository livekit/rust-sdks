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
//! ```
//! # #[tokio::main]
//! # async fn main() -> Result<(), livekit::telemetry::StartError> {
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
        Arc, Mutex,
    },
};

use livekit_telemetry::{
    global::{self, Refused},
    NetTransport, Sdk, Telemetry, TelemetryConfig, TelemetryResource,
};
use thiserror::Error;
use tokio::{
    runtime::{Handle, Runtime},
    task::JoinHandle,
};

/// What [`start`] needs from the application.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct TelemetryOptions {
    /// A directory that keeps the batches a failed upload left behind, so the next launch can
    /// send them. The pipeline owns it and deletes other files in it. Its parent must exist.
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
    /// Called outside a Tokio runtime, and no runtime could be built for the upload task.
    #[error("no runtime is available for the telemetry upload task")]
    NoRuntime,
    /// `livekit-net` has no HTTP client: build with the `native` feature, or register one.
    #[error("no HTTP client is available for telemetry uploads")]
    NoHttpClient,
}

/// Whether the upload task of a started pipeline still runs. That task owns
/// [`TelemetryOptions::storage_dir`], so no other pipeline starts until it stops.
static EXPORTING: AtomicBool = AtomicBool::new(false);

/// Clears [`EXPORTING`] when the upload task ends, also when it is aborted or its runtime
/// shuts down.
struct Exporting;

impl Drop for Exporting {
    fn drop(&mut self) {
        EXPORTING.store(false, Ordering::SeqCst);
    }
}

/// Starts telemetry for every [`Room`](crate::Room) that this process connects from now on.
///
/// Call it from any thread, where a short block is acceptable: the first call can load the
/// system root certificates, and it opens [`TelemetryOptions::storage_dir`]. Inside a Tokio
/// runtime the upload task runs on that runtime; elsewhere it runs on a thread of its own.
///
/// After [`disable`], this deletes the batches that `storage_dir` keeps from an earlier launch
/// and fails.
pub fn start(options: TelemetryOptions) -> Result<TelemetryHandle, StartError> {
    // One start at a time, so two callers cannot both find no pipeline.
    static STARTING: Mutex<()> = Mutex::new(());
    let _starting = STARTING.lock().unwrap_or_else(|e| e.into_inner());

    // Also erases what the directory kept, or retains it for the next opt-out.
    if global::refuse_configuration(options.storage_dir.as_deref()) {
        return Err(StartError::Disabled);
    }
    if EXPORTING.load(Ordering::SeqCst) || global::is_installed() {
        return Err(StartError::AlreadyStarted);
    }
    let transport = NetTransport::from_registry().ok_or(StartError::NoHttpClient)?;
    let (runtime, owned) = match Handle::try_current() {
        Ok(handle) => (handle, None),
        Err(_) => {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .thread_name("livekit-telemetry")
                .enable_all()
                .build()
                .map_err(|_| StartError::NoRuntime)?;
            (runtime.handle().clone(), Some(runtime))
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
        storage_dir: options.storage_dir,
        ..Default::default()
    };
    let (telemetry, exporter) = Telemetry::new(config, Arc::new(transport));
    // Installed before its exporter is spawned: a refused pipeline's exporter never runs, and
    // is dropped here with it.
    if let Err(refused) = global::install_if_vacant(telemetry.clone(), Vec::new()) {
        // Outside any runtime, so dropping the owned one may block.
        drop(owned);
        return Err(match refused {
            Refused::Disabled(_) => StartError::Disabled,
            Refused::Occupied(_) => StartError::AlreadyStarted,
        });
    }
    EXPORTING.store(true, Ordering::SeqCst);
    let exporting = Exporting;
    let exporter = runtime.spawn(async move {
        let _exporting = exporting;
        exporter.run().await;
    });
    Ok(TelemetryHandle { telemetry, exporter, runtime, owned })
}

/// Opts this process out of telemetry for good: it stops collecting at once, and [`start`]
/// fails from now on.
///
/// The returned future deletes what was collected and not sent yet, and resolves to `false`
/// when some of it could not be deleted. Await it or spawn it.
pub fn disable() -> impl Future<Output = bool> + Send + 'static {
    global::disable()
}

/// The running telemetry of this process, returned by [`start`].
///
/// Dropping it stops telemetry without the last upload. Call [`shutdown`](Self::shutdown) to
/// send what is pending first.
#[must_use = "dropping the handle stops telemetry"]
pub struct TelemetryHandle {
    telemetry: Telemetry,
    exporter: JoinHandle<()>,
    /// The runtime of the upload task.
    runtime: Handle,
    /// That runtime, when [`start`] built it because it was called outside one.
    owned: Option<Runtime>,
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
    /// Work already under way, such as a cache write, can still run past that. With a
    /// [`storage_dir`](TelemetryOptions::storage_dir), a batch that is still in the cache can be
    /// sent by a later launch. Returns once the upload task has stopped. The caller can await
    /// it on any executor: the wait runs on the runtime of the upload task.
    pub async fn shutdown(mut self) {
        drop(global::uninstall_if_current(&self.telemetry));
        // An opt-out already stopped the exporter, and a drain would wait for it in vain.
        if !self.exporter.is_finished() {
            let telemetry = self.telemetry.clone();
            let _ = self.runtime.spawn(async move { telemetry.shutdown().await }).await;
        }
        self.exporter.abort();
        let _ = (&mut self.exporter).await;
    }
}

impl Drop for TelemetryHandle {
    fn drop(&mut self) {
        drop(global::uninstall_if_current(&self.telemetry));
        self.exporter.abort();
        // Not dropped here: dropping a runtime blocks, which an async caller must not do.
        if let Some(runtime) = self.owned.take() {
            runtime.shutdown_background();
        }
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

    fn already_started(result: Result<TelemetryHandle, StartError>) -> bool {
        matches!(result, Err(StartError::AlreadyStarted))
    }

    /// One test, because the pipeline is one per process and the opt-out cannot be undone.
    /// The current-thread runtime runs an aborted task only when the test yields.
    #[tokio::test]
    async fn start_owns_the_pipeline_until_its_upload_task_stops() {
        assert!(!global::is_installed(), "nothing reports before start");

        let telemetry = start(TelemetryOptions::default()).expect("first start");
        assert!(global::is_installed());
        assert!(already_started(start(TelemetryOptions::default())));
        telemetry.shutdown().await;
        assert!(!global::is_installed(), "shutdown removes the pipeline");

        // A dropped handle uninstalls at once, but its upload task still owns the storage
        // until it has stopped.
        drop(start(TelemetryOptions::default()).expect("start after shutdown"));
        assert!(!global::is_installed(), "a dropped handle removes the pipeline");
        assert!(already_started(start(TelemetryOptions::default())), "the old task still runs");
        let restarted = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                tokio::task::yield_now().await;
                if let Ok(telemetry) = start(TelemetryOptions::default()) {
                    return telemetry;
                }
            }
        })
        .await
        .expect("the aborted upload task did not release the pipeline");
        restarted.shutdown().await;

        // A pipeline that another caller installed through the core is not replaced, and the
        // refused start leaves nothing behind.
        let transport = NetTransport::from_registry().expect("an HTTP client");
        let (other, other_exporter) = Telemetry::new(Default::default(), Arc::new(transport));
        assert!(global::install(other.clone(), Vec::new()).is_none());
        assert!(already_started(start(TelemetryOptions::default())));
        assert!(!EXPORTING.load(Ordering::SeqCst), "the refused start spawned no upload task");
        assert!(global::uninstall_if_current(&other).is_some(), "the other pipeline stays");
        // The opt-out below would wait for an exporter that is held but never runs.
        drop(other_exporter);

        // Outside any runtime, telemetry runs its own, and shuts down on any executor.
        std::thread::spawn(|| {
            assert!(Handle::try_current().is_err());
            let telemetry = start(TelemetryOptions::default()).expect("start on a plain thread");
            assert!(global::is_installed());
            block_on(telemetry.shutdown());
            assert!(!global::is_installed() && !EXPORTING.load(Ordering::SeqCst));
        })
        .join()
        .expect("plain thread");

        let telemetry = start(TelemetryOptions::default()).expect("start before the opt-out");
        assert!(disable().await, "nothing to delete, so the purge is complete");
        assert!(!global::is_installed());
        telemetry.shutdown().await;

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
