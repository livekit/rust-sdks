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

//! A timeout map for queued FFI publishes. Removal claims the right to answer a request.
//! The server owns one sweeper on its existing runtime and joins it during disposal.
//! Cancellation stops pending publishes; it does not prove that an active send was undone.

use std::{collections::HashMap, sync::Arc, time::Duration};

use parking_lot::Mutex;
use tokio::{runtime::Handle, task::JoinHandle, time::Instant};
use tokio_util::sync::CancellationToken;

use super::FfiServer;
use crate::{proto, FfiError, FfiHandleId, FfiResult};

/// Default backstop, including queueing and reconnect waits; callers may override it.
pub(super) const PUBLISH_TIMEOUT: Duration = Duration::from_secs(120);
/// Bound completion metadata across all rooms.
const MAX_PENDING_REQUESTS: usize = 4096;
const SWEEP_INTERVAL: Duration = Duration::from_millis(500);

type Callback = Arc<dyn Fn(proto::FfiEvent) + Send + Sync>;
type FailureCallback =
    Box<dyn FnOnce(FfiHandleId, RequestFailure) -> proto::ffi_event::Message + Send>;

/// A registration identity, distinct from a possibly reused client request ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct RequestKey {
    pub async_id: FfiHandleId,
    nonce: u64,
}

/// The queue's request identity and cancellation signal; dropping it has no side effects.
#[derive(Debug)]
pub(super) struct AsyncRequest {
    pub key: RequestKey,
    pub cancellation: CancellationToken,
}

/// Why a pending request was removed without its normal result.
#[derive(Clone, Copy, Debug)]
pub(super) enum RequestFailure {
    TimedOut,
    Shutdown,
}

impl std::fmt::Display for RequestFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::TimedOut => "request timed out; delivery outcome may be unknown",
            Self::Shutdown => "FFI server closed; delivery outcome may be unknown",
        })
    }
}

/// Completion metadata; payloads remain owned by the room's existing queues and workers.
struct Pending {
    key: RequestKey,
    deadline: Instant,
    cancellation: CancellationToken,
    callback: Callback,
    on_failure: FailureCallback,
}

impl Pending {
    /// Cancels pending work and answers outside the registry lock.
    fn fail(self, reason: RequestFailure) {
        self.cancellation.cancel();
        let message = (self.on_failure)(self.key.async_id, reason);
        (self.callback)(proto::FfiEvent { message: Some(message) });
    }
}

/// Request admission and completion are serialized by this one map lock.
#[derive(Default)]
struct State {
    accepting: bool,
    pending: HashMap<FfiHandleId, Pending>,
}

/// The owned expiry task and its cooperative stop signal.
struct Sweeper {
    stop: CancellationToken,
    task: JoinHandle<()>,
}

/// Owns the request map and its single sweeper; no request has a watchdog task or Drop hook.
#[derive(Default)]
pub(super) struct AsyncRequests {
    state: Arc<Mutex<State>>,
    sweeper: Mutex<Option<Sweeper>>,
}

impl AsyncRequests {
    /// Opens admission for a new configuration and resolves requests from an older one.
    pub(super) fn open(&self) {
        let previous = {
            let mut state = self.state.lock();
            state.accepting = true;
            std::mem::take(&mut state.pending)
        };
        for pending in previous.into_values() {
            pending.fail(RequestFailure::Shutdown);
        }
    }

