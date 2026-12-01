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

//! The storage simulation's file faults, compiled only with the `sim` feature: every `file` door that changes a file
//! under a simulated directory first tells `before`, which keeps what a power loss would take back and may fail the
//! door with a crash or a full disk the seed chose, and `Sim::recover` rolls the directory back to what was durable.
//!
//! A rename within a directory is one change, durable at the directory's sync. A file renamed into another directory is
//! two, the source's removal and the target's addition, each durable at its own directory's sync, so that a crash can
//! leave it under both names or neither, which recovery must survive anyway. A directory renamed into another is one
//! change, durable once both parents are synced, since every filesystem a data directory runs on (NTFS, APFS, ext4, XFS,
//! btrfs) commits a rename in one transaction (STORAGE_DESIGN's filesystem assumption).
//!
//! Where a `sim` build differs from production, the whole list:
//! - the doors call `before` (this module), which changes nothing for a directory no `Sim` runs over;
//! - `chunks::simulated` is true for a directory a `Sim` runs over, and the WAL then starts no writer thread, its
//!   appends and flushes writing their own batches as they do whenever the writer is busy, so that the order of its
//!   writes depends on the seed alone. Records appended with no flush (`synchronous_commit` off, `commit_delay`) then
//!   wait in the buffer for the next flush or a full buffer, so a crash loses all of them, as production may too;
//! - the store starts no checkpointer thread over a simulated directory, and `Store::wake_checkpointer` does the
//!   checkpointer's work in the thread that wakes it, so that its checkpoints and collections come where the seed puts
//!   them;
//! - the storage crates' maps hash with a fixed seed (`hash`), so that their order, and the order of what they drive,
//!   depends on the seed alone;
//! - the storage crates' clock, process id, and unique numbers (`host`) come from the simulation the thread started, a
//!   clock that a reading moves a microsecond, so that the times and names they write depend on the seed alone. Waits
//!   and sleeps keep the real clock (a lock's wait, a fold's wait for a collection, a collection's pacing), and so do
//!   a remote's pruning, which compares files' real modification times, and the debug check of the active trees, which
//!   writes nothing.
//!
//! What a simulation sets through ordinary options instead, which production can set too: no background work
//! (`Options::background` None), no fold helper threads (`Manager::set_fold_threads(0)`), one worker for checks and
//! fsck, and no pacing. `map_in_parallel` still runs its one worker on a thread of its own, whose work only reads and
//! whose clock readings, which only time its reads, fall to the real clock. The recovery reader's thread stays, since
//! it only reads and a fault comes only at a change.
#![allow(clippy::disallowed_methods)]
#![expect(
    clippy::disallowed_types,
    reason = "the simulation's own state, built only with the sim feature, which the doors and the clock it stands in for consult with no Held to give"
)]

use crate::hash::{HashMap, HashSet};
use std::cell::Cell;
use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use parking_lot::Mutex;

/// SIMS are the simulations running, each over its own directory.
static SIMS: Mutex<Vec<Arc<Sim>>> = Mutex::new(Vec::new());

/// EPOCH is the time of day a simulation's clock starts at, 2026-01-01 UTC.
const EPOCH: Duration = Duration::from_secs(1_767_225_600);

thread_local! {
    /// CURRENT is the simulation the thread started, whose clock and numbers `host` reads.
    static CURRENT: Cell<Option<Arc<Sim>>> = const { Cell::new(None) };
}

