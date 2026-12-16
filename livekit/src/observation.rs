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

//! Per-object observation. Values are copied under the object's authoritative
//! locks; child handles and native WebRTC queries are not deep snapshots.
//! Each core write is a commit. Multi-step operations may publish multiple
//! revisions, including equal value content; revisions are not equality keys.
use parking_lot::{RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::{
    ops::{Deref, DerefMut},
    sync::Arc,
};

/// An owned observation of one object's core-owned state.
#[derive(Clone, Debug)]
pub struct StateSnapshot<T> {
    /// Opaque revision belonging only to this object instance.
    pub revision: u64,
    /// Removal is final; reconnect and unpublishing a reusable local track are not.
    pub terminal: bool,
    /// Owned values; any child handles within this value remain live.
    pub value: T,
}

#[derive(Default, Clone, Copy)]
pub(crate) struct Stamp {
    revision: u64,
    terminal: bool,
}

/// Shared only by the authoritative locks of a single object.
pub(crate) struct StateRevision {
    stamp: tokio::sync::watch::Sender<Stamp>,
}

impl Default for StateRevision {
    fn default() -> Self {
        Self { stamp: tokio::sync::watch::Sender::new(Stamp::default()) }
    }
}

/// A stamp that is written and not announced yet. The drop wakes the waits, so the caller
/// drops it after it released the authoritative locks.
pub(crate) struct Wake<'a> {
    stamp: &'a tokio::sync::watch::Sender<Stamp>,
    changed: bool,
}

impl Drop for Wake<'_> {
    fn drop(&mut self) {
        // The watch releases its own lock before it wakes, so a waker can read the source.
        self.stamp.send_if_modified(|_| self.changed);
    }
}

impl StateRevision {
    /// Caller holds every authoritative read lock represented by `value`, until
    /// this returns. Writers advance the revision before releasing their lock.
    pub(crate) fn snapshot<T>(&self, value: T) -> StateSnapshot<T> {
        let stamp = *self.stamp.borrow();
        StateSnapshot { revision: stamp.revision, terminal: stamp.terminal, value }
    }

    /// Writes the stamp and wakes nobody. A `false` from the closure keeps the watch silent.
    fn write(&self, write: impl FnOnce(&mut Stamp) -> bool) -> Wake<'_> {
        let mut changed = false;
        self.stamp.send_if_modified(|stamp| {
            changed = write(stamp);
            false
        });
        Wake { stamp: &self.stamp, changed }
    }

    fn advance(&self) -> Wake<'_> {
        self.write(|stamp| {
            stamp.revision = stamp.revision.checked_add(1).expect("state revision exhausted");
            true
        })
    }

    /// Hold the returned wake until authoritative locks are released.
    pub(crate) fn mark_finished(&self) -> Wake<'_> {
        self.write(|stamp| {
            let first = !stamp.terminal;
            if first {
                stamp.revision = stamp.revision.checked_add(1).expect("state revision exhausted");
                stamp.terminal = true;
            }
            first
        })
    }

    pub(crate) fn is_terminal(&self) -> bool {
        self.stamp.borrow().terminal
    }

    #[cfg(test)]
    fn finish(&self) {
        drop(self.mark_finished());
    }

    /// Returns after the terminal revision. A caller can drop it and wait again.
    pub(crate) async fn finished(&self) {
        let _ = self.stamp.subscribe().wait_for(|stamp| stamp.terminal).await;
    }

    pub(crate) async fn wait(&self, since: Option<u64>) -> bool {
        // A receiver for each wait: observers are independent and keep no cursor here.
        let mut stamps = self.stamp.subscribe();
        let stamp = *stamps
            .wait_for(|stamp| since != Some(stamp.revision) || stamp.terminal)
            .await
            .expect("the sender lives in self");
        since != Some(stamp.revision)
    }
}

