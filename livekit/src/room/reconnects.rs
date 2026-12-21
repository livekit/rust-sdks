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

//! Which reconnect of a room is the current one.
//!
//! The room finishes a full reconnect only once it republished its tracks, after the engine
//! released its reconnect lock. A newer reconnect can begin before that republish ends. The
//! older one must then neither report the room connected while the newer one runs, nor end
//! the span of the newer one. `EngineEvent` carries no identity, so the room numbers the
//! reconnects itself, in the order in which it handles their events.

use parking_lot::Mutex;

use super::telemetry::OpSpan;

/// The reconnects of one room, in the order in which they began.
#[derive(Default)]
pub(super) struct Reconnects(Mutex<State>);

#[derive(Default)]
struct State {
    /// The number of the current reconnect: each `Resuming` and each `Restarting` begins a newer
    /// one, as does the disconnect, which no reconnect outlives.
    current: u64,
    /// The span of the current reconnect from the moment the engine recovered until the room
    /// reports itself connected again.
    recovering: OpSpan,
    /// The room disconnected: no reconnect begins or finishes from now on.
    disconnected: bool,
}

impl Reconnects {
    /// A reconnect begins. `report` runs under the lock, so that a reconnect that finishes
    /// meanwhile sees either the old number or the new state. Returns the span of an older
    /// reconnect that the room did not finish, which then ends `cancelled` outside the lock.
    pub fn begin(&self, report: impl FnOnce()) -> OpSpan {
        let mut state = self.0.lock();
        state.current += 1;
        report();
        std::mem::take(&mut state.recovering)
    }

    /// The engine recovered from the current reconnect with `span`. Returns the number that the
    /// room finishes it with, and a span to end `cancelled` outside the lock: `span` itself once
    /// the room disconnected, otherwise none.
    pub fn recovered(&self, span: OpSpan) -> (u64, OpSpan) {
        let mut state = self.0.lock();
        if state.disconnected {
            return (state.current, span);
        }
        (state.current, std::mem::replace(&mut state.recovering, span))
    }

    /// The room finished recovering from reconnect `number`. `report` runs under the lock, only
    /// while that reconnect is still the current one, and says whether the room reported itself
    /// connected. Returns its span in that case, to end `ok` outside the lock.
    pub fn finish(&self, number: u64, report: impl FnOnce() -> bool) -> Option<OpSpan> {
        let mut state = self.0.lock();
        if state.current != number || !report() {
            return None;
        }
        Some(std::mem::take(&mut state.recovering))
    }

    /// The room disconnects. `report` runs under the lock, as for [`begin`](Self::begin) and
    /// [`finish`](Self::finish), so that a reconnect reports either all of its change before the
    /// disconnect or nothing. It says whether the room reported itself disconnected. In that
    /// case, returns the span of a reconnect that the room did not finish, to end `cancelled`
    /// outside the lock.
    pub fn disconnected(&self, report: impl FnOnce() -> bool) -> Option<OpSpan> {
        let mut state = self.0.lock();
        if !report() {
            return None;
        }
        state.current += 1;
        state.disconnected = true;
        Some(std::mem::take(&mut state.recovering))
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::mpsc, time::Duration};
    #[cfg(feature = "telemetry")]
    use {
        livekit_telemetry::{self as lkt, SpanOutcome},
        std::sync::Arc,
    };

    use parking_lot::Mutex;

    use super::Reconnects;
    use crate::{room::telemetry::OpSpan, ConnectionState};

    /// The room as these tests see it: its state, and the events that it reported.
    #[derive(Default)]
    struct Room {
        reconnects: Reconnects,
        state: Mutex<Option<ConnectionState>>,
        reported: Mutex<Vec<&'static str>>,
        /// Runs between the state change of a recovery and its event.
        between: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    }

    impl Room {
        /// As `update_connection_state`: whether the state changed. A disconnected room stays so.
        fn update(&self, state: ConnectionState) -> bool {
            let mut current = self.state.lock();
            if *current == Some(state) || *current == Some(ConnectionState::Disconnected) {
                return false;
            }
            *current = Some(state);
            true
        }

