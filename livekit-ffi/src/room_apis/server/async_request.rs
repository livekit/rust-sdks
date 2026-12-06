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

//! Lifecycle tracking for async FFI requests.
//!
//! An async FFI request is a request the server answers later, out of band, by emitting a
//! callback event carrying the request's `async_id`. The caller blocks until that event
//! arrives. Nothing today guarantees it ever does: a request task can return early, panic,
//! be dropped with its queue, or await something unbounded, and in every one of those
//! cases the caller waits forever with no error and no diagnostic.
//!
//! This module makes the guarantee explicit. [`FfiServer::begin_request`] registers a
//! request and hands back a [`RequestHandle`]; exactly one callback is sent for it, either
//! because the handler completed it or because the server answered on the handler's
//! behalf. The handle is the only way to produce that callback, so "a request that is
//! never answered" stops being representable.
//!
//! Two distinct mechanisms, deliberately separate:
//!
//! - **The deadline** is a backstop against the SDK blocking longer than it should. It is
//!   *not* a latency budget: defaults are derived from the inner timeouts a request can
//!   legitimately wait on, so they are generous. Callers that want a tighter bound should
//!   set their own (see `request_timeout_ms` in the request protos).
//! - **The drop detector** is a bug detector. A handler that finishes without completing
//!   its request is always a defect, independent of timing, so it is reported immediately
//!   rather than waiting out a deadline — and it panics in debug builds.

use std::{
    fmt,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

use dashmap::DashMap;
use tokio::time::Instant;

use crate::{proto, FfiHandleId};

use super::FfiServer;

/// How long the server waits for a request before answering it on the handler's behalf.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimeoutPolicy {
    /// Fail the request if it has not completed within this long.
    After(Duration),
    /// Track the request for completion but never impose a deadline.
    ///
    /// For requests whose duration the caller controls (`perform_rpc` carries its own
    /// `response_timeout_ms`) or that are bounded by their own retry policy rather than by
    /// a single wait (`connect` retries and fails over between regions).
    Never,
    /// Do not track the request at all.
    ///
    /// Reserved for per-frame hot paths, where one registration per frame costs more than
    /// the safety is worth. `capture_audio_frame` runs at roughly 100 requests per second
    /// per source.
    Untracked,
}

/// Default deadlines.
///
/// Each is the sum of the inner waits the request can legitimately sit through, plus
/// slack. They are intentionally generous: a deadline that can fire while the SDK is still
/// working would manufacture failures on exactly the slow, lossy networks this machinery
/// exists to survive.
pub mod policy {
    use super::TimeoutPolicy;
    use std::time::Duration;

    /// An engine reconnect episode: `RECONNECT_MAX_DURATION`, which almost every request
    /// can be made to wait through because it holds the reconnect read lock.
    const RECONNECT: Duration = Duration::from_secs(60);
    /// `ICE_CONNECT_TIMEOUT`.
    const TRANSPORT_CONNECT: Duration = Duration::from_secs(15);
    /// `PUBLISH_DATA_TIMEOUT`, the data channel backpressure drain.
    const DATA_CHANNEL_DRAIN: Duration = Duration::from_secs(30);
    /// `TRACK_PUBLISH_TIMEOUT`.
    const TRACK_PUBLISH: Duration = Duration::from_secs(10);
    /// `REQUEST_TIMEOUT`, one signalling round trip.
    const SIGNAL_ROUND_TRIP: Duration = Duration::from_secs(5);
    /// Headroom so a request that is merely slow is never reported as stuck.
    const SLACK: Duration = Duration::from_secs(15);

    const fn budget(inner: Duration) -> TimeoutPolicy {
        TimeoutPolicy::After(inner.saturating_add(RECONNECT).saturating_add(SLACK))
    }

    /// `publish_data`, `publish_transcription`, `publish_sip_dtmf` and the raw data stream
    /// sends, all of which run `ensure_publisher_connected` and then wait for the drain.
    pub const PUBLISH_DATA: TimeoutPolicy =
        budget(TRANSPORT_CONNECT.saturating_add(DATA_CHANNEL_DRAIN));

    /// `publish_track`: an `AddTrack` round trip followed by negotiation.
    pub const PUBLISH_TRACK: TimeoutPolicy =
        budget(TRACK_PUBLISH.saturating_add(TRANSPORT_CONNECT));

    /// `unpublish_track`: sender removal plus the `LocalTrackUnpublished` correlation.
    pub const UNPUBLISH_TRACK: TimeoutPolicy = budget(SIGNAL_ROUND_TRIP);

    /// Requests that are one signalling round trip: metadata, name, attributes, chat.
    pub const SIGNAL_REQUEST: TimeoutPolicy = budget(SIGNAL_ROUND_TRIP);

