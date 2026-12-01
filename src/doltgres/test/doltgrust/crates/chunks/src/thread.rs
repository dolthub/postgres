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

//! The capability to do file I/O, which a thread gets once at its entry point and which every storage lock borrows
//! while it is held, so that no file door, and no wait on another thread's I/O, runs under one (L1).

use std::collections::BTreeSet;
use std::marker::PhantomData;
use std::ops::{Deref, DerefMut};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use crate::Result;
use crate::stop::{Stop, Waitable};

/// Held is the part of a thread's `Io` a storage lock's guard lends on: it takes further storage locks, and reaches no
/// file door.
pub struct Held(PhantomData<*mut ()>);

impl Held {
    /// in_drop returns a `Held` for a drop, which has no `Io` to lend, so that it takes the locks under which no file
    /// I/O runs, and still reaches no file door.
    pub fn in_drop() -> Held {
        Held(PhantomData)
    }
}

/// Io is a thread's capability to do file I/O, which every `file` door and every wait on another thread's I/O takes,
/// with the thread's stop token, which each item a long loop hands out through it checks (L2b). It is neither cloned
/// nor sent, and is made only for a thread's body by `spawn` or `scope`, for a process by its entry point, and for a
/// test by `Io::testing`, so a thread holds one at most.
pub struct Io {
    held: Held,
    stop: Arc<Stop>,
    /// The thread's own stop token while a statement's stands in for it.
    thread: Option<Arc<Stop>>,
}

impl Io {
    /// enter runs the body with the capability of the thread it runs on and the thread's stop token, which only
    /// `spawn`, `scope`, and a process's entry point call.
    pub fn enter<R>(stop: Arc<Stop>, body: impl FnOnce(&mut Io) -> R) -> R {
        body(&mut Io { held: Held(PhantomData), stop, thread: None })
    }

    /// testing returns the capability of a test's thread, whose stop token only the test raises.
    #[cfg(any(test, feature = "testing"))]
    pub fn testing() -> Io {
        Io { held: Held(PhantomData), stop: Stop::new(), thread: None }
    }

    /// stop returns the thread's stop token.
    pub fn stop(&self) -> &Arc<Stop> {
        &self.stop
    }

    /// split lends the thread's `Held` and its stop token together, to wait on the stop while a lock holds the `Held`.
    pub fn split(&mut self) -> (&mut Held, &Arc<Stop>) {
        (&mut self.held, &self.stop)
    }

    /// check fails with `Error::Stopped` once the thread's stop was requested, the check each item a long loop hands out
    /// through the `Io` makes.
    pub fn check(&mut self) -> Result<()> {
        self.stop.check(&mut self.held)
    }

    /// begin_statement makes a statement's stop token the one the thread's long loops and waits take until
    /// `end_statement`, raised by the thread's own token too, so that a cancel of the statement ends every wait it is
    /// in.
    pub fn begin_statement(&mut self, stop: Arc<Stop>) {
        let thread = self.thread.get_or_insert_with(|| self.stop.clone());
        thread.adopt(&mut self.held, &stop);
        self.stop = stop;
    }

    /// end_statement gives the thread's long loops and waits the thread's own stop token back once a statement ends.
    pub fn end_statement(&mut self) {
        if let Some(thread) = self.thread.take() {
            self.stop = thread;
        }
    }

    /// with_stop runs the body with another stop token in place of the thread's, restoring the thread's after, for the
    /// shutdown checkpoint alone, which only an immediate shutdown's token stops.
    pub fn with_stop<R>(&mut self, stop: Arc<Stop>, body: impl FnOnce(&mut Io) -> R) -> R {
        let thread = std::mem::replace(&mut self.stop, stop);
        let ran = body(self);
        self.stop = thread;
        ran
    }
}

impl Deref for Io {
    type Target = Held;

    fn deref(&self) -> &Held {
        &self.held
    }
}

impl DerefMut for Io {
    fn deref_mut(&mut self) -> &mut Held {
        &mut self.held
    }
}

impl Io {
    /// ending returns the view of the thread's `Io` that ends a transaction.
    pub fn ending(&mut self) -> EndIo<'_> {
        EndIo { held: &mut self.held }
    }
}

/// sealed keeps the views that do file I/O to the ones this module defines.
mod sealed {
    /// Sealed is implemented only by this crate's views of a thread's `Io`.
    pub trait Sealed {}
}

/// IoDoors is what the file doors take: the thread's whole `Io`, the view a short lender's guard lends, or the view
/// that ends a transaction.
pub trait IoDoors: sealed::Sealed + DerefMut<Target = Held> {}

/// TakesShort is what takes a short lender and waits for a visible commit: the thread's whole `Io` or the view that
/// ends a transaction, never a short lender's own view, under which no other lender is taken.
pub trait TakesShort: IoDoors {}

impl sealed::Sealed for Io {}

impl IoDoors for Io {}

impl TakesShort for Io {}

