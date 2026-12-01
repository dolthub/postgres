// Copyright 2026 Dolthub, Inc.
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

//! The stop token every long loop of the storage and the engine takes its items and its waits through, so that a
//! requested stop ends the loop within one item, or wakes its wait, instead of only between its big steps (L2).

#![expect(clippy::disallowed_types, reason = "the wait door's own locks, which its condition variables wait on")]

#[cfg(test)]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Weak};

use parking_lot::{Condvar, Mutex, MutexGuard};

use crate::lock::IoMutex;
use crate::thread::{Held, Io};
use crate::{Error, Result};

/// StopReason is why a stop was raised, which the error of what it stopped reports, as Postgres' `ProcessInterrupts`
/// reports the interrupt that stopped a query.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopReason {
    /// A cancel of the running statement a user asked for.
    Cancel,
    /// A cancel of the running statement by `statement_timeout`.
    StatementTimeout,
    /// A cancel of an autovacuum worker's task.
    AutovacuumCancel,
    /// A request that ends the session.
    Terminate,
    /// A request that ends an autovacuum worker.
    AutovacuumTerminate,
    /// The loss of the session's client.
    ConnectionLost,
    /// The end of the session by `transaction_timeout`.
    TransactionTimeout,
    /// The server's shutdown.
    Shutdown,
}

/// REASONS are the reasons in the order a stop keeps them, each as its place plus one.
const REASONS: [StopReason; 8] = [
    StopReason::Cancel,
    StopReason::StatementTimeout,
    StopReason::AutovacuumCancel,
    StopReason::Terminate,
    StopReason::AutovacuumTerminate,
    StopReason::ConnectionLost,
    StopReason::TransactionTimeout,
    StopReason::Shutdown,
];

impl StopReason {
    /// message returns the message of the error a stop for the reason ends a query with, Postgres' wording.
    pub fn message(self) -> &'static str {
        match self {
            StopReason::Cancel => "canceling statement due to user request",
            StopReason::StatementTimeout => "canceling statement due to statement timeout",
            StopReason::AutovacuumCancel => "canceling autovacuum task",
            StopReason::Terminate | StopReason::Shutdown => "terminating connection due to administrator command",
            StopReason::AutovacuumTerminate => "terminating autovacuum process due to administrator command",
            StopReason::ConnectionLost => "connection to client lost",
            StopReason::TransactionTimeout => "terminating connection due to transaction timeout",
        }
    }
}

/// Stop is a server's request to stop, which a raise sets once and for good with the reason of the first raise, and
/// which wakes every wait that took it.
#[derive(Default)]
pub struct Stop {
    /// The place in `REASONS` of the reason of the first raise, plus one, or zero while the stop is not raised.
    raised: AtomicU8,
    /// What a raise tells: the waitables of the waits that took the token, locked after a waitable's state and never
    /// before it.
    waits: IoMutex<Vec<Weak<dyn OnStop>>>,
    /// What a sleep through the token waits on, which a raise wakes.
    sleeping: (Mutex<()>, Condvar),
    /// The check at which a test raises the token, counted across every check.
    #[cfg(any(test, feature = "testing"))]
    raise_at: Mutex<Option<u64>>,
    /// Whether a sleep through the token began its wait, for tests that raise the token only once it waits.
    #[cfg(test)]
    asleep: AtomicBool,
}

impl Stop {
    /// new returns a token not yet raised.
    pub fn new() -> Arc<Stop> {
        Arc::new(Stop::default())
    }

    /// raise requests the stop and wakes every wait that took the token, outside the lock of the waits it tells, since a
    /// wait takes that lock under its waitable's, and under no lock of its caller's, which its `Held` shows. A wake that
    /// reaches a wait that already ended is a spurious one, which its waiter's check of its condition absorbs.
    pub fn raise(&self, held: &mut Held, reason: StopReason) {
        let place = REASONS.iter().position(|kept| *kept == reason).unwrap_or_default() as u8 + 1;
        let _ = self.raised.compare_exchange(0, place, Ordering::Relaxed, Ordering::Relaxed);
        let woken: Vec<Arc<dyn OnStop>> = {
            let mut waits = self.waits.lock(held);
            waits.retain(|wait| wait.strong_count() > 0);
            waits.iter().filter_map(Weak::upgrade).collect()
        };
        for wait in woken {
            wait.on_stop(held, reason);
        }
        drop(self.sleeping.0.lock());
        self.sleeping.1.notify_all();
    }

    /// child returns a token the raise of this one raises too, as a statement's stop is raised by its session's, already
    /// raised when this one is.
    pub fn child(self: &Arc<Self>, held: &mut Held) -> Arc<Stop> {
        let child = Stop::new();
        self.adopt(held, &child);
        child
    }

