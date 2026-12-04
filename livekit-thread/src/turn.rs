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

//! One turn of the agent: the frames of one `SendStreamingMessage` response, into
//! events as one growing answer.

use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use livekit::prelude::ParticipantIdentity;
use livekit_session::MessageOrigin;
use tokio::sync::mpsc;

use crate::a2a::{self, Frame, Frames, TaskState, WireMessage};
use crate::a2a_client::ClientEvent;
use crate::feed::{lock, Update};
use crate::thread::TurnOutcome;

/// Where to ask for the state of a task after its stream broke.
pub(crate) struct Recovery {
    pub url: String,
    pub token: String,
    pub context_id: String,
}

pub(crate) struct Turn {
    events: mpsc::UnboundedSender<ClientEvent>,
    /// Set when the turn ends with a question for the user.
    input_task: Arc<Mutex<Option<String>>>,
    agent: ParticipantIdentity,
    started: SystemTime,
    /// The task of the turn. The answer message has this id.
    task_id: Option<String>,
    answer: String,
}

impl Turn {
    pub(crate) fn new(
        events: mpsc::UnboundedSender<ClientEvent>,
        input_task: Arc<Mutex<Option<String>>>,
        agent: ParticipantIdentity,
    ) -> Self {
        Self {
            events,
            input_task,
            agent,
            started: SystemTime::now(),
            task_id: None,
            answer: String::new(),
        }
    }

    /// Follows the remaining frames until the turn ends, then ends it. When
    /// the stream breaks first, asks the agent how the task ended.
    pub(crate) async fn run(mut self, mut frames: Frames, recovery: Recovery) {
        let outcome = loop {
            match frames.next().await {
                Ok(Some(frame)) => {
                    if let Some(outcome) = self.apply(frame) {
                        break outcome;
                    }
                }
                Ok(None) => {
                    break self
                        .recover(&recovery, "the stream ended before the turn finished")
                        .await
                }
                Err(error) => break self.recover(&recovery, &error.to_string()).await,
            }
        };
        self.end(outcome);
    }

    /// The outcome of a turn whose stream broke because of `cause`.
    ///
    /// The agent stores no stream events, so the stream cannot resume. One
    /// `GetTask` gives the final state and answer of a task that already
    /// ended. A task that still runs, and the progress and answer chunks that
    /// were lost, cannot be recovered: the turn then fails.
    async fn recover(&mut self, recovery: &Recovery, cause: &str) -> TurnOutcome {
        let lost = |detail: &str| TurnOutcome::Failed {
            reason: format!("connection lost ({cause}); {detail}"),
        };
        let Some(task_id) = self.task_id.clone() else {
            return lost("the agent did not name the task");
        };
        let body = a2a::get_task_request("recover", &recovery.context_id, &task_id);
        let data = match a2a::open(&recovery.url, &recovery.token, "application/json", body).await {
            Ok(mut frames) => frames.next_data().await,
            Err(error) => Err(error),
        };
        let frame = match data {
            Ok(Some(data)) => a2a::task_frame(&data).map_err(|error| error.to_string()),
            Ok(None) => return lost("the agent sent no task state"),
            Err(error) => return lost(&format!("the task state could not be read: {error}")),
        };
        match frame {
            Ok(frame) => self
                .apply(frame)
                .unwrap_or_else(|| lost("the task still runs, and its answer is not recoverable")),
            Err(error) => lost(&format!("the task state is not valid: {error}")),
        }
    }

    /// Ends the turn with `outcome`.
    pub(crate) fn end(self, outcome: TurnOutcome) {
        if outcome == TurnOutcome::InputRequired {
            *lock(&self.input_task) = self.task_id;
        }
        // The receiver is gone only when the thread is.
        let _ = self.events.send(ClientEvent::TurnEnded(outcome));
    }

    /// Applies one frame to the answer. Returns the outcome when the turn ended.
    pub(crate) fn apply(&mut self, frame: Frame) -> Option<TurnOutcome> {
        if let Some(error) = frame.error {
            return Some(self.finish(TaskState::Failed, None, Some(error.reason)));
        }
        let result = frame.result?;

        if let Some(task) = result.task {
            self.task_id = Some(task.id);
            let state = TaskState::parse(&task.status.state);
            if state.ends_turn() {
                // A task that already ended carries its answer as artifacts.
                let answer: String =
                    task.artifacts.iter().map(|artifact| a2a::text_of(&artifact.parts)).collect();
                if !answer.is_empty() {
                    self.answer = answer;
                }
                return Some(self.finish(state, task.status.message.as_ref(), None));
            }
        }

        if let Some(update) = result.artifact_update {
            self.task_id.get_or_insert(update.task_id);
            let chunk = a2a::text_of(&update.artifact.parts);
            if update.append {
                self.answer.push_str(&chunk);
            } else {
                self.answer = chunk;
            }
            self.publish(false);
        }

        if let Some(update) = result.status_update {
            self.task_id.get_or_insert(update.task_id);
            let state = TaskState::parse(&update.status.state);
            if update.is_final || state.ends_turn() {
                return Some(self.finish(state, update.status.message.as_ref(), None));
            }
        }
        None
    }

