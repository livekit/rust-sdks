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
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc, Arc,
    },
    thread,
    time::{Duration, Instant},
};

use parking_lot::Mutex;

use crate::proto::FfiEvent;

/// Callback of the host, as given to [`super::FfiConfig`].
pub(crate) type EventCallback = Arc<dyn Fn(FfiEvent) + Send + Sync>;

/// Queue length above which [`EventDispatcher`] warns that the host is not keeping up.
const BACKLOG_WARN_THRESHOLD: usize = 1000;
/// Minimum time between two backlog warnings.
const BACKLOG_WARN_INTERVAL: Duration = Duration::from_secs(10);

const THREAD_NAME: &str = "livekit-ffi-events";

/// Delivers events to the host callback on one dedicated thread, in the order they were sent.
///
/// The host callback can block for a long time: a Python host has to take the GIL, and its
/// log handler may write to a pipe that is full. Calling it from a tokio worker parks that
/// worker for as long, and with few workers this stalls unrelated tasks such as signaling
/// (CLTCU-35: `publish_track` delayed by 5 s). Only this thread waits for the host.
///
/// The queue is unbounded on purpose. Bounding it would make the producers, which run on
/// tokio workers, wait for the host again, and dropping events would break the protocol with
/// the host (callbacks, handle ownership). The producers have a bounded rate (audio frames,
/// one log batch per second), so the queue only grows while the host is stalled, and a warning
/// is logged when it holds more than [`BACKLOG_WARN_THRESHOLD`] events.
pub(crate) struct EventDispatcher {
    state: Mutex<Option<Running>>,
    queued: Arc<AtomicUsize>,
    last_warning: Mutex<Option<Instant>>,
}

struct Running {
    tx: mpsc::Sender<(EventCallback, FfiEvent)>,
    thread: thread::JoinHandle<()>,
}

/// The dispatcher thread is not running, so the event was not queued.
#[derive(Debug)]
pub(crate) struct NotRunning;

