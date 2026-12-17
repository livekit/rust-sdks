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

//! `warn!` and `error!` for this crate.
//!
//! Each one is the `log` macro of the same name, so the application keeps its logger and sees
//! the same records. With the `telemetry` feature, the line is also reported to telemetry under
//! the session of the room that the current task works for, whatever logger and level the
//! application uses. A line from a task with no session is not reported.
//!
//! With the feature, the arguments of a line are evaluated once, also when `log` skips the line.
//! The line is formatted once for each of the two that takes it.
//!
//! What a server answered stays on the device: an error prints it as a [`ServerText`], which
//! telemetry reads as [`REDACTED`].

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

#[cfg(not(feature = "telemetry"))]
macro_rules! log_and_report {
    ($level:ident, $($arg:tt)+) => {
        log::log!(log::Level::$level, $($arg)+)
    };
}

// `format_args!` evaluates the arguments, once. `log` and the session of the task each format
// the line only if they take it.
#[cfg(feature = "telemetry")]
macro_rules! log_and_report {
    ($level:ident, $($arg:tt)+) => {
        match format_args!($($arg)+) {
            line => {
                log::log!(log::Level::$level, "{}", line);
                livekit_telemetry::context::log(
                    log::Level::$level.into(),
                    module_path!(),
                    Some(file!()),
                    Some(line!()),
                    line,
                );
            }
        }
    };
}

/// [`log::warn!`], and a telemetry log record with the `telemetry` feature.
macro_rules! warn {
    ($($arg:tt)+) => {
        log_and_report!(Warn, $($arg)+)
    };
}

/// [`log::error!`], and a telemetry log record with the `telemetry` feature.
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

    /// This is the only test of this crate that installs a logger or changes the log level, so
    /// only that logger and the session can format a line here.
    #[tokio::test]
    async fn a_line_goes_to_the_application_and_to_the_session_of_its_task() {
        log::set_logger(&AppLogger).expect("no other logger");
        let received = || RECEIVED.lock().expect("lock").clone();
        let (telemetry, _exporter) = Telemetry::new(TelemetryConfig::default(), Arc::new(Never));
        let session = telemetry.begin_scope();
        let (formatted, mut evaluated) = (Cell::new(0), 0);

        // The application skips the line and the task has no session.
        log::set_max_level(log::LevelFilter::Off);
        error!("{} {}", Counted(&formatted), {
            evaluated += 1;
            evaluated
        });
        assert_eq!((formatted.get(), evaluated), (0, 1), "arguments read once, line not built");

        // The application takes the line, as the record of the call site.
        log::set_max_level(log::LevelFilter::Warn);
        let line = line!() + 1;
        warn!("{}", Counted(&formatted));
        assert_eq!(received(), [(log::Level::Warn, file!(), line, "boom".to_owned())]);
        assert_eq!(formatted.get(), 1, "no session: only the application built the line");

        // The session takes the line, also when the application skips it.
        log::set_max_level(log::LevelFilter::Off);
        session
            .in_context(async {
                error!("{} {}", Counted(&formatted), {
                    evaluated += 1;
                    evaluated
                });
            })
            .await;
        assert_eq!((formatted.get(), evaluated), (2, 2), "one copy for the session");

        // Both take the line: one copy for each, and the application still gets its record.
        log::set_max_level(log::LevelFilter::Warn);
        session.in_context(async { error!("{}", Counted(&formatted)) }).await;
        assert_eq!((formatted.get(), received().len()), (4, 2));
        assert_eq!(received()[1].0, log::Level::Error);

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
    }
}
