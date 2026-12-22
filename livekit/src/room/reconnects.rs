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
//!
//! The end of a span reaches the host logger, so no span ends under the lock. The room holds
//! back its events instead, and a span that ends before them still ends before an observer sees
//! them. No event goes out under the lock either: a send can wake a task of the application at
//! once, on the same thread, and that task can use the room. The room pauses its events before
//! it takes the lock, and they go out, in order, once it released it.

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
    /// while that reconnect is still the current one, and returns something only once the room
    /// reported itself connected. Returns that with the span, to end `ok` outside the lock.
    pub fn finish<R>(
        &self,
        number: u64,
        report: impl FnOnce() -> Option<R>,
    ) -> Option<(OpSpan, R)> {
        let mut state = self.0.lock();
        if state.current != number {
            return None;
        }
        let reported = report()?;
        Some((std::mem::take(&mut state.recovering), reported))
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
    #[cfg(feature = "telemetry")]
    use livekit_telemetry::{self as lkt, SpanOutcome};
    use std::{
        sync::{mpsc, Arc},
        time::Duration,
    };

    use parking_lot::Mutex;
    use tokio::sync::mpsc::UnboundedReceiver;

    use super::Reconnects;
    use crate::{room::telemetry::OpSpan, utils::observer::Dispatcher, ConnectionState};

    /// A test hook of the room.
    type Hook = Mutex<Option<Box<dyn FnOnce() + Send>>>;

    /// The room as these tests see it: its state, and the events that an observer received.
    struct Room {
        reconnects: Reconnects,
        state: Mutex<Option<ConnectionState>>,
        events: Dispatcher<&'static str>,
        observer: Mutex<UnboundedReceiver<&'static str>>,
        received: Mutex<Vec<&'static str>>,
        /// Runs under the lock, between the state change of a recovery and its event.
        between: Hook,
        /// Runs with no lock held, once a recovery ended its span, before its event goes out.
        span_ended: Hook,
    }

    impl Room {
        fn new() -> Self {
            let events = Dispatcher::default();
            Self {
                reconnects: Reconnects::default(),
                state: Mutex::default(),
                observer: Mutex::new(events.register()),
                events,
                received: Mutex::default(),
                between: Mutex::default(),
                span_ended: Mutex::default(),
            }
        }

        /// Runs `hook` once, if set.
        fn run(hook: &Hook) {
            let hook = hook.lock().take();
            if let Some(hook) = hook {
                hook();
            }
        }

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
            let paused = self.events.pause();
            let superseded = self.reconnects.begin(|| {
                if self.update(ConnectionState::Reconnecting) {
                    self.events.dispatch(&"reconnecting");
                }
            });
            drop(superseded);
            drop(paused);
        }

        /// As `handle_resumed` and `handle_restarted`: the room takes the span that the engine
        /// handed over before it sent the event.
        fn recovered(&self, span: OpSpan) -> u64 {
            let (number, cancelled) = self.reconnects.recovered(span);
            drop(cancelled);
            number
        }

        /// As `finish_reconnect`, at the end of `handle_resumed` and of the republish of
        /// `handle_restarted`.
        fn finish(&self, number: u64) {
            let paused = self.events.pause();
            let finished = self.reconnects.finish(number, || {
                if !self.update(ConnectionState::Connected) {
                    return None;
                }
                Self::run(&self.between);
                self.events.dispatch(&"reconnected");
                Some(())
            });
            if let Some((span, ())) = finished {
                span.ok();
                Self::run(&self.span_ended);
            }
            drop(paused);
        }

        /// As `handle_disconnected`.
        fn disconnect(&self) {
            let paused = self.events.pause();
            let cut_short = self.reconnects.disconnected(|| {
                let disconnected = self.update(ConnectionState::Disconnected);
                if disconnected {
                    self.events.dispatch(&"disconnected");
                }
                disconnected
            });
            drop(cut_short);
            drop(paused);
        }

        fn state(&self) -> Option<ConnectionState> {
            *self.state.lock()
        }

        /// What an observer received so far.
        fn reported(&self) -> Vec<&'static str> {
            let mut received = self.received.lock();
            let mut observer = self.observer.lock();
            received.extend(std::iter::from_fn(|| observer.try_recv().ok()));
            received.clone()
        }
    }

    fn connected() -> Room {
        let room = Room::new();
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
        let room = Arc::new(connected());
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

    /// A recovery ends its span with no lock held, since that end reaches the host logger. A
    /// disconnect that comes meanwhile, for example from that logger, does not wait for the
    /// recovery. The room still reports it after `Reconnected`, which goes out only once the
    /// span ended.
    #[test]
    fn a_disconnect_while_a_recovery_ends_its_span_reports_after_it() {
        let room = Arc::new(connected());
        room.reconnecting();
        #[cfg(feature = "telemetry")]
        let (span, ended) = reconnect();
        #[cfg(not(feature = "telemetry"))]
        let span = OpSpan::default();
        let number = room.recovered(span);
        let during = room.clone();
        *room.span_ended.lock() = Some(Box::new(move || {
            #[cfg(feature = "telemetry")]
            assert_eq!(ended.outcome(), Some(SpanOutcome::Ok), "the span ended first");
            let (returned, returns) = mpsc::channel();
            let disconnecting = {
                let room = during.clone();
                std::thread::spawn(move || {
                    room.disconnect();
                    let _ = returned.send(());
                })
            };
            let waited = returns.recv_timeout(Duration::from_secs(5));
            assert!(waited.is_ok(), "the disconnect waited for the recovery");
            disconnecting.join().expect("the disconnect");
            assert_eq!(during.state(), Some(ConnectionState::Disconnected));
            assert_eq!(during.reported(), ["reconnecting"], "nothing of the recovery went out yet");
        }));
        room.finish(number);
        assert_eq!(room.reported(), ["reconnecting", "reconnected", "disconnected"]);
    }

    /// A task that runs at once when an event wakes it, on the thread that sends the event, as
    /// some executors poll a task.
    struct Reacting(Hook);

    impl std::task::Wake for Reacting {
        fn wake(self: Arc<Self>) {
            self.wake_by_ref();
        }

        fn wake_by_ref(self: &Arc<Self>) {
            Room::run(&self.0);
        }
    }

    /// Runs `work` on a thread of its own, and fails once it takes longer than five seconds.
    fn bounded(what: &str, work: impl FnOnce() + Send + 'static) {
        let (done, returned) = mpsc::channel();
        let thread = std::thread::spawn(move || {
            work();
            let _ = done.send(());
        });
        // A thread that panicked drops its sender, and the join below reports the panic.
        if let Err(mpsc::RecvTimeoutError::Timeout) = returned.recv_timeout(Duration::from_secs(5))
        {
            panic!("{what} did not return within five seconds");
        }
        thread.join().expect(what);
    }

    impl Room {
        /// Has `then` run with the room once the next event that the observer gets wakes it.
        /// Weakly: the room holds the task, through the receiver that it waits on, until it wakes.
        fn on_the_next_event(self: &Arc<Self>, then: impl FnOnce(&Room) + Send + 'static) {
            let room = Arc::downgrade(self);
            let then: Box<dyn FnOnce() + Send> =
                Box::new(move || then(&room.upgrade().expect("the room")));
            let task = Arc::new(Reacting(Mutex::new(Some(then))));
            let waker = std::task::Waker::from(task);
            let mut context = std::task::Context::from_waker(&waker);
            assert!(self.observer.lock().poll_recv(&mut context).is_pending(), "nothing waits");
        }
    }

    /// An event can wake a task that changes the room right away, on the thread that sends it:
    /// the room sends no event under the lock of the reconnects, nor under that of its events.
    /// What the task reports goes out after the event that woke it.
    #[test]
    fn a_task_that_an_event_wakes_can_change_the_room_at_once() {
        // `Reconnecting` goes out from `begin`, and the task disconnects the room.
        let room = Arc::new(connected());
        room.on_the_next_event(|room| room.disconnect());
        bounded("the reconnect that wakes the task", {
            let room = room.clone();
            move || room.reconnecting()
        });
        assert_eq!(room.reported(), ["reconnecting", "disconnected"]);
        assert_eq!(room.state(), Some(ConnectionState::Disconnected));

        // `Reconnected` goes out once the pause of `finish` ends, and the task begins the next
        // reconnect.
        let room = Arc::new(connected());
        room.reconnecting();
        let number = room.recovered(OpSpan::default());
        assert_eq!(room.reported(), ["reconnecting"]);
        room.on_the_next_event(|room| room.reconnecting());
        bounded("the recovery that wakes the task", {
            let room = room.clone();
            move || room.finish(number)
        });
        assert_eq!(room.reported(), ["reconnecting", "reconnected", "reconnecting"]);
        assert_eq!(room.state(), Some(ConnectionState::Reconnecting));

        // `Disconnected` goes out from `disconnected`, and the task handles a late recovery.
        let room = Arc::new(connected());
        room.reconnecting();
        let number = room.recovered(OpSpan::default());
        assert_eq!(room.reported(), ["reconnecting"]);
        room.on_the_next_event(move |room| room.finish(number));
        bounded("the disconnect that wakes the task", {
            let room = room.clone();
            move || room.disconnect()
        });
        assert_eq!(room.reported(), ["reconnecting", "disconnected"]);
        assert_eq!(room.state(), Some(ConnectionState::Disconnected));
    }

    /// A finished recovery hands its span back still open: the room ends it once the lock is
    /// released, since that end reaches the host logger.
    #[test]
    #[cfg(feature = "telemetry")]
    fn a_finished_recovery_hands_back_its_span_open() {
        let room = connected();
        room.reconnecting();
        let (span, ended) = reconnect();
        let number = room.recovered(span);
        let finished = room.reconnects.finish(number, || Some(()));
        let (span, ()) = finished.expect("the recovery is the current one");
        assert_eq!(ended.outcome(), None, "the span ended under the lock");
        span.ok();
        assert_eq!(ended.outcome(), Some(SpanOutcome::Ok));
    }
}