    /// Data stream open/write/close, which sit on top of the data packet path.
    pub const DATA_STREAM: TimeoutPolicy = PUBLISH_DATA;

    /// `disconnect`, bounded by room teardown.
    pub const DISCONNECT: TimeoutPolicy = budget(TRANSPORT_CONNECT);

    /// `perform_rpc` already carries the caller's own `response_timeout_ms`.
    pub const CALLER_BOUNDED: TimeoutPolicy = TimeoutPolicy::Never;

    /// `connect`, which retries and fails over between regions on its own schedule.
    pub const CONNECT: TimeoutPolicy = TimeoutPolicy::Never;

    /// Per-frame capture. See [`TimeoutPolicy::Untracked`].
    pub const HOT_PATH: TimeoutPolicy = TimeoutPolicy::Untracked;
}

/// Builds the callback that answers a request the handler did not answer itself.
///
/// Boxed per request rather than derived from a request-type enum because the callback
/// protos have no common shape: some carry `optional string error`, some a `oneof` with a
/// typed error, some a structured `RpcError`. The closure is the only place that knows
/// which one this request needs.
type TimeoutCallback =
    Box<dyn FnOnce(FfiHandleId, UnansweredReason) -> proto::ffi_event::Message + Send + Sync>;

/// Why the server answered a request instead of its handler.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnansweredReason {
    /// The request outlived its deadline.
    TimedOut,
    /// The handler finished, or was dropped, without completing the request. Always a bug.
    Abandoned,
}

impl fmt::Display for UnansweredReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TimedOut => f.write_str("timed out"),
            Self::Abandoned => f.write_str("abandoned by its handler"),
        }
    }
}

struct Pending {
    kind: &'static str,
    /// `None` for [`TimeoutPolicy::Never`].
    deadline: Option<Instant>,
    on_unanswered: TimeoutCallback,
}

/// Registry of in-flight async requests.
#[derive(Default)]
pub struct AsyncRequests {
    pending: DashMap<FfiHandleId, Pending>,
    sweeper_started: AtomicBool,
}

/// How often the sweeper looks for expired requests. Deadlines are tens of seconds, so
/// this only bounds how late a timeout callback can be, not whether it arrives.
const SWEEP_INTERVAL: Duration = Duration::from_millis(500);

impl AsyncRequests {
    /// Removes a request, returning its entry if this caller is the one that claimed it.
    ///
    /// Completion and expiry race by construction. Whoever removes the entry owns the
    /// right to send the callback; the loser sends nothing. A second callback for one
    /// `async_id` would resolve the caller's promise twice, which is worse than the hang
    /// this machinery replaces.
    fn claim(&self, async_id: FfiHandleId) -> Option<Pending> {
        self.pending.remove(&async_id).map(|(_, pending)| pending)
    }

    fn expired(&self, now: Instant) -> Vec<FfiHandleId> {
        self.pending
            .iter()
            .filter(|entry| entry.deadline.is_some_and(|deadline| deadline <= now))
            .map(|entry| *entry.key())
            .collect()
    }

    /// Number of requests currently in flight. Test and diagnostic use.
    pub fn in_flight(&self) -> usize {
        self.pending.len()
    }
}

impl FfiServer {
    /// Starts tracking an async request and returns the handle that must answer it.
    ///
    /// `request_async_id` is the client-supplied id when there is one, matching the
    /// existing `resolve_async_id` contract. `kind` names the request in diagnostics.
    /// `on_unanswered` builds the callback sent if the handler never completes the
    /// request; it must produce the same callback variant the handler would have sent, or
    /// the client will not recognise it as the answer to this request.
    pub fn begin_request<F>(
        &'static self,
        request_async_id: Option<u64>,
        kind: &'static str,
        policy: TimeoutPolicy,
        on_unanswered: F,
    ) -> RequestHandle
    where
        F: FnOnce(FfiHandleId, UnansweredReason) -> proto::ffi_event::Message
            + Send
            + Sync
            + 'static,
    {
        let async_id = self.resolve_async_id(request_async_id);

        let deadline = match policy {
            TimeoutPolicy::After(budget) => Some(Instant::now() + budget),
            TimeoutPolicy::Never => None,
            TimeoutPolicy::Untracked => {
                return RequestHandle { server: self, async_id, kind, tracked: false }
            }
        };

        self.async_requests()
            .pending
            .insert(async_id, Pending { kind, deadline, on_unanswered: Box::new(on_unanswered) });
        self.start_sweeper();

        RequestHandle { server: self, async_id, kind, tracked: true }
    }

