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

//! Log forwarding for the typed surface.
//!
//! The exports have the names and shapes of the `core-modules` log exports,
//! so a host SDK reads logs from both surfaces with the same code. This
//! module does not install a logger. It observes the records of the logger
//! that the FFI server owns, so the protobuf log capture is unchanged.

use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};

use log::{Level, LevelFilter};

use super::Cancellation;

/// Largest number of entries that wait for the consumer.
// ponytail: fixed bound, the oldest entry goes first. Make it an argument if a host needs more.
const MAX_ENTRIES: usize = 1024;

static FILTER: AtomicUsize = AtomicUsize::new(LevelFilter::Off as usize);
static ENTRIES: parking_lot::Mutex<VecDeque<LogForwardEntry>> =
    parking_lot::Mutex::new(VecDeque::new());
/// Wakes the consumer after each new entry. It keeps one wake for a consumer that is not
/// waiting yet.
static ADDED: tokio::sync::Notify = tokio::sync::Notify::const_new();

/// Returns `true` when a record of `level` is forwarded.
pub(crate) fn enabled(level: Level) -> bool {
    level as usize <= FILTER.load(Ordering::Relaxed)
}

/// Keeps a copy of `record` for the consumer. Never waits and never logs.
pub(crate) fn observe(record: &log::Record) {
    if !enabled(record.level()) {
        return;
    }
    let entry = LogForwardEntry {
        level: record.level(),
        target: record.target().to_owned(),
        file: record.file().map(str::to_owned),
        line: record.line(),
        message: record.args().to_string(),
    };
    {
        let mut entries = ENTRIES.lock();
        if entries.len() >= MAX_ENTRIES {
            entries.pop_front();
        }
        entries.push_back(entry);
    }
    // After the unlock: the wake can run the consumer inline.
    ADDED.notify_one();
}

/// Starts log forwarding, or changes its level.
///
/// At most 1024 entries wait for the consumer. When the consumer is slower
/// than the log, the oldest entries are dropped.
#[uniffi::export]
pub(crate) fn log_forward_bootstrap(level: LevelFilter) {
    // The server installs the process logger on first use.
    lazy_static::initialize(&crate::FFI_SERVER);
    FILTER.store(level as usize, Ordering::Relaxed);
}

/// Waits for the next forwarded log entry. Returns `None` after `cancel`.
///
/// Call it repeatedly with one `cancel` for each listener, and cancel it when the listener
/// ends. Concurrent calls compete: each entry goes to one call. With UniFFI 0.31, do not
/// cancel from a Swift `onCancel` handler, because the wake can deadlock in the handler.
#[uniffi::export]
pub(crate) async fn log_forward_receive(cancel: Arc<Cancellation>) -> Option<LogForwardEntry> {
    cancel
        .until_cancelled(async {
            loop {
                if let Some(entry) = ENTRIES.lock().pop_front() {
                    return entry;
                }
                // A cancelled wait passes its wake on to the next waiter.
                ADDED.notified().await;
            }
        })
        .await
}

/// Filters process-wide diagnostics independently from Room event and state lifetimes.
#[uniffi::remote(Enum)]
#[uniffi(name = "LogForwardFilter")]
pub enum LevelFilter {
    Off,
    Error,
    Warn,
    Info,
    Debug,
    Trace,
}

/// Preserves log severity without coupling diagnostics to an event cursor.
#[uniffi::remote(Enum)]
#[uniffi(name = "LogForwardLevel")]
pub enum Level {
    Error,
    Warn,
    Info,
    Debug,
    Trace,
}

/// Owns diagnostic text and source context after the emitting operation has completed.
#[derive(uniffi::Record)]
pub struct LogForwardEntry {
    pub(crate) level: Level,
    target: String,
    file: Option<String>,
    line: Option<u32>,
    // The name matches the `core-modules` record. A record field named
    // `message` compiles in Kotlin; only an error variant field does not.
    pub(crate) message: String,
}
