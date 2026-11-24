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

//! The A2A client of a thread: sends text to the agent's text endpoint and
//! follows each answer as a turn, which it reports as events.

use std::mem;
use std::sync::{Arc, Mutex};

use livekit::prelude::ParticipantIdentity;
use tokio::sync::mpsc;
use tokio::task::JoinSet;

use crate::a2a::{self, Frame, Frames};
use crate::directory::Directory;
use crate::error::SendError;
use crate::feed::{lock, Update};
use crate::thread::TurnOutcome;
use crate::turn::{Recovery, Turn};

/// What the client reports about the agent's answers. It does not know the
/// feed: the thread decides where the events go.
#[derive(Debug)]
pub(crate) enum ClientEvent {
    /// The agent's answer grew, or completed.
    Message(Update),
    /// A turn of the agent ended.
    TurnEnded(TurnOutcome),
}

/// The text transport of one thread. Owns the tasks of its turns, which stop
/// with [`end`](Self::end) or when the client drops.
pub(crate) struct A2aClient {
    directory: Arc<Directory>,
    thread_id: String,
    agent: ParticipantIdentity,
    /// Unbounded: a turn must never block on the thread, and the rate is
    /// bounded by the conversation.
    events: mpsc::UnboundedSender<ClientEvent>,
    /// The task that waits for the user's input, which the next message
    /// continues. Shared with the turns, which set it when they end.
    input_task: Arc<Mutex<Option<String>>>,
    /// Turns that run. The tasks do not hold the client, so the set drops
    /// with it.
    turns: Mutex<JoinSet<()>>,
}

impl A2aClient {
    /// Creates the client and the receiver of its events. The receiver ends
    /// when the client drops.
    pub(crate) fn new(
        directory: Arc<Directory>,
        thread_id: &str,
    ) -> (Self, mpsc::UnboundedReceiver<ClientEvent>) {
        let (events, receiver) = mpsc::unbounded_channel();
        let agent = ParticipantIdentity(directory.options.agent_name.clone());
        let client = Self {
            directory,
            thread_id: thread_id.to_owned(),
            agent,
            events,
            input_task: Arc::default(),
            turns: Mutex::default(),
        };
        (client, receiver)
    }

    /// Sends `text` and waits until the agent accepts or refuses it.
    ///
    /// The turn does not run until [`Accepted::start`], so that the caller can
    /// record the message first. Dropping the [`Accepted`] drops the turn.
    pub(crate) async fn send(&self, text: &str) -> Result<Accepted<'_>, SendError> {
        let message_id = new_id("msg");
        let input_task = lock(&self.input_task).clone();
        let body = a2a::stream_request(
            &new_id("rpc"),
            &message_id,
            &self.thread_id,
            input_task.as_deref(),
            text,
        );
        let options = &self.directory.options;
        let token = self.directory.api_key.thread_token(
            &options.scope,
            &self.thread_id,
            &options.agent_name,
        )?;
        let mut frames =
            a2a::open(&self.directory.endpoint_url, &token, "text/event-stream", body).await?;

        // The first frame says whether the agent accepted the message.
        let first = frames.next().await?.ok_or(SendError::EmptyResponse)?;
        if let Some(error) = first.error {
            return Err(SendError::Rejected { code: error.code, reason: error.reason });
        }
        Ok(Accepted { client: self, message_id, token, first, frames })
    }

    /// Stops the running turns.
    pub(crate) async fn end(&self) {
        let mut turns = mem::take(&mut *lock(&self.turns));
        turns.shutdown().await;
    }
}

/// A message that the agent accepted, whose turn has not started.
pub(crate) struct Accepted<'a> {
    client: &'a A2aClient,
    message_id: String,
    token: String,
    first: Frame,
    frames: Frames,
}

impl Accepted<'_> {
    /// The id of the accepted message.
    pub(crate) fn message_id(&self) -> &str {
        &self.message_id
    }

    /// Starts the turn, which reports its progress as [`ClientEvent`]s.
    pub(crate) fn start(self) {
        let client = self.client;
        // A message continues the task that waited for input, so that task no
        // longer waits.
        *lock(&client.input_task) = None;

        let mut turn =
            Turn::new(client.events.clone(), Arc::clone(&client.input_task), client.agent.clone());
        if let Some(outcome) = turn.apply(self.first) {
            turn.end(outcome);
            return;
        }
        let recovery = Recovery {
            url: client.directory.endpoint_url.clone(),
            token: self.token,
            context_id: client.thread_id.clone(),
        };
        let mut turns = lock(&client.turns);
        // Turns that ended are removed, so the set does not grow.
        while turns.try_join_next().is_some() {}
        turns.spawn(turn.run(self.frames, recovery));
    }
}

fn new_id(prefix: &str) -> String {
    format!("{prefix}_{:032x}", rand::random::<u128>())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ThreadDirectory, ThreadDirectoryOptions};
    use livekit_session::SessionOptions;

    #[tokio::test]
    async fn dropping_the_client_ends_its_events() {
        let directory = ThreadDirectory::with_api_key(
            "wss://example.invalid",
            "key",
            "secret",
            ThreadDirectoryOptions {
                agent_name: "agent".into(),
                endpoint: "chat".into(),
                scope: "user".into(),
                deployment: None,
                session_options: SessionOptions::default(),
            },
        );
        let (client, mut events) = A2aClient::new(Arc::clone(&directory.inner), "AT_test");

        client.end().await;
        drop(client);

        assert!(events.recv().await.is_none());
    }
}
