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

//! `warn!` and `error!` for this crate. Each takes a format string and its arguments, as the
//! `log` macro of the same name does, and not a `target:` or key-values.
//!
//! Without the `telemetry` feature, each one is that `log` macro. With the feature, the
//! application keeps its logger and gets a record with the same level, target, location and
//! text. The telemetry session of the current task also gets the line, whatever logger and
//! level the application uses, and reports it when it takes it: not below the log level of the
//! telemetry pipeline, not after an opt-out, and not for a project that receives nothing. A
//! session that the task got for one connection (`Scope::in_context_of`) takes a line only
//! while it is the session of that connection. A line from a task with no session is not
//! reported.
//!
//! The arguments of a line are evaluated once when the log level of the process admits the
//! line, as for a `log` macro, or when the session of the task takes it. They are not
//! evaluated when neither holds. Telemetry formats its copy of a line once, and no copy when
//! the session stops taking lines in between. The logger of the application formats the line
//! when and as often as it does for a `log` macro.
//!
//! What a server answered stays on the device: an error prints it as a [`ServerText`], which
//! telemetry reads as [`REDACTED`]. A region error prints its text as a [`RegionText`], which
//! telemetry reads without the detail of the parser.

use std::fmt;

/// What telemetry reads in place of a [`ServerText`].
pub(crate) const REDACTED: &str = "<redacted>";

/// What a server answered, as an error carries it. The application reads the text, in the
/// error and in the line that its logger receives. The copy of a line that telemetry formats
/// has [`REDACTED`] in its place.
///
/// A line must format the error itself, as in `warn!("refused: {err}")`. Text that is built
/// before the line, such as with `to_string`, is built for the application and has the answer.
pub(crate) struct ServerText<'a>(pub &'a str);

impl ServerText<'_> {
    /// Whether telemetry formats this text at this moment.
    fn reported() -> bool {
        #[cfg(feature = "telemetry")]
        return livekit_telemetry::context::is_reporting();
        #[cfg(not(feature = "telemetry"))]
        false
    }
}

impl fmt::Display for ServerText<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(if Self::reported() { REDACTED } else { self.0 })
    }
}

impl fmt::Debug for ServerText<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(if Self::reported() { REDACTED } else { self.0 }, f)
    }
}

/// Starts the text of a region error for a response that is no region list. The kind of the
/// fault and its position follow, in parentheses, and then the detail of the parser.
const MALFORMED_REGIONS: &str = "malformed region response (";

/// The text of a region error for a response that the parser refused with `error`: the kind of
/// the fault and its position, then the detail of the parser, which can quote the response.
pub(crate) fn malformed_regions(error: &serde_json::Error) -> String {
    use serde_json::error::Category;
    let kind = match error.classify() {
        Category::Io => "io",
        Category::Syntax => "syntax",
        Category::Data => "data",
        Category::Eof => "eof",
    };
    let (line, column) = (error.line(), error.column());
    format!("{MALFORMED_REGIONS}{kind} error at line {line} column {column}): {error}")
}

/// The text of a region error. The application reads all of it. Of a
/// [`malformed_regions`] text, telemetry reads the kind of the fault and its position, and not
/// the detail of the parser.
///
/// A line must format the error itself, as for a [`ServerText`].
pub(crate) struct RegionText<'a>(pub &'a str);

impl RegionText<'_> {
    /// What the current reader gets: the application all of it, telemetry no parser detail.
    fn read(&self) -> &str {
        let text = self.0;
        if !ServerText::reported() {
            return text;
        }
        let end = text.strip_prefix(MALFORMED_REGIONS).and_then(|rest| rest.find(')'));
        end.map_or(text, |end| &text[..=MALFORMED_REGIONS.len() + end])
    }
}

impl fmt::Display for RegionText<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.read())
    }
}

impl fmt::Debug for RegionText<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.read(), f)
    }
}

#[cfg(not(feature = "telemetry"))]
macro_rules! log_and_report {
    ($level:ident, $($arg:tt)+) => {
        log::log!(log::Level::$level, $($arg)+)
    };
}

// `local` is the condition that `log::log!` tests before it reads its arguments.
// `format_args!` then evaluates the arguments, once. The logger of the application gets the
// result as the one argument of its record, and telemetry formats it for its copy.
#[cfg(feature = "telemetry")]
macro_rules! log_and_report {
    ($level:ident, $($arg:tt)+) => {{
        let level = log::Level::$level;
        let local = level <= log::STATIC_MAX_LEVEL && level <= log::max_level();
        let reported = livekit_telemetry::context::admits(level.into());
        if local || reported {
            match format_args!($($arg)+) {
                line => {
                    if local {
                        livekit_telemetry::context::for_application(|| {
                            log::log!(level, "{}", line)
                        });
                    }
                    if reported {
                        livekit_telemetry::context::log(
                            level.into(),
                            module_path!(),
                            Some(file!()),
                            Some(line!()),
                            line,
                        );
                    }
                }
            }
        }
    }};
}

