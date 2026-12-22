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

//! The change signal of one object.
//!
//! The values stay under the lock of the object. [`Observed`] is that lock: a write of its
//! value bumps one signal, and the signal also carries the end. A reader waits on the
//! signal with [`Changes`] and then reads the object. There is no copy of the state, no
//! observer registry, no task and no queue.
use parking_lot::{RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::ops::{Deref, DerefMut};
use tokio::sync::watch;

// Finishing seals the object under its locks. Readers can only see EOF once the
// final notification has been published after those locks are released.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum End {
    Open,
    Finishing,
    Ended,
}

/// The changes of one object, for one reader.
///
/// It carries no value: after [`Changes::next`] returns `true`, read the object. Each reader
/// has its own position, so readers are independent.
#[derive(Debug)]
pub struct Changes(watch::Receiver<End>);

impl Changes {
    /// Waits for a change that this reader did not see, and returns `true`. Returns `false`
    /// when the object ended and this reader saw its last change.
    ///
    /// The first call returns at once, so a loop also reads the start values. The end is a
    /// change, so a loop also reads the last values. Changes between two calls are one
    /// result. The call starts no task, and a caller can drop it.
    pub async fn next(&mut self) -> bool {
        {
            let state = self.0.borrow();
            if *state == End::Ended && !state.has_changed() {
                return false;
            }
        }
        // The sender lives in the object: a dropped object is an ended one.
        self.0.changed().await.is_ok()
    }

    #[cfg(test)]
    pub(crate) fn is_ended(&self) -> bool {
        *self.0.borrow() == End::Ended
    }
}

/// A core lock that carries the change signal of its object.
///
/// A write that changed the value is a new version of the watch channel, and the channel
/// also marks the end of the object. The wake of a reader always comes after the
/// unlock: a wake can run a reader inline, and that reader takes the lock. The watch
/// releases its own lock before it wakes.
// Getters keep shared parking_lot reads. Only a write that changed the value signals.
pub(crate) struct Observed<T> {
    value: RwLock<T>,
    ended: watch::Sender<End>,
}
impl<T> Observed<T> {
    pub(crate) fn new(value: T) -> Self {
        Self { value: RwLock::new(value), ended: watch::Sender::new(End::Open) }
    }
    pub(crate) fn read(&self) -> RwLockReadGuard<'_, T> {
        self.value.read()
    }
    pub(crate) fn write(&self) -> Write<'_, T> {
        Write { guard: Some(self.value.write()), ended: &self.ended, dirty: false }
    }

    pub(crate) fn changes(&self) -> Changes {
        let mut changes = self.ended.subscribe();
        changes.mark_changed();
        Changes(changes)
    }

    pub(crate) fn is_terminal(&self) -> bool {
        *self.ended.borrow() != End::Open
    }

    /// Ends the object: writes the end under this lock, so no write crosses it, and wakes
    /// the readers after the unlock. `also_locked` holds the other locks of the object that
    /// the end must not cross. A second call does nothing.
    pub(crate) fn finish<G>(&self, also_locked: G) {
        let value = self.value.read();
        let mut first = false;
        self.ended.send_if_modified(|ended| {
            if *ended == End::Open {
                *ended = End::Finishing;
                first = true;
            }
            false
        });
        drop((value, also_locked));
        if first {
            self.ended.send_replace(End::Ended);
        }
    }

    /// Returns after the end. A caller can drop it and wait again.
    pub(crate) async fn finished(&self) {
        let _ = self.ended.subscribe().wait_for(|ended| *ended == End::Ended).await;
    }
}

fn announce(ended: &watch::Sender<End>) {
    ended.send_if_modified(|state| *state == End::Open);
}

