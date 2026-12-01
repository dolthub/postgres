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

//! The storage crates' locks. A lock under which no file I/O runs borrows its taker's `Held` for as long as its guard
//! lives, so no file door compiles under it, and a lock held across I/O is taken only with the whole `Io`, which its
//! guard lends back, so it is never taken under one that does no I/O (L1).

#![expect(clippy::disallowed_types, reason = "the lock doors every other lock is taken through")]

use std::ops::{Deref, DerefMut};
use std::sync::{Arc, OnceLock};

use parking_lot::{
    ArcRwLockReadGuard, ArcRwLockWriteGuard, MappedRwLockWriteGuard, Mutex, MutexGuard, RawRwLock, RwLock,
    RwLockReadGuard, RwLockWriteGuard,
};

use crate::Result;
use crate::stop::Waitable;
use crate::thread::{Held, Io, ShortIo, TakesShort};

/// IoMutex is a mutex under which no file I/O runs.
#[derive(Debug, Default)]
pub struct IoMutex<T>(Mutex<T>);

impl<T> IoMutex<T> {
    /// new returns a mutex holding the value.
    pub const fn new(value: T) -> IoMutex<T> {
        IoMutex(Mutex::new(value))
    }

    /// lock takes the mutex, lending the taker's `Held` to the guard.
    pub fn lock<'a>(&'a self, held: &'a mut Held) -> Locked<'a, MutexGuard<'a, T>> {
        Locked { guard: self.0.lock(), held }
    }

    /// lock_all takes each mutex of a list once, in the order of their addresses, which is an array's order, lending the
    /// taker's `Held` to one guard of them all, for a search that reads every partition of a table at once.
    pub fn lock_all<'a>(
        mutexes: impl IntoIterator<Item = &'a IoMutex<T>>,
        held: &'a mut Held,
    ) -> Locked<'a, Vec<MutexGuard<'a, T>>> {
        Locked { guard: take_in_order(mutexes.into_iter().map(|mutex| &mutex.0)), held }
    }

    /// get_mut returns the value of a mutex no one else can reach.
    pub fn get_mut(&mut self) -> &mut T {
        self.0.get_mut()
    }

    /// into_inner returns the value.
    pub fn into_inner(self) -> T {
        self.0.into_inner()
    }
}

/// IoRwLock is a reader-writer lock under which no file I/O runs.
#[derive(Debug, Default)]
pub struct IoRwLock<T>(RwLock<T>);

impl<T> IoRwLock<T> {
    /// new returns a lock holding the value.
    pub const fn new(value: T) -> IoRwLock<T> {
        IoRwLock(RwLock::new(value))
    }

    /// read takes the lock shared, lending the taker's `Held` to the guard.
    pub fn read<'a>(&'a self, held: &'a mut Held) -> Locked<'a, RwLockReadGuard<'a, T>> {
        Locked { guard: self.0.read(), held }
    }

    /// write takes the lock exclusively, lending the taker's `Held` to the guard.
    pub fn write<'a>(&'a self, held: &'a mut Held) -> Locked<'a, RwLockWriteGuard<'a, T>> {
        Locked { guard: self.0.write(), held }
    }

    /// get_mut returns the value of a lock no one else can reach.
    pub fn get_mut(&mut self) -> &mut T {
        self.0.get_mut()
    }

    /// into_inner returns the value.
    pub fn into_inner(self) -> T {
        self.0.into_inner()
    }
}

/// SharedRwLock is a reader-writer lock under which no file I/O runs, shared by its handles, whose guards own their hold
/// on it rather than borrow a handle. A clone is another handle of the same lock, for a list of locks copied whole.
#[derive(Debug, Default)]
pub struct SharedRwLock<T>(Arc<RwLock<T>>);

impl<T> Clone for SharedRwLock<T> {
    fn clone(&self) -> SharedRwLock<T> {
        SharedRwLock(self.0.clone())
    }
}

impl<T> SharedRwLock<T> {
    /// new returns a lock holding the value.
    pub fn new(value: T) -> SharedRwLock<T> {
        SharedRwLock(Arc::new(RwLock::new(value)))
    }

    /// same reports whether two handles are of one lock.
    pub fn same(&self, other: &SharedRwLock<T>) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    /// read takes the lock shared, lending the taker's `Held` to the guard.
    pub fn read<'a>(&self, held: &'a mut Held) -> Locked<'a, ArcRwLockReadGuard<RawRwLock, T>> {
        Locked { guard: self.0.read_arc(), held }
    }

    /// write takes the lock exclusively, lending the taker's `Held` to the guard.
    pub fn write<'a>(&self, held: &'a mut Held) -> Locked<'a, ArcRwLockWriteGuard<RawRwLock, T>> {
        Locked { guard: self.0.write_arc(), held }
    }
}