    /// Starts the expiry sweeper once, on first use.
    ///
    /// Lazy so a process that only ever uses untracked requests never pays for it.
    fn start_sweeper(&'static self) {
        let requests = self.async_requests();
        if requests.sweeper_started.swap(true, Ordering::AcqRel) {
            return;
        }

        self.async_runtime.spawn(async move {
            let mut ticker = tokio::time::interval(SWEEP_INTERVAL);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                let now = ticker.tick().await;
                for async_id in self.async_requests().expired(now) {
                    self.answer_unanswered(async_id, UnansweredReason::TimedOut);
                }
            }
        });
    }

    /// Sends the fallback callback for a request its handler did not answer.
    fn answer_unanswered(&'static self, async_id: FfiHandleId, reason: UnansweredReason) {
        let Some(pending) = self.async_requests().claim(async_id) else {
            // The handler completed it first; it is already answered.
            return;
        };

        log::error!(
            "ffi request {kind} (async_id={async_id}) {reason}; answering it on the \
             handler's behalf. This is a bug in the FFI server, not in the caller.",
            kind = pending.kind,
        );

        let _ = self.send_event((pending.on_unanswered)(async_id, reason));
    }
}

/// A started async request.
///
/// Holding one is an obligation: the request must be completed through it. Dropping it
/// without completing is reported as a defect and the request is answered anyway, so a
/// caller is never left waiting on a handler that gave up silently.
pub struct RequestHandle {
    server: &'static FfiServer,
    async_id: FfiHandleId,
    kind: &'static str,
    tracked: bool,
}

impl RequestHandle {
    /// The id the callback for this request must carry.
    pub fn async_id(&self) -> FfiHandleId {
        self.async_id
    }

    /// Answers the request, sending `message` to the client.
    ///
    /// Does nothing if the request was already answered by its deadline, so a handler that
    /// eventually finishes after timing out cannot emit a second callback.
    pub fn complete(self, message: proto::ffi_event::Message) {
        if self.tracked && self.server.async_requests().claim(self.async_id).is_none() {
            log::debug!(
                "ffi request {} (async_id={}) completed after it was already answered; \
                 dropping the late callback",
                self.kind,
                self.async_id,
            );
            std::mem::forget(self);
            return;
        }

        let _ = self.server.send_event(message);
        // Completed: suppress the drop check without running it.
        std::mem::forget(self);
    }
}

impl Drop for RequestHandle {
    fn drop(&mut self) {
        if !self.tracked {
            return;
        }

        // Still registered at drop means the handler ended without answering. Answer it so
        // the caller is not stranded, then report it: this is deterministic, unlike a
        // deadline, so it is a reliable signal that something is wrong.
        let was_pending = self.server.async_requests().pending.contains_key(&self.async_id);
        if !was_pending {
            return;
        }

        self.server.answer_unanswered(self.async_id, UnansweredReason::Abandoned);

        // Panicking while already unwinding aborts the process, so only assert when this
        // drop is not itself part of a panic.
        if cfg!(debug_assertions) && !std::thread::panicking() {
            panic!(
                "ffi request {} (async_id={}) was dropped without being completed",
                self.kind, self.async_id
            );
        }
    }
}

impl fmt::Debug for RequestHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RequestHandle")
            .field("kind", &self.kind)
            .field("async_id", &self.async_id)
            .field("tracked", &self.tracked)
            .finish()
    }
}

