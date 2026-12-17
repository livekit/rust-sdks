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
//! inside [`Scope::in_context`], and [`log`] files each line of that work under the session of
//! the room. The session decides where the line goes: to the project of its room, or nowhere
//! when that room reports nothing.
//!
//! A line outside a session has no owner, and [`log`] does not report it. It never goes to the
//! project of another room.
//!
//! A caller that receives a session from someone else, and cannot know that the session belongs
//! to its work, runs the work inside [`Scope::in_context_of`]. A line of that work is reported
//! only while the session reports for the connection that the work serves. A dial of that
//! connection names the token that it sends with [`with_token`](crate::context::with_token).
//!
//! The application and telemetry each format a line for themselves. A value whose text must
//! stay on the device asks [`is_reporting`] which of the two reads it.
//!
//! A caller that also gives the line to the logger of the application asks [`admits`] first,
//! so the arguments of a line that neither takes are not evaluated:
//!
//! ```
//! use livekit_telemetry::{context, Severity};
//!
//! let mut evaluated = 0;
//! let application = false; // What the logger of the application answers.
//! let reported = context::admits(Severity::Warn);
//! if application || reported {
//!     evaluated += 1;
//!     let line = format_args!("attempt {evaluated} failed");
//!     if application {
//!         context::for_application(|| println!("{line}"));
//!     }
//!     if reported {
//!         context::log(Severity::Warn, module_path!(), Some(file!()), Some(line!()), line);
//!     }
//! }
//! // This thread works for no session, and the application skipped the line.
//! assert_eq!(evaluated, 0);
//! ```

use std::{cell::Cell, fmt, future::Future};

use crate::{cache::logged_after, LogRecord, Scope, Severity};

tokio::task_local! {
    static SESSION: Session;
}

/// What a task works for: a session and, for [`Scope::in_context_of`], the one connection of
/// that session that the task serves.
struct Session {
    scope: Scope,
    connection: Option<Connection>,
}

/// The server and the token of a connection, as its owner gave them to `Scope::set_server`.
struct Connection {
    url: String,
    token: String,
}

thread_local! {
    /// Whether this thread formats a line for telemetry at this moment.
    static REPORTING: Cell<bool> = const { Cell::new(false) };
}

/// Whether the current thread formats a [`log`] line for telemetry at this moment.
///
/// A value whose text must stay on the device, such as what a server answered, asks this when
/// it is formatted, and writes a placeholder when the answer is `true`. The logger of the
/// application formats the same line outside [`log`], and reads the text.
///
/// ```
/// use std::fmt;
///
/// struct ServerAnswer(&'static str);
///
/// impl fmt::Display for ServerAnswer {
///     fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
///         let reported = livekit_telemetry::context::is_reporting();
///         f.write_str(if reported { "<redacted>" } else { self.0 })
///     }
/// }
///
/// assert_eq!(ServerAnswer("no permissions").to_string(), "no permissions");
/// ```
pub fn is_reporting() -> bool {
    REPORTING.get()
}

/// Holds [`is_reporting`] at one answer until it drops, then restores what it replaced. It
/// also drops when the formatting of a line unwinds.
struct Reporting {
    before: bool,
}

impl Reporting {
    fn hold(reporting: bool) -> Self {
        Self { before: REPORTING.replace(reporting) }
    }
}

impl Drop for Reporting {
    fn drop(&mut self) {
        REPORTING.set(self.before);
    }
}

impl Scope {
    /// Runs `future` with this session as the context of its task: a [`log`] line from `future`
    /// is filed under this session.
    ///
    /// A task that `future` spawns starts with no context.
    pub fn in_context<F: Future>(&self, future: F) -> impl Future<Output = F::Output> {
        SESSION.scope(Session { scope: self.clone(), connection: None }, future)
    }