        /// As `handle_resuming` and `handle_restarting`.
        fn reconnecting(&self) {
            let superseded = self.reconnects.begin(|| {
                if self.update(ConnectionState::Reconnecting) {
                    self.reported.lock().push("reconnecting");
                }
            });
            drop(superseded);
        }

        /// As `handle_resumed` and `handle_restarted`: the room takes the span that the engine
        /// handed over before it sent the event.
        fn recovered(&self, span: OpSpan) -> u64 {
            let (number, cancelled) = self.reconnects.recovered(span);
            drop(cancelled);
            number
        }

        /// As the end of `handle_resumed`, and of the republish of `handle_restarted`.
        fn finish(&self, number: u64) {
            let finished = self.reconnects.finish(number, || {
                let connected = self.update(ConnectionState::Connected);
                if connected {
                    let between = self.between.lock().take();
                    if let Some(between) = between {
                        between();
                    }
                    self.reported.lock().push("reconnected");
                }
                connected
            });
            if let Some(span) = finished {
                span.ok();
            }
        }

        /// As `handle_disconnected`.
        fn disconnect(&self) {
            let cut_short = self.reconnects.disconnected(|| {
                let disconnected = self.update(ConnectionState::Disconnected);
                if disconnected {
                    self.reported.lock().push("disconnected");
                }
                disconnected
            });
            drop(cut_short);
        }

        fn state(&self) -> Option<ConnectionState> {
            *self.state.lock()
        }