    /// adopt makes a token one this one's raise raises too, raising it at once when this one is raised, so that a
    /// token can have more than one parent.
    pub(crate) fn adopt(self: &Arc<Self>, held: &mut Held, child: &Arc<Stop>) {
        let target: Arc<dyn OnStop> = child.clone();
        self.register(held, &target);
        if let Some(reason) = self.reason() {
            child.raise(held, reason);
        }
    }

    /// raised reports whether the stop was requested.
    pub fn raised(&self) -> bool {
        self.raised.load(Ordering::Relaxed) != 0
    }

    /// reason returns the reason the stop was first raised with, none while it is not raised.
    pub fn reason(&self) -> Option<StopReason> {
        REASONS.get((self.raised.load(Ordering::Relaxed) as usize).checked_sub(1)?).copied()
    }

    /// check fails with `Error::Stopped` once the stop was requested, the check every item of a long loop makes, under no
    /// lock of the checker's, which its `Held` shows, so that a test's raise at a check wakes the token's waits.
    pub fn check(&self, held: &mut Held) -> Result<()> {
        #[cfg(any(test, feature = "testing"))]
        {
            let mut at = self.raise_at.lock();
            match *at {
                Some(0) => {
                    *at = None;
                    drop(at);
                    self.raise(held, StopReason::Shutdown);
                }
                Some(n) => *at = Some(n - 1),
                None => {}
            }
        }
        #[cfg(not(any(test, feature = "testing")))]
        let _ = held;
        self.stopped()
    }

    /// stopped fails with `Error::Stopped` once the stop was requested, the door's own check under a waitable's lock,
    /// which no test's raise at a check counts.
    fn stopped(&self) -> Result<()> {
        match self.reason() {
            Some(reason) => Err(Error::Stopped(reason)),
            None => Ok(()),
        }
    }

    /// wait waits, holding a waitable's lock, until the waitable is notified or the stop is requested, failing with
    /// `Error::Stopped` in the second case, the one door the long loops' waits take.
    #[expect(clippy::disallowed_methods, reason = "the stop door's own wait")]
    pub fn wait<T: Send + 'static>(&self, waiting: &mut Waiting<'_, T, CanWait<'_>>) -> Result<()> {
        #[cfg(test)]
        if let Some(hook) = BEFORE_REGISTER.take() {
            hook();
        }
        let notify: Arc<dyn OnStop> = waiting.waitable.clone();
        self.register(waiting.held, &notify);
        self.stopped()?;
        waiting.waitable.changed.wait(&mut waiting.state);
        self.stopped()
    }

    /// wait_for is `wait` that also ends once the timeout passes, for a loop that wakes on its own schedule too.
    #[expect(clippy::disallowed_methods, reason = "the stop door's own wait")]
    pub fn wait_for<T: Send + 'static>(
        &self,
        waiting: &mut Waiting<'_, T, CanWait<'_>>,
        timeout: std::time::Duration,
    ) -> Result<()> {
        let notify: Arc<dyn OnStop> = waiting.waitable.clone();
        self.register(waiting.held, &notify);
        self.stopped()?;
        waiting.waitable.changed.wait_for(&mut waiting.state, timeout);
        self.stopped()
    }

    /// sleep waits out a pause, such as a pace's, failing with `Error::Stopped` once the stop is requested, which ends
    /// it early.
    #[expect(clippy::disallowed_methods, reason = "the stop door's own wait")]
    pub fn sleep(&self, duration: std::time::Duration) -> Result<()> {
        let mut sleeping = self.sleeping.0.lock();
        self.stopped()?;
        #[cfg(test)]
        self.asleep.store(true, Ordering::Relaxed);
        self.sleeping.1.wait_for(&mut sleeping, duration);
        self.stopped()
    }

    /// register adds what a raise tells, once however often it registers, dropping what is gone.
    fn register(&self, held: &mut Held, target: &Arc<dyn OnStop>) {
        let weak = Arc::downgrade(target);
        let mut waits = self.waits.lock(held);
        waits.retain(|wait| wait.strong_count() > 0);
        if !waits.iter().any(|wait| wait.ptr_eq(&weak)) {
            waits.push(weak);
        }
    }

    /// raise_at raises the token at the check `n` checks from now, which fails, for deterministic tests of a stop
    /// inside a loop.
    #[cfg(any(test, feature = "testing"))]
    pub fn raise_at(&self, n: u64) {
        *self.raise_at.lock() = Some(n);
    }
}

/// Waitable is a state and the condition its waiters wait on, whose waits a raise of the stop wakes.
#[derive(Default)]
pub struct Waitable<T> {
    state: Mutex<T>,
    changed: Condvar,
}