/// A core lock whose writes cannot omit revision publication. There is no
/// mirrored domain state, observer registry, background task or subscriber queue.
// Getters keep shared parking_lot reads. Only a write takes the revision stamp.
pub(crate) struct Observed<T> {
    value: RwLock<T>,
    revision: Arc<StateRevision>,
}
impl<T> Observed<T> {
    pub(crate) fn new(value: T, revision: &Arc<StateRevision>) -> Self {
        Self { value: RwLock::new(value), revision: revision.clone() }
    }
    pub(crate) fn read(&self) -> RwLockReadGuard<'_, T> {
        self.value.read()
    }
    pub(crate) fn write(&self) -> Write<'_, T> {
        Write { guard: Some(self.value.write()), revision: &self.revision, dirty: false }
    }
}
pub(crate) struct Write<'a, T> {
    dirty: bool,
    guard: Option<RwLockWriteGuard<'a, T>>,
    revision: &'a StateRevision,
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
        // Acquire the commit guard while the domain lock still protects the values.
        // Release the domain lock first, then announce the stamp and wake outside both.
        let publication = self.dirty.then(|| self.revision.advance());
        drop(self.guard.take());
        drop(publication);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        future::Future,
        pin::pin,
        sync::atomic::{AtomicUsize, Ordering},
        task::{Context, Poll, Wake, Waker},
    };

    #[derive(Default)]
    struct Wakes(AtomicUsize);
    impl Wake for Wakes {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn independent_observers_register_before_change_and_coalesce() {
        let a = Arc::new(StateRevision::default());
        let b = Arc::new(StateRevision::default());
        let value = Observed::new(vec![0], &a);
        let historical = {
            let value = value.read();
            a.snapshot(value.clone())
        };
        let mut first = pin!(a.wait(Some(0)));
        let mut second = pin!(a.wait(Some(0)));
        let mut other = pin!(b.wait(Some(0)));
        let wakes: [Arc<Wakes>; 3] = std::array::from_fn(|_| Arc::default());
        for (mut wait, wakes) in
            [first.as_mut(), second.as_mut(), other.as_mut()].into_iter().zip(&wakes)
        {
            assert!(wait
                .as_mut()
                .poll(&mut Context::from_waker(&Waker::from(wakes.clone())))
                .is_pending());
        }
        value.write().push(1);
        value.write().push(2);
        assert!(wakes[0].0.load(Ordering::SeqCst) > 0);
        assert!(wakes[1].0.load(Ordering::SeqCst) > 0);
        assert_eq!(wakes[2].0.load(Ordering::SeqCst), 0);
        assert!(first.await && second.await);
        assert_eq!(historical.value, vec![0]);
        let latest = {
            let value = value.read();
            a.snapshot(value.clone())
        };
        assert_eq!(latest.value, vec![0, 1, 2]);
        assert_eq!(latest.revision, 2);
        b.finish();
        assert!(other.await);
        assert!(!b.wait(Some(1)).await);
        assert!(b.wait(None).await);
    }

    #[test]
    fn publication_wakes_after_unlock_and_dropped_wait_does_not_cancel_siblings() {
        struct ReadOnWake {
            value: Arc<Observed<u64>>,
            seen: AtomicUsize,
        }
        impl Wake for ReadOnWake {
            fn wake(self: Arc<Self>) {
                let value = self.value.value.try_read().expect("domain lock held during wake");
                let snapshot = self.value.revision.snapshot(*value);
                assert_eq!(snapshot.revision, snapshot.value + u64::from(snapshot.terminal));
                self.seen.fetch_add(1, Ordering::SeqCst);
            }
        }
        let revision = Arc::new(StateRevision::default());
        let value = Arc::new(Observed::new(0, &revision));
        let wake = Arc::new(ReadOnWake { value: value.clone(), seen: AtomicUsize::new(0) });
        let waker = Waker::from(wake.clone());
        let mut cx = Context::from_waker(&waker);
        let mut abandoned = Box::pin(revision.wait(Some(0)));
        let mut sibling = Box::pin(revision.wait(Some(0)));
        assert!(abandoned.as_mut().poll(&mut cx).is_pending());
        assert!(sibling.as_mut().poll(&mut cx).is_pending());
        drop(abandoned);
        *value.write() = 1;
        assert!(wake.seen.load(Ordering::SeqCst) > 0);
        assert_eq!(sibling.as_mut().poll(&mut cx), Poll::Ready(true));
        let mut terminal = Box::pin(revision.wait(Some(1)));
        assert!(terminal.as_mut().poll(&mut cx).is_pending());
        let domain = value.read();
        let publication = revision.mark_finished();
        drop(domain);
        drop(publication);
        assert_eq!(terminal.as_mut().poll(&mut cx), Poll::Ready(true));
        let wakes = wake.seen.load(Ordering::SeqCst);
        revision.finish();
        assert_eq!(wake.seen.load(Ordering::SeqCst), wakes);
        let mut eof = Box::pin(revision.wait(Some(2)));
        assert_eq!(eof.as_mut().poll(&mut cx), Poll::Ready(false));
    }

    #[test]
    fn multiple_authoritative_locks_and_revision_are_coherent() {
        let revision = Arc::new(StateRevision::default());
        let left = Observed::new(0u64, &revision);
        let right = Observed::new(0u64, &revision);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for _ in 0..2000 {
                    *left.write() += 1;
                }
            });
            scope.spawn(|| {
                for _ in 0..2000 {
                    *right.write() += 1;
                }
            });
            for _ in 0..2000 {
                let left = left.read();
                let right = right.read();
                let snapshot = revision.snapshot((*left, *right));
                assert_eq!(snapshot.revision, snapshot.value.0 + snapshot.value.1);
            }
        });
    }

    #[test]
    fn unwinding_writer_still_publishes_and_read_only_guard_does_not() {
        let revision = Arc::new(StateRevision::default());
        let value = Observed::new(0, &revision);
        drop(value.write());
        assert_eq!(revision.snapshot(()).revision, 0);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            *value.write() = 1;
            let mut guard = value.write();
            *guard = 2;
            panic!("mutation interrupted");
        }));
        assert!(result.is_err());
        let value = value.read();
        assert_eq!(revision.snapshot(*value).revision, 2);
    }
    /// A lost wake leaves a follower pending for ever, so the time limit fails the test.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn followers_reach_the_end_while_a_writer_races_their_registration() {
        let revision = Arc::new(StateRevision::default());
        let value = Arc::new(Observed::new(0u64, &revision));
        let followers: Vec<_> = (0..8)
            .map(|_| {
                let (revision, value) = (revision.clone(), value.clone());
                tokio::spawn(async move {
                    let mut since = None;
                    while revision.wait(since).await {
                        let snapshot = revision.snapshot(*value.read());
                        if snapshot.terminal {
                            return snapshot.revision;
                        }
                        since = Some(snapshot.revision);
                    }
                    unreachable!("a follower stops at the terminal state");
                })
            })
            .collect();
        let writer = std::thread::spawn({
            let (revision, value) = (revision.clone(), value.clone());
            move || {
                for _ in 0..50_000 {
                    *value.write() += 1;
                }
                revision.finish();
            }
        });
        for follower in followers {
            let end = tokio::time::timeout(std::time::Duration::from_secs(20), follower).await;
            assert_eq!(end.expect("a follower lost a wake").unwrap(), 50_001);
        }
        writer.join().unwrap();
    }
}
