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

//! How long the client's callback takes, by what is being delivered.
//!
//! [`FfiServer::send_event`] calls the callback inline, so its duration is time a runtime
//! worker spends blocked rather than running the room. When that time grows, publishing
//! and signalling slow down with it and nothing in the SDK says so.
//!
//! These counters are read through [`crate::cabi::livekit_ffi_runtime_stats`], not
//! reported through the forwarded logger: a log record is itself delivered by the callback
//! being measured, so it is delayed by exactly the problem it would be describing.
//!
//! [`FfiServer::send_event`]: crate::server::FfiServer::send_event

use std::sync::atomic::{AtomicU64, Ordering};

use crate::proto;

/// What a callback was delivering. Coarse on purpose: the useful distinction is between
/// the media frames that arrive constantly, the control events a room's progress waits on,
/// and the forwarded logs, rather than between individual message types.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum EventKind {
    /// Audio and video frames.
    Media,
    /// Forwarded log batches.
    Logs,
    /// Everything else: room events, and the callbacks a request completes with.
    Control,
}

impl EventKind {
    pub const ALL: [EventKind; 3] = [EventKind::Media, EventKind::Logs, EventKind::Control];

    pub fn of(message: &proto::ffi_event::Message) -> Self {
        use proto::ffi_event::Message;
        match message {
            Message::AudioStreamEvent(_) | Message::VideoStreamEvent(_) => EventKind::Media,
            Message::Logs(_) => EventKind::Logs,
            _ => EventKind::Control,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            EventKind::Media => "media",
            EventKind::Logs => "logs",
            EventKind::Control => "control",
        }
    }
}

#[derive(Default)]
struct Counters {
    calls: AtomicU64,
    total_us: AtomicU64,
    max_us: AtomicU64,
}

static COUNTERS: [Counters; 3] = [Counters::NEW, Counters::NEW, Counters::NEW];
/// Callbacks entered but not yet returned. Equals the number of runtime workers blocked
/// inside the client right now.
static IN_FLIGHT: AtomicU64 = AtomicU64::new(0);

impl Counters {
    #[allow(clippy::declare_interior_mutable_const)]
    const NEW: Self =
        Self { calls: AtomicU64::new(0), total_us: AtomicU64::new(0), max_us: AtomicU64::new(0) };
}

/// Measures one callback, counting it as in flight until dropped.
pub struct InFlight {
    kind: EventKind,
    started: std::time::Instant,
}

impl InFlight {
    pub fn enter(kind: EventKind) -> Self {
        IN_FLIGHT.fetch_add(1, Ordering::Relaxed);
        Self { kind, started: std::time::Instant::now() }
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        // Recorded on drop so a callback that unwinds is still counted; leaving it in
        // flight forever would make the gauge say every worker is stuck.
        let us = self.started.elapsed().as_micros().min(u64::MAX as u128) as u64;
        let counters = &COUNTERS[self.kind as usize];
        counters.calls.fetch_add(1, Ordering::Relaxed);
        counters.total_us.fetch_add(us, Ordering::Relaxed);
        counters.max_us.fetch_max(us, Ordering::Relaxed);
        IN_FLIGHT.fetch_sub(1, Ordering::Relaxed);
    }
}

/// What one kind of event has cost so far.
pub struct KindStats {
    pub kind: EventKind,
    pub calls: u64,
    pub total_us: u64,
    pub max_us: u64,
}

/// A snapshot of every counter.
pub struct Snapshot {
    pub kinds: [KindStats; 3],
    pub in_flight: u64,
}

pub fn snapshot() -> Snapshot {
    let of = |kind: EventKind| {
        let counters = &COUNTERS[kind as usize];
        KindStats {
            kind,
            calls: counters.calls.load(Ordering::Relaxed),
            total_us: counters.total_us.load(Ordering::Relaxed),
            max_us: counters.max_us.load(Ordering::Relaxed),
        }
    };
    Snapshot { kinds: EventKind::ALL.map(of), in_flight: IN_FLIGHT.load(Ordering::Relaxed) }
}