impl<T> Waitable<T> {
    /// new returns a waitable holding a state.
    pub fn new(state: T) -> Arc<Waitable<T>> {
        Arc::new(Waitable { state: Mutex::new(state), changed: Condvar::new() })
    }

    /// lock locks the state to read or change it, lending the taker's `Held` to the guard, which no wait waits on.
    pub fn lock<'a>(self: &'a Arc<Self>, held: &'a mut Held) -> Waiting<'a, T> {
        Waiting { waitable: self, state: self.state.lock(), held, waits: NoWait }
    }

    /// lock_to_wait locks the state with the whole `Io`, whose guard the stop door's waits wait on, so that only a
    /// thread's full `Io`, never a view of it that holds a lock across I/O or ends a transaction, waits on a stop.
    pub fn lock_to_wait<'a>(self: &'a Arc<Self>, io: &'a mut Io) -> Waiting<'a, T, CanWait<'a>> {
        let (held, stop) = io.split();
        Waiting { waitable: self, state: self.state.lock(), held, waits: CanWait(stop) }
    }

    /// notify_all wakes every waiter, after a change to the state.
    pub fn notify_all(&self) {
        self.changed.notify_all();
    }
}

/// Waiting is a waitable's locked state, which derefs to the state and which only `Stop::wait` and `Stop::wait_for`
/// wait on.
pub struct Waiting<'a, T, W = NoWait> {
    waitable: &'a Arc<Waitable<T>>,
    state: MutexGuard<'a, T>,
    /// The taker's `Held`, so that no file door, lending lock, or raise compiles while the state is locked, which a wait
    /// takes the token's list of waits with.
    held: &'a mut Held,
    /// Whether the guard waits, and on which stop.
    waits: W,
}

impl<T: Send + 'static> Waiting<'_, T, CanWait<'_>> {
    /// wait is `Stop::wait` on the stop of the thread that took the guard.
    pub fn wait(&mut self) -> Result<()> {
        let stop = self.waits.0;
        stop.wait(self)
    }

    /// wait_for is `Stop::wait_for` on the stop of the thread that took the guard.
    pub fn wait_for(&mut self, timeout: std::time::Duration) -> Result<()> {
        let stop = self.waits.0;
        stop.wait_for(self, timeout)
    }
}

/// NoWait marks a waitable's guard taken with a `Held`, which no wait waits on.
pub struct NoWait;

/// CanWait marks a waitable's guard taken with the whole `Io`, which the stop door's waits wait on, with the stop of
/// the thread that took it.
pub struct CanWait<'a>(&'a Arc<Stop>);

impl<T, W> std::ops::Deref for Waiting<'_, T, W> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.state
    }
}

impl<T, W> std::ops::DerefMut for Waiting<'_, T, W> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.state
    }
}

/// OnStop is what a raise of the stop tells: a waitable, whose waiters it wakes under its lock so that no waiter misses
/// the wake.
trait OnStop: Send + Sync {
    /// on_stop tells it the stop was requested, and why, under no lock of the raiser's, which its `Held` shows.
    fn on_stop(&self, held: &mut Held, reason: StopReason);
}

impl std::fmt::Debug for Stop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Stop").field("raised", &self.raised()).finish_non_exhaustive()
    }
}

impl<T> std::fmt::Debug for Waitable<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Waitable").finish_non_exhaustive()
    }
}

impl OnStop for Stop {
    fn on_stop(&self, held: &mut Held, reason: StopReason) {
        self.raise(held, reason);
    }
}

impl<T: Send> OnStop for Waitable<T> {
    fn on_stop(&self, _: &mut Held, _: StopReason) {
        #[cfg(test)]
        if self.state.is_locked()
            && let Some(hook) = WAKING.take()
        {
            hook();
        }
        drop(self.state.lock());
        self.changed.notify_all();
    }
}

