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

use std::mem;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{ready, Context, Poll};

use std::time::SystemTime;

use futures_util::{Stream, StreamExt};
use livekit::prelude::ParticipantIdentity;
use livekit_session::{Message, MessageOrigin, Session, SessionEvent, SessionEventStream};
use tokio::sync::{broadcast, mpsc, watch};
use tokio::task::JoinSet;
use tokio_stream::wrappers::errors::BroadcastStreamRecvError;
use tokio_stream::wrappers::BroadcastStream;

use crate::a2a_client::{A2aClient, ClientEvent};
use crate::directory::{Directory, ThreadInfo};
use crate::error::SendError;
use crate::feed::{lock, Shared, Update};

/// A change to a [`Thread`]'s feed or turns. The turn state is also
/// observed through [`Thread::state`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ThreadEvent {
    /// A message was added, or updated in place (a growing answer or
    /// transcript).
    MessageUpserted(Message),
    /// A turn of the agent ended.
    TurnEnded(TurnOutcome),
}

/// A stream of [`ThreadEvent`]s from a [`Thread`], created by
/// [`Thread::subscribe`].
///
/// Ends when the thread ends. Drop the stream to unsubscribe.
#[derive(Debug)]
pub struct ThreadEventStream {
    inner: BroadcastStream<ThreadEvent>,
}

impl ThreadEventStream {
    fn new(events: broadcast::Receiver<ThreadEvent>) -> Self {
        Self { inner: BroadcastStream::new(events) }
    }
}

impl Stream for ThreadEventStream {
    type Item = ThreadEvent;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        loop {
            match ready!(Pin::new(&mut this.inner).poll_next(cx)) {
                Some(Ok(event)) => return Poll::Ready(Some(event)),
                Some(Err(BroadcastStreamRecvError::Lagged(missed))) => {
                    log::warn!("a thread event subscriber lagged and missed {missed} events");
                }
                None => return Poll::Ready(None),
            }
        }
    }
}

/// How a turn of the agent ended.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum TurnOutcome {
    /// The agent answered.
    Completed,
    /// The agent asked a question. The next [`Thread::send_text`] answers it.
    InputRequired,
    /// The agent cancelled the turn, or the handler reported it as
    /// interrupted.
    Canceled,
    /// The turn failed.
    Failed { reason: String },
}

/// What the agent is doing with the thread's text.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum TurnState {
    /// No turn runs.
    #[default]
    Idle,
    /// The agent works on at least one message.
    Working,
}

impl TurnState {
    /// Whether no turn runs.
    pub fn is_idle(self) -> bool {
        self == Self::Idle
    }
}

/// The state of a [`Thread`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ThreadState {
    /// What the agent is doing with the thread's text.
    pub turn: TurnState,
}

/// One conversation with an agent that lasts across text and calls, from a
/// [`ThreadDirectory`](crate::ThreadDirectory).
///
/// A thread is the memory of the conversation. It composes two transports: an
/// A2A client for text ([`send_text`](Self::send_text)), and a [`Session`]
/// for calls ([`session`](Self::session)), which joins a room with the agent
/// for the same thread. The feed ([`messages`](Self::messages),
/// [`subscribe`](Self::subscribe)) merges the history, the text turns and the
/// session's transcripts, and [`state`](Self::state) covers the text turns.
///
/// [`end`](Self::end) or dropping the thread stops its turns and ends its
/// session. The thread itself stays on the server and can be opened again.
pub struct Thread {
    info: ThreadInfo,
    shared: Arc<Shared>,
    user: ParticipantIdentity,
    a2a: A2aClient,
    session: Session,
    owned: Mutex<Owned>,
}

/// The task that the thread owns: the one that copies the transports into the
/// feed.
#[derive(Default)]
struct Owned {
    ended: bool,
    /// Aborted when the set drops with the thread.
    tasks: JoinSet<()>,
}

impl Thread {
    /// Must be called within a Tokio runtime.
    pub(crate) fn new(directory: Arc<Directory>, info: ThreadInfo, history: Vec<Update>) -> Self {
        let shared = Arc::new(Shared::new(history));
        let session = directory.session(&info.id);
        let (a2a, a2a_events) = A2aClient::new(
            Arc::clone(&directory.a2a_tokens),
            &directory.endpoint_url,
            &directory.options.agent_name,
            &info.id,
        );
        let mut owned = Owned::default();
        owned.tasks.spawn(forward(session.subscribe(), a2a_events, Arc::clone(&shared)));
        Self {
            user: ParticipantIdentity(directory.options.scope.clone()),
            a2a,
            session,
            shared,
            owned: Mutex::new(owned),
            info,
        }
    }

