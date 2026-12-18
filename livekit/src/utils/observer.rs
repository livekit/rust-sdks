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

use std::{collections::VecDeque, pin::Pin, sync::Arc};

use futures_util::{
    sink::Sink,
    task::{Context, Poll},
};
use parking_lot::Mutex;
use tokio::sync::mpsc;

#[derive(Clone, Debug)]
pub struct Dispatcher<T>
where
    T: Clone,
{
    senders: Arc<Mutex<Vec<mpsc::UnboundedSender<T>>>>,
    /// Events in commit order, until `flush` sends them. `None` is a `clear` in that order.
    pending: Arc<Mutex<VecDeque<Option<T>>>>,
    /// Held by the one thread that sends the pending events.
    draining: Arc<Mutex<()>>,
}

impl<T> Default for Dispatcher<T>
where
    T: Clone,
{
    fn default() -> Self {
        Self {
            senders: Default::default(),
            pending: Default::default(),
            draining: Default::default(),
        }
    }
}

impl<T> Dispatcher<T>
where
    T: Clone,
{
    pub fn register(&self) -> mpsc::UnboundedReceiver<T> {
        let (tx, rx) = mpsc::unbounded_channel();
        self.senders.lock().push(tx);
        rx
    }

    pub fn dispatch(&self, msg: &T) {
        self.enqueue(msg.clone());
        self.flush();
    }

    /// Gives `msg` its place in the event order and wakes no reader. A caller that holds a
    /// state lock calls this under the lock, and [`Self::flush`] after it released the lock.
    pub fn enqueue(&self, msg: T) {
        self.pending.lock().push_back(Some(msg));
    }

    /// Sends the pending events. A channel send runs the waker of the reader inline, so the
    /// caller must hold no lock that a reader can take.
    pub fn flush(&self) {
        // One thread drains at a time: the channel order is the commit order. A thread that
        // finds the drain taken leaves its event to that thread. This includes a waker that
        // calls back into the core on the draining thread.
        while !self.pending.lock().is_empty() {
            let Some(_draining) = self.draining.try_lock() else { return };
            loop {
                let next = self.pending.lock().pop_front();
                let Some(next) = next else { break };
                let Some(msg) = next else {
                    // The drop of the last sender wakes the reader: do it outside the lock.
                    let senders = std::mem::take(&mut *self.senders.lock());
                    drop(senders);
                    continue;
                };
                // The waker runs outside `senders` too, so it can subscribe.
                let senders = self.senders.lock().clone();
                // `filter` sends to every sender. `any` stops at the first closed one.
                let closed =
                    senders.iter().filter(|sender| sender.send(msg.clone()).is_err()).count() > 0;
                if closed {
                    self.senders.lock().retain(|sender| !sender.is_closed());
                }
            }
        }
    }

    /// Ends every channel, after the events that are pending. Another thread can still send
    /// those events when this returns.
    pub fn clear(&self) {
        self.pending.lock().push_back(None);
        self.flush();
    }
}

impl<T> Sink<T> for Dispatcher<T>
where
    T: Clone,
{
    type Error = ();

    fn poll_ready(self: Pin<&mut Self>, _: &mut Context) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn start_send(self: Pin<&mut Self>, item: T) -> Result<(), Self::Error> {
        self.dispatch(&item);
        Ok(())
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn poll_close(self: Pin<&mut Self>, _: &mut Context) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        future::Future,
        sync::atomic::{AtomicBool, Ordering},
        task::{Wake, Waker},
    };

    /// Dispatches once more from inside the wake, on the thread that drains.
    struct DispatchOnWake(Dispatcher<u8>, AtomicBool);
    impl Wake for DispatchOnWake {
        fn wake(self: Arc<Self>) {
            if !self.1.swap(true, Ordering::SeqCst) {
                self.0.dispatch(&2);
                let _ = self.0.register();
            }
        }
    }

    #[test]
    fn a_wake_that_dispatches_keeps_the_order_and_does_not_block() {
        let dispatcher = Dispatcher::default();
        let mut events = dispatcher.register();
        let waker = Waker::from(Arc::new(DispatchOnWake(dispatcher.clone(), false.into())));
        let mut context = Context::from_waker(&waker);
        assert!(std::pin::pin!(events.recv()).poll(&mut context).is_pending());

        dispatcher.enqueue(1);
        dispatcher.flush();
        assert_eq!((events.try_recv(), events.try_recv()), (Ok(1), Ok(2)));
    }

    /// Parks the draining thread inside the send, until the test releases it.
    struct ParkOnWake(std::sync::mpsc::SyncSender<()>, Mutex<std::sync::mpsc::Receiver<()>>);
    impl Wake for ParkOnWake {
        fn wake(self: Arc<Self>) {
            let _ = self.0.send(());
            let _ = self.1.lock().recv();
        }
    }

    #[test]
    fn clear_keeps_an_event_that_another_thread_still_sends() {
        let dispatcher = Dispatcher::default();
        let mut events = dispatcher.register();
        let (parked, is_parked) = std::sync::mpsc::sync_channel(1);
        let (release, released) = std::sync::mpsc::channel();
        let waker = Waker::from(Arc::new(ParkOnWake(parked, Mutex::new(released))));
        assert!(std::pin::pin!(events.recv()).poll(&mut Context::from_waker(&waker)).is_pending());

        let draining = std::thread::spawn({
            let dispatcher = dispatcher.clone();
            move || dispatcher.dispatch(&1)
        });
        is_parked.recv().expect("the draining thread is inside the send");
        // This thread finds the drain taken, so its event waits for the other thread.
        dispatcher.dispatch(&2);
        dispatcher.clear();
        release.send(()).expect("release the draining thread");
        draining.join().expect("drain");

        assert_eq!((events.try_recv(), events.try_recv()), (Ok(1), Ok(2)));
        assert_eq!(events.try_recv(), Err(mpsc::error::TryRecvError::Disconnected));
    }

    #[test]
    fn a_closed_receiver_does_not_hide_the_event_from_later_ones() {
        let dispatcher = Dispatcher::default();
        drop(dispatcher.register());
        let mut events = dispatcher.register();
        dispatcher.dispatch(&1);
        assert_eq!(events.try_recv(), Ok(1));
    }
}
