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

//! The state a thread shares with its tasks: the message feed, its
//! subscribers and the turn state.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::SystemTime;

use livekit::prelude::ParticipantIdentity;
use livekit_session::{Message, MessageOrigin};
use tokio::sync::{broadcast, watch};

use crate::thread::{ThreadEvent, ThreadState, TurnOutcome, TurnState};

/// How many feed events the thread keeps for a subscriber that falls behind,
/// the same as a session's default. Documented on `Thread::subscribe`.
pub(crate) const EVENT_BUFFER_SIZE: usize = 256;

/// A message as a source reports it, before the feed assigns its `seq`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Update {
    pub id: String,
    pub timestamp: SystemTime,
    pub origin: MessageOrigin,
    pub participant_identity: ParticipantIdentity,
    pub text: String,
    pub is_final: bool,
}

impl From<Message> for Update {
    fn from(message: Message) -> Self {
        Self {
            id: message.id,
            timestamp: message.timestamp,
            origin: message.origin,
            participant_identity: message.participant_identity,
            text: message.text,
            is_final: message.is_final,
        }
    }
}

/// The messages of a thread in receive order. A message is identified by its
/// id and participant, like in a session, and is updated in place.
#[derive(Default)]
struct Store {
    messages: Vec<Message>,
    index: HashMap<(String, ParticipantIdentity), usize>,
    next_seq: u64,
}

impl Store {
    fn upsert(&mut self, update: Update) -> Message {
        let key = (update.id, update.participant_identity);
        if let Some(&position) = self.index.get(&key) {
            let message = &mut self.messages[position];
            message.timestamp = update.timestamp;
            message.origin = update.origin;
            message.text = update.text;
            message.is_final = update.is_final;
            return message.clone();
        }

        let (id, participant_identity) = key.clone();
        let mut message = Message::new(id, update.origin, participant_identity, update.text)
            .with_timestamp(update.timestamp)
            .with_is_final(update.is_final);
        message.seq = self.next_seq;
        self.next_seq += 1;
        self.index.insert(key, self.messages.len());
        self.messages.push(message.clone());
        message
    }
}

struct Feed {
    store: Store,
    /// Bounded: the thread never blocks on a slow subscriber, which loses
    /// the oldest events instead. `None` once the feed is closed, which ends
    /// every receiver.
    events: Option<broadcast::Sender<ThreadEvent>>,
}

impl Feed {
    fn new(store: Store) -> Self {
        Self { store, events: Some(broadcast::channel(EVENT_BUFFER_SIZE).0) }
    }

    fn dispatch(&self, event: ThreadEvent) {
        if let Some(events) = &self.events {
            // Fails only when there is no subscriber.
            _ = events.send(event);
        }
    }

    /// Adds a subscriber. After close, the receiver ends at once.
    fn subscribe(&self) -> broadcast::Receiver<ThreadEvent> {
        match &self.events {
            Some(events) => events.subscribe(),
            // The sender drops here.
            None => broadcast::channel(1).1,
        }
    }
}

#[derive(Default)]
struct Turns {
    /// Turns that the agent accepted and that have not ended.
    active: usize,
}

pub(crate) struct Shared {
    feed: Mutex<Feed>,
    turns: Mutex<Turns>,
    state: watch::Sender<ThreadState>,
}

impl Shared {
    pub(crate) fn new(history: Vec<Update>) -> Self {
        let mut store = Store::default();
        for update in history {
            store.upsert(update);
        }
        Self {
            feed: Mutex::new(Feed::new(store)),
            turns: Mutex::default(),
            state: watch::Sender::new(ThreadState::default()),
        }
    }

    /// Adds or updates a message and notifies subscribers. The event is sent
    /// under the feed's lock, so subscribers see changes in feed order.
    pub(crate) fn upsert(&self, update: Update) -> Message {
        let mut feed = lock(&self.feed);
        let message = feed.store.upsert(update);
        feed.dispatch(ThreadEvent::MessageUpserted(message.clone()));
        message
    }

    pub(crate) fn messages(&self) -> Vec<Message> {
        lock(&self.feed).store.messages.clone()
    }

    pub(crate) fn subscribe(&self) -> broadcast::Receiver<ThreadEvent> {
        lock(&self.feed).subscribe()
    }

