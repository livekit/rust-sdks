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

//! The bounded event backlog between the room driver and the foreign consumer.
//!
//! The backlog is plain state in a [`kio::Shared`]. kio owns the lock and wakes a
//! pending [`NativeRoomEventCursor::next`] after each change, so this module has
//! no notification code. `kio::Queue` does not fit: it bounds only the number of
//! items, and it cannot coalesce, count bytes or release its items on a failure.

use std::{collections::VecDeque, sync::Arc, task::Poll};

use super::records::{
    DataPacketKind, FfiRoomError, FfiRoomState, NativeEventCursorOptions, NativeRoomEvent,
    NativeRoomUpdate,
};

/// Converts a condition into the answer of a kio wait predicate.
pub(super) fn ready_if(condition: bool) -> Poll<()> {
    if condition {
        Poll::Ready(())
    } else {
        Poll::Pending
    }
}

/// Identifies events where only the newest value matters.
#[derive(PartialEq)]
enum CoalesceKey {
    Room,
    Speakers,
    Quality(String),
}

impl NativeRoomEvent {
    fn coalesce_key(&self) -> Option<CoalesceKey> {
        match self {
            Self::RoomUpdated { .. } => Some(CoalesceKey::Room),
            Self::ActiveSpeakersChanged { .. } => Some(CoalesceKey::Speakers),
            Self::ConnectionQualityChanged { participant, .. } => {
                Some(CoalesceKey::Quality(participant.identity().into()))
            }
            _ => None,
        }
    }

    /// Payload bytes that count toward the byte limit.
    fn cost(&self) -> usize {
        match self {
            Self::DataReceived { packet } => packet.payload.len(),
            Self::RpcRequested { invocation } => invocation.payload_bytes(),
            Self::DtmfReceived { digit, .. } => digit.as_ref().map_or(0, String::len),
            _ => 0,
        }
    }

    fn is_lossy(&self) -> bool {
        matches!(self, Self::DataReceived { packet } if packet.kind == DataPacketKind::Lossy)
    }
}

enum End {
    /// The room ended. Items that remain are still delivered.
    Finished,
    Failed(FfiRoomError),
}

/// A bounded, ordered backlog of room events. The room driver and the cursor
/// share one in a [`kio::Shared`], and each change is one lock of that value.
pub(super) struct Backlog {
    limits: NativeEventCursorOptions,
    items: VecDeque<NativeRoomUpdate>,
    bytes: usize,
    end: Option<End>,
    dropped_lossy: u64,
}

impl Backlog {
    pub(super) fn new(limits: NativeEventCursorOptions) -> Self {
        let invalid = limits.max_items == 0 || limits.max_bytes == 0;
        let end = invalid.then(|| {
            End::Failed(FfiRoomError::InvalidState {
                reason: "event cursor limits must both be greater than zero".into(),
            })
        });
        Self { limits, items: VecDeque::new(), bytes: 0, end, dropped_lossy: 0 }
    }

    /// Adds an event. Never waits for the consumer.
    ///
    /// When the backlog is full, a lossy data packet is dropped and counted.
    /// Any other event fails the backlog with [`FfiRoomError::Overflow`],
    /// because a silent drop would corrupt the consumer's view of the room.
    pub(super) fn push(&mut self, update: NativeRoomUpdate) {
        if self.end.is_some() {
            return;
        }
        // Search only the trailing run of coalescable events, so the newer
        // value never moves across an ordered event.
        // ponytail: linear scan, bounded by max_items; index by key if it shows in a profile.
        let from_back = update.event.coalesce_key().and_then(|key| {
            self.items
                .iter()
                .rev()
                .map(|item| item.event.coalesce_key())
                .take_while(Option::is_some)
                .position(|queued| queued.as_ref() == Some(&key))
        });
        if let Some(from_back) = from_back {
            // The newer value goes to the back, not into the old position, so
            // the revisions of the backlog never go back.
            let index = self.items.len() - 1 - from_back;
            self.items.remove(index);
            self.items.push_back(update);
            return;
        }
        let cost = update.event.cost();
        let full = self.items.len() >= self.limits.max_items as usize
            || (self.bytes + cost) as u64 > self.limits.max_bytes;
        if full && update.event.is_lossy() {
            self.dropped_lossy += 1;
        } else if full {
            let error =
                FfiRoomError::Overflow { items: self.items.len() as u32, bytes: self.bytes as u64 };
            log::error!("room event cursor failed: {error}");
            self.fail(error);
        } else {
            self.bytes += cost;
            self.items.push_back(update);
        }
    }