/// [`log::warn!`] for a format string and its arguments. With the `telemetry` feature, the
/// session of the current task also gets the line.
macro_rules! warn {
    ($($arg:tt)+) => {
        log_and_report!(Warn, $($arg)+)
    };
}

/// [`log::error!`] for a format string and its arguments. With the `telemetry` feature, the
/// session of the current task also gets the line.
macro_rules! error {
    ($($arg:tt)+) => {
        log_and_report!(Error, $($arg)+)
    };
}

/// [`tokio::spawn`] for a task of this crate. With the `telemetry` feature, the task runs in the
/// telemetry context of its caller, so its `warn!` and `error!` lines stay with that room. The
/// task does not keep the session of the room alive.
#[track_caller]
pub(crate) fn spawn<F>(future: F) -> tokio::task::JoinHandle<F::Output>
where
    F: std::future::Future + Send + 'static,
    F::Output: Send + 'static,
{
    #[cfg(feature = "telemetry")]
    return tokio::spawn(livekit_telemetry::context::inherit(future));
    #[cfg(not(feature = "telemetry"))]
    tokio::spawn(future)
}

/// [`spawn`] for a task of a connection that just dialed with `token`. With the `telemetry`
/// feature, the lines of the task are filed like the lines of that dial: under the session that
/// has `token`, and not under the token that the caller began with.
#[track_caller]
pub(crate) fn spawn_with_token<F>(token: &str, future: F) -> tokio::task::JoinHandle<F::Output>
where
    F: std::future::Future + Send + 'static,
    F::Output: Send + 'static,
{
    #[cfg(feature = "telemetry")]
    return spawn(livekit_telemetry::context::with_token(token, future));
    #[cfg(not(feature = "telemetry"))]
    {
        let _ = token;
        spawn(future)
    }
}

/// The application reads an error as `derive(Debug)` and the `error` attributes write it.
#[cfg(test)]
mod server_text {
    use http::StatusCode;
    use livekit_protocol::{leave_request::Action, DisconnectReason};

    use crate::SignalError;

    #[test]
    fn the_application_reads_what_the_server_answered() {
        let refused = SignalError::Client(StatusCode::UNAUTHORIZED, "no \"permissions\"".into());
        assert_eq!(refused.to_string(), "client error: 401 Unauthorized - no \"permissions\"");
        assert_eq!(format!("{refused:?}"), r#"Client(401, "no \"permissions\"")"#);
        let failed = SignalError::Server(StatusCode::BAD_GATEWAY, "down".into());
        assert_eq!(failed.to_string(), "server error: 502 Bad Gateway - down");
        assert_eq!(format!("{failed:?}"), r#"Server(502, "down")"#);

        // The variants with no answer of a server, in each shape that `Debug` has.
        let upgrade = SignalError::Handshake { status: StatusCode::NOT_FOUND };
        assert_eq!(format!("{upgrade:?}"), "Handshake { status: 404 }");
        assert_eq!(format!("{:?}", SignalError::Timeout("late".into())), r#"Timeout("late")"#);
        assert_eq!(format!("{:?}", SignalError::Closed), "Closed");
        let leave = SignalError::LeaveRequest {
            reason: DisconnectReason::ServerShutdown,
            action: Action::Reconnect,
        };
        assert_eq!(
            format!("{leave:?}"),
            "LeaveRequest { reason: ServerShutdown, action: Reconnect }"
        );
        assert_eq!(
            format!("{leave:#?}"),
            "LeaveRequest {\n    reason: ServerShutdown,\n    action: Reconnect,\n}"
        );
    }
}

/// The application reads all of a region error, with or without the `telemetry` feature.
#[cfg(test)]
mod region_text {
    use crate::{
        region_url_provider::fetch_from_endpoint,
        test_transport::{install_mock_transport, PRIVATE_REGION_VALUE},
        SignalError,
    };

    #[tokio::test]
    async fn the_application_reads_the_detail_of_a_malformed_region_response() {
        install_mock_transport();
        let endpoint = "http://mock.test/privatejson/settings/regions";
        let error = fetch_from_endpoint(endpoint, "tok").await.expect_err("no region list");

        let fault = "malformed region response (data error at line 1 column 36)";
        let detail = format!(
            r#"invalid type: string "{PRIVATE_REGION_VALUE}", expected a sequence at line 1 column 36"#
        );
        assert_eq!(error.to_string(), format!("failed to retrieve region info: {fault}: {detail}"));
        assert_eq!(
            format!("{error:?}"),
            format!("RegionError({:?})", format!("{fault}: {detail}"))
        );
        assert!(matches!(&error, SignalError::RegionError(text) if text.ends_with(&detail)));
    }
}

#[cfg(all(test, feature = "telemetry"))]
mod tests {
    use std::{
        cell::{Cell, RefCell},
        fmt,
        sync::{Arc, Mutex},
    };

    use livekit_telemetry::{
        ExportError, ExportRequest, ExportResponse, Telemetry, TelemetryConfig, TelemetryTransport,
    };

    /// Counts how often it is formatted.
    struct Counted<'a>(&'a Cell<u32>);

    impl fmt::Display for Counted<'_> {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            self.0.set(self.0.get() + 1);
            f.write_str("boom")
        }
    }

