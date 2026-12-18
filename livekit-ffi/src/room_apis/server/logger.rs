// Copyright 2025 LiveKit, Inc.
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

use std::{
    ffi::OsStr,
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};

use env_logger;
use log::{self, Level, LevelFilter, Log};
use tokio::sync::{mpsc, oneshot};

use crate::{proto, FFI_SERVER};

/// How long a partial batch waits before it is forwarded anyway.
pub const FLUSH_INTERVAL: Duration = Duration::from_secs(1);
/// Records per forwarded batch. Also the cap: the batch is flushed on reaching it, so a
/// burst cannot accumulate into one event that holds the client busy for a long time.
pub const BATCH_SIZE: usize = 32;
/// Records allowed to be waiting at once before the chatty ones start being dropped.
///
/// Forwarding blocks on the client's callback, so a client that stops consuming leaves
/// records accumulating with nothing to bound them. Roughly a second of a noisy libwebrtc
/// burst, which is enough to ride out a slow callback without holding a burst that is no
/// longer worth delivering.
pub const MAX_BACKLOG: usize = 4096;

/// Sets the level forwarded to the client, overriding the default of everything.
pub const LOG_LEVEL_ENV: &str = "LIVEKIT_FFI_LOG_LEVEL";

/// Logger that forward logs to the FfiClient when capture_logs is enabled
/// Otherwise fallback to the env_logger
pub struct FfiLogger {
    async_runtime: tokio::runtime::Handle,
    log_tx: mpsc::UnboundedSender<LogMsg>,
    capture_logs: AtomicBool,
    /// The [`LevelFilter`] forwarded to the client, as `usize`.
    forward_level: AtomicUsize,
    /// Records sent but not yet taken by the forwarding task. Shared with that task,
    /// which is what decrements it.
    backlog: Arc<AtomicUsize>,
    /// Records dropped for exceeding [`MAX_BACKLOG`], ever.
    dropped: AtomicU64,
    env_logger: env_logger::Logger,
}

enum LogMsg {
    Log(proto::LogRecord),
    Flush(oneshot::Sender<()>),
}

/// What the forwarding path is doing, for the stats snapshot. Read without going through
/// the logger, which is unusable exactly when these numbers matter.
pub struct LogForwardStats {
    pub backlog: usize,
    pub dropped: u64,
}

/// The level to forward, from [`LOG_LEVEL_ENV`]. Everything, when it is unset or unusable:
/// the client has always done its own filtering, and this must not start hiding records
/// from one that has not asked for it.
fn configured_level(raw: Option<&OsStr>) -> LevelFilter {
    raw.and_then(OsStr::to_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .and_then(|text| text.parse::<LevelFilter>().ok())
        .unwrap_or(LevelFilter::Trace)
}

impl FfiLogger {
    pub fn new(async_runtime: tokio::runtime::Handle) -> Self {
        let (log_tx, log_rx) = mpsc::unbounded_channel();
        let backlog = Arc::new(AtomicUsize::new(0));
        async_runtime.spawn(log_forward_task(log_rx, backlog.clone()));

        let env_logger = env_logger::Builder::from_default_env().build();
        FfiLogger {
            async_runtime,
            log_tx,
            capture_logs: AtomicBool::new(false), // Always false by default to ensure the server
            // is always initialized when using capture_logs
            forward_level: AtomicUsize::new(configured_level(
                std::env::var_os(LOG_LEVEL_ENV).as_deref(),
            ) as usize),
            backlog,
            dropped: AtomicU64::new(0),
            env_logger,
        }
    }
}

impl FfiLogger {
    pub fn capture_logs(&self) -> bool {
        self.capture_logs.load(Ordering::Acquire)
    }

    pub fn set_capture_logs(&self, capture: bool) {
        self.capture_logs.store(capture, Ordering::Release);
    }

    /// The level forwarded to the client.
    pub fn forward_level(&self) -> LevelFilter {
        // Written only from the values of `LevelFilter`, which are contiguous from 0.
        match self.forward_level.load(Ordering::Relaxed) {
            0 => LevelFilter::Off,
            1 => LevelFilter::Error,
            2 => LevelFilter::Warn,
            3 => LevelFilter::Info,
            4 => LevelFilter::Debug,
            _ => LevelFilter::Trace,
        }
    }

    pub fn set_forward_level(&self, level: LevelFilter) {
        self.forward_level.store(level as usize, Ordering::Relaxed);
    }

    /// A snapshot of the forwarding path.
    pub fn stats(&self) -> LogForwardStats {
        LogForwardStats {
            backlog: self.backlog.load(Ordering::Relaxed),
            dropped: self.dropped.load(Ordering::Relaxed),
        }
    }

    /// Whether `level` is worth building a record for.
    ///
    /// `Level` and `LevelFilter` share their ordering, so this is the same comparison the
    /// `log` macros make against the global maximum — applied again here because that
    /// maximum has to stay permissive for whatever the host logger wants.
    fn forwards(&self, level: Level) -> bool {
        level <= self.forward_level()
    }
}

impl Log for FfiLogger {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        if !self.capture_logs() {
            return self.env_logger.enabled(metadata);
        }

        self.forwards(metadata.level())
    }

    fn log(&self, record: &log::Record) {
        if !self.capture_logs() {
            return self.env_logger.log(record);
        }
        // Before `record.into()`: that formats the message and allocates four strings, and
        // for a libwebrtc build logging at its most verbose it is the bulk of the work.
        if !self.forwards(record.level()) {
            return;
        }
        // A warning or an error is never dropped. Those are what a client needs when the
        // forwarding path is backed up, and they are far too rare to be what backed it up.
        if record.level() > Level::Warn && self.backlog.load(Ordering::Relaxed) >= MAX_BACKLOG {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }

        self.backlog.fetch_add(1, Ordering::Relaxed);
        if self.log_tx.send(LogMsg::Log(record.into())).is_err() {
            self.backlog.fetch_sub(1, Ordering::Relaxed);
        }
    }

    fn flush(&self) {
        if !self.capture_logs() {
            return self.env_logger.flush();
        }

        let (tx, rx) = oneshot::channel();
        if self.log_tx.send(LogMsg::Flush(tx)).is_err() {
            return;
        }
        let _ = self.async_runtime.block_on(rx); // should we block?
    }
}