    /// The thread id (`AT_...`).
    pub fn id(&self) -> &str {
        &self.info.id
    }

    /// The thread's record as of when it was created or opened: its title
    /// and other attributes, and when it was last active. It is what a
    /// list shows for the thread; [`ThreadDirectory::get`] fetches the
    /// current record.
    ///
    /// [`ThreadDirectory::get`]: crate::ThreadDirectory::get
    pub fn info(&self) -> &ThreadInfo {
        &self.info
    }

    /// The message feed, ordered by [`Message::seq`].
    ///
    /// `seq` identifies a message in the feed: it is unique, and an update
    /// in place keeps it. `id` is unique only together with
    /// `participant_identity`.
    pub fn messages(&self) -> Vec<Message> {
        self.shared.messages()
    }

    /// Subscribes to changes to the feed and to ended turns. The stream
    /// yields the events after this call, and ends when the thread ends.
    ///
    /// The thread never blocks on a slow subscriber. It keeps the last 256
    /// events: a subscriber that falls further behind loses the oldest ones,
    /// and a warning is logged. [`messages`](Self::messages) always returns
    /// the complete feed, and [`state`](Self::state) the current turn state.
    /// Drop the stream to unsubscribe.
    ///
    /// To show the feed and then follow it, use
    /// [`subscribe_with_messages`](Self::subscribe_with_messages), which
    /// takes both at once.
    pub fn subscribe(&self) -> ThreadEventStream {
        ThreadEventStream::new(self.shared.subscribe())
    }

    /// The feed and a stream of its later changes, taken together: no
    /// change falls between the two, so the stream does not replay what
    /// the messages already hold. Like [`messages`](Self::messages) and
    /// [`subscribe`](Self::subscribe) otherwise.
    pub fn subscribe_with_messages(&self) -> (Vec<Message>, ThreadEventStream) {
        let (messages, events) = self.shared.subscribe_with_messages();
        (messages, ThreadEventStream::new(events))
    }

    /// A receiver of the thread's state. [`borrow`](watch::Receiver::borrow)
    /// reads the current value, and [`wait_for`](watch::Receiver::wait_for)
    /// awaits a condition.
    pub fn state(&self) -> watch::Receiver<ThreadState> {
        self.shared.watch()
    }

    /// Sends `text` to the agent, also while a call runs.
    ///
    /// Returns when the agent accepted the message, which is then in the feed
    /// as [`MessageOrigin::UserInput`]. The answer arrives in the feed as
    /// [`MessageOrigin::AgentText`], and the turn ends with
    /// [`ThreadEvent::TurnEnded`]. A new message does not interrupt a turn
    /// that still runs: the agent queues it, and its turn starts after the
    /// first ends. A queued message can fail if it waits too long (one minute
    /// by default). After [`TurnOutcome::InputRequired`], the message
    /// answers the agent's question.
    ///
    /// If the connection breaks during a turn, the agent cannot resume the
    /// stream. The turn then reads the final task state once. It ends as
    /// [`TurnOutcome::Failed`] if the task still runs, and progress and
    /// answer chunks that were lost are not replayed.
    ///
    /// Awaiting the acceptance is usually one round trip to the endpoint.
    /// Only the caller waits: the turn then runs in its own task, and the
    /// feed and the session stay live. Spawn the send if the caller must not
    /// block, e.g. the one loop of an actor.
    pub async fn send_text(&self, text: &str) -> Result<Message, SendError> {
        if lock(&self.owned).ended {
            return Err(SendError::Ended);
        }

        let accepted = self.a2a.send(text).await?;

        let owned = lock(&self.owned);
        if owned.ended {
            return Err(SendError::Ended);
        }
        // The user's message and the turn's start come before any frame of the
        // turn reaches the feed: the turn runs only after `start`.
        let message = self.shared.upsert(Update {
            id: accepted.message_id().to_owned(),
            timestamp: SystemTime::now(),
            origin: MessageOrigin::UserInput,
            participant_identity: self.user.clone(),
            text: text.to_owned(),
            is_final: true,
        });
        self.shared.begin_turn();
        accepted.start();
        drop(owned);
        Ok(message)
    }

    /// The thread's session, for calls. [`Session::start`] joins a new room
    /// with the agent, which continues the thread, and the session's state is
    /// [`Session::state`].
    ///
    /// - The session's transcripts appear in the thread's feed. Send text with
    ///   [`send_text`](Self::send_text) instead of [`Session::send_text`]: the
    ///   thread's text turns go over A2A, which is not the case for text sent
    ///   in the room.
    /// - Every start joins a new room, so register RPC methods and other room
    ///   state again after each start.
    /// - [`end`](Self::end) ends the session, but does not stop it from
    ///   starting again. Do not start the session of an ended thread.
    pub fn session(&self) -> &Session {
        &self.session
    }

