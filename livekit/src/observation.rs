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
    task::Poll,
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
#[derive(Default)]
pub(crate) struct StateRevision {
    stamp: kio::Shared<Stamp>,
}

impl StateRevision {
    /// Caller holds every authoritative read lock represented by `value`, until
    /// this returns. Writers advance the revision before releasing their lock.
    pub(crate) fn snapshot<T>(&self, value: T) -> StateSnapshot<T> {
        let stamp = *self.stamp.read();
        StateSnapshot { revision: stamp.revision, terminal: stamp.terminal, value }
    }

    fn advance(&self) -> kio::Mut<'_, Stamp> {
        let mut stamp = self.stamp.lock();
        stamp.revision = stamp.revision.checked_add(1).expect("state revision exhausted");
        stamp
    }

    /// Hold the returned publication guard until authoritative locks are released.
    /// kio publishes and wakes on drop, so callbacks can read the source safely.
    pub(crate) fn mark_finished(&self) -> kio::Mut<'_, Stamp> {
        let mut stamp = self.stamp.lock();
        if !stamp.terminal {
            stamp.revision = stamp.revision.checked_add(1).expect("state revision exhausted");
            stamp.terminal = true;
        }
        stamp
    }

    pub(crate) fn is_terminal(&self) -> bool {
        self.stamp.read().terminal
    }
    #[cfg(test)]
    fn finish(&self) {
        drop(self.mark_finished());
    }

    pub(crate) async fn wait(&self, since: Option<u64>) -> bool {
        let stamp = self
            .stamp
            .wait(|stamp| {
                if since != Some(stamp.revision) || stamp.terminal {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            })
            .await;
        since != Some(stamp.revision)
    }
}

/// A core lock whose writes cannot omit revision publication. There is no
/// mirrored domain state, observer registry, background task or subscriber queue.
// Tracks/publications keep shared parking_lot reads for hot getters; only writes
// acquire the kio revision stamp. Room/participant snapshots instead need one owned graph lock.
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
        // Release the domain lock first, then let kio publish and wake outside both.
        let publication = self.dirty.then(|| self.revision.advance());
        drop(self.guard.take());
        drop(publication);
    }
}

/// One authoritative value and its public cursor, protected by kio's mutex.
/// Child objects and operation/callback locks remain outside this state.
/// Lock order is Room state -> Participant state -> publication state. Release
/// state guards before callbacks, awaits, or child teardown. Callback unlinking after
/// membership removal runs outside participant state.
pub(crate) struct Owned<T>(kio::Shared<StateSnapshot<T>>);

impl<T> Owned<T> {
    pub(crate) fn new(value: T) -> Self {
        Self(kio::Shared::new(StateSnapshot { revision: 0, terminal: false, value }))
    }

    pub(crate) fn read(&self) -> kio::Ref<'_, StateSnapshot<T>> {
        self.0.read()
    }

    pub(crate) fn write(&self) -> Commit<'_, T> {
        Commit { guard: self.0.lock(), dirty: false }
    }

    pub(crate) fn snapshot<U>(&self, capture: impl FnOnce(&T) -> U) -> StateSnapshot<U> {
        self.read().capture(capture)
    }

    pub(crate) async fn wait<U>(
        &self,
        since: Option<u64>,
        capture: impl FnOnce(&T) -> U,
    ) -> Option<StateSnapshot<U>> {
        let state = self
            .0
            .wait(|state| {
                if since != Some(state.revision) || state.terminal {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            })
            .await;
        (since != Some(state.revision)).then(|| state.capture(capture))
    }

    pub(crate) fn finish(&self) {
        let mut state = self.0.lock();
        if !state.terminal {
            state.revision = state.revision.checked_add(1).expect("state revision exhausted");
            state.terminal = true;
        }
    }
}

impl<T> StateSnapshot<T> {
    fn capture<U>(&self, capture: impl FnOnce(&T) -> U) -> StateSnapshot<U> {
        StateSnapshot {
            revision: self.revision,
            terminal: self.terminal,
            value: capture(&self.value),
        }
    }
}

/// Advances the public cursor once per mutable guard, including equal writes.
/// kio releases the state mutex before notifying observers on guard drop.
pub(crate) struct Commit<'a, T> {
    guard: kio::Mut<'a, StateSnapshot<T>>,
    dirty: bool,
}

impl<T> Commit<'_, T> {
    pub(crate) fn is_terminal(&self) -> bool {
        self.guard.terminal
    }

    /// Internal bookkeeping may wake kio waiters to recheck their predicates,
    /// but does not advance the public revision or commit observable values.
    pub(crate) fn internal_mut(&mut self) -> &mut T {
        &mut self.guard.value
    }
}

impl<T> Deref for Commit<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.guard.value
    }
}

