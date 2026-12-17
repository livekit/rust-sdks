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
//! Rust has no ambient context, so a log line does not know its room. A room runs its work
//! inside [`Scope::in_context`] and starts its tasks with [`inherit`], and [`log`] files each
//! line of that work under the session of the room. The session decides where the line goes:
//! to the project of its room, or nowhere when that room reports nothing.
//!
//! A line outside a session has no owner, and [`log`] does not report it. It never goes to the
//! project of another room.

use std::{fmt, future::Future};

use crate::{LogRecord, Scope, Severity};

tokio::task_local! {
    static SESSION: Scope;
}

impl Scope {
    /// Runs `future` with this session as the context of its task: a [`log`] line from `future`
    /// is filed under this session.
    ///
    /// A task that `future` spawns starts with no context: wrap it in [`inherit`].
    pub fn in_context<F: Future>(&self, future: F) -> impl Future<Output = F::Output> {
        SESSION.scope(self.clone(), future)
    }
}

/// `future` with the session of the calling task, for a task that the caller spawns. The new
/// task holds the session until it ends. Without a session in the caller, such as on a thread
/// that runs no task, `future` runs without one.
pub fn inherit<F: Future>(future: F) -> impl Future<Output = F::Output> {
    let session = SESSION.try_with(Clone::clone).ok();
    async move {
        match session {
            Some(session) => SESSION.scope(session, future).await,
            None => future.await,
        }
    }
}