/// Locked is the guard of a lock under which no file I/O runs, which holds its taker's `Held` until it drops.
pub struct Locked<'a, G> {
    guard: G,
    held: &'a mut Held,
}

impl<'a, G> Locked<'a, G> {
    /// held lends the guard's `Held` on, to take a further lock under it.
    pub fn held(&mut self) -> &mut Held {
        self.held
    }

    /// guard returns the lock's own guard, for a condition variable's wait that the wait door exempts by name.
    pub fn guard(&mut self) -> &mut G {
        &mut self.guard
    }
}

impl<'a, T> Locked<'a, RwLockWriteGuard<'a, T>> {
    /// map narrows an exclusive guard to a part of the locked value, still holding the taker's `Held`.
    pub fn map<U>(self, part: impl FnOnce(&mut T) -> &mut U) -> Locked<'a, MappedRwLockWriteGuard<'a, U>> {
        Locked { guard: RwLockWriteGuard::map(self.guard, part), held: self.held }
    }
}

impl<G: DerefMut> Locked<'_, G> {
    /// split returns the locked value and the guard's `Held` together, to change the one under a further lock the other
    /// takes.
    pub fn split(&mut self) -> (&mut G::Target, &mut Held) {
        (&mut *self.guard, self.held)
    }
}

impl<G: Deref> Locked<'_, G> {
    /// split_ref returns the locked value shared and the guard's `Held` together, to read the one under a further lock
    /// the other takes.
    pub fn split_ref(&mut self) -> (&G::Target, &mut Held) {
        (&*self.guard, self.held)
    }
}

impl<G: Deref> Deref for Locked<'_, G> {
    type Target = G::Target;

    fn deref(&self) -> &G::Target {
        &self.guard
    }
}

impl<G: DerefMut> DerefMut for Locked<'_, G> {
    fn deref_mut(&mut self) -> &mut G::Target {
        &mut self.guard
    }
}

/// take_in_order takes each mutex of a list once, in the order of their addresses, so that two takers of lists that
/// share mutexes never each hold one the other waits for.
fn take_in_order<'a, T>(mutexes: impl Iterator<Item = &'a Mutex<T>>) -> Vec<MutexGuard<'a, T>> {
    let mut mutexes: Vec<&Mutex<T>> = mutexes.collect();
    mutexes.sort_by_key(|mutex| std::ptr::from_ref(*mutex) as usize);
    mutexes.dedup_by(|a, b| std::ptr::eq(*a, *b));
    let mut guards = Vec::with_capacity(mutexes.len());
    for mutex in mutexes {
        #[cfg(any(test, feature = "testing"))]
        if mutex.is_locked()
            && let Some(blocked) = BLOCKED.take()
        {
            blocked();
        }
        guards.push(mutex.lock());
        #[cfg(any(test, feature = "testing"))]
        if guards.len() == 1
            && let Some(between) = BETWEEN_TAKES.take()
        {
            between();
        }
    }
    guards
}

#[cfg(any(test, feature = "testing"))]
thread_local! {
    /// BLOCKED runs once on this thread when a take of a `LongMutex`, or of a mutex of a list, finds it held, for
    /// the tests that a lock's second taker waits for its first.
    static BLOCKED: std::cell::Cell<Option<Box<dyn FnOnce()>>> = const { std::cell::Cell::new(None) };

    /// BETWEEN_TAKES runs once on this thread after a take of a list of mutexes takes its first, for the tests that two
    /// takers of one list wait on each other only for the first.
    static BETWEEN_TAKES: std::cell::Cell<Option<Box<dyn FnOnce()>>> = const { std::cell::Cell::new(None) };
}

/// on_blocked runs a function once, when a take of a `LongMutex`, or of a mutex of a list, on this thread finds it
/// held.
#[cfg(any(test, feature = "testing"))]
pub fn on_blocked(hook: Box<dyn FnOnce()>) {
    BLOCKED.set(Some(hook));
}

/// between_takes runs a function once, when a take of a list of mutexes on this thread has taken its first.
#[cfg(any(test, feature = "testing"))]
pub fn between_takes(hook: Box<dyn FnOnce()>) {
    BETWEEN_TAKES.set(Some(hook));
}

/// Released is what the takers of a lock held across file I/O wait on through the stop door, notified each time the
/// lock is let go of, made when a taker first waits.
#[derive(Debug, Default)]
struct Released(OnceLock<Arc<Waitable<()>>>);