/// ShortIo is the view of a thread's `Io` that a short lender's guard lends for its one bounded I/O step: it does file
/// I/O and takes locks under which no I/O runs, but takes no lender, enters no wait, and checks no stop.
pub struct ShortIo<'a> {
    held: &'a mut Held,
}

impl<'a> ShortIo<'a> {
    /// new returns the view a short lender's guard lends.
    pub(crate) fn new(held: &'a mut Held) -> ShortIo<'a> {
        ShortIo { held }
    }
}

impl Deref for ShortIo<'_> {
    type Target = Held;

    fn deref(&self) -> &Held {
        self.held
    }
}

impl DerefMut for ShortIo<'_> {
    fn deref_mut(&mut self) -> &mut Held {
        self.held
    }
}

impl sealed::Sealed for ShortIo<'_> {}

impl IoDoors for ShortIo<'_> {}

/// EndIo is the view of a thread's `Io` that a transaction ends on, from its commit record's append or its abort's
/// cleanup on: it does file I/O, takes short lenders and locks under which no I/O runs, and waits for earlier commits
/// to become visible, but takes no long lender and checks no stop, so that a commit that is durable never reports a
/// stop. That wait is bounded because every transaction between its record's append and becoming visible runs on an
/// `EndIo`, which never waits for a long lender's holder.
pub struct EndIo<'a> {
    held: &'a mut Held,
}

impl Deref for EndIo<'_> {
    type Target = Held;

    fn deref(&self) -> &Held {
        self.held
    }
}

impl DerefMut for EndIo<'_> {
    fn deref_mut(&mut self) -> &mut Held {
        self.held
    }
}

impl sealed::Sealed for EndIo<'_> {}

impl IoDoors for EndIo<'_> {}

impl TakesShort for EndIo<'_> {}

/// Joining is a thread `spawn` started, whose end its spawner waits for with its own `Io`.
pub struct Joining<T>(std::thread::JoinHandle<T>);

impl<T> Joining<T> {
    /// join waits for the thread to end and returns what its body returned, or the panic it ended with.
    pub fn join(self, _: &mut Io) -> std::thread::Result<T> {
        #[expect(
            clippy::disallowed_methods,
            reason = "the one door that waits for a thread, which takes the waiter's Io"
        )]
        self.0.join()
    }

    /// is_finished reports whether the thread's body has returned.
    pub fn is_finished(&self) -> bool {
        self.0.is_finished()
    }
}

/// spawn starts a thread with the name, whose body gets the thread's `Io` with the stop token.
pub fn spawn<T: Send + 'static>(
    name: impl Into<String>,
    stop: Arc<Stop>,
    body: impl FnOnce(&mut Io) -> T + Send + 'static,
) -> std::io::Result<Joining<T>> {
    start(std::thread::Builder::new().name(name.into()), stop, body)
}

/// spawn_sized starts a thread as `spawn` does, with a stack of the size, for the threads that run queries.
pub fn spawn_sized<T: Send + 'static>(
    name: impl Into<String>,
    stack: usize,
    stop: Arc<Stop>,
    body: impl FnOnce(&mut Io) -> T + Send + 'static,
) -> std::io::Result<Joining<T>> {
    start(std::thread::Builder::new().name(name.into()).stack_size(stack), stop, body)
}

/// start starts the thread a builder describes, whose body gets the thread's `Io` with the stop token.
fn start<T: Send + 'static>(
    builder: std::thread::Builder,
    stop: Arc<Stop>,
    body: impl FnOnce(&mut Io) -> T + Send + 'static,
) -> std::io::Result<Joining<T>> {
    #[expect(clippy::disallowed_methods, reason = "the one door that starts a thread, which makes its Io")]
    let spawned = builder.spawn(move || {
        #[expect(clippy::disallowed_methods, reason = "a thread's body is its entry point")]
        Io::enter(stop, body)
    });
    spawned.map(Joining)
}

/// Scope starts threads that end before `scope` returns, each with the stop token of the thread that began the scope.
pub struct Scope<'scope, 'env>(&'scope std::thread::Scope<'scope, 'env>, Arc<Stop>);

impl<'scope> Scope<'scope, '_> {
    /// spawn starts a thread whose body gets the thread's `Io`.
    pub fn spawn<T: Send + 'scope>(&self, body: impl FnOnce(&mut Io) -> T + Send + 'scope) -> ScopedJoining<'scope, T> {
        let stop = self.1.clone();
        #[expect(clippy::disallowed_methods, reason = "the one door that starts a scoped thread, which makes its Io")]
        ScopedJoining(self.0.spawn(move || {
            #[expect(clippy::disallowed_methods, reason = "a thread's body is its entry point")]
            Io::enter(stop, body)
        }))
    }
}

/// ScopedJoining is a thread `Scope::spawn` started, whose end its spawner waits for with its own `Io`.
pub struct ScopedJoining<'scope, T>(std::thread::ScopedJoinHandle<'scope, T>);

