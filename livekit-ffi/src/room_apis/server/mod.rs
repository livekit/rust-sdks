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

pub mod async_request;
pub mod audio_plugin;
pub mod audio_source;
pub mod audio_stream;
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
impl FfiHandle for AudioFrame<'static> {}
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

    next_id: AtomicU64,
    config: Mutex<Option<FfiConfig>>,
    logger: &'static logger::FfiLogger,
    handle_dropped_txs: DashMap<FfiHandleId, Vec<oneshot::Sender<()>>>,
    /// The URL and task of each prepare request, so that [`Self::dispose`] can undo them: a
    /// prepare leaves a region refresh running that no room or handle owns.
    prepared_connections: Mutex<Vec<(String, JoinHandle<()>)>>,
    /// In-flight async requests, so every one of them is guaranteed an answer.
    /// See [`async_request`].
    async_requests: async_request::AsyncRequests,
}

impl Default for FfiServer {
    fn default() -> Self {
        let async_runtime =
            tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();

        // Dedicated single-threaded runtime for audio capture
        // This ensures audio tasks never compete with other operations
        let audio_runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("livekit-audio")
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
            config: Default::default(),
            logger,
            handle_dropped_txs: Default::default(),
            prepared_connections: Default::default(),
            async_requests: Default::default(),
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

        cb(proto::FfiEvent { message: Some(message) });
        Ok(())
    }

    pub fn next_id(&self) -> FfiHandleId {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    /// In-flight async requests. See [`async_request`].
    pub fn async_requests(&self) -> &async_request::AsyncRequests {
        &self.async_requests
    }

    /// Resolves the async_id to use for a request.
    /// Uses the client-provided ID if available, otherwise generates a new one.
    ///
    /// Prefer [`Self::begin_request`], which additionally guarantees the request is
    /// answered. This remains for the call sites not yet converted; an `async_id` obtained
    /// here is tracked by nothing, so a handler that fails to emit its callback leaves the
    /// caller blocked with no error and no diagnostic.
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
