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

#[derive(Debug)]
struct Inner<T> {
    senders: Vec<mpsc::UnboundedSender<T>>,
    /// How many [`Paused`] guards live.
    paused: usize,
    /// What the dispatcher was asked to do while paused, in order.
    queued: VecDeque<Op<T>>,
}

#[derive(Debug)]
enum Op<T> {
    Dispatch(T),
    Register(mpsc::UnboundedSender<T>),
    Clear,
}

impl<T> Inner<T>
where
    T: Clone,
{
    fn run(&mut self, op: Op<T>) {
        if self.paused > 0 {
            self.queued.push_back(op);
            return;
        }
        match op {
            Op::Dispatch(msg) => self.senders.retain(|sender| sender.send(msg.clone()).is_ok()),
            Op::Register(sender) => self.senders.push(sender),
            Op::Clear => self.senders.clear(),
        }
    }
}

impl<T> Default for Dispatcher<T>
where
    T: Clone,
{
    fn default() -> Self {
        let inner = Inner { senders: Vec::new(), paused: 0, queued: VecDeque::new() };
        Self { inner: Arc::new(Mutex::new(inner)) }
    }
}

impl<T> Dispatcher<T>
where
    T: Clone,
{
    pub fn register(&self) -> mpsc::UnboundedReceiver<T> {
        let (tx, rx) = mpsc::unbounded_channel();
        self.inner.lock().run(Op::Register(tx));
        rx
    }

    pub fn dispatch(&self, msg: &T) {
        let mut inner = self.inner.lock();
        if inner.paused > 0 {
            inner.queued.push_back(Op::Dispatch(msg.clone()));
            return;
        }
        inner.senders.retain(|sender| sender.send(msg.clone()).is_ok());
    }

    pub fn clear(&self) {
        self.inner.lock().run(Op::Clear);
    }

    /// Holds back every dispatch, registration and clear until the returned guard drops, then
    /// does them in order. A caller can so put work between an event and the events after it,
    /// without a lock across that work. Guards nest: the last one to drop releases.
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
        if inner.paused == 0 {
            for op in std::mem::take(&mut inner.queued) {
                inner.run(op);
            }
        }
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
}