        fn reported(&self) -> Vec<&'static str> {
            self.reported.lock().clone()
        }
    }

    fn connected() -> Room {
        let room = Room::default();
        assert!(room.update(ConnectionState::Connected));
        room
    }

    #[cfg(feature = "telemetry")]
    fn reconnect() -> (OpSpan, Arc<lkt::Span>) {
        OpSpan::detached(lkt::SpanName::Reconnect { reason: lkt::ReconnectReason::Debug })
    }

    /// Full reconnect A recovers, and its republish waits. Quick reconnect B begins and ends
    /// meanwhile, then the republish of A ends. B reports the room connected, and A, which
    /// the room never finished, ends `cancelled`. The late end of A changes nothing.
    #[test]
    #[cfg(feature = "telemetry")]
    fn a_reconnect_that_begins_during_a_republish_supersedes_it() {
        let room = connected();
        let (a, a_span) = reconnect();
        room.reconnecting();
        let a_number = room.recovered(a);
        assert_eq!(room.state(), Some(ConnectionState::Reconnecting), "A republishes");

        let (b, b_span) = reconnect();
        room.reconnecting();
        assert_eq!(a_span.outcome(), Some(SpanOutcome::Cancelled), "B superseded A");
        let b_number = room.recovered(b);
        room.finish(b_number);
        assert_eq!(b_span.outcome(), Some(SpanOutcome::Ok));
        assert_eq!(room.state(), Some(ConnectionState::Connected));

        room.finish(a_number);
        assert_eq!(room.reported(), ["reconnecting", "reconnected"], "one recovery, by B");
        assert_eq!(a_span.outcome(), Some(SpanOutcome::Cancelled), "A stays cancelled");
        assert_eq!(room.state(), Some(ConnectionState::Connected));
    }

    /// Full reconnect A recovers and its republish waits. Full reconnect B recovers too, and
    /// its republish waits. The republish of A ends first: the room stays reconnecting, and the
    /// span of B stays open, until the republish of B ends.
    #[test]
    #[cfg(feature = "telemetry")]
    fn a_stale_republish_neither_reports_the_room_connected_nor_ends_the_newer_span() {
        let room = connected();
        let (a, a_span) = reconnect();
        room.reconnecting();
        let a_number = room.recovered(a);
        let (b, b_span) = reconnect();
        room.reconnecting();
        let b_number = room.recovered(b);

        room.finish(a_number);
        assert_eq!(room.state(), Some(ConnectionState::Reconnecting), "B still republishes");
        assert_eq!(b_span.outcome(), None, "A did not end B");
        assert_eq!(room.reported(), ["reconnecting"]);

        room.finish(b_number);
        assert_eq!(room.state(), Some(ConnectionState::Connected));
        assert_eq!(room.reported(), ["reconnecting", "reconnected"]);
        assert_eq!(b_span.outcome(), Some(SpanOutcome::Ok));
        assert_eq!(a_span.outcome(), Some(SpanOutcome::Cancelled));
    }

    /// The room disconnects while the republish of A waits: A ends `cancelled` before the room
    /// reports the disconnect, and the end of its republish changes nothing.
    #[test]
    #[cfg(feature = "telemetry")]
    fn a_disconnect_during_a_republish_cancels_it() {
        let room = connected();
        let (a, a_span) = reconnect();
        room.reconnecting();
        let a_number = room.recovered(a);
        room.disconnect();
        assert_eq!(a_span.outcome(), Some(SpanOutcome::Cancelled));
        room.finish(a_number);
        assert_eq!(room.state(), Some(ConnectionState::Disconnected));
        assert_eq!(room.reported(), ["reconnecting", "disconnected"]);
    }

    /// The room disconnects before it handles the recovery of A: the span that the engine
    /// handed over ends `cancelled` at once, and A changes nothing.
    #[test]
    #[cfg(feature = "telemetry")]
    fn a_recovery_after_the_disconnect_ends_cancelled_at_once() {
        let room = connected();
        room.reconnecting();
        room.disconnect();
        let (a, a_span) = reconnect();
        let a_number = room.recovered(a);
        assert_eq!(a_span.outcome(), Some(SpanOutcome::Cancelled));
        room.finish(a_number);
        assert_eq!(room.state(), Some(ConnectionState::Disconnected));
        assert_eq!(room.reported(), ["reconnecting", "disconnected"]);
    }

    /// One reconnect that escalates from a resume to a full reconnect begins twice, and still
    /// finishes as the current one.
    #[test]
    #[cfg(feature = "telemetry")]
    fn an_escalated_reconnect_finishes_as_the_current_one() {
        let room = connected();
        let (a, a_span) = reconnect();
        room.reconnecting();
        room.reconnecting();
        let a_number = room.recovered(a);
        room.finish(a_number);
        assert_eq!(a_span.outcome(), Some(SpanOutcome::Ok));
        assert_eq!(room.reported(), ["reconnecting", "reconnected"]);
    }

    /// A reconnect reports the room connected, and a disconnect comes before it reports
    /// `Reconnected`. The disconnect waits for the lock, so the room reports `Reconnected`
    /// first, and never after `Disconnected`.
    #[test]
    fn a_disconnect_waits_until_a_recovery_reported_itself() {
        let room = std::sync::Arc::new(connected());
        room.reconnecting();
        let number = room.recovered(OpSpan::default());
        let (paused, pausing) = mpsc::channel();
        let (release, released) = mpsc::channel::<()>();
        *room.between.lock() = Some(Box::new(move || {
            let _ = paused.send(());
            let _ = released.recv();
        }));
        let recovering = std::thread::spawn({
            let room = room.clone();
            move || room.finish(number)
        });
        pausing.recv().expect("the recovery changed the state");
        assert_eq!(room.state(), Some(ConnectionState::Connected));

        let (reported, disconnect_returned) = mpsc::channel();
        let disconnecting = std::thread::spawn({
            let room = room.clone();
            move || {
                room.disconnect();
                let _ = reported.send(());
            }
        });
        let waited = disconnect_returned.recv_timeout(Duration::from_millis(300));
        assert!(waited.is_err(), "the disconnect reported while the recovery reported");
        release.send(()).expect("the recovery waits");
        recovering.join().expect("the recovery");
        disconnecting.join().expect("the disconnect");
        assert_eq!(room.reported(), ["reconnecting", "reconnected", "disconnected"]);
        assert_eq!(room.state(), Some(ConnectionState::Disconnected));
    }
}
