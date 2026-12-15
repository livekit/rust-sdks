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

//! The session that a task works for.
//!
//! Rust has no ambient context, so a log line does not know its room. A room runs its tasks
//! inside [`Scope::in_context`], and [`global::log_core`](crate::global::log_core) then files
//! each line from those tasks under the session of the room.

use std::future::Future;

use crate::Scope;

tokio::task_local! {
    static SESSION: Option<Scope>;
}

impl Scope {
    /// Runs `future` with this session as the context of its task. A
    /// [`global::log_core`](crate::global::log_core) line from that task is filed under this
    /// session, and no longer under the session of the process.
    ///
    /// A task that `future` spawns starts with no context: wrap it in [`inherit`].
    pub fn in_context<F: Future>(&self, future: F) -> impl Future<Output = F::Output> {
        SESSION.scope(Some(self.clone()), future)
    }
}

/// `future` with the context of the calling task, for a task that the caller spawns. Without a
/// context in the caller, `future` runs without one.
pub fn inherit<F: Future>(future: F) -> impl Future<Output = F::Output> {
    SESSION.scope(SESSION.try_with(Clone::clone).ok().flatten(), future)
}

/// Runs `f` with the session of the current task, if the task has one.
pub(crate) fn with_session<R>(f: impl FnOnce(&Scope) -> R) -> Option<R> {
    SESSION.try_with(|session| session.as_ref().map(f)).ok().flatten()
}

#[cfg(test)]
mod tests {
    use opentelemetry_proto::tonic::common::v1::any_value::Value;

    use super::*;
    use crate::{
        global::log_core,
        telemetry::tests::{pipeline, records, FakeTransport},
        Severity,
    };

    fn line(body: &str) {
        log_core(Severity::Warn, "livekit::room", Some("room.rs"), Some(1), format_args!("{body}"));
    }

    /// No pipeline is installed for the process here, so a line with no context goes nowhere.
    #[tokio::test(start_paused = true)]
    async fn a_line_is_filed_under_the_session_of_its_task() {
        let transport = FakeTransport::scripted([]);
        let telemetry = pipeline(transport.clone());
        let (room, other) = (telemetry.begin_scope(), telemetry.begin_scope());

        line("outside");
        room.in_context(async {
            line("in the room");
            tokio::spawn(inherit(async { line("in a task of the room") })).await.expect("task");
            tokio::spawn(async { line("in a task that did not inherit") }).await.expect("task");
            other.in_context(async { line("in the other room") }).await;
        })
        .await;
        tokio::spawn(inherit(async { line("inherited nothing") })).await.expect("task");

        telemetry.flush().await;
        let filed: Vec<(String, String)> = transport
            .sent()
            .iter()
            .flat_map(records)
            .map(|record| {
                let body = match record.body.and_then(|body| body.value) {
                    Some(Value::StringValue(body)) => body,
                    other => panic!("not a text body: {other:?}"),
                };
                (body, record.trace_id.iter().map(|byte| format!("{byte:02x}")).collect())
            })
            .collect();
        assert_eq!(
            filed,
            [
                ("in the room".to_owned(), room.trace_id()),
                ("in a task of the room".to_owned(), room.trace_id()),
                ("in the other room".to_owned(), other.trace_id()),
            ]
        );
    }
}