    /// Runs `future`, the work of the connection to `url` with `token`, like
    /// [`in_context`](Self::in_context). A [`log`] line from `future` is filed under this
    /// session only while the session reports for that connection: while `url` and `token` are
    /// the pair that [`set_server`](Self::set_server) last received.
    ///
    /// For a caller that did not make this session and cannot know that it belongs to the
    /// connection. A line is not reported before the first `set_server`, after a `set_server`
    /// with another server or another token, or after
    /// [`disconnected`](Self::disconnected). The session is asked for each line, so a session
    /// that changes its server stops the lines of this work, and a session that changes back
    /// resumes them. A server change of the session waits for a line that is being queued, so
    /// no line follows the session to another project.
    ///
    /// A `url` with no host names no server. The session keeps the project that it had, and
    /// the work of the connection to that `url` is not reported. A `set_server` after
    /// `disconnected`, such as a late token refresh, does not resume the lines. The next
    /// `lk.connect` span of the session does.
    ///
    /// A connection can replace its token, and then dials with the new one. The work wraps
    /// each such dial in [`with_token`].
    ///
    /// ```
    /// # use livekit_telemetry::{context, Scope, Severity};
    /// # async fn connect(url: &str, token: &str) {}
    /// async fn connect_for(session: &Scope, url: &str, token: &str) {
    ///     // Reported only when `session` is the session of this server and this token.
    ///     session.in_context_of(url, token, connect(url, token)).await
    /// }
    /// ```
    pub fn in_context_of<F: Future>(
        &self,
        url: &str,
        token: &str,
        future: F,
    ) -> impl Future<Output = F::Output> {
        let connection = Connection { url: url.to_owned(), token: token.to_owned() };
        SESSION.scope(Session { scope: self.clone(), connection: Some(connection) }, future)
    }
}

/// Runs `dial`, a dial of the connection of the current task that sends `token`.
///
/// A connection can replace its token between two dials, as with a token that the server
/// refreshed. Inside [`Scope::in_context_of`], a [`fn@log`] line from `dial` is filed under the
/// session only while the session reports for the server of that work and `token`: the
/// credential that the dial sends, and not the token that the work began with. Elsewhere,
/// `dial` runs as it is: the owner of a session ([`Scope::in_context`]) reports its lines
/// whatever the token, and a task with no session reports none.
///
/// ```
/// # use livekit_telemetry::{context, Scope};
/// # async fn dial(url: &str, token: &str) {}
/// # fn refreshed_token() -> String { String::new() }
/// async fn resume_for(session: &Scope, url: &str, token: &str) {
///     let work = async {
///         // The connection may hold a newer token by now.
///         let token = refreshed_token();
///         context::with_token(&token, dial(url, &token)).await
///     };
///     session.in_context_of(url, token, work).await
/// }
/// ```
pub fn with_token<F: Future>(token: &str, dial: F) -> impl Future<Output = F::Output> {
    let token = token.to_owned();
    async move {
        // Read on the task that runs the dial, which is the task that has the session.
        let of_dial = SESSION.try_with(|session| {
            let Connection { url, .. } = session.connection.as_ref()?;
            let connection = Connection { url: url.clone(), token };
            Some(Session { scope: session.scope.clone(), connection: Some(connection) })
        });
        match of_dial {
            Ok(Some(session)) => SESSION.scope(session, dial).await,
            _ => dial.await,
        }
    }
}

/// Runs `hand_over`, which gives a line to the logger of the application, with
/// [`is_reporting`] at `false`.
///
/// A line can be logged while telemetry formats another line, from the `Display` of a value of
/// that line. The application then still reads the inner line in full.
pub fn for_application<R>(hand_over: impl FnOnce() -> R) -> R {
    let _local = Reporting::hold(false);
    hand_over()
}

/// Whether [`log`] takes a line of `severity` from the current task at this moment.
///
/// A caller asks before it evaluates the arguments of a line, and skips them when nothing else
/// takes the line either. [`log`] decides again when it runs, so a line that an opt-out
/// overtakes is not reported.
///
/// The answer is `false` without a session, while the session does not report for the
/// connection of the task ([`Scope::in_context_of`]), below the log level of the pipeline,
/// after an opt-out, once the pipeline of the session stopped, and when the project of the
/// session receives nothing. The last case counts the line as dropped, so a caller that got
/// `false` does not call [`log`] for that line.
pub fn admits(severity: Severity) -> bool {
    SESSION.try_with(|session| session.admits_log(severity)).unwrap_or(false)
}

impl Session {
    /// Whether the session reports for the connection of this task. A task with no connection
    /// is the work of the owner of the session.
    fn owns_connection(&self) -> bool {
        let Some(Connection { url, token }) = &self.connection else { return true };
        self.scope.state.reports_for(url, token)
    }

    /// Whether the session takes a log line of `severity` from this task at this moment.
    fn admits_log(&self, severity: Severity) -> bool {
        let scope = &self.scope;
        self.owns_connection()
            && scope.is_live()
            && scope.telemetry.admits_log(severity, &scope.state)
    }