    /// Marks the end of the room. Items that remain are still delivered.
    pub(super) fn finish(&mut self) {
        self.end.get_or_insert(End::Finished);
    }

    /// Releases the items and fails every current and later `next` call.
    /// The first end stays: a failure does not replace an earlier end.
    pub(super) fn fail(&mut self, error: FfiRoomError) {
        if self.end.is_none() {
            self.items = VecDeque::new();
            self.bytes = 0;
            self.end = Some(End::Failed(error));
        }
    }

    /// Number of events and payload bytes that wait for the consumer.
    #[cfg(test)]
    pub(super) fn retained(&self) -> (usize, usize) {
        (self.items.len(), self.bytes)
    }

    /// Returns `true` when [`take`](Self::take) has an answer.
    fn is_ready(&self) -> bool {
        !self.items.is_empty() || self.end.is_some()
    }

    /// Removes the oldest event. Call it only when [`is_ready`](Self::is_ready)
    /// holds: `None` then means that the room ended and nothing remains.
    fn take(&mut self) -> Result<Option<NativeRoomUpdate>, FfiRoomError> {
        if let Some(End::Failed(error)) = &self.end {
            return Err(error.clone());
        }
        let update = self.items.pop_front();
        if let Some(update) = &update {
            self.bytes -= update.event.cost();
        }
        Ok(update)
    }
}

/// An ordered cursor over the events of one room.
///
/// Get it from [`FfiRoom::events`](super::FfiRoom::events).
/// To release the cursor without a call to [`cancel`](Self::cancel) has the
/// same effect as the call.
#[derive(uniffi::Object)]
pub struct NativeRoomEventCursor {
    backlog: kio::Shared<Backlog>,
    start: FfiRoomState,
}

impl NativeRoomEventCursor {
    pub(super) fn new(backlog: kio::Shared<Backlog>, start: FfiRoomState) -> Arc<Self> {
        Arc::new(Self { backlog, start })
    }

    /// Returns `false` after the backlog finished or failed. Does not read.
    #[cfg(test)]
    pub(super) fn is_open(&self) -> bool {
        self.backlog.read().end.is_none()
    }
}

#[uniffi::export]
impl NativeRoomEventCursor {
    /// Returns the next event, or `None` after the last event of the room.
    ///
    /// Fails with [`FfiRoomError::Cancelled`] after a cancel, and with
    /// [`FfiRoomError::Overflow`] when the consumer was too slow. Both
    /// are final for this cursor. The room stays usable after an overflow:
    /// get a new cursor and start again from its
    /// [`start_state`](Self::start_state).
    ///
    /// Concurrent calls compete: each event goes to one of them.
    pub async fn next(&self) -> Result<Option<NativeRoomUpdate>, FfiRoomError> {
        // kio returns the lock with the answer, so no other call can take it first.
        self.backlog.wait(|backlog| ready_if(backlog.is_ready())).await.take()
    }

    /// Returns the snapshot from the moment the cursor was created.
    ///
    /// For a connected room, subsequent events follow this snapshot. A cursor
    /// created before connect starts at Idle: consume the snapshot returned by
    /// `connect` before reading events; initial entities are not replayed here.
    pub fn start_state(&self) -> FfiRoomState {
        self.start.clone()
    }

    /// Ends the cursor, releases its backlog and wakes a pending
    /// [`next`](Self::next). Safe to call more than once.
    ///
    /// With UniFFI 0.31, do not call this from a Swift `onCancel` handler.
    /// The call wakes a pending future, and that can deadlock in the handler.
    pub fn cancel(&self) {
        self.backlog.lock().fail(FfiRoomError::Cancelled);
    }

    /// Number of lossy data packets that were dropped because the backlog was full.
    pub fn dropped_lossy_packets(&self) -> u64 {
        self.backlog.read().dropped_lossy
    }
}

impl Drop for NativeRoomEventCursor {
    fn drop(&mut self) {
        self.cancel();
    }
}