    /// The messages and a new subscriber, under one lock: a change
    /// dispatched after this is not in the messages, and none in the
    /// messages reaches the subscriber.
    pub(crate) fn subscribe_with_messages(
        &self,
    ) -> (Vec<Message>, broadcast::Receiver<ThreadEvent>) {
        let feed = lock(&self.feed);
        let messages = feed.store.messages.clone();
        (messages, feed.subscribe())
    }

    pub(crate) fn watch(&self) -> watch::Receiver<ThreadState> {
        self.state.subscribe()
    }

    /// Starts a turn that the agent accepted.
    pub(crate) fn begin_turn(&self) {
        let mut turns = lock(&self.turns);
        turns.active += 1;
        self.set_turn(TurnState::Working);
    }

    /// Ends a turn: publishes its outcome, and the idle state when no other
    /// turn runs.
    pub(crate) fn end_turn(&self, outcome: TurnOutcome) {
        {
            let mut turns = lock(&self.turns);
            turns.active = turns.active.saturating_sub(1);
            if turns.active == 0 {
                self.set_turn(TurnState::Idle);
            }
        }
        lock(&self.feed).dispatch(ThreadEvent::TurnEnded(outcome));
    }

    /// Ends the feed: subscribers' receivers end, and the state is idle.
    pub(crate) fn close(&self) {
        lock(&self.feed).events = None;
        *lock(&self.turns) = Turns::default();
        self.state.send_if_modified(|state| {
            let changed = *state != ThreadState::default();
            *state = ThreadState::default();
            changed
        });
    }

    fn set_turn(&self, turn: TurnState) {
        self.state.send_if_modified(|state| {
            let changed = state.turn != turn;
            state.turn = turn;
            changed
        });
    }
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn update(id: &str, text: &str, is_final: bool) -> Update {
        Update {
            id: id.into(),
            timestamp: SystemTime::UNIX_EPOCH,
            origin: MessageOrigin::AgentText,
            participant_identity: ParticipantIdentity("agent".into()),
            text: text.into(),
            is_final,
        }
    }

    #[test]
    fn upsert_updates_in_place_after_history() {
        let shared = Shared::new(vec![update("old", "earlier", true)]);
        let mut events = shared.subscribe();

        assert_eq!(shared.upsert(update("a", "Hel", false)).seq, 1);
        assert_eq!(shared.upsert(update("a", "Hello", true)).seq, 1);

        let texts: Vec<_> = shared.messages().into_iter().map(|m| m.text).collect();
        assert_eq!(texts, ["earlier", "Hello"]);
        assert!(
            matches!(events.try_recv(), Ok(ThreadEvent::MessageUpserted(m)) if m.text == "Hel")
        );
        assert!(
            matches!(events.try_recv(), Ok(ThreadEvent::MessageUpserted(m)) if m.text == "Hello")
        );
    }

    #[test]
    fn subscribe_with_messages_does_not_replay_the_messages() {
        let shared = Shared::new(vec![update("old", "earlier", true)]);
        shared.upsert(update("a", "Hel", false));

        let (messages, mut events) = shared.subscribe_with_messages();
        let texts: Vec<_> = messages.into_iter().map(|m| m.text).collect();
        assert_eq!(texts, ["earlier", "Hel"]);
        assert!(events.try_recv().is_err());

        shared.upsert(update("a", "Hello", true));
        assert!(
            matches!(events.try_recv(), Ok(ThreadEvent::MessageUpserted(m)) if m.text == "Hello")
        );
    }

    #[test]
    fn turn_state_is_working_until_the_last_turn_ends() {
        let shared = Shared::new(Vec::new());
        let state = shared.watch();
        shared.begin_turn();
        shared.begin_turn();
        shared.end_turn(TurnOutcome::Canceled);
        assert_eq!(state.borrow().turn, TurnState::Working);
        shared.end_turn(TurnOutcome::InputRequired);
        assert!(state.borrow().turn.is_idle());
    }

    #[test]
    fn close_ends_every_receiver() {
        use broadcast::error::TryRecvError;

        let shared = Shared::new(Vec::new());
        let mut before = shared.subscribe();
        shared.close();
        let mut after = shared.subscribe();
        assert_eq!(before.try_recv(), Err(TryRecvError::Closed));
        assert_eq!(after.try_recv(), Err(TryRecvError::Closed));
    }
}