#[cfg(test)]
thread_local! {
    /// BEFORE_REGISTER runs once on this thread when a wait through a token holds its waitable's lock and has yet to
    /// tell the token, for the tests of a raise during a wait.
    static BEFORE_REGISTER: std::cell::Cell<Option<Box<dyn FnOnce()>>> = const { std::cell::Cell::new(None) };
    /// WAKING runs once on this thread when a raise wakes a waitable whose lock another thread holds, for the same
    /// tests.
    static WAKING: std::cell::Cell<Option<Box<dyn FnOnce()>>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_raise_wakes_a_wait_that_took_the_token() {
        let (stop, waitable) = (Stop::new(), Waitable::new(()));
        crate::thread::scope(&mut crate::thread::Io::testing(), |scope, io| {
            let waiting = scope.spawn(|io| {
                let mut waiting = waitable.lock_to_wait(io);
                stop.wait(&mut waiting)
            });
            while stop.waits.lock(io).is_empty() {
                std::thread::yield_now();
            }
            drop(waitable.lock(io));
            stop.raise(io, StopReason::Shutdown);
            assert!(matches!(waiting.join(io).unwrap(), Err(Error::Stopped(_))));
        });
    }

    #[test]
    fn a_waitable_waited_on_many_times_is_registered_once() {
        let (io, stop, waitable) = (&mut crate::thread::Io::testing(), Stop::new(), Waitable::new(()));
        let target: Arc<dyn OnStop> = waitable.clone();
        for _ in 0..1000 {
            stop.register(io, &target);
        }
        assert_eq!(stop.waits.lock(io).len(), 1);
        drop((target, waitable));
        stop.register(io, &(Waitable::new(()) as Arc<dyn OnStop>));
        assert_eq!(stop.waits.lock(io).len(), 1);
    }

    #[test]
    fn a_raise_raises_the_children_taken_before_it_and_a_child_taken_after_it_starts_raised() {
        let (io, parent) = (&mut crate::thread::Io::testing(), Stop::new());
        let (child, other) = (parent.child(io), Stop::new());
        let grandchild = child.child(io);
        child.raise(io, StopReason::Shutdown);
        assert!(!parent.raised() && child.raised() && grandchild.raised());
        let sibling = parent.child(io);
        parent.raise(io, StopReason::Shutdown);
        assert!(sibling.raised() && !other.raised());
        assert!(parent.child(io).raised());
    }

    #[test]
    fn a_raise_ends_a_sleep_through_the_token() {
        let stop = Stop::new();
        crate::thread::scope(&mut crate::thread::Io::testing(), |scope, io| {
            let sleeping = scope.spawn(|_| stop.sleep(std::time::Duration::from_secs(3600)));
            while !stop.asleep.load(Ordering::Relaxed) {
                std::thread::yield_now();
            }
            drop(stop.sleeping.0.lock());
            stop.raise(io, StopReason::Shutdown);
            assert!(matches!(sleeping.join(io).unwrap(), Err(Error::Stopped(_))));
        });
    }

    #[test]
    fn a_raise_while_a_wait_holds_its_waitable_before_telling_the_token_ends_the_wait() {
        let (stop, waitable) = (Stop::new(), Waitable::new(()));
        let io = &mut crate::thread::Io::testing();
        stop.wait_for(&mut waitable.lock_to_wait(io), std::time::Duration::ZERO).unwrap();
        let flag = || Arc::new(AtomicBool::new(false));
        let (paused, resume, waking) = (flag(), flag(), flag());
        crate::thread::scope(io, |scope, io| {
            let (pausing, resuming) = (paused.clone(), resume.clone());
            let waiting = scope.spawn(|io| {
                BEFORE_REGISTER.set(Some(Box::new(move || {
                    pausing.store(true, Ordering::SeqCst);
                    while !resuming.load(Ordering::SeqCst) {
                        std::thread::yield_now();
                    }
                })));
                let mut waiting = waitable.lock_to_wait(io);
                stop.wait(&mut waiting)
            });
            while !paused.load(Ordering::SeqCst) {
                std::thread::yield_now();
            }
            let woke = waking.clone();
            let raising = scope.spawn(|io| {
                WAKING.set(Some(Box::new(move || woke.store(true, Ordering::SeqCst))));
                stop.raise(io, StopReason::Shutdown);
            });
            while !waking.load(Ordering::SeqCst) {
                std::thread::yield_now();
            }
            resume.store(true, Ordering::SeqCst);
            assert!(matches!(waiting.join(io).unwrap(), Err(Error::Stopped(_))));
            raising.join(io).unwrap();
        });
    }

    #[test]
    fn a_raise_at_a_check_armed_before_a_wait_ends_the_wait_and_never_fires_under_its_lock() {
        let (stop, waitable) = (Stop::new(), Waitable::new(()));
        crate::thread::scope(&mut crate::thread::Io::testing(), |scope, io| {
            stop.raise_at(0);
            let waiting = scope.spawn(|io| {
                let mut waiting = waitable.lock_to_wait(io);
                stop.wait(&mut waiting)
            });
            while stop.waits.lock(io).is_empty() {
                std::thread::yield_now();
            }
            drop(waitable.lock(io));
            assert!(!stop.raised(), "a wait counted a check toward the test's raise");
            assert!(matches!(stop.check(io), Err(Error::Stopped(_))));
            assert!(matches!(waiting.join(io).unwrap(), Err(Error::Stopped(_))));
        });
    }
}
