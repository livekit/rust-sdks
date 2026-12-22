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
    inner: Arc<Mutex<Inner<T>>>,
}

/// The state of a dispatcher. Its lock is never held while a sender sends or drops: either can
/// wake the task that waits on the receiver, and some executors poll that task at once, on the
/// thread that wakes it. That task can then use the dispatcher, or lock what the caller of the
/// dispatcher holds.
#[derive(Debug)]
struct Inner<T> {
    /// Empty while a thread delivers: that thread holds the senders.
    senders: Vec<mpsc::UnboundedSender<T>>,
    /// How many [`Paused`] guards live.
    paused: usize,
    /// Whether a thread delivers what is queued. Only one does at a time, so the queue goes out
    /// in its order.
    delivering: bool,
    /// What the dispatcher was asked to do and did not do yet, in order, with a clone of each
    /// event. It fills while a [`Paused`] guard lives, or while a thread delivers. The thread
    /// that queues while the dispatcher is idle, or drops the last guard, delivers it until it
    /// is empty or a new guard holds the rest back. The dispatcher and every guard own it
    /// together, so a guard that outlives the dispatcher still delivers it. It is unbounded:
    /// the room pauses only across short work that does not wait for the queue.
    queued: VecDeque<Op<T>>,
}

#[derive(Debug)]
enum Op<T> {
    Dispatch(T),
    Register(mpsc::UnboundedSender<T>),
    Clear,
}

/// The senders, taken out of the dispatcher by the one thread that delivers. Dropped while a
/// woken task unwinds, it hands them back, and the next thread that queues delivers what is left.
struct Delivery<'a, T> {
    inner: &'a Mutex<Inner<T>>,
    senders: Vec<mpsc::UnboundedSender<T>>,
    /// Whether the senders went back, under the lock that found nothing left to deliver.
    returned: bool,
}

impl<'a, T> Delivery<'a, T>
where
    T: Clone,
{
    /// Takes over the delivery: only when something is queued, no guard lives, and no other
    /// thread delivers.
    fn begin(inner: &'a Mutex<Inner<T>>, locked: &mut Inner<T>) -> Option<Self> {
        if locked.paused > 0 || locked.delivering || locked.queued.is_empty() {
            return None;
        }
        locked.delivering = true;
        Some(Self { inner, senders: std::mem::take(&mut locked.senders), returned: false })
    }

    /// Does what is queued, in order, also what a woken task queues meanwhile, until nothing is
    /// left or a guard holds the rest back. No lock is held while a sender sends or drops.
    fn run(mut self) {
        loop {
            let mut inner = self.inner.lock();
            let next = if inner.paused > 0 { None } else { inner.queued.pop_front() };
            let Some(op) = next else {
                inner.senders = std::mem::take(&mut self.senders);
                inner.delivering = false;
                self.returned = true;
                return;
            };
            drop(inner);
            match op {
                Op::Dispatch(msg) => self.send(msg),
                Op::Register(sender) => self.senders.push(sender),
                Op::Clear => self.senders.clear(),
            }
        }
    }

    /// Sends `msg` to every open receiver, and drops the senders of the others. The last sender
    /// takes `msg` itself, so that an event is cloned once per receiver, the clone that queued
    /// it included.
    fn send(&mut self, msg: T) {
        let mut msg = Some(msg);
        let last = self.senders.len().saturating_sub(1);
        let mut index = 0;
        self.senders.retain(|sender| {
            let msg = if index == last { msg.take() } else { msg.clone() };
            index += 1;
            msg.is_some_and(|msg| sender.send(msg).is_ok())
        });
    }
}

impl<T> Drop for Delivery<'_, T> {
    fn drop(&mut self) {
        if self.returned {
            return;
        }
        let mut inner = self.inner.lock();
        inner.senders = std::mem::take(&mut self.senders);
        inner.delivering = false;
    }
}

impl<T> Default for Dispatcher<T>
where
    T: Clone,
{
    fn default() -> Self {
        let inner =
            Inner { senders: Vec::new(), paused: 0, delivering: false, queued: VecDeque::new() };
        Self { inner: Arc::new(Mutex::new(inner)) }
    }
}

impl<T> Dispatcher<T>
where
    T: Clone,
{
    pub fn register(&self) -> mpsc::UnboundedReceiver<T> {
        let (tx, rx) = mpsc::unbounded_channel();
        self.submit(Op::Register(tx));
        rx
    }

    /// Sends `msg` to every receiver. While a [`Paused`] guard lives, or another thread
    /// delivers, it goes out later, in order, and this returns at once.
    pub fn dispatch(&self, msg: &T) {
        self.submit(Op::Dispatch(msg.clone()));
    }

    pub fn clear(&self) {
        self.submit(Op::Clear);
    }

    /// Queues `op`, and delivers the queue unless a guard or another delivery holds it.
    fn submit(&self, op: Op<T>) {
        let mut inner = self.inner.lock();
        inner.queued.push_back(op);
        let Some(delivery) = Delivery::begin(&self.inner, &mut inner) else { return };
        drop(inner);
        delivery.run();
    }

    /// Holds back every dispatch, registration and clear until the returned guard drops, then
    /// does them in order. A caller can so put work between an event and the events after it,
    /// and take its own locks meanwhile: nothing is sent until the guard drops, which it then
    /// does after it released them. Guards nest: the last one to drop releases.
    pub fn pause(&self) -> Paused<T> {
        self.inner.lock().paused += 1;
        Paused(self.inner.clone())
    }
}