    /// Queues `record` under the session. For the work of a connection, the session is asked
    /// again under the lock that a server change holds: the session cannot leave the connection
    /// between the answer and the moment the record takes its project.
    ///
    /// The pipeline can warn while it queues the record, about a full queue or a flood. Those
    /// warnings wait until the lock is released: the logger of the host may log through this
    /// context again or give the session a server, and both take that lock.
    fn log(&self, record: LogRecord) {
        if self.connection.is_none() {
            return self.scope.log(record);
        }
        logged_after(|| {
            let state = &self.scope.state;
            let _transition = state.transition.lock().unwrap_or_else(|e| e.into_inner());
            if self.owns_connection() {
                self.scope.log(record);
            }
        })
    }
}

/// A warning or an error that a LiveKit Rust crate logged, as a [`LogRecord::core`] record under
/// the session of the current task. The crates call this next to their `log` macro, so the
/// record does not depend on the logger of the application.
///
/// Without a session, the line is not reported. `body` is formatted only when the session
/// takes the line: not while the session does not report for the connection of the task
/// ([`Scope::in_context_of`]), when the line is below the log level of the pipeline, after an
/// opt-out, once the pipeline of the session stopped, or when the project of the session
/// receives nothing. [`is_reporting`] is `true` while `body` is formatted.
pub fn log(
    severity: Severity,
    logger: &str,
    file: Option<&str>,
    line: Option<u32>,
    body: fmt::Arguments<'_>,
) {
    // Outside a task, or in a task with no session, there is nothing to do.
    let _ = SESSION.try_with(|session| {
        if session.admits_log(severity) {
            let record = {
                let _reporting = Reporting::hold(true);
                LogRecord::core(severity, logger, file, line, body)
            };
            session.log(record);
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
        // An upload of spans has no log record.
        for request in transport.sent().into_iter().filter(|r| r.url.contains("/logs/")) {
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
        // A task that a room spawns, a task of the application and a thread that is no task
        // have no session.
        let spawned = a.in_context(async { tokio::spawn(async { line("spawned") }).await }).await;
        spawned.expect("task");
        tokio::spawn(async { line("application task") }).await.expect("task");
        std::thread::spawn(|| line("callback thread")).join().expect("thread");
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

    /// [`admits`] answers for the session of the task what [`log`] then does. `log` decides
    /// again, so an opt-out between the two ends the line before it is formatted.
    #[tokio::test(start_paused = true)]
    async fn admits_answers_before_the_arguments_of_a_line_are_read() {
        let telemetry = start_cloud(test_config(), FakeTransport::scripted([]));
        let (cloud, hosted) = (telemetry.begin_scope(), telemetry.begin_scope());
        cloud.set_server("wss://a.livekit.cloud", &granted(3600));
        hosted.set_server("wss://sfu.example.com", &granted(3601));
        let disabled = || telemetry.stats().dropped_disabled;

        assert!(!admits(Severity::Error), "no session");
        assert!(!hosted.in_context(async { admits(Severity::Error) }).await, "no project");
        assert_eq!(disabled(), 1, "the line of the room with no project is counted once");
        assert!(!cloud.in_context(async { admits(Severity::Info) }).await, "below the level");
        assert!(cloud.in_context(async { admits(Severity::Warn) }).await);
        assert_eq!(disabled(), 1);

        let (stopped, exporter) = Telemetry::new(test_config(), FakeTransport::scripted([]));
        let late = stopped.begin_scope();
        late.set_server("wss://a.livekit.cloud", &granted(3602));
        drop(exporter);
        assert!(!late.in_context(async { admits(Severity::Error) }).await, "a stopped pipeline");

        let formatted = Cell::new(0);
        cloud
            .in_context(async {
                assert!(admits(Severity::Error));
                telemetry.shared.revoke();
                let line = format_args!("{}", Counted(&formatted));
                log(Severity::Error, "livekit::room", None, None, line);
                assert!(!admits(Severity::Error), "an opt-out ends it");
            })
            .await;
        assert_eq!(formatted.get(), 0, "the opt-out overtook the line");
    }

    /// An opt-out that takes effect while telemetry formats a line: the line is built, and it
    /// does not leave the device.
    #[tokio::test(start_paused = true)]
    async fn a_line_that_an_opt_out_overtakes_is_not_uploaded() {
        struct OptsOut<'a>(&'a Telemetry);

        impl fmt::Display for OptsOut<'_> {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.shared.revoke();
                f.write_str("too late")
            }
        }

        let transport = FakeTransport::scripted([]);
        let telemetry = start_cloud(test_config(), transport.clone());
        let cloud = telemetry.begin_scope();
        cloud.set_server("wss://a.livekit.cloud", &granted(3600));
        cloud
            .in_context(async {
                line("before");
                let late = format_args!("{}", OptsOut(&telemetry));
                log(Severity::Error, "livekit::room", None, None, late);
            })
            .await;
        assert!(!is_reporting());
        bounded(telemetry.shared.purge()).await;
        assert_eq!(bodies_by_host(&transport), BTreeMap::new(), "nothing left the device");
    }

    /// A value that panics while telemetry formats its line ends the report of that line: the
    /// application reads the next value in full, and the next line is reported.
    #[tokio::test(start_paused = true)]
    async fn a_report_that_unwinds_is_over() {
        struct Panics;

        impl fmt::Display for Panics {
            fn fmt(&self, _: &mut fmt::Formatter<'_>) -> fmt::Result {
                assert!(is_reporting());
                panic!("this value cannot be formatted")
            }
        }

        let transport = FakeTransport::scripted([]);
        let telemetry = start_cloud(test_config(), transport.clone());
        let cloud = telemetry.begin_scope();
        cloud.set_server("wss://a.livekit.cloud", &granted(3600));
        let seen = Cell::new(Vec::new());
        cloud
            .in_context(async {
                let unwound = std::panic::catch_unwind(|| {
                    log(Severity::Warn, "livekit::room", None, None, format_args!("{Panics}"))
                });
                assert!(unwound.is_err(), "the formatting panicked");
                assert!(!is_reporting(), "the report ended with the unwind");
                assert_eq!(Answer(&seen).to_string(), "no permissions");
                line("after");
            })
            .await;

        bounded(telemetry.flush()).await;
        let expected = BTreeMap::from([("a.livekit.cloud".to_owned(), vec!["after".to_owned()])]);
        assert_eq!(bodies_by_host(&transport), expected, "the session still reports");
    }

    /// Reads [`is_reporting`] each time it is formatted.
    struct Answer<'a>(&'a Cell<Vec<bool>>);

    impl fmt::Display for Answer<'_> {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            let mut seen = self.0.take();
            seen.push(is_reporting());
            self.0.set(seen);
            f.write_str(if is_reporting() { "<redacted>" } else { "no permissions" })
        }
    }

    /// A line with the answer of a server: the application reads the answer, and the record
    /// that the project of the room receives has the placeholder.
    #[tokio::test(start_paused = true)]
    async fn a_value_knows_when_telemetry_formats_its_line() {
        let transport = FakeTransport::scripted([]);
        let telemetry = start_cloud(test_config(), transport.clone());
        let (cloud, hosted) = (telemetry.begin_scope(), telemetry.begin_scope());
        cloud.set_server("wss://a.livekit.cloud", &granted(3600));
        hosted.set_server("wss://sfu.example.com", &granted(3601));
        let seen = Cell::new(Vec::new());
        let refused = || {
            let line = format_args!("refused: {}", Answer(&seen));
            log(Severity::Warn, "livekit::room", None, None, line)
        };

        // The application formats the line outside `log`.
        assert_eq!(format!("refused: {}", Answer(&seen)), "refused: no permissions");
        // No session and no project: nothing formats the line.
        refused();
        hosted.in_context(async { refused() }).await;
        assert_eq!(seen.take(), [false], "only the application read the answer");

        cloud.in_context(async { refused() }).await;
        assert_eq!(seen.take(), [true], "telemetry formatted its copy");
        assert!(!is_reporting(), "the report is over");
        assert_eq!(Answer(&seen).to_string(), "no permissions", "the application reads it again");

        bounded(telemetry.flush()).await;
        let expected = BTreeMap::from([(
            "a.livekit.cloud".to_owned(),
            vec!["refused: <redacted>".to_owned()],
        )]);
        assert_eq!(bodies_by_host(&transport), expected);
    }

    /// A line that is logged while another line is formatted for telemetry keeps the answer of
    /// [`is_reporting`] for the rest of the outer line.
    #[tokio::test(start_paused = true)]
    async fn a_nested_report_restores_the_outer_one() {
        struct Nested<'a>(&'a Cell<Vec<bool>>);

        impl fmt::Display for Nested<'_> {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                line("inner");
                let mut seen = self.0.take();
                seen.push(is_reporting());
                self.0.set(seen);
                f.write_str("outer")
            }
        }

        let telemetry = start_cloud(test_config(), FakeTransport::scripted([]));
        let cloud = telemetry.begin_scope();
        cloud.set_server("wss://a.livekit.cloud", &granted(3600));
        let seen = Cell::new(Vec::new());
        cloud
            .in_context(async {
                log(Severity::Warn, "livekit::room", None, None, format_args!("{}", Nested(&seen)))
            })
            .await;
        assert_eq!(seen.take(), [true], "still the report of the outer line");
        assert!(!is_reporting());
    }

    /// A line that is given to the application while telemetry formats another line: the
    /// application reads its values in full, and the outer report goes on.
    #[tokio::test(start_paused = true)]
    async fn the_application_reads_a_line_in_full_inside_a_report() {
        struct Nested<'a>(&'a Cell<Vec<bool>>, &'a Cell<String>);

        impl fmt::Display for Nested<'_> {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.1.set(for_application(|| format!("inner: {}", Answer(self.0))));
                write!(f, "outer: {}", Answer(self.0))
            }
        }

        let transport = FakeTransport::scripted([]);
        let telemetry = start_cloud(test_config(), transport.clone());
        let cloud = telemetry.begin_scope();
        cloud.set_server("wss://a.livekit.cloud", &granted(3600));
        let (seen, application) = (Cell::new(Vec::new()), Cell::new(String::new()));
        cloud
            .in_context(async {
                let outer = format_args!("{}", Nested(&seen, &application));
                log(Severity::Warn, "livekit::room", None, None, outer)
            })
            .await;
        assert_eq!(seen.take(), [false, true], "the application, then the outer report");
        assert_eq!(application.take(), "inner: no permissions");
        assert!(!is_reporting());

        bounded(telemetry.flush()).await;
        let expected =
            BTreeMap::from([("a.livekit.cloud".to_owned(), vec!["outer: <redacted>".to_owned()])]);
        assert_eq!(bodies_by_host(&transport), expected);
    }

    /// The log bodies that each host received, each with the trace id of its record.
    fn traced_bodies(transport: &FakeTransport) -> BTreeMap<String, Vec<(String, String)>> {
        let mut by_host: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
        for request in transport.sent() {
            let host = request.url.split('/').nth(2).expect("an absolute URL").to_owned();
            for record in records(&request) {
                let trace = record.trace_id.iter().map(|byte| format!("{byte:02x}")).collect();
                match record.body.and_then(|body| body.value) {
                    Some(Value::StringValue(body)) => {
                        by_host.entry(host.clone()).or_default().push((body, trace))
                    }
                    other => panic!("not a text body: {other:?}"),
                }
            }
        }
        by_host
    }

    /// The work of a connection runs with a session that someone else made. Its lines are
    /// reported only while that session reports for the server and the token of the
    /// connection, and then in the trace of that session, to the project of that server.
    #[tokio::test(start_paused = true)]
    async fn a_line_of_a_connection_needs_the_session_of_that_connection() {
        const A: &str = "wss://a.livekit.cloud";
        const B: &str = "wss://b.livekit.cloud";
        const HOSTED: &str = "wss://sfu.example.com";

        let transport = FakeTransport::scripted([]);
        let telemetry = start_cloud(test_config(), transport.clone());
        let (room_1, room_2, other) = (granted(3600), granted(3601), granted(3602));
        let session = telemetry.begin_scope();
        let formatted = Cell::new(0);
        let work = |url: &'static str, token: &str, body: &'static str| {
            let line = async {
                let reported = admits(Severity::Warn);
                let counted = Counted(&formatted);
                log(Severity::Warn, "livekit_signaling", None, None, format_args!("{counted}"));
                self::line(body);
                reported
            };
            session.in_context_of(url, token, line)
        };

        assert!(!work(A, &room_1, "before the session has a server").await);
        session.set_server(A, &room_1);
        assert!(work(A, &room_1, "a: room 1").await);
        assert_eq!(formatted.get(), 1);
        // The session of room 1 of project A, given to the work of four other connections.
        assert!(!work(HOSTED, &room_1, "a self-hosted server").await);
        assert!(!work(B, &other, "another project").await);
        assert!(!work(B, &room_1, "another project, the token of the session").await);
        assert!(!work(A, &room_2, "another room of the project").await);
        assert_eq!(formatted.get(), 1, "a line that is not reported is not formatted");
        assert_eq!(telemetry.stats().dropped_disabled, 0, "and it met no project that is off");

        // The owner moves the session to another project, and then back.
        session.set_server(B, &other);
        assert!(!work(A, &room_1, "a: the session left").await);
        assert!(work(B, &other, "b: the connection of the session").await);
        session.set_server(A, &room_1);
        assert!(work(A, &room_1, "a: the session is back").await);
        // A refreshed token is a new pair: the work of the old token waits for nothing.
        session.set_server(A, &room_2);
        assert!(!work(A, &room_1, "the token before the refresh").await);
        assert!(work(A, &room_2, "a: the refreshed token").await);
        session.disconnected(crate::DisconnectReason::ClientInitiated);
        assert!(!work(A, &room_2, "after the disconnect").await);
        assert_eq!(formatted.get(), 4, "one for each line that was reported");

        bounded(telemetry.flush()).await;
        let trace = session.trace_id();
        let lines = |bodies: &[&str]| -> Vec<(String, String)> {
            bodies.iter().map(|body| ((*body).to_owned(), trace.clone())).collect()
        };
        let mut received = traced_bodies(&transport);
        received.values_mut().for_each(|lines| lines.retain(|(body, _)| body != "boom"));
        // The last record of project A is the session's own.
        let of_a = [
            "a: room 1",
            "a: the session is back",
            "a: the refreshed token",
            "disconnected: client_initiated",
        ];
        let expected = BTreeMap::from([
            ("a.livekit.cloud".to_owned(), lines(&of_a)),
            ("b.livekit.cloud".to_owned(), lines(&["b: the connection of the session"])),
        ]);
        assert_eq!(received, expected);
    }

    /// The owner of a session moves it to another project while telemetry formats a line of a
    /// connection. The line is built for the old project, and it goes to no project.
    #[tokio::test(start_paused = true)]
    async fn a_line_does_not_follow_its_session_to_another_project() {
        struct Moves<'a>(&'a Scope, &'a str);

        impl fmt::Display for Moves<'_> {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.set_server("wss://b.livekit.cloud", self.1);
                f.write_str("a line of the connection to a")
            }
        }

        let transport = FakeTransport::scripted([]);
        let telemetry = start_cloud(test_config(), transport.clone());
        let (token_a, token_b) = (granted(3600), granted(3601));
        let session = telemetry.begin_scope();
        session.set_server("wss://a.livekit.cloud", &token_a);
        let work = async {
            assert!(admits(Severity::Warn));
            let late = format_args!("{}", Moves(&session, &token_b));
            log(Severity::Warn, "livekit_signaling", None, None, late);
        };
        session.in_context_of("wss://a.livekit.cloud", &token_a, work).await;
        // The session itself still reports, to its new project.
        session.in_context(async { line("b: the owner") }).await;

        bounded(telemetry.flush()).await;
        let expected =
            BTreeMap::from([("b.livekit.cloud".to_owned(), vec!["b: the owner".to_owned()])]);
        assert_eq!(bodies_by_host(&transport), expected);
    }

    /// The owner of a session that reports to a project gives it a URL with no host. That URL
    /// names no server, so the session keeps the route of the project. The connection to that
    /// URL is not a connection to the project, and none of its lines goes there. The same
    /// holds for a session whose first URL has no host: no line waits for its first project.
    #[tokio::test(start_paused = true)]
    async fn a_url_with_no_host_does_not_report_to_the_project_before_it() {
        const A: &str = "wss://a.livekit.cloud";
        const NO_HOST: &str = "wss://";

        let transport = FakeTransport::scripted([]);
        let telemetry = start_cloud(test_config(), transport.clone());
        let (token, other) = (granted(3600), granted(3601));
        let (session, fresh) = (telemetry.begin_scope(), telemetry.begin_scope());
        let work = |session: &Scope, url: &'static str, token: &str, body: &'static str| {
            let line = async move {
                let reported = admits(Severity::Warn);
                self::line(body);
                reported
            };
            session.in_context_of(url, token, line)
        };

        session.set_server(A, &token);
        assert!(work(&session, A, &token, "a: the connection of the session").await);
        session.set_server(NO_HOST, &token);
        assert!(!work(&session, NO_HOST, &token, "no host, after project a").await);
        assert!(!work(&session, A, &token, "the connection that the session left").await);
        // The session is still the session of its owner, on the route that it had.
        session.in_context(async { line("a: the owner") }).await;

        fresh.set_server(NO_HOST, &other);
        assert!(!work(&fresh, NO_HOST, &other, "no host, before project a").await);
        fresh.set_server(A, &other);
        assert!(work(&fresh, A, &other, "a: the second session").await);
        // A URL that is no URL at all.
        fresh.set_server("not a url", &other);
        assert!(!work(&fresh, "not a url", &other, "no url").await);

        bounded(telemetry.flush()).await;
        let of_a = ["a: the connection of the session", "a: the owner", "a: the second session"];
        let expected =
            BTreeMap::from([("a.livekit.cloud".to_owned(), of_a.map(str::to_owned).to_vec())]);
        assert_eq!(bodies_by_host(&transport), expected);
    }

    /// A token refresh that arrives after the disconnect gives the session a server again. The
    /// session is not back in its call, and the work of a connection is not reported, with the
    /// late pair or with the pair of the call. The next connect of the session is a new call.
    #[tokio::test(start_paused = true)]
    async fn a_server_after_the_disconnect_does_not_report_for_a_connection() {
        const A: &str = "wss://a.livekit.cloud";

        let transport = FakeTransport::scripted([]);
        let telemetry = start_cloud(test_config(), transport.clone());
        let (token, refreshed) = (granted(3600), granted(3601));
        let session = telemetry.begin_scope();
        let work = |token: &str, body: &'static str| {
            let line = async move {
                let reported = admits(Severity::Warn);
                self::line(body);
                reported
            };
            session.in_context_of(A, token, line)
        };

        session.set_server(A, &token);
        assert!(work(&token, "a: in the call").await);
        session.disconnected(crate::DisconnectReason::ClientInitiated);
        assert!(!work(&token, "after the disconnect").await);
        session.set_server(A, &refreshed);
        assert!(!work(&refreshed, "the late refresh").await);
        session.set_server(A, &token);
        assert!(!work(&token, "the pair of the call, again").await);

        session.start(crate::SpanName::Connect, None).end(crate::SpanOutcome::Ok, None);
        assert!(!work(&refreshed, "another token than the session has").await);
        assert!(work(&token, "a: the next call").await);

        bounded(telemetry.flush()).await;
        let mut received = bodies_by_host(&transport);
        // The record of the disconnect is the session's own.
        received.values_mut().for_each(|bodies| bodies.retain(|b| !b.starts_with("disconnected")));
        let of_a = ["a: in the call", "a: the next call"];
        let expected =
            BTreeMap::from([("a.livekit.cloud".to_owned(), of_a.map(str::to_owned).to_vec())]);
        assert_eq!(received, expected);
    }

    /// A connection replaced its token, and its work dials with the new one. The lines of the
    /// dial are reported while the session has the token of the dial, whatever token the work
    /// began with. Outside the dial, the token of the work counts again.
    #[tokio::test(start_paused = true)]
    async fn a_dial_reports_under_the_session_of_the_token_that_it_sends() {
        const A: &str = "wss://a.livekit.cloud";

        let transport = FakeTransport::scripted([]);
        let telemetry = start_cloud(test_config(), transport.clone());
        let (before, refreshed, other) = (granted(3600), granted(3601), granted(3602));
        let session = telemetry.begin_scope();
        let dial = |body: &'static str| async move {
            let reported = admits(Severity::Warn);
            line(body);
            reported
        };

        // The owner of the session already has the refreshed token.
        session.set_server(A, &refreshed);
        let stale_work = async {
            assert!(!dial("before the dial, with the token of the work").await);
            assert!(with_token(&refreshed, dial("a: the dial with the refreshed token")).await);
            assert!(!with_token(&other, dial("a dial with another token")).await);
            assert!(!dial("after the dial").await, "the token of the work counts again");
        };
        session.in_context_of(A, &before, stale_work).await;

        // The owner of the session still has the token before the refresh.
        session.set_server(A, &before);
        let current_work = async {
            assert!(dial("a: before the dial").await);
            assert!(!with_token(&refreshed, dial("a dial that the session cannot know")).await);
        };
        session.in_context_of(A, &before, current_work).await;

        // The owner of a session reports its lines whatever a dial sends, and a task with no
        // session reports none.
        assert!(session.in_context(with_token(&other, dial("a: the owner"))).await);
        assert!(!with_token(&before, dial("no session")).await);

        bounded(telemetry.flush()).await;
        let of_a = ["a: before the dial", "a: the dial with the refreshed token", "a: the owner"];
        let expected =
            BTreeMap::from([("a.livekit.cloud".to_owned(), of_a.map(str::to_owned).to_vec())]);
        assert_eq!(bodies_by_host(&transport), expected);
    }

    /// The pipeline warns about a full queue and about a flood while it queues a line of a
    /// connection. Both warnings reach the logger of the host once the session transition lock
    /// is released. This logger calls back into the session: it gives the session its server
    /// and logs a line of the connection, and both take that lock.
    #[tokio::test(start_paused = true)]
    async fn a_pipeline_warning_reaches_the_host_logger_outside_the_transition() {
        const A: &str = "wss://a.livekit.cloud";

        crate::test_log::capture();
        let config =
            crate::TelemetryConfig { max_queue_size: 1, max_events_per_10min: 3, ..test_config() };
        let telemetry = start_cloud(config, FakeTransport::scripted([]));
        let token = granted(3600);
        let session = telemetry.begin_scope();
        session.set_server(A, &token);
        crate::test_log::take();

        let reentered = std::rc::Rc::new(Cell::new(0));
        crate::test_log::mark_while({
            let (session, token, reentered) = (session.clone(), token.clone(), reentered.clone());
            move || {
                let held = session.state.transition.try_lock().is_err();
                // Under the lock, the calls below would wait for their own thread.
                if !held && reentered.replace(reentered.get() + 1) == 0 {
                    session.set_server(A, &token);
                    line("from the logger of the host");
                }
                held
            }
        });
        let work = async {
            for body in ["first", "second", "third", "fourth"] {
                line(body);
            }
        };
        session.in_context_of(A, &token, work).await;
        // The logger lets go of the session.
        crate::test_log::mark_while(|| false);

        let lines = crate::test_log::take();
        assert!(lines.iter().any(|l| l.contains("queue full")), "{lines:?}");
        assert!(lines.iter().any(|l| l.contains("flood")), "{lines:?}");
        assert!(lines.iter().all(|l| !l.starts_with("held: ")), "{lines:?}");
        assert!(reentered.get() >= 1, "the logger called back into the session");
    }

    /// A session lives no longer than the work that runs in its context.
    #[tokio::test]
    async fn the_context_releases_its_session_with_its_future() {
        let telemetry = start_cloud(test_config(), FakeTransport::scripted([]));
        let session = telemetry.begin_scope();
        let state = std::sync::Arc::downgrade(&session.state);

        let task = tokio::spawn(session.in_context(std::future::pending::<()>()));
        drop(session);
        assert!(state.upgrade().is_some(), "the work holds its session");

        task.abort();
        assert!(bounded(task).await.expect_err("cancelled").is_cancelled());
        assert!(state.upgrade().is_none(), "the cancelled work released it");

        // The same for the work of a connection.
        let session = telemetry.begin_scope();
        let state = std::sync::Arc::downgrade(&session.state);
        let work =
            session.in_context_of("wss://a.livekit.cloud", "t", std::future::pending::<()>());
        let task = tokio::spawn(work);
        drop(session);
        assert!(state.upgrade().is_some(), "the work holds its session");
        task.abort();
        assert!(bounded(task).await.expect_err("cancelled").is_cancelled());
        assert!(state.upgrade().is_none(), "the cancelled work released it");

        // And for a dial of that work, which holds the session a second time.
        let session = telemetry.begin_scope();
        let state = std::sync::Arc::downgrade(&session.state);
        let (started, dialing) = tokio::sync::oneshot::channel();
        let dial = with_token("refreshed", async {
            let _ = started.send(());
            std::future::pending::<()>().await
        });
        let task = tokio::spawn(session.in_context_of("wss://a.livekit.cloud", "t", dial));
        bounded(dialing).await.expect("the dial began");
        drop(session);
        assert!(state.upgrade().is_some(), "the dial holds its session");
        task.abort();
        assert!(bounded(task).await.expect_err("cancelled").is_cancelled());
        assert!(state.upgrade().is_none(), "the cancelled dial released it");
    }
}