impl Released {
    /// new returns the notifier of a lock no taker waited on yet.
    const fn new() -> Released {
        Released(OnceLock::new())
    }

    /// wait waits through the stop door while `taken` reports the lock held, failing with `Error::Stopped` once the
    /// thread's stop is requested.
    fn wait(&self, io: &mut Io, taken: impl Fn() -> bool) -> Result<()> {
        #[cfg(any(test, feature = "testing"))]
        if let Some(blocked) = BLOCKED.take() {
            blocked();
        }
        let mut waiting = self.0.get_or_init(|| Waitable::new(())).lock_to_wait(io);
        match taken() {
            true => waiting.wait(),
            false => Ok(()),
        }
    }

    /// notify wakes the takers waiting for the lock, once the lock was let go of.
    fn notify(&self, held: &mut Held) {
        if let Some(waitable) = self.0.get() {
            drop(waitable.lock(held));
            waitable.notify_all();
        }
    }
}

/// Notify wakes the takers waiting for the locks a guard held when it is dropped, after the guard let them go.
enum Notify<'a> {
    One(&'a Released),
    Many(Vec<&'a Released>),
}

impl Drop for Notify<'_> {
    #[expect(clippy::disallowed_methods, reason = "the locks' waiters wake however their holder ends")]
    fn drop(&mut self) {
        let held = &mut Held::in_drop();
        match self {
            Notify::One(released) => released.notify(held),
            Notify::Many(released) => released.iter().for_each(|released| released.notify(held)),
        }
    }
}

/// LongMutex is a mutex held across file I/O, which its taker takes with the whole `Io`, so no thread takes it
/// under a lock that does no I/O.
#[derive(Debug, Default)]
pub struct LongMutex<T> {
    lock: Mutex<T>,
    released: Released,
}

impl<T> LongMutex<T> {
    /// new returns a mutex holding the value.
    pub const fn new(value: T) -> LongMutex<T> {
        LongMutex { lock: Mutex::new(value), released: Released::new() }
    }

    /// lock takes the mutex, lending the taker's `Io` to the guard, waiting for its holder through the stop door, and
    /// fails with `Error::Stopped` once the thread's stop is requested.
    pub fn lock<'a>(&'a self, io: &'a mut Io) -> Result<Lending<'a, MutexGuard<'a, T>>> {
        let guard = self.take(io)?;
        Ok(Lending { guard, io, _notify: Notify::One(&self.released) })
    }

    /// take takes the mutex, waiting for its holder through the stop door.
    fn take(&self, io: &mut Io) -> Result<MutexGuard<'_, T>> {
        loop {
            if let Some(guard) = self.lock.try_lock() {
                return Ok(guard);
            }
            self.released.wait(io, || self.lock.is_locked())?;
        }
    }

    /// lock_all takes each mutex of a list once, in the order of their addresses, lending the taker's `Io` to one guard
    /// of them all, for a commit that holds every sequence page it resets.
    pub fn lock_all<'a>(
        mutexes: impl IntoIterator<Item = &'a LongMutex<T>>,
        io: &'a mut Io,
    ) -> Result<Lending<'a, Vec<MutexGuard<'a, T>>>> {
        let mut mutexes: Vec<&LongMutex<T>> = mutexes.into_iter().collect();
        mutexes.sort_by_key(|mutex| std::ptr::from_ref(*mutex) as usize);
        mutexes.dedup_by(|a, b| std::ptr::eq(*a, *b));
        let mut notify = Notify::Many(Vec::with_capacity(mutexes.len()));
        let mut guards = Vec::with_capacity(mutexes.len());
        for mutex in mutexes {
            guards.push(mutex.take(io)?);
            if let Notify::Many(released) = &mut notify {
                released.push(&mutex.released);
            }
        }
        Ok(Lending { guard: guards, io, _notify: notify })
    }

    /// try_lock takes the mutex when it is free, without waiting, so that a holder of a lock under which no file I/O
    /// runs may take it, and does I/O under it only once it lends its `Io` after releasing that lock.
    pub fn try_lock(&self) -> Option<Acquired<'_, T>> {
        let guard = self.lock.try_lock()?;
        Some(Acquired { guard, _notify: Notify::One(&self.released) })
    }

    /// get_mut returns the value of a mutex no one else can reach.
    pub fn get_mut(&mut self) -> &mut T {
        self.lock.get_mut()
    }

    /// into_inner returns the value.
    pub fn into_inner(self) -> T {
        self.lock.into_inner()
    }
}