/// Returned by [`Dispatcher::pause`]: the dispatcher holds back what it is asked to do while
/// this lives.
#[must_use = "dropping the guard releases the dispatcher at once"]
pub struct Paused<T>(Arc<Mutex<Inner<T>>>)
where
    T: Clone;

impl<T> Drop for Paused<T>
where
    T: Clone,
{
    fn drop(&mut self) {
        let mut inner = self.0.lock();
        inner.paused -= 1;
        let Some(delivery) = Delivery::begin(&self.0, &mut inner) else { return };
        drop(inner);
        delivery.run();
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

    fn received(events: &mut mpsc::UnboundedReceiver<u32>) -> Vec<u32> {
        std::iter::from_fn(|| events.try_recv().ok()).collect()
    }

    /// What the dispatcher is asked to do while paused waits for the last guard, and then
    /// happens in the order in which it was asked.
    #[test]
    fn a_pause_holds_back_what_comes_after_it_in_order() {
        let dispatcher = Dispatcher::<u32>::default();
        let mut early = dispatcher.register();
        dispatcher.dispatch(&1);
        let outer = dispatcher.pause();
        dispatcher.dispatch(&2);
        let inner = dispatcher.pause();
        let mut late = dispatcher.register();
        dispatcher.dispatch(&3);
        dispatcher.clear();
        dispatcher.dispatch(&4);

        drop(inner);
        assert_eq!(received(&mut early), [1], "held while a guard lives");
        drop(outer);
        assert_eq!(received(&mut early), [2, 3], "in order, and nothing after the clear");
        assert_eq!(received(&mut late), [3], "registered after 2");
        assert!(early.is_closed() && late.is_closed(), "the clear dropped both senders");

        let mut again = dispatcher.register();
        dispatcher.dispatch(&5);
        assert_eq!(received(&mut again), [5], "no longer paused");
    }

    /// A task that runs at once when a send wakes it, on the thread that sends, as some executors
    /// poll a task. It uses the dispatcher right away. It holds the dispatcher weakly: the
    /// dispatcher holds it, through the receiver that it waits on, until it wakes.
    struct Reentrant {
        dispatcher: std::sync::Weak<Mutex<Inner<u32>>>,
        /// Registered by the task, once it woke.
        late: Mutex<Option<mpsc::UnboundedReceiver<u32>>>,
    }

    impl std::task::Wake for Reentrant {
        fn wake(self: Arc<Self>) {
            self.wake_by_ref();
        }

        fn wake_by_ref(self: &Arc<Self>) {
            let Some(inner) = self.dispatcher.upgrade() else { return };
            let dispatcher = Dispatcher { inner };
            dispatcher.dispatch(&2);
            *self.late.lock() = Some(dispatcher.register());
            drop(dispatcher.pause());
            dispatcher.dispatch(&3);
        }
    }

    /// Runs `work` on a thread of its own, and fails once it takes longer than five seconds.
    fn bounded(what: &str, work: impl FnOnce() + Send + 'static) {
        let (done, returned) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            work();
            let _ = done.send(());
        });
        // A thread that panicked drops its sender, and the join below reports the panic.
        let waited = returned.recv_timeout(std::time::Duration::from_secs(5));
        if let Err(std::sync::mpsc::RecvTimeoutError::Timeout) = waited {
            panic!("{what} did not return within five seconds");
        }
        thread.join().expect(what);
    }

    /// A send that wakes [`Reentrant`] holds no lock of the dispatcher, whether a dispatch or the
    /// end of a pause sends. What the woken task dispatches goes out after the event that woke
    /// it, and what it registers gets only what it dispatched after that.
    #[test]
    fn a_task_that_a_send_wakes_can_use_the_dispatcher_at_once() {
        for paused in [false, true] {
            let dispatcher = Dispatcher::<u32>::default();
            let mut events = dispatcher.register();
            let task = Arc::new(Reentrant {
                dispatcher: Arc::downgrade(&dispatcher.inner),
                late: Mutex::default(),
            });
            let waker = std::task::Waker::from(task.clone());
            let polled = events.poll_recv(&mut Context::from_waker(&waker));
            assert!(polled.is_pending(), "the task waits for the first event");

            let pause = paused.then(|| dispatcher.pause());
            bounded("the send that wakes the task", {
                let dispatcher = dispatcher.clone();
                move || {
                    dispatcher.dispatch(&1);
                    drop(pause);
                }
            });
            assert_eq!(received(&mut events), [1, 2, 3], "paused: {paused}");
            let late = task.late.lock().take().expect("the task woke");
            assert_eq!(received(&mut { late }), [3], "paused: {paused}");
        }
    }
}