/// Change is what a door is about to do to the files.
pub(crate) enum Change<'a> {
    /// Bytes written at an offset of a file.
    Write(&'a Path, u64, usize),
    /// A file cut or grown to a length.
    Truncate(&'a Path),
    /// A file created, or emptied if it exists.
    Create(&'a Path),
    /// A file removed.
    Remove(&'a Path),
    /// A file or directory renamed over another.
    Rename(&'a Path, &'a Path),
    /// A directory created.
    CreateDir(&'a Path),
    /// A directory removed with everything in it.
    RemoveDir(&'a Path),
    /// A file's bytes made durable.
    Sync(&'a Path),
    /// A directory's entries made durable.
    SyncDir(&'a Path),
}

/// Undo is how a recovery takes back a change to a directory's entries that no sync of the directory made durable.
enum Undo {
    /// A file or directory that didn't exist, to remove.
    Created(PathBuf),
    /// A file removed, with its durable bytes, to put back.
    Removed(PathBuf, Vec<u8>),
    /// A rename within a directory to take back, with the durable bytes of the file it replaced.
    Renamed(PathBuf, PathBuf, Option<Vec<u8>>),
    /// A file a rename from another directory added, to remove, with the durable bytes of the file it replaced, to put
    /// back.
    Added(PathBuf, Option<Vec<u8>>),
    /// A directory renamed into another directory, to rename back as one step, with the parent directories not synced
    /// since, which must all be before it is durable.
    MovedDir(PathBuf, PathBuf, Vec<PathBuf>),
    /// A directory removed, with each file's path and durable bytes, to put back.
    RemovedDir(PathBuf, Vec<(PathBuf, Vec<u8>)>),
}

impl Undo {
    /// paths returns every path the change names, which a durable rename of a directory they lie under moves, since no
    /// recovery moves the directory back first.
    fn paths(&mut self) -> Vec<&mut PathBuf> {
        match self {
            Undo::Created(path) | Undo::Removed(path, _) | Undo::Added(path, _) => vec![path],
            Undo::Renamed(from, to, _) => vec![from, to],
            Undo::MovedDir(from, to, parents) => [from, to].into_iter().chain(parents.iter_mut()).collect(),
            Undo::RemovedDir(dir, files) => {
                std::iter::once(dir).chain(files.iter_mut().map(|(path, _)| path)).collect()
            }
        }
    }
}

/// DISK_TOTAL is the size of a simulated disk.
const DISK_TOTAL: u64 = 1 << 40;

/// DISK_FREE is the free space of a simulated disk outside the windows a simulation makes it low in.
const DISK_FREE: u64 = 1 << 39;

/// FILLING is how many door calls before a full disk it plans the disk reports no free space, as a disk filling up
/// does before a write fails on it.
const FILLING: u64 = 16;

/// State is a simulation's record: how many door calls it saw, the faults it plans, whether it crashed, the durable
/// bytes of each file changed since its last sync, the entry changes since their directory's last sync, the last
/// write, which a crash may leave half done, the files opened so that each write is durable once it returns, its clock's
/// readings, the unique numbers it gave, and its trace.
#[derive(Default)]
struct State {
    calls: u64,
    crash_at: Option<u64>,
    full_at: Vec<u64>,
    short_at: Vec<u64>,
    deferred_at: Vec<u64>,
    /// The files a failed sync dropped writes of, whose durable bytes no later sync moves past that sync's.
    dropped: HashSet<PathBuf>,
    /// The door calls in which the disk reports a low free space, with the space it reports.
    low: Vec<(std::ops::Range<u64>, u64)>,
    crashed: bool,
    durable: HashMap<PathBuf, Option<Vec<u8>>>,
    undo: Vec<Undo>,
    last_write: Option<(PathBuf, u64, Vec<u8>)>,
    through: HashSet<PathBuf>,
    random: u64,
    ticks: u64,
    ids: u64,
    trace: Vec<String>,
}

/// Sim is a simulation of the files under a directory, which a seed drives.
pub struct Sim {
    root: PathBuf,
    state: Mutex<State>,
    /// The real monotonic clock's reading at the start, which the simulated readings count from.
    started: Instant,
}

impl Sim {
    /// start begins simulating the files under a directory and the clock of the thread that calls it, seeded so that a
    /// run repeats exactly.
    pub fn start(root: &Path, seed: u64) -> Arc<Sim> {
        let state = State { random: seed | 1, ..State::default() };
        let sim = Arc::new(Sim { root: root.to_path_buf(), state: Mutex::new(state), started: Instant::now() });
        SIMS.lock().push(sim.clone());
        CURRENT.with(|current| current.set(Some(sim.clone())));
        sim
    }

    /// stop ends the simulation, leaving the files as they are.
    pub fn stop(self: &Arc<Self>) {
        SIMS.lock().retain(|sim| !Arc::ptr_eq(sim, self));
        if current().is_some_and(|sim| Arc::ptr_eq(&sim, self)) {
            CURRENT.with(|current| current.set(None));
        }
    }

    /// trace returns every door call the simulation saw, in order, with its paths under the simulated directory and a
    /// digest of each write's bytes, which two runs of one seed share line for line.
    pub fn trace(&self) -> Vec<String> {
        self.state.lock().trace.clone()
    }

    /// calls returns how many door calls that change a file the simulation has seen.
    pub fn calls(&self) -> u64 {
        self.state.lock().calls
    }

    /// crash_at plans a crash at a door call, counting from the first, which fails it and every call after until
    /// `recover`.
    pub fn crash_at(&self, call: u64) {
        self.state.lock().crash_at = Some(call);
    }

    /// full_at plans a full disk at a door call, which fails that call alone, and no free space in the `FILLING` calls
    /// before it.
    pub fn full_at(&self, call: u64) {
        let mut state = self.state.lock();
        state.full_at.push(call);
        state.low.push((call.saturating_sub(FILLING)..call, 0));
    }

    /// short_at plans a write at a door call that a disk filling up cuts short: it writes a seeded part of its bytes and
    /// then fails, as a write the disk ran out of room in partway does.
    pub fn short_at(&self, call: u64) {
        self.state.lock().short_at.push(call);
    }

    /// deferred_at plans a sync at a door call that fails for want of room the writes before it were never given, as a
    /// file system that allocates at sync does, after which the file's writes since its last good sync stay as a power
    /// loss would take them back, whatever later syncs report, as a kernel that drops the pages of a failed sync does.
    pub fn deferred_at(&self, call: u64) {
        self.state.lock().deferred_at.push(call);
    }

    /// low_at makes the disk report a free space while the door calls seen are in a range.
    pub fn low_at(&self, calls: std::ops::Range<u64>, free: u64) {
        self.state.lock().low.push((calls, free));
    }

    /// crashed reports whether the simulation crashed.
    pub fn crashed(&self) -> bool {
        self.state.lock().crashed
    }

    /// recover takes the directory back to what a power loss at the crash leaves: every file's bytes back to its last
    /// sync, where its name is now, then every entry change no sync of its directory made durable undone, newest first,
    /// so that a rename taken back carries the synced bytes to the old name, keeping of the last write a seeded part when
    /// `torn`, as a write a crash cut short leaves. It ends the crash.
    pub fn recover(&self, torn: bool) -> std::io::Result<()> {
        let mut state = self.state.lock();
        let torn = match (torn, state.last_write.take()) {
            (true, Some((path, offset, bytes))) => {
                let kept = (next(&mut state.random) % (bytes.len() as u64 + 1)) as usize;
                Some((path, offset, bytes[..kept].to_vec()))
            }
            _ => None,
        };
        for (path, bytes) in std::mem::take(&mut state.durable) {
            if path.exists() {
                std::fs::write(&path, bytes.unwrap_or_default())?;
            }
        }
        for undo in std::mem::take(&mut state.undo).into_iter().rev() {
            match undo {
                Undo::Created(path) if path.is_dir() => std::fs::remove_dir_all(&path)?,
                Undo::Created(path) => remove_if_present(&path)?,
                Undo::Removed(path, bytes) => restore(&path, &bytes)?,
                Undo::Renamed(from, to, replaced) => {
                    if to.exists() {
                        std::fs::rename(&to, &from)?;
                    }
                    if let Some(bytes) = replaced {
                        restore(&to, &bytes)?;
                    }
                }
                Undo::Added(path, replaced) => {
                    remove_if_present(&path)?;
                    if let Some(bytes) = replaced {
                        restore(&path, &bytes)?;
                    }
                }
                Undo::MovedDir(from, to, _) => {
                    if to.exists() {
                        std::fs::rename(&to, &from)?;
                    }
                }
                Undo::RemovedDir(dir, files) => {
                    std::fs::create_dir_all(&dir)?;
                    for (path, bytes) in files {
                        restore(&path, &bytes)?;
                    }
                }
            }
        }
        if let Some((path, offset, bytes)) = torn.filter(|(path, ..)| path.exists()) {
            let file = std::fs::OpenOptions::new().write(true).open(&path)?;
            let end = offset + bytes.len() as u64;
            if file.metadata()?.len() < end {
                file.set_len(end)?;
            }
            write_at(&file, offset, &bytes)?;
        }
        state.crashed = false;
        state.crash_at = None;
        Ok(())
    }

    /// damage flips bits of a file's bytes at an offset, as damage a crash never leaves does, and in each copy of those
    /// bytes a power loss would put back, as of a sync or under a name a rename or removal took from them, since damage
    /// lies in the medium rather than in a write.
    pub fn damage(&self, path: &Path, offset: usize, flip: u8) -> std::io::Result<()> {
        let before = std::fs::read(path)?;
        let mut after = before.clone();
        after[offset] ^= flip;
        std::fs::write(path, &after)?;
        let mut state = self.state.lock();
        let State { durable, undo, .. } = &mut *state;
        let copies = durable.values_mut().flatten().chain(undo.iter_mut().flat_map(|undo| match undo {
            Undo::Removed(_, bytes) => vec![bytes],
            Undo::Renamed(.., Some(bytes)) | Undo::Added(_, Some(bytes)) => vec![bytes],
            Undo::RemovedDir(_, files) => files.iter_mut().map(|(_, bytes)| bytes).collect(),
            _ => Vec::new(),
        }));
        copies.filter(|bytes| **bytes == before).for_each(|bytes| bytes.clone_from(&after));
        Ok(())
    }

    /// before records what a power loss would take back of a change, or fails it with the fault planned for it.
    fn before(&self, change: &Change<'_>) -> std::io::Result<()> {
        let mut state = self.state.lock();
        if state.crashed {
            return Err(std::io::Error::other("the simulated store crashed"));
        }
        state.calls += 1;
        let line = self.traced(change);
        state.trace.push(line);
        let call = state.calls;
        if state.crash_at == Some(call) {
            state.crashed = true;
            return Err(std::io::Error::other("the simulated store crashed"));
        }
        if state.full_at.contains(&call) {
            return Err(std::io::Error::new(ErrorKind::StorageFull, "the simulated disk is full"));
        }
        if let Change::Sync(path) = *change
            && state.deferred_at.contains(&call)
        {
            state.dropped.insert(path.to_path_buf());
            return Err(std::io::Error::new(ErrorKind::StorageFull, "the simulated disk is full"));
        }
        match *change {
            Change::Write(path, offset, len) => {
                keep_durable(&mut state, path);
                state.last_write = Some((path.to_path_buf(), offset, Vec::with_capacity(len)));
            }
            Change::Truncate(path) => keep_durable(&mut state, path),
            Change::Create(path) => match path.exists() {
                true => keep_durable(&mut state, path),
                false => {
                    state.durable.insert(path.to_path_buf(), None);
                    state.undo.push(Undo::Created(path.to_path_buf()));
                }
            },
            Change::Remove(path) => {
                let bytes = durable_bytes(&state, path)?;
                state.durable.remove(path);
                state.through.remove(path);
                state.dropped.remove(path);
                state.undo.push(Undo::Removed(path.to_path_buf(), bytes));
            }
            Change::Rename(from, to) => {
                let replaced = match to.is_file() {
                    true => Some(durable_bytes(&state, to)?),
                    false => None,
                };
                let across = from.parent() != to.parent();
                let undo = match (across, from.is_dir()) {
                    (false, _) => vec![Undo::Renamed(from.to_path_buf(), to.to_path_buf(), replaced)],
                    (true, true) => {
                        let parents = [from.parent(), to.parent()].into_iter().flatten().map(Path::to_path_buf);
                        vec![Undo::MovedDir(from.to_path_buf(), to.to_path_buf(), parents.collect())]
                    }
                    (true, false) => vec![
                        Undo::Removed(from.to_path_buf(), durable_bytes(&state, from)?),
                        Undo::Added(to.to_path_buf(), replaced),
                    ],
                };
                let renamed = |path: &Path| {
                    let rest = path.strip_prefix(from).ok()?;
                    Some(if rest.as_os_str().is_empty() { to.to_path_buf() } else { to.join(rest) })
                };
                let State { through, dropped, .. } = &mut *state;
                for paths in [through, dropped] {
                    let moved: Vec<PathBuf> = paths.iter().filter(|path| path.starts_with(from)).cloned().collect();
                    for path in moved {
                        paths.remove(&path);
                        paths.extend(renamed(&path));
                    }
                }
                let moved: Vec<PathBuf> = state.durable.keys().filter(|path| path.starts_with(from)).cloned().collect();
                for path in moved {
                    let durable = state.durable.remove(&path).unwrap_or_default();
                    let renamed = to.join(path.strip_prefix(from).unwrap_or(Path::new("")));
                    state.durable.insert(if path == from { to.to_path_buf() } else { renamed }, durable);
                }
                state.undo.extend(undo);
            }
            Change::CreateDir(dir) if !dir.exists() => state.undo.push(Undo::Created(dir.to_path_buf())),
            Change::CreateDir(_) => {}
            Change::RemoveDir(dir) => {
                let mut files = Vec::new();
                for path in files_under(dir)? {
                    files.push((path.clone(), durable_bytes(&state, &path)?));
                }
                state.durable.retain(|path, _| !path.starts_with(dir));
                state.through.retain(|path| !path.starts_with(dir));
                state.undo.push(Undo::RemovedDir(dir.to_path_buf(), files));
            }
            Change::Sync(path) => {
                if !state.dropped.contains(path) {
                    state.durable.remove(path);
                }
                if state.last_write.as_ref().is_some_and(|(written, ..)| written == path) {
                    state.last_write = None;
                }
            }
            Change::SyncDir(dir) => {
                let mut kept: Vec<Undo> = Vec::new();
                for mut undo in std::mem::take(&mut state.undo) {
                    let durable = match &mut undo {
                        Undo::MovedDir(_, _, unsynced) => {
                            unsynced.retain(|parent| parent != dir);
                            unsynced.is_empty()
                        }
                        undo => undo_in(undo, dir),
                    };
                    match (durable, &undo) {
                        (false, _) => kept.push(undo),
                        (true, Undo::Renamed(from, to, _) | Undo::MovedDir(from, to, _)) => {
                            for path in kept.iter_mut().flat_map(Undo::paths) {
                                if let Some(rest) =
                                    path.strip_prefix(from).ok().filter(|rest| !rest.as_os_str().is_empty())
                                {
                                    *path = to.join(rest);
                                }
                            }
                        }
                        (true, _) => {}
                    }
                }
                state.undo = kept;
            }
        }
        Ok(())
    }

    /// wrote records the bytes of the last write, which a crash may leave in part, or makes them durable at once in a
    /// file opened so.
    fn wrote(&self, path: &Path, bytes: &[u8]) {
        let mut state = self.state.lock();
        state.trace.push(format!("wrote {}", blake3::hash(bytes).to_hex()));
        if state.through.contains(path) {
            state.durable.remove(path);
            state.last_write = None;
        } else if let Some((_, _, kept)) = state.last_write.as_mut().filter(|(written, ..)| written == path) {
            kept.extend_from_slice(bytes);
        }
    }

    /// traced returns a door call as a line of the trace, with its paths under the simulated directory.
    fn traced(&self, change: &Change<'_>) -> String {
        let relative = |path: &Path| {
            let parts = path.strip_prefix(&self.root).unwrap_or(path).components();
            parts.map(|part| part.as_os_str().to_string_lossy()).collect::<Vec<_>>().join("/")
        };
        match *change {
            Change::Write(path, offset, len) => format!("write {} {offset} {len}", relative(path)),
            Change::Truncate(path) => format!("truncate {}", relative(path)),
            Change::Create(path) => format!("create {}", relative(path)),
            Change::Remove(path) => format!("remove {}", relative(path)),
            Change::Rename(from, to) => format!("rename {} {}", relative(from), relative(to)),
            Change::CreateDir(dir) => format!("create dir {}", relative(dir)),
            Change::RemoveDir(dir) => format!("remove dir {}", relative(dir)),
            Change::Sync(path) => format!("sync {}", relative(path)),
            Change::SyncDir(dir) => format!("sync dir {}", relative(dir)),
        }
    }

    /// now returns the simulated time of day.
    pub(crate) fn now(&self) -> SystemTime {
        SystemTime::UNIX_EPOCH + EPOCH + self.tick()
    }

    /// instant returns a reading of the simulated monotonic clock.
    pub(crate) fn instant(&self) -> Instant {
        self.started + self.tick()
    }

    /// unique returns a number no other call of the simulation returns.
    pub(crate) fn unique(&self) -> u64 {
        let mut state = self.state.lock();
        state.ids += 1;
        state.ids
    }

    /// tick moves the simulated clock a microsecond and returns its time since the start.
    fn tick(&self) -> Duration {
        let mut state = self.state.lock();
        state.ticks += 1;
        Duration::from_micros(state.ticks)
    }
}

/// current returns the simulation the thread started, if one runs.
pub(crate) fn current() -> Option<Arc<Sim>> {
    CURRENT.with(|current| {
        let sim = current.take();
        current.set(sim.clone());
        sim
    })
}

/// disk_space returns the free and the total bytes of the simulated disk a directory is on, if a simulation runs over it:
/// the least free space a window the simulation planned over the door calls seen so far reports, else `DISK_FREE`.
pub(crate) fn disk_space(dir: &Path) -> Option<(u64, u64)> {
    let sim = SIMS.lock().iter().find(|sim| dir.starts_with(&sim.root)).cloned()?;
    let state = sim.state.lock();
    let low = state.low.iter().filter(|(calls, _)| calls.contains(&state.calls)).map(|&(_, free)| free);
    Some((low.min().unwrap_or(DISK_FREE), DISK_TOTAL))
}

/// covers reports whether a simulation runs over the directory a path is in.
pub(crate) fn covers(path: &Path) -> bool {
    SIMS.lock().iter().any(|sim| path.starts_with(&sim.root))
}

/// before tells the simulation over a changed file's directory, if one runs, what a door is about to do, failing the
/// door with the fault it planned.
pub(crate) fn before(change: Change<'_>) -> std::io::Result<()> {
    let path = match change {
        Change::Write(path, ..)
        | Change::Truncate(path)
        | Change::Create(path)
        | Change::Remove(path)
        | Change::Rename(_, path)
        | Change::CreateDir(path)
        | Change::RemoveDir(path)
        | Change::Sync(path)
        | Change::SyncDir(path) => path,
    };
    let sim = SIMS.lock().iter().find(|sim| path.starts_with(&sim.root)).cloned();
    match sim {
        Some(sim) => sim.before(&change),
        None => Ok(()),
    }
}

/// cut returns the part of a write's bytes that a short write planned at the door call just made lets through, with the
/// error the write then fails with, or all of them.
pub(crate) fn cut<'a>(path: &Path, bytes: &'a [u8]) -> (&'a [u8], std::io::Result<()>) {
    let Some(sim) = SIMS.lock().iter().find(|sim| path.starts_with(&sim.root)).cloned() else { return (bytes, Ok(())) };
    let mut state = sim.state.lock();
    if !state.short_at.contains(&state.calls) {
        return (bytes, Ok(()));
    }
    let kept = (next(&mut state.random) % bytes.len().max(1) as u64) as usize;
    (&bytes[..kept], Err(std::io::Error::new(ErrorKind::StorageFull, "the simulated disk is full")))
}

/// opened_through tells the simulation over a file's directory, if one runs, that the file was opened so that each
/// write is durable once it returns.
pub(crate) fn opened_through(path: &Path) {
    let sim = SIMS.lock().iter().find(|sim| path.starts_with(&sim.root)).cloned();
    if let Some(sim) = sim {
        sim.state.lock().through.insert(path.to_path_buf());
    }
}

/// wrote tells the simulation over a written file's directory, if one runs, the bytes a write wrote.
pub(crate) fn wrote(path: &Path, bytes: &[u8]) {
    let sim = SIMS.lock().iter().find(|sim| path.starts_with(&sim.root)).cloned();
    if let Some(sim) = sim {
        sim.wrote(path, bytes);
    }
}

/// keep_durable keeps a file's durable bytes, as of its last sync, the first time it changes after it.
fn keep_durable(state: &mut State, path: &Path) {
    if !state.durable.contains_key(path) {
        let bytes = std::fs::read(path).ok();
        state.durable.insert(path.to_path_buf(), bytes);
    }
}

/// durable_bytes returns a file's bytes as of its last sync.
fn durable_bytes(state: &State, path: &Path) -> std::io::Result<Vec<u8>> {
    match state.durable.get(path) {
        Some(bytes) => Ok(bytes.clone().unwrap_or_default()),
        None => std::fs::read(path),
    }
}

/// undo_in reports whether an entry change is of a directory's entries.
fn undo_in(undo: &Undo, dir: &Path) -> bool {
    let path = match undo {
        Undo::Created(path) | Undo::Removed(path, _) | Undo::RemovedDir(path, _) | Undo::Added(path, _) => path,
        Undo::Renamed(_, to, _) | Undo::MovedDir(_, to, _) => to,
    };
    path.parent() == Some(dir)
}

/// files_under returns the files under a directory, at any depth, in path order.
fn files_under(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut files = BTreeMap::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let path = entry?.path();
            match path.is_dir() {
                true => pending.push(path),
                false => drop(files.insert(path, ())),
            }
        }
    }
    Ok(files.into_keys().collect())
}

/// restore writes a file back whole, making its directory first.
fn restore(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, bytes)
}

/// remove_if_present removes a file that may be gone already.
fn remove_if_present(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Err(err) if err.kind() != ErrorKind::NotFound => Err(err),
        _ => Ok(()),
    }
}

/// write_at writes bytes at an offset of an open file.
fn write_at(file: &std::fs::File, offset: u64, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::{Seek, SeekFrom, Write};
    let mut file = file;
    file.seek(SeekFrom::Start(offset))?;
    file.write_all(bytes)
}

/// next returns the seeded generator's next number.
fn next(state: &mut u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file::{create, remove_file, rename, sync, sync_dir, write_at, write_file};
    use crate::thread::Io;

    #[test]
    fn a_crash_keeps_exactly_the_bytes_and_the_entries_that_were_synced() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let sim = Sim::start(root, 1);
        let (kept, renamed, moved, removed) =
            (root.join("kept"), root.join("renamed"), root.join("moved"), root.join("removed"));
        write_file(io, &kept, b"synced").unwrap();
        write_file(io, &renamed, b"renamed").unwrap();
        write_file(io, &removed, b"removed").unwrap();
        let file = std::fs::OpenOptions::new().write(true).open(&kept).unwrap();
        write_at(io, &file, &kept, 0, b"unsynced").unwrap();
        let created = root.join("created");
        let new = create(io, &created).unwrap();
        write_at(io, &new, &created, 0, b"bytes").unwrap();
        sync(io, &new, &created).unwrap();
        rename(io, &renamed, &moved).unwrap();
        remove_file(io, &removed).unwrap();
        sim.crash_at(sim.calls() + 1);
        assert!(write_file(io, &root.join("after"), b"after").is_err() && sim.crashed());
        assert!(sync_dir(io, root).is_err());
        drop((file, new));
        sim.recover(false).unwrap();
        assert_eq!(std::fs::read(&kept).unwrap(), b"synced");
        assert_eq!(std::fs::read(&created).unwrap(), b"bytes");
        assert!(renamed.exists() && !moved.exists());
        assert_eq!(std::fs::read(&removed).unwrap(), b"removed");
        assert!(!root.join("after").exists() && !root.join("after.tmp").exists());
        sim.stop();
    }

    #[test]
    fn a_torn_last_write_keeps_a_part_of_it_and_a_full_disk_fails_one_call() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let sim = Sim::start(root, 7);
        let path = root.join("torn");
        write_file(io, &path, b"0123456789").unwrap();
        let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        write_at(io, &file, &path, 2, b"abcdef").unwrap();
        drop(file);
        sim.crash_at(sim.calls() + 1);
        assert!(sync_dir(io, root).is_err());
        sim.recover(true).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let kept = (0..=6).find(|&kept| bytes == [&b"01"[..], &b"abcdef"[..kept], &b"23456789"[kept..]].concat());
        assert!(kept.is_some(), "{bytes:?}");
        sim.full_at(sim.calls() + 1);
        let full = write_file(io, &root.join("full"), b"full");
        assert!(matches!(full, Err(crate::Error::Io { ref err, .. }) if err.kind() == ErrorKind::StorageFull));
        write_file(io, &root.join("full"), b"full").unwrap();
        sim.stop();
    }

    #[test]
    fn a_crash_after_a_rename_across_directories_leaves_a_file_under_both_names_or_neither_and_a_directory_under_one() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let (from_dir, to_dir) = (dir.path().join("from"), dir.path().join("to"));
        std::fs::create_dir_all(&from_dir).unwrap();
        std::fs::create_dir_all(&to_dir).unwrap();
        let sim = Sim::start(dir.path(), 3);
        for synced in [&to_dir, &from_dir] {
            let (from, to) = (from_dir.join("file"), to_dir.join("file"));
            write_file(io, &from, b"moved").unwrap();
            rename(io, &from, &to).unwrap();
            sync_dir(io, synced).unwrap();
            sim.crash_at(sim.calls() + 1);
            assert!(sync_dir(io, dir.path()).is_err());
            sim.recover(false).unwrap();
            match synced == &to_dir {
                true => assert!(from.exists() && to.exists(), "the source's removal wasn't synced"),
                false => assert!(!from.exists() && !to.exists(), "the target's addition wasn't synced"),
            }
            let _ = std::fs::remove_file(&to);
        }
        let (moving, moved) = (from_dir.join("moving"), to_dir.join("moved"));
        for synced in [vec![&to_dir], vec![&to_dir, &from_dir]] {
            std::fs::create_dir_all(&moving).unwrap();
            write_file(io, &moving.join("file"), b"inside").unwrap();
            sync_dir(io, &from_dir).unwrap();
            rename(io, &moving, &moved).unwrap();
            synced.iter().for_each(|dir| sync_dir(io, dir).unwrap());
            sim.crash_at(sim.calls() + 1);
            assert!(sync_dir(io, dir.path()).is_err());
            sim.recover(false).unwrap();
            let (back, kept) = (moving.join("file"), moved.join("file"));
            match synced.len() {
                1 => assert!(back.exists() && !moved.exists(), "a directory's rename is one step, not durable yet"),
                _ => assert!(kept.exists() && !moving.exists(), "both parents were synced"),
            }
            let _ = std::fs::remove_dir_all(&moved);
            let _ = std::fs::remove_dir_all(&moving);
        }
        sim.stop();
    }

    #[test]
    fn a_rename_a_crash_takes_back_carries_the_synced_bytes_to_the_old_name() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let (from_dir, to_dir) = (dir.path().join("from"), dir.path().join("to"));
        std::fs::create_dir_all(&from_dir).unwrap();
        std::fs::create_dir_all(&to_dir).unwrap();
        let sim = Sim::start(dir.path(), 5);
        let (a, b) = (from_dir.join("a"), from_dir.join("b"));
        write_file(io, &a, b"synced").unwrap();
        let file = std::fs::OpenOptions::new().write(true).open(&a).unwrap();
        write_at(io, &file, &a, 0, b"UNSYNC").unwrap();
        drop(file);
        rename(io, &a, &b).unwrap();
        sim.crash_at(sim.calls() + 1);
        assert!(sync_dir(io, &from_dir).is_err());
        sim.recover(false).unwrap();
        assert_eq!(std::fs::read(&a).unwrap(), b"synced");
        assert!(!b.exists());
        let (moving, moved) = (from_dir.join("moving"), to_dir.join("moved"));
        std::fs::create_dir_all(&moving).unwrap();
        write_file(io, &moving.join("file"), b"synced").unwrap();
        sync_dir(io, &from_dir).unwrap();
        let file = std::fs::OpenOptions::new().write(true).open(moving.join("file")).unwrap();
        write_at(io, &file, &moving.join("file"), 0, b"UNSYNC").unwrap();
        drop(file);
        rename(io, &moving, &moved).unwrap();
        sync_dir(io, &to_dir).unwrap();
        sim.crash_at(sim.calls() + 1);
        assert!(sync_dir(io, dir.path()).is_err());
        sim.recover(false).unwrap();
        assert_eq!(std::fs::read(moving.join("file")).unwrap(), b"synced");
        assert!(!moved.exists());
        sim.stop();
    }

    #[test]
    fn a_whole_write_a_full_disk_fails_keeps_the_two_generations_a_crash_there_implies() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("list");
        let sim = Sim::start(dir.path(), 6);
        crate::file::write_appended(io, &path, b"first").unwrap();
        let first = std::fs::read(&path).unwrap();
        for call in 2..=7 {
            sim.full_at(sim.calls() + call);
            assert!(crate::file::write_appended(io, &path, b"second").is_err());
            let (newest, previous) = crate::file::generations(&path);
            let records = crate::file::read_appended(io, &path).unwrap().unwrap().records;
            let kept = std::fs::read(&newest).unwrap() == first
                || (records == [b"second".to_vec()] && std::fs::read(&previous).ok() == Some(first.clone()));
            assert!(kept, "a full disk at call {call} of the write: {records:?}");
        }
        sim.stop();
    }

    #[test]
    fn a_short_write_keeps_a_part_of_its_bytes_and_a_failed_sync_keeps_its_writes_from_every_later_sync() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let sim = Sim::start(root, 9);
        let path = root.join("file");
        write_file(io, &path, b"0123456789").unwrap();
        let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        sim.short_at(sim.calls() + 1);
        let short = write_at(io, &file, &path, 0, b"abcdefghij");
        assert!(matches!(short, Err(crate::Error::Io { ref err, .. }) if err.kind() == ErrorKind::StorageFull));
        let bytes = std::fs::read(&path).unwrap();
        let kept = (0..10).find(|&kept| bytes == [&b"abcdefghij"[..kept], &b"0123456789"[kept..]].concat());
        assert!(kept.is_some_and(|kept| kept < 10), "{bytes:?}");
        sync(io, &file, &path).unwrap();
        write_at(io, &file, &path, 0, b"ABCDEFGHIJ").unwrap();
        sim.deferred_at(sim.calls() + 1);
        assert!(sync(io, &file, &path).is_err());
        write_at(io, &file, &path, 0, b"after").unwrap();
        sync(io, &file, &path).unwrap();
        drop(file);
        sim.recover(false).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), bytes, "a power loss keeps the writes of a failed sync");
        sim.stop();
    }

    #[test]
    fn a_crash_takes_back_an_unsynced_entry_change_of_a_directory_renamed_since_where_it_now_is() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let sim = Sim::start(root, 13);
        let (from, to) = (root.join("from"), root.join("to"));
        crate::file::create_dir_all(io, &from).unwrap();
        write_file(io, &from.join("a"), b"kept").unwrap();
        rename(io, &from.join("a"), &from.join("b")).unwrap();
        rename(io, &from, &to).unwrap();
        sync_dir(io, root).unwrap();
        sim.crash_at(sim.calls() + 1);
        assert!(sync_dir(io, root).is_err());
        sim.recover(false).unwrap();
        assert_eq!(std::fs::read(to.join("a")).unwrap(), b"kept");
        assert!(!to.join("b").exists());
        sim.stop();
    }

    #[test]
    fn a_pack_writer_whose_write_a_full_disk_failed_refuses_every_later_write_and_its_finish() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let sim = Sim::start(dir.path(), 8465);
        let mut writer = crate::PackWriter::create(io, dir.path(), 1).unwrap();
        let mut state = 8465u64;
        let filled: Vec<u8> = (0..(1 << 20) + 4096).map(|_| next(&mut state) as u8).collect();
        sim.full_at(sim.calls() + 1);
        assert!(writer.write(io, crate::Address::of(&filled), &filled, false).is_err());
        let refused = writer.write(io, crate::Address::of(b"after"), b"after", false).unwrap_err().to_string();
        assert!(
            refused.contains("an earlier write failed") && refused.contains("No space left on device"),
            "{refused}"
        );
        let finished = writer.finish(io).err().map(|err| err.to_string()).unwrap_or_default();
        assert!(finished.contains("an earlier write failed"), "{finished}");
        sim.stop();
    }

    #[test]
    fn a_kept_file_crashed_or_failed_at_any_step_of_its_rotation_keeps_the_two_generations_a_crash_there_implies() {
        let io = &mut Io::testing();
        let written = |io: &mut Io, dir: &Path| {
            let path = dir.join("kept");
            crate::file::write_kept(io, &path, b"a").unwrap();
            crate::file::write_kept(io, &path, b"b").unwrap();
            path
        };
        let calls = {
            let dir = tempfile::tempdir().unwrap();
            let sim = Sim::start(dir.path(), 8469);
            let path = written(io, dir.path());
            let start = sim.calls() + 1;
            crate::file::write_kept(io, &path, b"c").unwrap();
            sim.stop();
            start..=sim.calls()
        };
        for (call, crashed) in calls.flat_map(|call| [(call, false), (call, true)]) {
            let dir = tempfile::tempdir().unwrap();
            let sim = Sim::start(dir.path(), 8469);
            let path = written(io, dir.path());
            match crashed {
                true => sim.crash_at(call),
                false => sim.full_at(call),
            }
            let wrote = crate::file::write_kept(io, &path, b"c").is_ok();
            if crashed {
                sim.recover(false).unwrap();
            }
            let newest = crate::file::read_kept(io, &path).unwrap().unwrap().0;
            let previous = crate::file::read_previous(io, &path).unwrap();
            let pair = (newest.as_slice(), previous.as_deref());
            let fault = if crashed { "a crash" } else { "a full disk" };
            assert!(pair == (b"c", Some(b"b")) || pair == (b"b", Some(b"a")), "{fault} at call {call}: {pair:?}");
            assert!(!wrote || newest == b"c", "{fault} at call {call} wrote c but reads {newest:?}");
            crate::file::write_kept(io, &path, b"d").unwrap();
            assert_eq!(crate::file::read_kept(io, &path).unwrap().unwrap(), (b"d".to_vec(), None));
            assert_eq!(crate::file::read_previous(io, &path).unwrap(), Some(newest));
            assert!(!dir.path().join("kept.older").exists(), "{fault} at call {call} left the older generation");
            sim.stop();
        }
    }

    /// Change is a change to a directory's entries a crash may keep or lose until the directory's next sync.
    #[derive(Clone)]
    enum EntryChange {
        Rename(String, String),
        Remove(String),
        Create(String),
    }

    /// GenerationsRead is a door call with the bytes of the newest and previous generations `generations` reads after a
    /// crash there.
    type GenerationsRead = (String, Option<Vec<u8>>, Option<Vec<u8>>);

    /// generation_pairs returns, for each door call of a trace from the files a directory durably held, every pair of
    /// generations `generations` reads after a crash there that keeps any subset of the entry changes since the
    /// directory's last sync, in any order, with the bytes a created file holds once written, passing over the door
    /// call a full disk failed, which changed nothing.
    fn generation_pairs(
        trace: &[String],
        failed: Option<u64>,
        durable: &BTreeMap<String, Vec<u8>>,
        created: &[u8],
    ) -> Vec<GenerationsRead> {
        let mut durable = durable.clone();
        let mut pending: Vec<EntryChange> = Vec::new();
        let mut pairs = Vec::new();
        let apply = |files: &mut BTreeMap<String, Vec<u8>>, change: &EntryChange| match change {
            EntryChange::Rename(from, to) => {
                if let Some(bytes) = files.remove(from) {
                    files.insert(to.clone(), bytes);
                }
            }
            EntryChange::Remove(name) => drop(files.remove(name)),
            EntryChange::Create(name) => drop(files.insert(name.clone(), created.to_vec())),
        };
        for (call, line) in (1..).zip(trace) {
            let words: Vec<&str> = match failed == Some(call) {
                true => Vec::new(),
                false => line.split(' ').collect(),
            };
            match words.as_slice() {
                ["rename", from, to] => pending.push(EntryChange::Rename(from.to_string(), to.to_string())),
                ["remove", name] => pending.push(EntryChange::Remove(name.to_string())),
                ["create", name] => pending.push(EntryChange::Create(name.to_string())),
                ["sync", "dir", ..] => {
                    for change in pending.drain(..) {
                        apply(&mut durable, &change);
                    }
                }
                _ => {}
            }
            let mut orders: Vec<Vec<usize>> = vec![Vec::new()];
            for _ in 0..pending.len() {
                let longer: Vec<Vec<usize>> = orders
                    .iter()
                    .flat_map(|order| {
                        (0..pending.len()).filter(|at| !order.contains(at)).map(|at| [&order[..], &[at]].concat())
                    })
                    .collect();
                orders.extend(longer);
            }
            orders.sort();
            orders.dedup();
            for order in orders {
                let mut files = durable.clone();
                for &at in &order {
                    apply(&mut files, &pending[at]);
                }
                let dir = tempfile::tempdir().unwrap();
                for (name, bytes) in &files {
                    std::fs::write(dir.path().join(name), bytes).unwrap();
                }
                let (newest, previous) = crate::file::generations(&dir.path().join("kept"));
                pairs.push((line.clone(), std::fs::read(newest).ok(), std::fs::read(previous).ok()));
            }
        }
        pairs
    }

    #[test]
    fn every_subset_of_the_entry_changes_a_rotation_leaves_unsynced_reads_two_generations_a_crash_there_implies() {
        let io = &mut Io::testing();
        let framed = |bytes: &[u8]| [bytes, &xxhash_rust::xxh3::xxh3_64(bytes).to_le_bytes()].concat();
        let (a, b, c) = (framed(b"a"), framed(b"b"), framed(b"c"));
        let rotated = |io: &mut Io, plan: Option<u64>| {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("kept");
            crate::file::write_kept(io, &path, b"a").unwrap();
            crate::file::write_kept(io, &path, b"b").unwrap();
            let sim = Sim::start(dir.path(), 8469);
            if let Some(call) = plan {
                sim.full_at(call);
            }
            drop(crate::file::write_kept(io, &path, b"c"));
            sim.stop();
            sim.trace().into_iter().filter(|line| !line.starts_with("wrote ")).collect::<Vec<_>>()
        };
        let durable: BTreeMap<String, Vec<u8>> =
            [("kept".to_string(), b.clone()), ("kept.prev".to_string(), a.clone())].into_iter().collect();
        let calls = rotated(io, None).len() as u64;
        for plan in std::iter::once(None).chain((1..=calls).map(Some)) {
            let trace = rotated(io, plan);
            for (line, newest, previous) in generation_pairs(&trace, plan, &durable, &c) {
                let pair = (newest.as_deref(), previous.as_deref());
                assert!(
                    pair == (Some(&b[..]), Some(&a[..])) || pair == (Some(&c[..]), Some(&b[..])),
                    "after {line} of {trace:?}: {pair:?}"
                );
            }
        }
        let left = [
            vec![("kept", &b), ("kept.older", &a)],
            vec![("kept.prev", &b), ("kept.older", &a)],
            vec![("kept", &c), ("kept.prev", &b), ("kept.older", &a)],
        ];
        for files in left {
            let dir = tempfile::tempdir().unwrap();
            for (name, bytes) in &files {
                std::fs::write(dir.path().join(name), bytes).unwrap();
            }
            let path = dir.path().join("kept");
            let (newest, previous) = crate::file::generations(&path);
            let implied = (std::fs::read(newest).unwrap(), std::fs::read(previous).unwrap());
            let durable: BTreeMap<String, Vec<u8>> =
                files.iter().map(|(name, bytes)| (name.to_string(), bytes.to_vec())).collect();
            let sim = Sim::start(dir.path(), 8469);
            crate::file::write_kept(io, &path, b"d").unwrap();
            sim.stop();
            let trace: Vec<String> = sim.trace().into_iter().filter(|line| !line.starts_with("wrote ")).collect();
            let d = framed(b"d");
            for (line, newest, previous) in generation_pairs(&trace, None, &durable, &d) {
                let pair = (newest, previous);
                let settled = (Some(implied.0.clone()), Some(implied.1.clone()));
                let written = (Some(d.clone()), Some(implied.0.clone()));
                assert!(pair == settled || pair == written, "settling {files:?}, after {line}: {pair:?}");
            }
        }
    }
}