/// Acquired is a `LongMutex` taken without waiting, under which no file I/O runs until its taker lends its `Io`.
pub struct Acquired<'a, T> {
    guard: MutexGuard<'a, T>,
    _notify: Notify<'a>,
}

impl<T> Deref for Acquired<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.guard
    }
}

impl<'a, T> Acquired<'a, T> {
    /// lend lends the taker's `Io` to the guard, for the I/O the mutex is held across.
    pub fn lend<'i>(self, io: &'i mut Io) -> Lending<'i, MutexGuard<'a, T>>
    where
        'a: 'i,
    {
        Lending { guard: self.guard, io, _notify: self._notify }
    }
}

/// LongRwLock is a reader-writer lock held across file I/O, which its taker takes with the whole `Io`, so no thread
/// takes it under a lock that does no I/O.
#[derive(Debug, Default)]
pub struct LongRwLock<T> {
    lock: RwLock<T>,
    released: Released,
}

impl<T> LongRwLock<T> {
    /// new returns a lock holding the value.
    pub const fn new(value: T) -> LongRwLock<T> {
        LongRwLock { lock: RwLock::new(value), released: Released::new() }
    }

    /// read takes the lock shared, lending the taker's `Io` to the guard, waiting for a writer through the stop door,
    /// and fails with `Error::Stopped` once the thread's stop is requested.
    pub fn read<'a>(&'a self, io: &'a mut Io) -> Result<Lending<'a, RwLockReadGuard<'a, T>>> {
        loop {
            if let Some(guard) = self.lock.try_read() {
                return Ok(Lending { guard, io, _notify: Notify::One(&self.released) });
            }
            self.released.wait(io, || self.lock.is_locked_exclusive())?;
        }
    }

    /// write takes the lock alone, lending the taker's `Io` to the guard, waiting for its holders through the stop
    /// door, and fails with `Error::Stopped` once the thread's stop is requested.
    pub fn write<'a>(&'a self, io: &'a mut Io) -> Result<Lending<'a, RwLockWriteGuard<'a, T>>> {
        loop {
            if let Some(guard) = self.lock.try_write() {
                return Ok(Lending { guard, io, _notify: Notify::One(&self.released) });
            }
            self.released.wait(io, || self.lock.is_locked())?;
        }
    }
}

/// Lending is the guard of a lock held across file I/O, which lends its taker's `Io` back to the holder and wakes the
/// lock's waiting takers once it lets the lock go.
pub struct Lending<'a, G> {
    guard: G,
    io: &'a mut Io,
    _notify: Notify<'a>,
}

impl<G> Lending<'_, G> {
    /// io lends the guard's `Io` on, for file I/O or a lock under it.
    pub fn io(&mut self) -> &mut Io {
        self.io
    }
}

impl<G: DerefMut> Lending<'_, G> {
    /// split returns the locked value and the guard's `Io` together, to change the one with I/O the other does.
    pub fn split(&mut self) -> (&mut G::Target, &mut Io) {
        (&mut *self.guard, self.io)
    }
}

impl<G: Deref> Deref for Lending<'_, G> {
    type Target = G::Target;

    fn deref(&self) -> &G::Target {
        &self.guard
    }
}

impl<G: DerefMut> DerefMut for Lending<'_, G> {
    fn deref_mut(&mut self) -> &mut G::Target {
        &mut self.guard
    }
}

/// ShortMutex is a mutex held across one bounded step of file I/O and nothing else: its guard lends a `ShortIo`,
/// which takes no other lender and waits on nothing, so a wait for its holder always ends within that step and wakes
/// on no stop.
#[derive(Debug, Default)]
pub struct ShortMutex<T>(Mutex<T>);

impl<T> ShortMutex<T> {
    /// new returns a mutex holding the value.
    pub const fn new(value: T) -> ShortMutex<T> {
        ShortMutex(Mutex::new(value))
    }

    /// lock takes the mutex, lending a view of the taker's `Io` that does file I/O for the step to the guard.
    pub fn lock<'a>(&'a self, io: &'a mut impl TakesShort) -> Short<'a, MutexGuard<'a, T>> {
        Short { guard: self.0.lock(), io: ShortIo::new(io) }
    }

    /// get_mut returns the value of a mutex no one else can reach.
    pub fn get_mut(&mut self) -> &mut T {
        self.0.get_mut()
    }

    /// into_inner returns the value.
    pub fn into_inner(self) -> T {
        self.0.into_inner()
    }
}

/// ShortRwLock is a reader-writer lock held across one bounded step of file I/O and nothing else, as `ShortMutex` is.
#[derive(Debug, Default)]
pub struct ShortRwLock<T>(RwLock<T>);

