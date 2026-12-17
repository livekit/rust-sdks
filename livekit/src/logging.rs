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
//! text. The telemetry session of the room that the current task works for also gets the
//! line, whatever logger and level the application uses, and reports it when it takes it: not
//! below the log level of the telemetry pipeline, not after an opt-out, and not for a project
//! that receives nothing. A line from a task with no session is not reported.
//!
//! The arguments of a line are evaluated once when the log level of the process admits the
//! line, as for a `log` macro, or when the session of the task takes it. They are not
//! evaluated when neither holds. Telemetry formats its copy of a line once, and no copy when
//! the session stops taking lines in between. The logger of the application formats the line
//! when and as often as it does for a `log` macro.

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
///
/// The caller must be work of the room of the task. Work that a call from outside the tasks of
/// a room starts for that room, such as a callback of a publication, takes
/// [`RoomTelemetry::spawn`](crate::room::telemetry::RoomTelemetry::spawn) instead.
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

#[cfg(all(test, feature = "telemetry"))]
mod tests {
    use std::{
        fmt,
        sync::{
            atomic::{AtomicU32, Ordering},
            Arc,
        },
    };

    use livekit_telemetry::{NetTransport, Telemetry, TelemetryConfig};

    /// The result of `task`. Fails if the task panicked or does not end.
    async fn joined<T>(task: tokio::task::JoinHandle<T>) -> T {
        let within = std::time::Duration::from_secs(60);
        tokio::time::timeout(within, task).await.expect("the task ran on").expect("task")
    }

    /// Counts how often it is formatted.
    struct Counted(Arc<AtomicU32>);

    impl fmt::Display for Counted {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            self.0.fetch_add(1, Ordering::Relaxed);
            f.write_str("boom")
        }
    }

    /// The pipeline of the session is not installed for the process and its exporter never runs.
    /// No test of this crate installs a logger. Only the session of the task can therefore
    /// format these lines.
    #[tokio::test]
    async fn a_line_is_reported_under_the_session_of_its_task() {
        let transport = NetTransport::from_registry().expect("the native HTTP client");
        let (telemetry, _exporter) =
            Telemetry::new(TelemetryConfig::default(), Arc::new(transport));
        let session = telemetry.begin_scope();
        let formatted = Arc::new(AtomicU32::new(0));
        let mut evaluated = 0;

        warn!("{} {}", Counted(formatted.clone()), {
            evaluated += 1;
            evaluated
        });
        assert_eq!(
            (formatted.load(Ordering::Relaxed), evaluated),
            (0, 0),
            "no logger and no session: the arguments are not read"
        );

        session
            .in_context(async {
                error!("{} {}", Counted(formatted.clone()), {
                    evaluated += 1;
                    evaluated
                })
            })
            .await;
        assert_eq!(
            (formatted.load(Ordering::Relaxed), evaluated),
            (1, 1),
            "the session took the line: arguments read once, one copy"
        );

        // A task of a task of the room keeps the session.
        let line = Counted(formatted.clone());
        session
            .in_context(async move {
                let task = super::spawn(async move {
                    joined(super::spawn(async move { warn!("{line}") })).await;
                });
                joined(task).await;
            })
            .await;
        assert_eq!(formatted.load(Ordering::Relaxed), 2, "the session took the line of the task");

        // A task that the application starts has no session to keep.
        let line = Counted(formatted.clone());
        joined(super::spawn(async move { warn!("{line}") })).await;
        assert_eq!(formatted.load(Ordering::Relaxed), 2, "no session: the line is not built");
    }
}