pub(crate) struct Write<'a, T> {
    dirty: bool,
    guard: Option<RwLockWriteGuard<'a, T>>,
    ended: &'a watch::Sender<End>,
}
impl<T> Deref for Write<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        self.guard.as_deref().expect("live write guard")
    }
}
impl<T> DerefMut for Write<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        self.dirty = true;
        self.guard.as_deref_mut().expect("live write guard")
    }
}
impl<T> Drop for Write<'_, T> {
    fn drop(&mut self) {
        // The lock goes first. A reader that wakes then finds the new value.
        drop(self.guard.take());
        if self.dirty {
            announce(self.ended);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        future::Future,
        pin::pin,
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        },
        task::{Context, Poll, Wake, Waker},
    };

    #[derive(Default)]
    struct Wakes(AtomicUsize);
    impl Wake for Wakes {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// One poll of `next`. A pending poll consumes nothing, so a later poll sees the change.
    fn poll(changes: &mut Changes) -> Poll<bool> {
        pin!(changes.next()).poll(&mut Context::from_waker(&Waker::from(Arc::<Wakes>::default())))
    }

    #[test]
    fn readers_are_independent_and_coalesce() {
        let (value, b) = (Observed::new(vec![0]), Observed::new(()));
        let (mut first, mut second, mut other) = (value.changes(), value.changes(), b.changes());
        // The first call is the start value.
        for changes in [&mut first, &mut second, &mut other] {
            assert_eq!(poll(changes), Poll::Ready(true));
            assert!(poll(changes).is_pending());
        }
        let wakes: [Arc<Wakes>; 2] = std::array::from_fn(|_| Arc::default());
        {
            let mut parked = pin!(first.next());
            let mut unrelated = pin!(other.next());
            for (wait, wakes) in [parked.as_mut(), unrelated.as_mut()].into_iter().zip(&wakes) {
                assert!(wait
                    .poll(&mut Context::from_waker(&Waker::from(wakes.clone())))
                    .is_pending());
            }
            value.write().push(1);
            value.write().push(2);
            assert!(wakes[0].0.load(Ordering::SeqCst) > 0);
            assert_eq!(wakes[1].0.load(Ordering::SeqCst), 0);
        }
        // Two writes are one result, and each reader gets it.
        for changes in [&mut first, &mut second] {
            assert_eq!(poll(changes), Poll::Ready(true));
            assert!(poll(changes).is_pending());
        }
        assert_eq!(*value.read(), vec![0, 1, 2]);
        // A reader that starts late gets the current value as its start.
        assert_eq!(poll(&mut value.changes()), Poll::Ready(true));
        b.finish(());
        // The end is one last change, then nothing.
        let mut late = b.changes();
        for changes in [&mut other, &mut late] {
            assert_eq!(poll(changes), Poll::Ready(true));
            assert_eq!(poll(changes), Poll::Ready(false));
            assert_eq!(poll(changes), Poll::Ready(false), "the end stays");
        }
        assert!(poll(&mut first).is_pending(), "another object ended");
        let mut last = b.changes();
        drop(b);
        assert_eq!(poll(&mut last), Poll::Ready(true), "unread end survives sender drop");
        assert_eq!(poll(&mut last), Poll::Ready(false));
    }

    #[test]
    fn the_wake_comes_after_the_unlock_and_a_dropped_wait_keeps_its_siblings() {
        struct ReadOnWake {
            value: Arc<Observed<u64>>,
            seen: AtomicUsize,
        }
        impl Wake for ReadOnWake {
            fn wake(self: Arc<Self>) {
                let value = self.value.value.try_read().expect("domain lock held during wake");
                assert_eq!(*value, 1, "the wake came before the value");
                self.seen.fetch_add(1, Ordering::SeqCst);
            }
        }
        let value = Arc::new(Observed::new(0));
        let wake = Arc::new(ReadOnWake { value: value.clone(), seen: AtomicUsize::new(0) });
        let waker = Waker::from(wake.clone());
        let mut cx = Context::from_waker(&waker);
        let (mut left, mut right) = (value.changes(), value.changes());
        assert_eq!((poll(&mut left), poll(&mut right)), (Poll::Ready(true), Poll::Ready(true)));
        {
            let mut abandoned = Box::pin(left.next());
            let mut sibling = Box::pin(right.next());
            assert!(abandoned.as_mut().poll(&mut cx).is_pending());
            assert!(sibling.as_mut().poll(&mut cx).is_pending());
            drop(abandoned);
            *value.write() = 1;
            assert!(wake.seen.load(Ordering::SeqCst) > 0);
            assert_eq!(sibling.as_mut().poll(&mut cx), Poll::Ready(true));
        }
        let mut end = Box::pin(right.next());
        assert!(end.as_mut().poll(&mut cx).is_pending());
        // The other locks of the object are released after the end is written and before
        // the wake.
        struct OnDrop<F: FnMut()>(F);
        impl<F: FnMut()> Drop for OnDrop<F> {
            fn drop(&mut self) {
                (self.0)()
            }
        }
        let wakes = wake.seen.load(Ordering::SeqCst);
        value.finish(OnDrop(|| {
            assert!(value.is_terminal(), "the end is visible under the lock");
            assert!(end.as_mut().poll(&mut cx).is_pending(), "EOF before the final wake");
            assert_eq!(wake.seen.load(Ordering::SeqCst), wakes, "the end woke under the lock");
        }));
        assert!(wake.seen.load(Ordering::SeqCst) > wakes);
        assert_eq!(end.as_mut().poll(&mut cx), Poll::Ready(true));
        drop(end);
        assert_eq!(poll(&mut right), Poll::Ready(false));
        // A second end changes nothing and wakes nobody.
        let wakes = wake.seen.load(Ordering::SeqCst);
        value.finish(());
        assert_eq!(wake.seen.load(Ordering::SeqCst), wakes);
        // The reader that was dropped mid-wait lost nothing: it sees the end too.
        assert_eq!(poll(&mut left), Poll::Ready(true));
        assert_eq!(poll(&mut left), Poll::Ready(false));
    }

    #[test]
    fn an_unwinding_writer_still_signals_and_a_read_only_guard_does_not() {
        let value = Observed::new(0);
        let mut changes = value.changes();
        assert_eq!(poll(&mut changes), Poll::Ready(true));
        drop(value.write());
        assert!(poll(&mut changes).is_pending());
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut guard = value.write();
            *guard = 2;
            panic!("mutation interrupted");
        }));
        assert!(result.is_err());
        assert_eq!(poll(&mut changes), Poll::Ready(true));
        assert_eq!(*value.read(), 2);
    }

    /// A lost wake leaves a follower pending for ever, so the time limit fails the test.
    /// A follower that reads after its last wake must find the last value.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn followers_reach_the_end_while_a_writer_races_their_registration() {
        let value = Arc::new(Observed::new(0u64));
        let followers: Vec<_> = (0..8)
            .map(|_| {
                let value = value.clone();
                tokio::spawn(async move {
                    let mut changes = value.changes();
                    // No read after the loop: the last change of the loop is the end.
                    let mut seen = 0;
                    while changes.next().await {
                        let now = *value.read();
                        assert!(now >= seen, "a value went back");
                        seen = now;
                    }
                    seen
                })
            })
            .collect();
        let writer = std::thread::spawn({
            let value = value.clone();
            move || {
                for _ in 0..50_000 {
                    *value.write() += 1;
                }
                value.finish(());
            }
        });
        for follower in followers {
            let end = tokio::time::timeout(std::time::Duration::from_secs(20), follower).await;
            assert_eq!(end.expect("a follower lost a wake").unwrap(), 50_000);
        }
        writer.join().unwrap();
    }
}