    /// Ends the thread: stops its turns, ends its session and ends the feed.
    /// Later sends fail with [`SendError::Ended`].
    pub async fn end(&self) {
        let mut tasks = {
            let mut owned = lock(&self.owned);
            if owned.ended {
                return;
            }
            owned.ended = true;
            mem::take(&mut owned.tasks)
        };
        tasks.shutdown().await;
        self.a2a.end().await;
        self.session.end().await;
        self.shared.close();
    }
}

impl Drop for Thread {
    fn drop(&mut self) {
        // The tasks stop when their `JoinSet`s drop with the thread and its
        // A2A client, and the session closes its room when it drops.
        self.shared.close();
    }
}

/// Copies the session's messages and the A2A client's events into the
/// thread's feed and state, until the thread aborts this task.
async fn forward(
    mut session: SessionEventStream,
    mut text: mpsc::UnboundedReceiver<ClientEvent>,
    shared: Arc<Shared>,
) {
    loop {
        tokio::select! {
            event = session.next() => match event {
                Some(SessionEvent::MessageUpserted(message)) => {
                    shared.upsert(Update::from(message));
                }
                Some(_) => {}
                // The session is gone, which only happens with the thread.
                None => return,
            },
            event = text.recv() => match event {
                Some(ClientEvent::Message(update)) => {
                    shared.upsert(update);
                }
                Some(ClientEvent::TurnEnded(outcome)) => shared.end_turn(outcome),
                // The client is gone, which only happens with the thread.
                None => return,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use livekit_protocol::agent::agent_thread;

    use crate::feed::EVENT_BUFFER_SIZE;

    use crate::{ThreadDirectory, ThreadDirectoryOptions};

    fn thread() -> Thread {
        let directory = ThreadDirectory::with_api_key(
            "wss://example.invalid",
            "key",
            "secret",
            ThreadDirectoryOptions {
                agent_name: "agent".into(),
                endpoint: "chat".into(),
                scope: "user".into(),
                deployment: None,
            },
        );
        let info = agent_thread::Thread { thread_id: "AT_test".into(), ..Default::default() };
        Thread::new(Arc::clone(&directory.inner), info.into(), Vec::new())
    }

    #[tokio::test]
    async fn the_thread_keeps_its_record() {
        let thread = thread();
        assert_eq!(thread.id(), "AT_test");
        assert_eq!(thread.info().id, "AT_test");
        assert_eq!(thread.info().title, None);
    }

    #[tokio::test]
    async fn lagging_subscriber_continues_with_the_oldest_kept_event() {
        let shared = Shared::new(Vec::new());
        let mut events = ThreadEventStream::new(shared.subscribe());
        let chunks = EVENT_BUFFER_SIZE + 2;
        for chunk in 0..chunks {
            shared.upsert(Update {
                id: "answer".into(),
                timestamp: SystemTime::UNIX_EPOCH,
                origin: MessageOrigin::AgentText,
                participant_identity: ParticipantIdentity("agent".into()),
                text: format!("chunk {chunk}"),
                is_final: false,
            });
        }

        // The two oldest events are lost. The rest arrive, then live events.
        for chunk in 2..chunks {
            let Some(ThreadEvent::MessageUpserted(message)) = events.next().await else {
                panic!("expected an upsert");
            };
            assert_eq!(message.text, format!("chunk {chunk}"));
        }
        shared.end_turn(TurnOutcome::Canceled);
        assert_eq!(events.next().await, Some(ThreadEvent::TurnEnded(TurnOutcome::Canceled)));
    }

    /// Lets aborted tasks drop their futures.
    async fn settle() {
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test]
    async fn dropping_the_thread_frees_its_feed_and_its_transports() {
        let thread = thread();
        let shared = Arc::downgrade(&thread.shared);
        let mut events = thread.subscribe();
        let mut state = thread.state();

        drop(thread);
        settle().await;

        assert!(events.next().await.is_none());
        // The forwarding task held the other strong reference to the feed: it
        // is gone with the thread, and the session and the A2A client with it.
        assert!(shared.upgrade().is_none());
        assert!(state.changed().await.is_err());
    }

    #[tokio::test]
    async fn ending_the_thread_stops_sends() {
        let thread = thread();
        let mut events = thread.subscribe();

        thread.end().await;

        assert!(events.next().await.is_none());
        assert!(matches!(thread.send_text("Hi").await, Err(SendError::Ended)));
        assert_eq!(*thread.state().borrow(), ThreadState::default());
        // The forwarding task released the feed: only the thread holds it.
        assert_eq!(Arc::strong_count(&thread.shared), 1);
    }
}
