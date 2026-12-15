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
//! Each one is the `log` macro of the same name. With the `telemetry` feature, the line also
//! goes to the telemetry pipeline, whatever logger and level the application uses.

#[cfg(not(feature = "telemetry"))]
macro_rules! log_and_report {
    ($level:ident, $($arg:tt)+) => {
        log::log!(log::Level::$level, $($arg)+)
    };
}

// The arguments are evaluated once. `log` and the pipeline each format the line only if they
// take it.
#[cfg(feature = "telemetry")]
macro_rules! log_and_report {
    ($level:ident, $($arg:tt)+) => {
        match format_args!($($arg)+) {
            line => {
                log::log!(log::Level::$level, "{}", line);
                livekit_telemetry::global::log_core(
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

/// [`tokio::spawn`] for a task of this crate. With the `telemetry` feature, the task keeps the
/// telemetry session of its caller, so its `warn!` and `error!` lines stay with that room.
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
    use std::{cell::Cell, fmt, sync::Arc};

    use livekit_telemetry::{
        global, ExportError, ExportRequest, ExportResponse, Telemetry, TelemetryConfig,
        TelemetryTransport,
    };

    /// Counts how often it is formatted.
    struct Counted<'a>(&'a Cell<u32>);

    impl fmt::Display for Counted<'_> {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            self.0.set(self.0.get() + 1);
            f.write_str("boom")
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

    /// No test of this crate installs a logger, so only the pipeline can format a line here.
    #[test]
    fn a_line_goes_to_the_pipeline_only_while_one_is_installed() {
        let (formatted, mut evaluated) = (Cell::new(0), 0);
        error!("{}", Counted(&formatted));
        assert_eq!(formatted.get(), 0, "no pipeline: the line is not built");

        let (telemetry, _exporter) = Telemetry::new(TelemetryConfig::default(), Arc::new(Never));
        assert!(global::install(telemetry, Vec::new()).is_none());
        error!("{} {}", Counted(&formatted), {
            evaluated += 1;
            evaluated
        });
        warn!("{}", Counted(&formatted));
        drop(global::uninstall());
        assert_eq!((formatted.get(), evaluated), (2, 1), "one copy a line, arguments read once");

        warn!("{}", Counted(&formatted));
        assert_eq!(formatted.get(), 2, "uninstalled: the line is not built");
    }
}