    /// Completes the answer and maps the final state to the
    /// turn's outcome.
    fn finish(
        &mut self,
        state: TaskState,
        message: Option<&WireMessage>,
        error: Option<String>,
    ) -> TurnOutcome {
        let status_text = message.map(|message| a2a::text_of(&message.parts)).unwrap_or_default();
        let outcome = match state {
            TaskState::Completed | TaskState::Submitted | TaskState::Working => {
                TurnOutcome::Completed
            }
            TaskState::InputRequired => {
                // The agent's question rides on the status, not on an artifact.
                if !status_text.is_empty() {
                    if !self.answer.is_empty() {
                        self.answer.push_str("\n\n");
                    }
                    self.answer.push_str(&status_text);
                }
                TurnOutcome::InputRequired
            }
            TaskState::Canceled => TurnOutcome::Canceled,
            TaskState::Failed
            | TaskState::Rejected
            | TaskState::AuthRequired
            | TaskState::Unknown => {
                let reason = error
                    .or_else(|| (!status_text.is_empty()).then_some(status_text))
                    .unwrap_or_else(|| format!("the task ended as {state:?}"));
                TurnOutcome::Failed { reason }
            }
        };
        if !self.answer.is_empty() {
            self.publish(true);
        }
        outcome
    }

    fn publish(&self, is_final: bool) {
        let Some(task_id) = &self.task_id else {
            return;
        };
        // The receiver is gone only when the thread is.
        let _ = self.events.send(ClientEvent::Message(Update {
            id: task_id.clone(),
            timestamp: self.started,
            origin: MessageOrigin::AgentText,
            participant_identity: self.agent.clone(),
            text: self.answer.clone(),
            is_final,
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(json: &str) -> Frame {
        serde_json::from_str(json).unwrap()
    }

    struct Harness {
        events: mpsc::UnboundedReceiver<ClientEvent>,
        input_task: Arc<Mutex<Option<String>>>,
    }

    impl Harness {
        /// The answer messages reported so far.
        fn messages(&mut self) -> Vec<Update> {
            let mut messages = Vec::new();
            while let Ok(event) = self.events.try_recv() {
                if let ClientEvent::Message(update) = event {
                    messages.push(update);
                }
            }
            messages
        }
    }

    fn turn() -> (Harness, Turn) {
        let (sender, events) = mpsc::unbounded_channel();
        let input_task = Arc::<Mutex<Option<String>>>::default();
        let turn = Turn::new(sender, Arc::clone(&input_task), ParticipantIdentity("agent".into()));
        (Harness { events, input_task }, turn)
    }

    #[test]
    fn streamed_answer_grows_and_completes() {
        let (mut harness, mut turn) = turn();
        let frames = [
            r#"{"result":{"task":{"id":"t","status":{"state":"TASK_STATE_SUBMITTED"}}}}"#,
            r#"{"result":{"statusUpdate":{"taskId":"t","status":{"state":"TASK_STATE_WORKING"}}}}"#,
            r#"{"result":{"artifactUpdate":{"taskId":"t","artifact":{"parts":[{"text":"Hel"}]}}}}"#,
            r#"{"result":{"artifactUpdate":{"taskId":"t","append":true,"artifact":{"parts":[{"text":"lo"}]}}}}"#,
        ];
        for json in frames {
            assert_eq!(turn.apply(frame(json)), None);
        }
        // Each chunk reports the whole answer so far.
        let messages = harness.messages();
        let last = messages.last().expect("an answer message");
        assert_eq!((last.text.as_str(), last.is_final), ("Hello", false));

        let done = r#"{"result":{"statusUpdate":{"taskId":"t","final":true,"status":{"state":"TASK_STATE_COMPLETED"}}}}"#;
        assert_eq!(turn.apply(frame(done)), Some(TurnOutcome::Completed));
        let messages = harness.messages();
        assert_eq!(messages.len(), 1);
        assert_eq!((messages[0].id.as_str(), messages[0].is_final), ("t", true));
    }

    #[test]
    fn input_required_shows_the_question() {
        let (mut harness, mut turn) = turn();
        let ask = r#"{"result":{"statusUpdate":{"taskId":"t","final":true,"status":{"state":"TASK_STATE_INPUT_REQUIRED",
            "message":{"role":"ROLE_AGENT","parts":[{"text":"Which day?"}]}}}}}"#;
        assert_eq!(turn.apply(frame(ask)), Some(TurnOutcome::InputRequired));
        assert_eq!(harness.messages()[0].text, "Which day?");
        turn.end(TurnOutcome::InputRequired);
        assert_eq!(lock(&harness.input_task).as_deref(), Some("t"));
    }

    #[test]
    fn rpc_error_fails_the_turn() {
        let (_, mut turn) = turn();
        let outcome = turn.apply(frame(r#"{"error":{"code":-32603,"message":"boom"}}"#));
        assert_eq!(outcome, Some(TurnOutcome::Failed { reason: "boom".into() }));
    }
}
