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
//! The warnings and errors that this crate and the signal client log during the connect of a
//! room, or in a task of the room, are reported too, with that room. The application sees the
//! same `log` records as without the feature, and the report does not depend on its logger or
//! its log level:
//!
//! - A line goes only to the project of its room. A line of a room on a self-hosted server, and
//!   a line that belongs to no room, are not reported.
//! - A line from a call that the application makes after the connect, such as `close` or
//!   `publish_track`, or from a WebRTC callback thread, runs outside the tasks of the room. It
//!   is not reported.
//! - The reported text has the tokens masked. The mask covers the text of the line only.
//! - The arguments of a line are evaluated once, also when the logger of the application skips
//!   the line. The line is formatted for telemetry only when its room reports.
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
    sync::{Arc, Mutex},
};

use livekit_telemetry::{global, NetTransport, Sdk, Telemetry, TelemetryConfig, TelemetryResource};
use thiserror::Error;
use tokio::{runtime::Handle, task::JoinHandle};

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
    /// Telemetry already runs in this process.
    #[error("telemetry is already started")]
    AlreadyStarted,
    /// [`disable`] opted this process out.
    #[error("telemetry is disabled for this process")]
    Disabled,
    /// The call was made outside a Tokio runtime, which runs the upload task.
    #[error("telemetry must start inside a Tokio runtime")]
    NoRuntime,
    /// `livekit-net` has no HTTP client: build with the `native` feature, or register one.
    #[error("no HTTP client is available for telemetry uploads")]
    NoHttpClient,
}

/// Starts telemetry for every [`Room`](crate::Room) that this process connects from now on.
///
/// Call it inside a Tokio runtime, where a short block is acceptable: the first call can load the
/// system root certificates, and it opens [`TelemetryOptions::storage_dir`].
pub fn start(options: TelemetryOptions) -> Result<TelemetryHandle, StartError> {
    // One start at a time, so two callers cannot both find no pipeline.
    static STARTING: Mutex<()> = Mutex::new(());
    let _starting = STARTING.lock().unwrap_or_else(|e| e.into_inner());

    if global::is_disabled() {
        return Err(StartError::Disabled);
    }
    if global::scope().is_some() {
        return Err(StartError::AlreadyStarted);
    }
    let runtime = Handle::try_current().map_err(|_| StartError::NoRuntime)?;
    let transport = NetTransport::from_registry().ok_or(StartError::NoHttpClient)?;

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
    let exporter = runtime.spawn(exporter.run());
    // Nothing was installed, so the only pipeline that can come back is this one, refused
    // because an opt-out landed since the check above. Its exporter stops by itself.
    if global::install(telemetry.clone(), Vec::new()).is_some() {
        return Err(StartError::Disabled);
    }
    Ok(TelemetryHandle { telemetry, exporter })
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
}

impl std::fmt::Debug for TelemetryHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TelemetryHandle").finish_non_exhaustive()
    }
}

impl TelemetryHandle {
    /// Uploads what is pending, then stops telemetry and its upload task.
    ///
    /// Waits for the upload for about 10 seconds at most. With a
    /// [`storage_dir`](TelemetryOptions::storage_dir), the next launch sends what is left.
    pub async fn shutdown(mut self) {
        drop(global::uninstall_if_current(&self.telemetry));
        // An opt-out already stopped the exporter, and a drain would wait for it in vain.
        if !self.exporter.is_finished() {
            self.telemetry.shutdown().await;
        }
        self.exporter.abort();
        let _ = (&mut self.exporter).await;
    }
}

impl Drop for TelemetryHandle {
    fn drop(&mut self) {
        drop(global::uninstall_if_current(&self.telemetry));
        self.exporter.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One test, because the pipeline is one per process.
    #[tokio::test]
    async fn start_runs_once_until_shutdown_and_never_after_an_opt_out() {
        assert!(global::scope().is_none(), "nothing reports before start");

        let telemetry = start(TelemetryOptions::default()).expect("first start");
        assert!(global::scope().is_some());
        assert!(matches!(start(TelemetryOptions::default()), Err(StartError::AlreadyStarted)));

        telemetry.shutdown().await;
        assert!(global::scope().is_none(), "shutdown removes the pipeline");

        let dropped = start(TelemetryOptions::default()).expect("start after shutdown");
        drop(dropped);
        assert!(global::scope().is_none(), "a dropped handle removes the pipeline");

        let telemetry = start(TelemetryOptions::default()).expect("start after drop");
        assert!(disable().await, "nothing to delete, so the purge is complete");
        assert!(global::scope().is_none());
        telemetry.shutdown().await;
        assert!(matches!(start(TelemetryOptions::default()), Err(StartError::Disabled)));
    }
}