impl<T> ScopedJoining<'_, T> {
    /// join waits for the thread to end and returns what its body returned, or the panic it ended with.
    pub fn join(self, _: &mut Io) -> std::thread::Result<T> {
        #[expect(
            clippy::disallowed_methods,
            reason = "the one door that waits for a thread, which takes the waiter's Io"
        )]
        self.0.join()
    }

    /// is_finished reports whether the thread's body has returned.
    pub fn is_finished(&self) -> bool {
        self.0.is_finished()
    }
}

/// scope runs the body with a `Scope` and the caller's `Io`, then waits for every thread the body started through the
/// scope.
pub fn scope<'env, T>(io: &mut Io, body: impl for<'scope> FnOnce(&Scope<'scope, 'env>, &mut Io) -> T) -> T {
    let stop = io.stop.clone();
    #[expect(clippy::disallowed_methods, reason = "the one door that starts scoped threads, which make their Io")]
    std::thread::scope(|scope| body(&Scope(scope, stop), io))
}

/// finished_while_paused runs `first` on its own thread until it reaches the pause point `pause` places, then runs
/// `second` on another until it finishes or finds a `LongMutex` held, releases the first, and returns whether the
/// second finished first, for the tests that a lock's second taker waits for its first.
#[cfg(any(test, feature = "testing"))]
#[expect(
    clippy::disallowed_methods,
    reason = "a test's pause point hands off through channels, with no server running"
)]
pub fn finished_while_paused(
    io: &mut Io,
    pause: impl FnOnce(&mut Io, Box<dyn FnOnce() + Send>),
    first: impl FnOnce(&mut Io) + Send,
    second: impl FnOnce(&mut Io) + Send,
) -> bool {
    let (paused, release) = (std::sync::mpsc::channel(), std::sync::mpsc::channel::<()>());
    let (paused_tx, release_rx) = (paused.0, release.1);
    pause(
        io,
        Box::new(move || {
            paused_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        }),
    );
    scope(io, |scope, io| {
        let first = scope.spawn(first);
        paused.1.recv().unwrap();
        let (ended, ending) = std::sync::mpsc::channel();
        let blocking = ended.clone();
        let second = scope.spawn(move |io| {
            crate::lock::on_blocked(Box::new(move || _ = blocking.send(false)));
            second(io);
            _ = ended.send(true);
        });
        let finished = ending.recv().unwrap();
        release.0.send(()).unwrap();
        first.join(io).unwrap();
        second.join(io).unwrap();
        finished
    })
}

/// Registry is a set of keys, such as the directories whose files a process's threads may still write, each held by one
/// live entry at most, under a lock that only its own methods take, with nothing taken inside it.
#[derive(Default)]
pub struct Registry {
    live: OnceLock<Arc<Waitable<Live>>>,
}

/// Live is a registry's keys, with the functions tests run when an `enter` waits for one.
#[derive(Default)]
struct Live {
    keys: BTreeSet<PathBuf>,
    #[cfg(any(test, feature = "testing"))]
    waits: Vec<(PathBuf, Box<dyn FnOnce() + Send>)>,
}

impl Registry {
    /// new returns an empty registry.
    pub const fn new() -> Registry {
        Registry { live: OnceLock::new() }
    }

    /// live returns the registry's keys and the condition their ends signal.
    fn live(&self) -> &Arc<Waitable<Live>> {
        self.live.get_or_init(|| Waitable::new(Live::default()))
    }

    /// enter waits for the live entry of a key to end, failing once the thread's stop is requested, then notes a new
    /// one.
    pub fn enter(&'static self, io: &mut Io, key: PathBuf) -> Result<Entered> {
        let mut live = self.live().lock_to_wait(io);
        while live.keys.contains(&key) {
            #[cfg(any(test, feature = "testing"))]
            if let Some(at) = live.waits.iter().position(|(waited, _)| *waited == key) {
                (live.waits.remove(at).1)();
            }
            live.wait()?;
        }
        live.keys.insert(key.clone());
        Ok(Entered { registry: self, key })
    }

    /// on_wait runs a function once, when an `enter` of the key finds its entry still live, for tests of the wait.
    #[cfg(any(test, feature = "testing"))]
    pub fn on_wait(&self, held: &mut Held, key: PathBuf, hook: Box<dyn FnOnce() + Send>) {
        self.live().lock(held).waits.push((key, hook));
    }
}

/// Entered is a key's entry in a registry, which goes however its holder ends, an unwinding panic included.
pub struct Entered {
    registry: &'static Registry,
    key: PathBuf,
}

impl Drop for Entered {
    #[expect(clippy::disallowed_methods, reason = "an entry ends however its holder ends, with no Io to lend")]
    fn drop(&mut self) {
        let live = self.registry.live();
        live.lock(&mut Held::in_drop()).keys.remove(&self.key);
        live.notify_all();
    }
}
