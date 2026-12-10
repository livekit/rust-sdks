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
//! pending [`NativeRoomEventCursor::next`] after each change. `kio::Queue` does not
//! fit: it bounds only the number of items, and it cannot coalesce, count bytes or
//! release its items on a failure.

use std::{collections::VecDeque, sync::Arc};

use super::ready_if;
use super::records::{
    DataPacketKind, FfiRoomError, FfiRoomState, NativeEventCursorOptions, NativeRoomEvent,
    NativeRoomUpdate,
};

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

pub(super) enum End {
    /// The room ended. Items that remain are still delivered.
    Finished,
    Failed(FfiRoomError),
}

/// Retained events and their bounds, accounting and terminal policy under one kio lock.
pub(super) struct Backlog {
    limits: NativeEventCursorOptions,
    items: VecDeque<NativeRoomUpdate>,
    bytes: usize,
    end: Option<End>,
    dropped_lossy: u64,
}

impl Backlog {
    /// Creates an empty backlog, failed immediately when either bound is zero.
    pub(super) fn new(limits: NativeEventCursorOptions) -> Self {
        let mut backlog =
            Self { limits, items: VecDeque::new(), bytes: 0, end: None, dropped_lossy: 0 };
        if limits.max_items == 0 || limits.max_bytes == 0 {
            backlog.end(End::Failed(FfiRoomError::InvalidState {
                reason: "event cursor limits must both be greater than zero".into(),
            }));
        }
        backlog
    }

    /// Adds an event. Never waits for the consumer.
    ///
    /// When the backlog is full, a lossy data packet is dropped and counted.
    /// Any other event fails the queue with
    /// [`FfiRoomError::Overflow`], because a silent drop would corrupt
    /// the consumer's view of the room.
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
            return;
        }
        if full {
            let error =
                FfiRoomError::Overflow { items: self.items.len() as u32, bytes: self.bytes as u64 };
            log::error!("room event cursor failed: {error}");
            self.end(End::Failed(error));
        } else {
            self.bytes += cost;
            self.items.push_back(update);
        }
    }

    /// Records the first terminal outcome; failure clears retained events and bytes.
    pub(super) fn end(&mut self, end: End) {
        if self.end.is_some() {
            return;
        }
        if matches!(end, End::Failed(_)) {
            self.items = VecDeque::new();
            self.bytes = 0;
        }
        self.end = Some(end);
    }

    /// Number of events and payload bytes that wait for the consumer.
    #[cfg(test)]
    pub(super) fn retained(&self) -> (usize, usize) {
        (self.items.len(), self.bytes)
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
        // kio checks and registers against the same version, then returns the
        // lock for an atomic dequeue. No guard survives this call or an await.
        let mut backlog = self
            .backlog
            .wait(|backlog| ready_if(backlog.end.is_some() || !backlog.items.is_empty()))
            .await;
        if let Some(End::Failed(error)) = &backlog.end {
            return Err(error.clone());
        }
        let update = backlog.items.pop_front();
        if let Some(update) = &update {
            backlog.bytes -= update.event.cost();
        }
        Ok(update)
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
        self.backlog.lock().end(End::Failed(FfiRoomError::Cancelled));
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

#[cfg(test)]
mod tests {
    use super::super::{FfiRoom, NativeDataPacket};
    use super::*;

    #[test]
    fn terminal_backlog_accounting_and_lossy_item_limit() {
        for finish in [true, false] {
            let queue = kio::Shared::new(Backlog::new(NativeEventCursorOptions {
                max_items: 1,
                max_bytes: 8,
            }));
            let cursor = NativeRoomEventCursor::new(queue.clone(), FfiRoom::new().state());
            for revision in 0..2 {
                queue.lock().push(NativeRoomUpdate {
                    revision,
                    event: NativeRoomEvent::DataReceived {
                        packet: NativeDataPacket {
                            payload: vec![0; 1],
                            topic: None,
                            kind: DataPacketKind::Lossy,
                            participant: None,
                        },
                    },
                });
            }
            // Full by items, not bytes; the second packet is dropped and counted.
            assert_eq!(cursor.dropped_lossy_packets(), 1);
            if finish {
                queue.lock().end(End::Finished);
            }
            drop(cursor);
            let backlog = queue.read();
            // First terminal wins: finish retains, cursor drop clears a live backlog.
            assert_eq!(backlog.items.len(), usize::from(finish));
            assert_eq!(backlog.bytes, usize::from(finish));
            assert_eq!(backlog.dropped_lossy, 1);
            assert!(matches!(
                (&backlog.end, finish),
                (Some(End::Finished), true) | (Some(End::Failed(FfiRoomError::Cancelled)), false)
            ));
        }
    }
}