async fn log_forward_task(mut rx: mpsc::UnboundedReceiver<LogMsg>, backlog: Arc<AtomicUsize>) {
    async fn flush(batch: &mut Vec<proto::LogRecord>) {
        if batch.is_empty() {
            return;
        }
        // It is safe to use FFI_SERVER here, if we receive logs when capture_logs is enabled,
        // it means the server has already been initialized
        let _ = FFI_SERVER.send_event(proto::LogBatch { records: std::mem::take(batch) }.into());
    }

    let mut batch = Vec::with_capacity(BATCH_SIZE);
    let mut interval = tokio::time::interval(FLUSH_INTERVAL);

    loop {
        tokio::select! {
            msg = rx.recv() => {
                let Some(msg) = msg else { break };
                match msg {
                    LogMsg::Log(record) => {
                        backlog.fetch_sub(1, Ordering::Relaxed);
                        batch.push(record);
                        // Size is the trigger, not just the capacity it used to be: without
                        // it a burst waits for the interval and arrives as one oversized
                        // event, which holds the client busy for as long as it took to
                        // build.
                        if batch.len() >= BATCH_SIZE {
                            flush(&mut batch).await;
                        }
                    }
                    LogMsg::Flush(tx) => {
                        flush(&mut batch).await;
                        let _ = tx.send(());
                    }
                }
            },
            _ = interval.tick() => {
                flush(&mut batch).await;
            }
        }
    }

    flush(&mut batch).await;
}

impl From<&log::Record<'_>> for proto::LogRecord {
    fn from(record: &log::Record) -> Self {
        proto::LogRecord {
            level: proto::LogLevel::from(record.level()).into(),
            target: record.target().to_string(),
            module_path: record.module_path().map(|s| s.to_string()),
            file: record.file().map(|s| s.to_string()),
            line: record.line(),
            message: record.args().to_string(), // Display trait
        }
    }
}

impl From<log::Level> for proto::LogLevel {
    fn from(level: log::Level) -> Self {
        match level {
            log::Level::Error => Self::LogError,
            log::Level::Warn => Self::LogWarn,
            log::Level::Info => Self::LogInfo,
            log::Level::Debug => Self::LogDebug,
            log::Level::Trace => Self::LogTrace,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use super::*;

    /// The level is read from the environment, and anything unusable leaves forwarding as
    /// permissive as it has always been rather than silently hiding records.
    #[test]
    fn the_configured_level_falls_back_to_everything() {
        for (raw, expected) in [
            ("off", LevelFilter::Off),
            ("ERROR", LevelFilter::Error),
            (" info ", LevelFilter::Info),
            ("debug", LevelFilter::Debug),
        ] {
            assert_eq!(configured_level(Some(OsStr::new(raw))), expected, "{raw:?}");
        }
        for raw in [Some("loud"), Some("3"), Some(""), Some("   "), None] {
            let level = configured_level(raw.map(OsStr::new));
            assert_eq!(level, LevelFilter::Trace, "{raw:?} must not narrow forwarding");
        }
    }

    fn logger() -> FfiLogger {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let logger = FfiLogger::new(runtime.handle().clone());
        // The forwarding task belongs to a runtime the test is not keeping alive; the
        // queue still accepts records, which is all these assertions look at.
        std::mem::forget(runtime);
        logger.set_capture_logs(true);
        logger
    }

    /// A record below the level never becomes a `proto::LogRecord`, which is where the
    /// cost of forwarding one actually is.
    #[test]
    fn a_record_below_the_level_is_not_built() {
        let logger = logger();
        logger.set_forward_level(LevelFilter::Info);

        assert!(!logger.enabled(&log::Metadata::builder().level(Level::Debug).build()));
        assert!(logger.enabled(&log::Metadata::builder().level(Level::Warn).build()));

        let before = logger.stats().backlog;
        logger.log(&log::Record::builder().level(Level::Debug).args(format_args!("x")).build());
        assert_eq!(logger.stats().backlog, before, "nothing was queued");
        logger.log(&log::Record::builder().level(Level::Warn).args(format_args!("x")).build());
        assert_eq!(logger.stats().backlog, before + 1, "the warning was queued");
    }

    /// Past the backlog limit the chatty levels are dropped and counted, while warnings
    /// and errors — what a client needs most when delivery is backed up — still go.
    #[test]
    fn a_full_backlog_drops_only_the_chatty_levels() {
        let logger = logger();
        logger.set_forward_level(LevelFilter::Trace);
        logger.backlog.store(MAX_BACKLOG, Ordering::Relaxed);

        for level in [Level::Debug, Level::Info, Level::Trace] {
            logger.log(&log::Record::builder().level(level).args(format_args!("x")).build());
        }
        assert_eq!(logger.stats().backlog, MAX_BACKLOG, "none were queued");
        assert_eq!(logger.stats().dropped, 3, "each was counted");

        for level in [Level::Warn, Level::Error] {
            logger.log(&log::Record::builder().level(level).args(format_args!("x")).build());
        }
        assert_eq!(logger.stats().backlog, MAX_BACKLOG + 2, "both were queued");
        assert_eq!(logger.stats().dropped, 3, "neither was dropped");
    }
}