    /// Keeps how its error read, as `Display` and as `Debug`, each time it is formatted.
    struct Read<'a>(&'a crate::SignalError, &'a RefCell<Vec<String>>);

    impl fmt::Display for Read<'_> {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            self.1.borrow_mut().push(format!("{0} / {0:?}", self.0));
            write!(f, "{}", self.0)
        }
    }

    /// Never answers.
    struct Never;

    #[async_trait::async_trait]
    impl TelemetryTransport for Never {
        async fn send(&self, _request: ExportRequest) -> Result<ExportResponse, ExportError> {
            std::future::pending().await
        }
    }

    /// The level, file, line and text of each record that the logger of the application
    /// received from this module.
    static RECEIVED: Mutex<Vec<(log::Level, &'static str, u32, String)>> = Mutex::new(Vec::new());

    /// Stands for the logger of the application.
    struct AppLogger;

    impl log::Log for AppLogger {
        fn enabled(&self, _metadata: &log::Metadata) -> bool {
            true
        }

        fn log(&self, record: &log::Record) {
            if record.target() == module_path!() {
                let (file, line) = (record.file_static().unwrap_or(""), record.line().unwrap_or(0));
                let received = (record.level(), file, line, record.args().to_string());
                RECEIVED.lock().expect("lock").push(received);
            }
        }

        fn flush(&self) {}
    }

    /// The region endpoint answers with a body that is no region list, and the parser quotes a
    /// value of that body. Telemetry reads the kind of the fault and its position. It reads
    /// every other region error in full.
    #[tokio::test]
    async fn telemetry_reads_no_parser_detail_of_a_malformed_region_response() {
        use crate::{region_url_provider::fetch_from_endpoint, test_transport};

        test_transport::install_mock_transport();
        let (telemetry, _exporter) = Telemetry::new(TelemetryConfig::default(), Arc::new(Never));
        let session = telemetry.begin_scope();
        let read = RefCell::new(Vec::new());
        // What the session of the task reads of `error` in a line such as the fallback
        // warnings of the region fetch.
        let reported = |error: crate::SignalError| {
            let (session, read) = (&session, &read);
            async move {
                let line = format_args!("region fetch failed ({})", Read(&error, read));
                let severity = livekit_telemetry::Severity::Warn;
                session
                    .in_context(async {
                        livekit_telemetry::context::log(severity, module_path!(), None, None, line)
                    })
                    .await;
                read.take()
            }
        };
        let fetch = |marker: &'static str| async move {
            let endpoint = format!("http://mock.test/{marker}/settings/regions");
            fetch_from_endpoint(&endpoint, "tok").await.expect_err("no region list")
        };

        let private = fetch("privatejson").await;
        assert!(private.to_string().contains(test_transport::PRIVATE_REGION_VALUE));
        let fault = "malformed region response (data error at line 1 column 36)";
        assert_eq!(
            reported(private).await,
            [format!("failed to retrieve region info: {fault} / RegionError({fault:?})")]
        );

        let fault = "malformed region response (syntax error at line 1 column 2)";
        assert_eq!(
            reported(fetch("badjson").await).await,
            [format!("failed to retrieve region info: {fault} / RegionError({fault:?})")]
        );

        let refused = "transport connection error: error trying to connect: connection refused";
        assert_eq!(
            reported(fetch("connrefused").await).await,
            [format!("failed to retrieve region info: {refused} / RegionError({refused:?})")]
        );
    }

    /// This is the only test of this crate that installs a logger or changes the log level, so
    /// only that logger and the session can format a line here.
    #[tokio::test]
    async fn a_line_goes_to_the_application_and_to_the_session_of_its_task() {
        log::set_logger(&AppLogger).expect("no other logger");
        let received = || RECEIVED.lock().expect("lock").clone();
        let (telemetry, _exporter) = Telemetry::new(TelemetryConfig::default(), Arc::new(Never));
        let session = telemetry.begin_scope();
        let (formatted, mut evaluated) = (Cell::new(0), 0);

        // Neither takes the line: the application skips it and the task has no session.
        log::set_max_level(log::LevelFilter::Off);
        error!("{} {}", Counted(&formatted), {
            evaluated += 1;
            evaluated
        });
        assert_eq!((formatted.get(), evaluated), (0, 0), "arguments not read, line not built");

        // Neither takes the line: the pipeline of the session of the task stopped.
        let (stopped, exporter) = Telemetry::new(TelemetryConfig::default(), Arc::new(Never));
        let late = stopped.begin_scope();
        drop(exporter);
        late.in_context(async {
            error!("{} {}", Counted(&formatted), {
                evaluated += 1;
                evaluated
            });
        })
        .await;
        assert_eq!((formatted.get(), evaluated), (0, 0), "a session that takes no line");

        // Only the application takes the line, as the record of the call site.
        log::set_max_level(log::LevelFilter::Warn);
        let line = line!() + 1;
        warn!("{} {}", Counted(&formatted), {
            evaluated += 1;
            evaluated
        });
        assert_eq!(received(), [(log::Level::Warn, file!(), line, "boom 1".to_owned())]);
        assert_eq!((formatted.get(), evaluated), (1, 1), "arguments read once, one copy");

        // Only the session takes the line.
        log::set_max_level(log::LevelFilter::Off);
        session
            .in_context(async {
                error!("{} {}", Counted(&formatted), {
                    evaluated += 1;
                    evaluated
                });
            })
            .await;
        assert_eq!((formatted.get(), evaluated), (2, 2), "arguments read once, one copy");

        // Both take the line: one copy for each, and the application still gets its record.
        log::set_max_level(log::LevelFilter::Warn);
        session
            .in_context(async {
                error!("{} {}", Counted(&formatted), {
                    evaluated += 1;
                    evaluated
                });
            })
            .await;
        assert_eq!((formatted.get(), evaluated), (4, 3), "arguments read once, two copies");
        assert_eq!(received().len(), 2);
        assert_eq!((received()[1].0, received()[1].3.as_str()), (log::Level::Error, "boom 3"));

        // An error with the answer of a server. The application reads the answer, in the error
        // and in its record. The session reads the status and a placeholder, for `Display`
        // and for `Debug`.
        let refused =
            crate::SignalError::Client(http::StatusCode::UNAUTHORIZED, "no permissions".into());
        let read = RefCell::new(Vec::new());
        session.in_context(async { warn!("refused ({})", Read(&refused, &read)) }).await;
        assert_eq!(
            read.take(),
            [
                r#"client error: 401 Unauthorized - no permissions / Client(401, "no permissions")"#,
                r#"client error: 401 Unauthorized - <redacted> / Client(401, "<redacted>")"#,
            ],
            "first the application, then the session"
        );
        assert_eq!(received()[2].3, "refused (client error: 401 Unauthorized - no permissions)");
        assert_eq!(refused.to_string(), "client error: 401 Unauthorized - no permissions");
        let failed = crate::SignalError::Server(http::StatusCode::BAD_GATEWAY, "down".into());
        session.in_context(async { error!("{}", Read(&failed, &read)) }).await;
        assert_eq!(
            read.take()[1],
            r#"server error: 502 Bad Gateway - <redacted> / Server(502, "<redacted>")"#
        );

        // A value that logs a line of its own while it is formatted. The session formats the
        // outer line at that moment, and the application still reads the inner line in full.
        struct Logs<'a>(&'a crate::SignalError);

        impl fmt::Display for Logs<'_> {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                warn!("inner ({})", self.0);
                f.write_str("outer")
            }
        }

        let before = received().len();
        session.in_context(async { error!("{}", Logs(&refused)) }).await;
        let texts: Vec<String> = received()[before..].iter().map(|r| r.3.clone()).collect();
        let inner = "inner (client error: 401 Unauthorized - no permissions)";
        assert_eq!(texts, [inner, "outer", inner], "once for each copy of the outer line");
    }
}