    /// Registers before work is queued and lazily starts the one sweeper.
    fn insert(&self, runtime: &Handle, pending: Pending) -> FfiResult<AsyncRequest> {
        // Keep start and stop ordered. The task only accesses state, never this lock.
        let mut sweeper = self.sweeper.lock();
        let mut state = self.state.lock();
        if !state.accepting {
            return Err(FfiError::NotConfigured);
        }
        if state.pending.contains_key(&pending.key.async_id) {
            return Err(FfiError::InvalidRequest("async request ID is already pending".into()));
        }
        if state.pending.len() >= MAX_PENDING_REQUESTS {
            return Err(FfiError::InvalidRequest("too many pending async requests".into()));
        }
        let request = AsyncRequest { key: pending.key, cancellation: pending.cancellation.clone() };
        state.pending.insert(pending.key.async_id, pending);
        drop(state);
        if sweeper.is_none() {
            let stop = CancellationToken::new();
            let stopped = stop.clone();
            // The task has no strong back-reference to its owner or map.
            let state = Arc::downgrade(&self.state);
            let task = runtime.spawn(async move {
                let mut ticker = tokio::time::interval(SWEEP_INTERVAL);
                ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                loop {
                    tokio::select! {
                        biased;
                        _ = stopped.cancelled() => break,
                        _ = ticker.tick() => {}
                    }
                    let Some(state) = state.upgrade() else { break };
                    let expired = {
                        let mut state = state.lock();
                        let now = Instant::now();
                        let ids: Vec<_> = state
                            .pending
                            .iter()
                            .filter(|(_, pending)| pending.deadline <= now)
                            .map(|(&id, _)| id)
                            .collect();
                        ids.into_iter()
                            .filter_map(|id| state.pending.remove(&id))
                            .collect::<Vec<_>>()
                    };
                    drop(state);
                    for pending in expired {
                        pending.fail(RequestFailure::TimedOut);
                    }
                }
            });
            *sweeper = Some(Sweeper { stop, task });
        }
        Ok(request)
    }

    /// Removes only this registration, so a late result cannot claim a reused request ID.
    fn claim(&self, key: RequestKey) -> Option<Pending> {
        let mut state = self.state.lock();
        if state.pending.get(&key.async_id).is_some_and(|pending| pending.key == key) {
            state.pending.remove(&key.async_id)
        } else {
            None
        }
    }

    /// Claims completion and invokes the saved callback after releasing the map lock.
    fn complete(&self, key: RequestKey, message: proto::ffi_event::Message) -> bool {
        let Some(pending) = self.claim(key) else { return false };
        (pending.callback)(proto::FfiEvent { message: Some(message) });
        true
    }

    /// Stops admission, joins the sweeper and fails pending requests before callbacks disappear.
    pub(super) async fn shutdown(&self) {
        let (sweeper, pending) = {
            let mut sweeper = self.sweeper.lock();
            let mut state = self.state.lock();
            state.accepting = false;
            (sweeper.take(), std::mem::take(&mut state.pending))
        };
        for pending in pending.values() {
            pending.cancellation.cancel();
        }
        if let Some(sweeper) = sweeper {
            sweeper.stop.cancel();
            let _ = sweeper.task.await;
        }
        for pending in pending.into_values() {
            pending.fail(RequestFailure::Shutdown);
        }
    }
}

impl Drop for AsyncRequests {
    fn drop(&mut self) {
        // Normal disposal joins the task. This is a fallback for partial initialization.
        if let Some(sweeper) = self.sweeper.get_mut().take() {
            sweeper.stop.cancel();
            sweeper.task.abort();
        }
        for pending in self.state.lock().pending.values() {
            pending.cancellation.cancel();
        }
    }
}

impl FfiServer {
    /// Registers a queued publish with a deadline measured from acceptance.
    pub(super) fn begin_request(
        &'static self,
        request_async_id: Option<u64>,
        timeout: Duration,
        on_failure: impl FnOnce(FfiHandleId, RequestFailure) -> proto::ffi_event::Message
            + Send
            + 'static,
    ) -> FfiResult<AsyncRequest> {
        let callback =
            self.config.lock().as_ref().ok_or(FfiError::NotConfigured)?.callback_fn.clone();
        let key =
            RequestKey { async_id: self.resolve_async_id(request_async_id), nonce: self.next_id() };
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or_else(|| FfiError::InvalidRequest("request timeout is too large".into()))?;
        self.async_requests.insert(
            self.async_runtime.handle(),
            Pending {
                key,
                deadline,
                cancellation: CancellationToken::new(),
                callback,
                on_failure: Box::new(on_failure),
            },
        )
    }

    /// Sends one result if this registration is still pending; late results are ignored.
    pub(super) fn complete_request(
        &self,
        key: RequestKey,
        message: proto::ffi_event::Message,
    ) -> bool {
        self.async_requests.complete(key, message)
    }
}

#[cfg(test)]
mod tests;