/// A warning or an error that a LiveKit Rust crate logged, as a [`LogRecord::core`] record under
/// the session of the current task. The crates call this next to their `log` macro, so the
/// record does not depend on the logger of the application.
///
/// Without a session, the line is not reported. `body` is formatted only when the session
/// takes the line: not when the line is below the log level of the pipeline, after an opt-out,
/// once the pipeline of the session stopped, or when the project of the session receives
/// nothing.
pub fn log(
    severity: Severity,
    logger: &str,
    file: Option<&str>,
    line: Option<u32>,
    body: fmt::Arguments<'_>,
) {
    // Outside a task, or in a task with no session, there is nothing to do.
    let _ = SESSION.try_with(|session| {
        if session.is_live() && session.telemetry.admits_log(severity, &session.state) {
            session.log(LogRecord::core(severity, logger, file, line, body));
        }
    });
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell, collections::BTreeMap};

    use opentelemetry_proto::tonic::common::v1::any_value::Value;

    use super::*;
    use crate::{
        destination::tests::granted,
        telemetry::tests::{bounded, records, start_cloud, test_config, FakeTransport},
        LogSource, Telemetry,
    };

    fn line(body: &str) {
        log(Severity::Warn, "livekit::room", Some("room.rs"), Some(1), format_args!("{body}"));
    }

    /// The log bodies that each host received, sorted.
    fn bodies_by_host(transport: &FakeTransport) -> BTreeMap<String, Vec<String>> {
        let mut by_host: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for request in transport.sent() {
            let host = request.url.split('/').nth(2).expect("an absolute URL").to_owned();
            for record in records(&request) {
                match record.body.and_then(|body| body.value) {
                    Some(Value::StringValue(body)) => {
                        by_host.entry(host.clone()).or_default().push(body)
                    }
                    other => panic!("not a text body: {other:?}"),
                }
            }
        }
        by_host.values_mut().for_each(|bodies| bodies.sort());
        by_host
    }

    /// Three rooms log in turns on one task: two on LiveKit Cloud projects and one on a
    /// self-hosted server. The line of the self-hosted room names a participant, as the
    /// decryption warning of `livekit` does.
    #[tokio::test(start_paused = true)]
    async fn a_line_goes_to_the_project_of_its_room_and_nowhere_else() {
        let transport = FakeTransport::scripted([]);
        let telemetry = start_cloud(test_config(), transport.clone());
        let (a, b, hosted) =
            (telemetry.begin_scope(), telemetry.begin_scope(), telemetry.begin_scope());
        a.set_server("wss://a.livekit.cloud", &granted(3600));
        hosted.set_server("wss://sfu.example.com", &granted(3601));
        // The project of `b` is the newest, so the process session reports to it.
        b.set_server("wss://b.livekit.cloud", &granted(3602));

        let turns = |room: &'static str| async move {
            line(&format!("{room}: first"));
            tokio::task::yield_now().await;
            line(&format!("{room}: Failed to decrypt data packet from {room}-alice"));
        };
        tokio::join!(
            a.in_context(turns("a")),
            hosted.in_context(turns("hosted")),
            b.in_context(turns("b")),
            turns("no room"),
        );
        // A task that a room spawns without `inherit`, a task of the application and a thread
        // that is no task have no session. Neither has a task that such a thread spawns.
        let spawned = a.in_context(async { tokio::spawn(async { line("spawned") }).await }).await;
        spawned.expect("task");
        tokio::spawn(inherit(async { line("application task") })).await.expect("task");
        let runtime = tokio::runtime::Handle::current();
        let callback = std::thread::spawn(move || {
            line("callback thread");
            runtime.spawn(inherit(async { line("task of a callback thread") }))
        });
        bounded(callback.join().expect("thread")).await.expect("task");
        // A record of the process keeps its own route.
        telemetry.log(LogRecord {
            severity: Severity::Warn,
            source: LogSource::Sdk,
            body: "process".into(),
            logger: None,
            function: None,
            file: None,
            line: None,
            timestamp_ns: None,
            span_id: None,
        });

        bounded(telemetry.flush()).await;
        let expected = [
            ("a.livekit.cloud", vec!["a: Failed to decrypt data packet from a-alice", "a: first"]),
            (
                "b.livekit.cloud",
                vec!["b: Failed to decrypt data packet from b-alice", "b: first", "process"],
            ),
        ];
        let expected: BTreeMap<String, Vec<String>> = expected
            .into_iter()
            .map(|(host, bodies)| {
                (host.to_owned(), bodies.into_iter().map(str::to_owned).collect())
            })
            .collect();
        assert_eq!(bodies_by_host(&transport), expected);
    }

    /// A task of a task of a room reports to the project of that room.
    #[tokio::test(start_paused = true)]
    async fn a_task_that_inherits_reports_under_the_session_of_its_caller() {
        let transport = FakeTransport::scripted([]);
        let telemetry = start_cloud(test_config(), transport.clone());
        let (a, b) = (telemetry.begin_scope(), telemetry.begin_scope());
        a.set_server("wss://a.livekit.cloud", &granted(3600));
        b.set_server("wss://b.livekit.cloud", &granted(3601));

        let tasks = |room: &'static str| async move {
            let inner = inherit(async move { line(&format!("{room}: task of a task")) });
            let outer = tokio::spawn(inherit(async move {
                line(&format!("{room}: task"));
                tokio::spawn(inner).await
            }));
            outer.await.expect("outer task").expect("inner task");
        };
        tokio::join!(a.in_context(tasks("a")), b.in_context(tasks("b")));

        bounded(telemetry.flush()).await;
        let expected = [
            ("a.livekit.cloud", vec!["a: task", "a: task of a task"]),
            ("b.livekit.cloud", vec!["b: task", "b: task of a task"]),
        ];
        let expected: BTreeMap<String, Vec<String>> = expected
            .into_iter()
            .map(|(host, bodies)| {
                (host.to_owned(), bodies.into_iter().map(str::to_owned).collect())
            })
            .collect();
        assert_eq!(bodies_by_host(&transport), expected);
    }

    /// Counts how often it is formatted.
    struct Counted<'a>(&'a Cell<u32>);

    impl fmt::Display for Counted<'_> {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            self.0.set(self.0.get() + 1);
            f.write_str("boom")
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_line_is_formatted_only_for_a_session_that_takes_it() {
        let telemetry = start_cloud(test_config(), FakeTransport::scripted([]));
        let (cloud, hosted) = (telemetry.begin_scope(), telemetry.begin_scope());
        cloud.set_server("wss://a.livekit.cloud", &granted(3600));
        hosted.set_server("wss://sfu.example.com", &granted(3601));
        let formatted = Cell::new(0);
        let report = |severity| {
            log(severity, "livekit::room", None, None, format_args!("{}", Counted(&formatted)))
        };
        let disabled = || telemetry.stats().dropped_disabled;

        report(Severity::Warn);
        hosted.in_context(async { report(Severity::Error) }).await;
        cloud.in_context(async { report(Severity::Info) }).await;
        assert_eq!(
            (formatted.get(), disabled()),
            (0, 1),
            "no session, no project, below the level"
        );

        cloud.in_context(async { report(Severity::Warn) }).await;
        assert_eq!(formatted.get(), 1, "the session took the line");

        let (stopped, exporter) = Telemetry::new(test_config(), FakeTransport::scripted([]));
        let late = stopped.begin_scope();
        late.set_server("wss://a.livekit.cloud", &granted(3602));
        drop(exporter);
        late.in_context(async { report(Severity::Error) }).await;
        assert_eq!(formatted.get(), 1, "a stopped pipeline takes no line");

        telemetry.shared.revoke();
        cloud.in_context(async { report(Severity::Error) }).await;
        assert_eq!(formatted.get(), 1, "an opt-out ends it");
    }

    /// A session lives no longer than the work that runs in its context.
    #[tokio::test]
    async fn the_context_releases_its_session_with_its_future() {
        let telemetry = start_cloud(test_config(), FakeTransport::scripted([]));
        let session = telemetry.begin_scope();
        let state = std::sync::Arc::downgrade(&session.state);

        // The work of the room starts a task that never ends by itself.
        let (started, task) = tokio::sync::oneshot::channel();
        let work = tokio::spawn(session.in_context(async move {
            let _ = started.send(tokio::spawn(inherit(std::future::pending::<()>())));
            std::future::pending::<()>().await
        }));
        drop(session);
        let task = bounded(task).await.expect("the work started its task");
        assert!(state.upgrade().is_some(), "the work and its task hold the session");

        work.abort();
        assert!(bounded(work).await.expect_err("cancelled").is_cancelled());
        assert!(state.upgrade().is_some(), "the task still holds the session");
        task.abort();
        assert!(bounded(task).await.expect_err("cancelled").is_cancelled());
        assert!(state.upgrade().is_none(), "the cancelled work and task released it");
    }
}