impl<T> DerefMut for Commit<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        if !self.dirty {
            self.guard.revision =
                self.guard.revision.checked_add(1).expect("state revision exhausted");
            self.dirty = true;
        }
        &mut self.guard.value
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        future::Future,
        pin::pin,
        sync::atomic::{AtomicUsize, Ordering},
        task::{Context, Wake, Waker},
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
    #[test]
    fn owned_waiters_snapshot_on_wake_and_cancel_independently() {
        struct SnapshotOnWake(Arc<Owned<u64>>, AtomicUsize);
        impl Wake for SnapshotOnWake {
            fn wake(self: Arc<Self>) {
                let snapshot = self.0.snapshot(|v| *v);
                assert_eq!(snapshot.revision, snapshot.value + u64::from(snapshot.terminal));
                self.1.fetch_add(1, Ordering::SeqCst);
            }
        }
        let state = Arc::new(Owned::new(0));
        let wake = Arc::new(SnapshotOnWake(state.clone(), AtomicUsize::new(0)));
        let waker = Waker::from(wake.clone());
        let mut cx = Context::from_waker(&waker);
        let mut cancelled = Box::pin(state.wait(Some(0), |v| *v));
        let mut sibling = Box::pin(state.wait(Some(0), |v| *v));
        assert!(cancelled.as_mut().poll(&mut cx).is_pending());
        assert!(sibling.as_mut().poll(&mut cx).is_pending());
        drop(cancelled);
        drop(state.read());
        drop(state.write());
        assert_eq!(wake.1.load(Ordering::SeqCst), 0);
        *state.write() = 1;
        assert!(wake.1.load(Ordering::SeqCst) > 0);
        let Poll::Ready(Some(snapshot)) = sibling.as_mut().poll(&mut cx) else {
            panic!("lost wake")
        };
        assert_eq!((snapshot.revision, snapshot.value), (1, 1));
        state.finish();
        let mut terminal = Box::pin(state.wait(Some(1), |v| *v));
        let Poll::Ready(Some(snapshot)) = terminal.as_mut().poll(&mut cx) else {
            panic!("terminal lost")
        };
        assert!(snapshot.terminal);
        let mut eof = Box::pin(state.wait(Some(snapshot.revision), |v| *v));
        assert!(matches!(eof.as_mut().poll(&mut cx), Poll::Ready(None)));
        state.finish();
        assert_eq!(state.read().revision, snapshot.revision);
    }

    #[test]
    fn owned_commits_equal_aba_and_unwinding_writes() {
        let state = Owned::new(0);
        *state.write() = 0;
        *state.write() = 1;
        *state.write() = 0;
        assert_eq!(state.snapshot(|v| *v).revision, 3);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut guard = state.write();
            *guard = 2;
            panic!("interrupted write");
        }));
        assert!(result.is_err());
        let snapshot = state.snapshot(|v| *v);
        assert_eq!((snapshot.revision, snapshot.value), (4, 2));

        let fields = Owned::new((0, 0));
        fields.write().internal_mut().1 = 10;
        assert_eq!(fields.read().revision, 0);
        {
            let mut guard = fields.write();
            guard.0 = 1;
            guard.0 = 2;
            guard.internal_mut().1 = 20;
        }
        let snapshot = fields.snapshot(|v| *v);
        assert_eq!((snapshot.revision, snapshot.value), (1, (2, 20)));

        // Overflow must fail before returning mutable access to domain state.
        fields.0.lock().revision = u64::MAX;
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            fields.write().0 = 3;
        }));
        assert!(result.is_err());
        let snapshot = fields.snapshot(|v| *v);
        assert_eq!((snapshot.revision, snapshot.value), (u64::MAX, (2, 20)));
    }

    #[tokio::test]
    async fn owned_registration_and_concurrent_fields_are_coherent() {
        let state = Owned::new((0u64, 0u64));
        // This covers mutation before the first poll, not the registration race.
        // kio's version-aware park_value handles that race; the parked-waiter test
        // above covers mutation after registration.
        let initial = state.wait(Some(0), |v| *v);
        state.write().0 += 1;
        assert_eq!(initial.await.unwrap().revision, 1);
        std::thread::scope(|scope| {
            for field in 0..2 {
                let state = &state;
                scope.spawn(move || {
                    for _ in 0..2000 {
                        if field == 0 {
                            state.write().0 += 1;
                        } else {
                            state.write().1 += 1;
                        }
                    }
                });
            }
            for _ in 0..2000 {
                let snapshot = state.snapshot(|v| *v);
                assert_eq!(snapshot.revision, snapshot.value.0 + snapshot.value.1);
            }
        });
        assert_eq!(state.read().revision, 4001);
    }
}