/// Shared ownership of a request, for handlers that must answer from one of several paths.
///
/// Prefer [`RequestHandle`] where the handler has a single exit: the drop detector only
/// works when ownership is unique.
pub type SharedRequestHandle = Arc<parking_lot::Mutex<Option<RequestHandle>>>;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{server::FfiConfig, FFI_SERVER};
    use std::{
        panic::{self, AssertUnwindSafe},
        sync::mpsc,
    };

    /// Routes the server's callbacks into a channel for the duration of a test.
    ///
    /// `FFI_SERVER` is process-wide and its config is global, so every test here is
    /// serialised.
    fn install_recorder() -> mpsc::Receiver<proto::ffi_event::Message> {
        let (tx, rx) = mpsc::channel();
        let tx = parking_lot::Mutex::new(tx);
        FFI_SERVER.setup(FfiConfig {
            callback_fn: Arc::new(move |event: proto::FfiEvent| {
                let _ = tx.lock().send(event.message.expect("event carries a message"));
            }),
            capture_logs: false,
            sdk: "test".to_string(),
            sdk_version: "0".to_string(),
        });
        rx
    }

    /// Any callback shape would do; this one is the simplest.
    fn callback(async_id: FfiHandleId, error: Option<String>) -> proto::ffi_event::Message {
        proto::PublishDataCallback { async_id, error }.into()
    }

    fn unanswered(async_id: FfiHandleId, reason: UnansweredReason) -> proto::ffi_event::Message {
        callback(async_id, Some(reason.to_string()))
    }

    fn expect_callback(
        rx: &mpsc::Receiver<proto::ffi_event::Message>,
    ) -> proto::PublishDataCallback {
        let message =
            rx.recv_timeout(Duration::from_secs(5)).expect("the request should have been answered");
        match message {
            proto::ffi_event::Message::PublishData(callback) => callback,
            other => panic!("unexpected callback: {other:?}"),
        }
    }

    #[serial_test::serial]
    #[test]
    fn a_completed_request_is_answered_once_and_deregistered() {
        let rx = install_recorder();
        let before = FFI_SERVER.async_requests().in_flight();

        let request = FFI_SERVER.begin_request(None, "test", TimeoutPolicy::Never, unanswered);
        let async_id = request.async_id();
        assert_eq!(FFI_SERVER.async_requests().in_flight(), before + 1);

        request.complete(callback(async_id, None));

        let answer = expect_callback(&rx);
        assert_eq!(answer.async_id, async_id);
        assert_eq!(answer.error, None);
        assert_eq!(
            FFI_SERVER.async_requests().in_flight(),
            before,
            "a completed request must not stay registered"
        );
        assert!(rx.try_recv().is_err(), "exactly one callback per request");
    }

    #[serial_test::serial]
    #[test]
    fn an_expired_request_is_answered_by_the_server() {
        let rx = install_recorder();

        let request = FFI_SERVER.begin_request(
            None,
            "test",
            TimeoutPolicy::After(Duration::from_millis(1)),
            unanswered,
        );
        let async_id = request.async_id();

        // Hold the handle so the answer can only come from the deadline, not from drop.
        let answer = expect_callback(&rx);
        assert_eq!(answer.async_id, async_id);
        assert_eq!(answer.error.as_deref(), Some("timed out"));

        // Already answered, so dropping it is not reported as abandonment.
        drop(request);
        assert!(rx.try_recv().is_err());
    }

    #[serial_test::serial]
    #[test]
    fn a_completion_losing_the_race_with_its_deadline_is_dropped() {
        let rx = install_recorder();

        let request = FFI_SERVER.begin_request(
            None,
            "test",
            TimeoutPolicy::After(Duration::from_millis(1)),
            unanswered,
        );
        let async_id = request.async_id();
        assert_eq!(expect_callback(&rx).error.as_deref(), Some("timed out"));

        // The handler finishes late. A second callback for one async_id would resolve the
        // caller's promise twice, so it must be discarded.
        request.complete(callback(async_id, None));
        assert!(rx.try_recv().is_err(), "a request must never be answered twice");
    }

    #[serial_test::serial]
    #[test]
    fn an_abandoned_request_is_answered_and_reported() {
        let rx = install_recorder();
        let before = FFI_SERVER.async_requests().in_flight();

        let previous_hook = panic::take_hook();
        panic::set_hook(Box::new(|_| {})); // the panic below is expected; keep output clean
        let outcome = panic::catch_unwind(AssertUnwindSafe(|| {
            let request = FFI_SERVER.begin_request(None, "test", TimeoutPolicy::Never, unanswered);
            let async_id = request.async_id();
            drop(request); // a handler that gives up without answering
            async_id
        }));
        panic::set_hook(previous_hook);

        // The caller is answered either way; the panic is the debug-build assertion.
        let answer = expect_callback(&rx);
        assert_eq!(answer.error.as_deref(), Some("abandoned by its handler"));
        assert_eq!(FFI_SERVER.async_requests().in_flight(), before);

        if cfg!(debug_assertions) {
            assert!(outcome.is_err(), "abandoning a request must fail loudly in debug builds");
        } else {
            assert_eq!(outcome.expect("release builds only log"), answer.async_id);
        }
    }

    #[serial_test::serial]
    #[test]
    fn an_untracked_request_is_neither_registered_nor_policed() {
        let rx = install_recorder();
        let before = FFI_SERVER.async_requests().in_flight();

        let request = FFI_SERVER.begin_request(None, "test", TimeoutPolicy::Untracked, unanswered);
        assert_eq!(
            FFI_SERVER.async_requests().in_flight(),
            before,
            "an untracked request costs no registry entry"
        );

        // Dropping it must not panic, and must not answer: nothing is watching it.
        drop(request);
        assert!(rx.try_recv().is_err());
    }

    #[serial_test::serial]
    #[test]
    fn an_untracked_request_still_sends_its_own_callback() {
        let rx = install_recorder();

        let request = FFI_SERVER.begin_request(None, "test", TimeoutPolicy::Untracked, unanswered);
        let async_id = request.async_id();
        request.complete(callback(async_id, None));

        assert_eq!(expect_callback(&rx).async_id, async_id);
    }
}