impl EventDispatcher {
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::new(None),
            queued: Arc::new(AtomicUsize::new(0)),
            last_warning: Mutex::new(None),
        }
    }

    /// Starts the dispatcher thread, unless it is already running.
    pub(crate) fn start(&self) {
        let mut state = self.state.lock();
        if state.is_some() {
            return;
        }

        let (tx, rx) = mpsc::channel::<(EventCallback, FfiEvent)>();
        let queued = self.queued.clone();
        let thread = thread::Builder::new()
            .name(THREAD_NAME.to_owned())
            .spawn(move || {
                // Ends once every sender is dropped and the queue is empty.
                for (callback, event) in rx {
                    callback(event);
                    queued.fetch_sub(1, Ordering::Relaxed);
                }
            })
            .expect("failed to spawn the FFI event thread");
        *state = Some(Running { tx, thread });
    }

    /// Delivers every event queued so far, then stops the thread.
    ///
    /// Does not wait when called from the dispatcher thread itself (a host that shuts down
    /// from inside its callback); the thread then stops once the callback returns.
    pub(crate) fn stop(&self) {
        let Some(Running { tx, thread }) = self.state.lock().take() else {
            return;
        };
        drop(tx);
        if thread.thread().id() == thread::current().id() {
            return;
        }
        if thread.join().is_err() {
            log::error!("FFI event thread panicked");
        }
    }

    /// Whether the dispatcher thread is running.
    #[cfg(test)]
    pub(crate) fn is_running(&self) -> bool {
        self.state.lock().as_ref().is_some_and(|running| !running.thread.is_finished())
    }

    /// Queues `event` for `callback` and returns without waiting for the host.
    pub(crate) fn dispatch(
        &self,
        callback: EventCallback,
        event: FfiEvent,
    ) -> Result<(), NotRunning> {
        let queued = self.queued.fetch_add(1, Ordering::Relaxed) + 1;
        let sent = match self.state.lock().as_ref() {
            Some(running) => running.tx.send((callback, event)).is_ok(),
            None => false,
        };
        if !sent {
            self.queued.fetch_sub(1, Ordering::Relaxed);
            return Err(NotRunning);
        }

        if queued > BACKLOG_WARN_THRESHOLD {
            self.warn_backlog(queued);
        }
        Ok(())
    }

    fn warn_backlog(&self, queued: usize) {
        let now = Instant::now();
        {
            let mut last_warning = self.last_warning.lock();
            if last_warning.is_some_and(|last| now - last < BACKLOG_WARN_INTERVAL) {
                return;
            }
            *last_warning = Some(now);
        }
        log::warn!(
            "{queued} FFI events are waiting for the host callback, which is not keeping up"
        );
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;
    use crate::proto;

    fn event(message: String) -> FfiEvent {
        FfiEvent { message: Some(proto::Panic { message }.into()) }
    }

    fn message(event: &FfiEvent) -> String {
        match &event.message {
            Some(proto::ffi_event::Message::Panic(panic)) => panic.message.clone(),
            other => panic!("unexpected event {other:?}"),
        }
    }

    #[test]
    fn dispatch_does_not_wait_for_a_blocked_callback() {
        let dispatcher = EventDispatcher::new();
        dispatcher.start();

        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Mutex::new(release_rx);
        let (delivered_tx, delivered_rx) = mpsc::channel::<String>();
        let callback: EventCallback = Arc::new(move |event| {
            // Stands in for a host that cannot take the GIL or write to a full pipe.
            let _ = release_rx.lock().recv_timeout(Duration::from_secs(10));
            let _ = delivered_tx.send(message(&event));
        });

        // A single worker, as in a container with a CPU quota of one.
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let elapsed = runtime.block_on(async {
            let start = Instant::now();
            for i in 0..3 {
                dispatcher.dispatch(callback.clone(), event(i.to_string())).unwrap();
            }
            // Another task on the only worker still runs while the host is blocked.
            tokio::spawn(async {}).await.unwrap();
            start.elapsed()
        });
        assert!(elapsed < Duration::from_secs(1), "dispatch waited {elapsed:?} for the host");
        assert!(delivered_rx.try_recv().is_err(), "the host callback should still be blocked");

        for _ in 0..3 {
            release_tx.send(()).unwrap();
        }
        dispatcher.stop();
        let delivered: Vec<_> = delivered_rx.try_iter().collect();
        assert_eq!(delivered, ["0", "1", "2"]);
    }

    #[test]
    fn events_from_each_sender_keep_their_order() {
        const SENDERS: usize = 8;
        const EVENTS: usize = 500;

        let dispatcher = Arc::new(EventDispatcher::new());
        dispatcher.start();
        let received = Arc::new(Mutex::new(Vec::new()));
        let callback: EventCallback = {
            let received = received.clone();
            Arc::new(move |event| received.lock().push(message(&event)))
        };

        let senders: Vec<_> = (0..SENDERS)
            .map(|sender| {
                let dispatcher = dispatcher.clone();
                let callback = callback.clone();
                thread::spawn(move || {
                    for i in 0..EVENTS {
                        dispatcher
                            .dispatch(callback.clone(), event(format!("{sender}:{i}")))
                            .unwrap();
                    }
                })
            })
            .collect();
        for sender in senders {
            sender.join().unwrap();
        }
        dispatcher.stop();

        let received = received.lock();
        assert_eq!(received.len(), SENDERS * EVENTS);
        let mut next = [0usize; SENDERS];
        for message in received.iter() {
            let (sender, i) = message.split_once(':').unwrap();
            let (sender, i): (usize, usize) = (sender.parse().unwrap(), i.parse().unwrap());
            assert_eq!(i, next[sender], "events of sender {sender} were reordered");
            next[sender] += 1;
        }
    }

    #[test]
    fn stop_delivers_queued_events_and_ends_the_thread() {
        let dispatcher = EventDispatcher::new();
        dispatcher.start();
        let received = Arc::new(AtomicUsize::new(0));
        let callback: EventCallback = {
            let received = received.clone();
            Arc::new(move |_| {
                thread::sleep(Duration::from_millis(5));
                received.fetch_add(1, Ordering::SeqCst);
            })
        };
        for i in 0..20 {
            dispatcher.dispatch(callback.clone(), event(i.to_string())).unwrap();
        }

        dispatcher.stop();
        assert_eq!(received.load(Ordering::SeqCst), 20);
        assert!(!dispatcher.is_running());
        assert!(dispatcher.dispatch(callback.clone(), event("late".into())).is_err());
        assert_eq!(dispatcher.queued.load(Ordering::SeqCst), 0);

        // The server can be set up again after a dispose.
        dispatcher.start();
        assert!(dispatcher.is_running());
        dispatcher.dispatch(callback, event("again".into())).unwrap();
        dispatcher.stop();
        assert_eq!(received.load(Ordering::SeqCst), 21);
    }

    #[test]
    fn stop_from_the_callback_does_not_deadlock() {
        let dispatcher = Arc::new(EventDispatcher::new());
        dispatcher.start();
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let callback: EventCallback = {
            let dispatcher = Arc::downgrade(&dispatcher);
            let done_tx = Mutex::new(done_tx);
            Arc::new(move |_| {
                if let Some(dispatcher) = dispatcher.upgrade() {
                    dispatcher.stop();
                }
                let _ = done_tx.lock().send(());
            })
        };
        dispatcher.dispatch(callback, event("shutdown".into())).unwrap();
        done_rx.recv_timeout(Duration::from_secs(5)).expect("stop deadlocked in the callback");
    }
}