impl<T> ShortRwLock<T> {
    /// new returns a lock holding the value.
    pub const fn new(value: T) -> ShortRwLock<T> {
        ShortRwLock(RwLock::new(value))
    }

    /// read takes the lock shared, lending a view of the taker's `Io` that does file I/O for the step to the guard.
    pub fn read<'a>(&'a self, io: &'a mut impl TakesShort) -> Short<'a, RwLockReadGuard<'a, T>> {
        Short { guard: self.0.read(), io: ShortIo::new(io) }
    }

    /// write takes the lock alone, lending a view of the taker's `Io` that does file I/O for the step to the guard.
    pub fn write<'a>(&'a self, io: &'a mut impl TakesShort) -> Short<'a, RwLockWriteGuard<'a, T>> {
        Short { guard: self.0.write(), io: ShortIo::new(io) }
    }
}

/// Short is the guard of a short lender, which lends the view of its taker's `Io` that does its step's file I/O.
pub struct Short<'a, G> {
    guard: G,
    io: ShortIo<'a>,
}

impl<'a, G> Short<'a, G> {
    /// io lends the guard's view on, for the step's file I/O or a lock under which no I/O runs.
    pub fn io(&mut self) -> &mut ShortIo<'a> {
        &mut self.io
    }
}

impl<'a, G: DerefMut> Short<'a, G> {
    /// split returns the locked value and the guard's view together, to change the one with the I/O the other does.
    pub fn split(&mut self) -> (&mut G::Target, &mut ShortIo<'a>) {
        (&mut *self.guard, &mut self.io)
    }
}

impl<G: Deref> Deref for Short<'_, G> {
    type Target = G::Target;

    fn deref(&self) -> &G::Target {
        &self.guard
    }
}

impl<G: DerefMut> DerefMut for Short<'_, G> {
    fn deref_mut(&mut self) -> &mut G::Target {
        &mut self.guard
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::thread::scope;

    #[test]
    #[expect(clippy::disallowed_methods, reason = "the takers hand off through channels, with no server running")]
    fn takers_of_one_list_in_opposite_orders_wait_for_each_other_only_at_the_first() {
        let (first, second) = (IoMutex::new(()), IoMutex::new(()));
        let io = &mut Io::testing();
        let (took, taking) = std::sync::mpsc::channel::<()>();
        let (moved, moving) = std::sync::mpsc::channel::<()>();
        scope(io, |scope, io| {
            let a = scope.spawn(|io| {
                between_takes(Box::new(move || {
                    took.send(()).unwrap();
                    moving.recv().unwrap();
                }));
                drop(IoMutex::lock_all([&first, &second], io));
            });
            taking.recv().unwrap();
            let b = scope.spawn(|io| {
                let blocked = moved.clone();
                on_blocked(Box::new(move || _ = blocked.send(())));
                between_takes(Box::new(move || _ = moved.send(())));
                drop(IoMutex::lock_all([&second, &first], io));
            });
            a.join(io).unwrap();
            b.join(io).unwrap();
        });
    }

    #[test]
    #[expect(clippy::disallowed_methods, reason = "the holder pauses through channels, with no server running")]
    fn a_taker_waiting_for_a_lender_ends_at_its_stop_while_the_holder_still_holds_it() {
        let lender = Arc::new(LongMutex::new(()));
        let io = &mut Io::testing();
        let (held, holding) = std::sync::mpsc::channel::<()>();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let holder = crate::thread::spawn("holder", crate::stop::Stop::new(), {
            let lender = lender.clone();
            move |io| {
                let _held = lender.lock(io).unwrap();
                held.send(()).unwrap();
                released.recv().unwrap();
            }
        })
        .unwrap();
        holding.recv().unwrap();
        let stop = crate::stop::Stop::new();
        let (blocked, blocking) = std::sync::mpsc::channel::<()>();
        let waiter = crate::thread::spawn("waiter", stop.clone(), {
            let lender = lender.clone();
            move |io| {
                on_blocked(Box::new(move || blocked.send(()).unwrap()));
                lender.lock(io).map(drop)
            }
        })
        .unwrap();
        blocking.recv().unwrap();
        stop.raise(io, crate::stop::StopReason::Shutdown);
        assert!(matches!(waiter.join(io).unwrap(), Err(crate::Error::Stopped(_))));
        assert!(lender.try_lock().is_none(), "the holder no longer holds the lender");
        release.send(()).unwrap();
        holder.join(io).unwrap();
    }
}
