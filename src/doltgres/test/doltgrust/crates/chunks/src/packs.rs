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

//! A repository's packs: its pack table, which gives each pack a number that locators name and the tablespace whose
//! directory holds it, and which adding a pack writes durably, and each tablespace's address index. A collection
//! retires packs, whose numbers are never given again, and the forwarding table says where it copied their live
//! chunks, for locators that still name them.

use crate::hash::{HashMap, HashSet};
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

use crate::file::{
    Fallback, GENERATION_HEADER, Synced, Whole, copy_file, create_dir, create_dir_all, damaged_name, file_names,
    hold_file, previous, previous_damaged, read_appended, read_generation, read_kept, read_only, remove_file, rename,
    same_or_prefix, scan, sync, sync_dir, tail, write_file, write_kept,
};
use crate::trace::{self, Event};
use crate::trailer::LOCATOR_LEN;
use crate::{
    Action, Address, AddressIndex, Chunk, Error, Locator, Lost, Pack, PackId, PackReader, PackWriter, Result, Run,
};

mod follow;
mod lists;

use crate::lock::{IoMutex, Lending, LongMutex};
use crate::thread::{Held, Io};
use follow::{follow, place, unplace};
use lists::{Change, Listed, Lists, ListsGuard, Logged, Restoring, Runtime, State, StateLock, write_forwarding};

/// TABLE is the file in the packs directory that holds the pack table, as appended records: the whole table, the
/// highest number a pack was added at, then each pack's number, tablespace, and id in number order, then each pack
/// added and each set of packs retired since, so that a change to the table writes only itself.
pub const TABLE: &str = "table";

/// HELD is the directory in each tablespace's directory of packs that `open` moves the packs the pack table doesn't
/// list into, with their address-index runs, so that a wrong table never deletes a pack.
pub const HELD: &str = "held";

/// SETTLED is the file in the packs directory that names, one per line, the files of the packs and runs collections
/// retired and verified dead that wait for their readers, which a settling `open` deletes rather than holds when the
/// table doesn't name them.
pub const SETTLED: &str = "settled";

/// RUNS is the file in each tablespace's directory of packs that names its address index's runs, oldest first, as
/// appended records: every run, one per line, each as its file name, a colon, and the numbers of the packs its entries
/// name, separated by commas, then each run added, each merge's run in the place of the runs it merged, and each set of
/// runs removed since.
const RUNS: &str = "runs";

/// DEFERRED is how many packs' records `add_deferred` leaves out of the pack table's and runs files before the next
/// add appends them.
const DEFERRED: usize = 64;

/// COMPACT_SLACK is how many more records than its whole holds a pack table's or runs file takes before it is written
/// whole again, which bounds the file to a few times its whole.
const COMPACT_SLACK: usize = 64;

/// FORWARDING is the file in the packs directory that holds the forwarding table: records appended one per
/// collection, each its number of entries, the entries, and a checksum of both, and each entry a retired pack's number,
/// the offset of a chunk in it, and the locator of the copy a collection made of that chunk.
const FORWARDING: &str = "forwarding";

/// Entry is an entry of the forwarding table: a retired pack's number and a chunk's offset in it, with the locator of
/// the chunk's copy.
type Entry = ((u32, u64), Locator);

/// FORWARD_ENTRY is the length of a forwarding table entry.
const FORWARD_ENTRY: usize = 12 + LOCATOR_LEN;

/// DEFAULT_SPACE is the tablespace of the packs of trees stored in their database's own tablespace, as
/// `reltablespace` 0 names it, whose directory is the repository's packs directory unless `open` is given another.
pub const DEFAULT_SPACE: u32 = 0;

/// Hits are the addresses `locate` found during a collection's marking, each with the tablespace of the pack it found
/// the chunk in and the locator it answered, which the writer that asked now names the chunk by.
pub type Hits = Vec<(Address, u32, Locator)>;

/// Dead is the offsets of the chunks a collection found dead in each pack it kept, sorted, by the pack's number.
pub type Dead = HashMap<u32, Vec<u64>>;

/// TableEntry is an entry of the pack table: a pack's number, tablespace, and id.
pub type TableEntry = (u32, u32, PackId);

/// ENTRY is the length of a pack table entry.
const ENTRY: usize = 24;

thread_local! {
    /// VERIFICATION_FAILURES counts the chunks the thread read whose stored bytes failed their verification, with when
    /// the last did, Postgres' `pgstat_report_checksum_failures_in_db` calls.
    static VERIFICATION_FAILURES: Cell<(u64, Option<SystemTime>)> = const { Cell::new((0, None)) };
}

/// take_verification_failures returns how many chunks the thread read whose stored bytes failed their verification
/// since it last took them, with when the last did.
pub fn take_verification_failures() -> (u64, Option<SystemTime>) {
    VERIFICATION_FAILURES.replace((0, None))
}

/// add_verification_failures counts chunks another thread read whose stored bytes failed their verification as the
/// thread's own, with when the last did, as a parallel query's leader takes in its workers'.
pub fn add_verification_failures((failures, last): (u64, Option<SystemTime>)) {
    let (count, latest) = VERIFICATION_FAILURES.get();
    VERIFICATION_FAILURES.set((count + failures, latest.max(last)));
}

/// OPENED counts the packs opened in the process, which numbers each.
static OPENED: AtomicU64 = AtomicU64::new(0);

/// Packs is a repository's open packs.
pub struct Packs {
    /// The number the process gave the packs as it opened them, which no other packs of the process have.
    id: u64,
    dir: PathBuf,
    /// Taken before the state's lock by every change to the pack table, the runs files, and the forwarding table,
    /// which appends its records and then changes the state under it, so that the files change in the order the state
    /// does, and no file is written under the state's lock.
    lists: LongMutex<Lists>,
    state: StateLock,
    /// Held while runs are merged, so merges happen one at a time, and true once `close` stopped them.
    merging: LongMutex<bool>,
    /// While a collection marks the packs, the newest pack number it marks and the addresses `locate` found in a pack
    /// no newer, which a writer may now refer to again, as a "has" check would let it.
    barrier: LongMutex<Option<(u32, Hits)>>,
    /// The chunks the packs `open` found in the held directories hold, by address, read once a read first finds a chunk
    /// in no pack of the table, held while a read puts a held pack back, so that one pack goes back once.
    healing: LongMutex<Option<HashMap<Address, usize>>>,
    /// What the repository does before a pack is added or packs are retired, outside the table's lock: the WAL record
    /// a recovery replays.
    on_change: std::sync::OnceLock<OnChange>,
    /// The roots of trees written outside a fold whose packs may be added before anything a collection reads names
    /// them, which a collection keeps (I4).
    registered: Arc<Registered>,
    writing: Writing,
    removals: Removals,
}

/// Registered are the roots of trees written outside a fold, under a lock that only its own methods take, with nothing
/// taken inside it, so that a pin's drop releases its root without an `Io`.
#[derive(Default)]
struct Registered(IoMutex<Vec<(Address, Locator)>>);

impl Registered {
    /// add registers a root.
    fn add(&self, held: &mut Held, root: (Address, Locator)) {
        self.0.lock(held).push(root);
    }

    /// remove releases a root.
    fn remove(&self, held: &mut Held, root: (Address, Locator)) {
        let mut roots = self.0.lock(held);
        if let Some(at) = roots.iter().position(|kept| *kept == root) {
            roots.swap_remove(at);
        }
    }

    /// roots returns the roots registered.
    fn roots(&self, held: &mut Held) -> Vec<(Address, Locator)> {
        self.0.lock(held).clone()
    }
}

/// Writing are the numbers given to pack writers whose packs are not added yet, or were added by `add_still_writing`,
/// with their tablespaces, under a lock that only its own methods take, with nothing taken inside it, so that a dropped
/// writer takes its pack out without an `Io`. A reader that pairs it with the listed packs reads it holding the state.
#[derive(Default)]
struct Writing(IoMutex<HashMap<u32, u32>>);

impl Writing {
    /// insert notes a pack writer's number and its tablespace.
    fn insert(&self, held: &mut Held, number: u32, space: u32) {
        self.0.lock(held).insert(number, space);
    }

    /// remove takes a number out.
    fn remove(&self, held: &mut Held, number: u32) {
        self.0.lock(held).remove(&number);
    }

    /// space returns the tablespace of a pack writer's number.
    fn space(&self, held: &mut Held, number: u32) -> Option<u32> {
        self.0.lock(held).get(&number).copied()
    }
}

/// Removals are the unfinished packs of writers dropped before they finished or abandoned them, which no list names,
/// under a lock that only its own methods take, with nothing taken inside it, so that a drop queues its file without an
/// `Io` and the next operation whose answer depends on which files exist removes it.
#[derive(Default)]
struct Removals(IoMutex<Vec<PathBuf>>);

impl Removals {
    /// push queues a file's removal.
    fn push(&self, held: &mut Held, path: PathBuf) {
        self.0.lock(held).push(path);
    }

    /// take returns the files queued, leaving none.
    fn take(&self, held: &mut Held) -> Vec<PathBuf> {
        std::mem::take(&mut self.0.lock(held))
    }
}

/// Pin is a root registered with its packs as unpublished, until it is dropped once the root is published.
pub struct Pin {
    registered: Arc<Registered>,
    root: (Address, Locator),
}

impl Drop for Pin {
    #[expect(clippy::disallowed_methods, reason = "a pin releases its root however it is dropped, with no Io to lend")]
    fn drop(&mut self) {
        self.registered.remove(&mut Held::in_drop(), self.root);
    }
}

/// Noted is a change to a repository's pack table, which the repository notes before the table changes.
pub enum Noted<'a> {
    /// A pack added, by its number, tablespace, id, and directory. The id's time, process, and counter make it unique
    /// among every repository's packs, so that an archive holds every pack under its own name. The flag says the pack
    /// table's and runs files leave the pack out until their next change, so the note is durable before the add ends.
    Added(u32, u32, PackId, &'a Path, bool),
    /// Packs retired, by number and id.
    Retired(&'a [(u32, PackId)]),
    /// Chunks a collection copied out of packs it is about to retire, each from its old locator to its copy's.
    Forwarded(&'a [(Locator, Locator)]),
    /// Forwarding entries a collection drops, each by the pack and offset it led from.
    Unforwarded(&'a [(u32, u64)]),
    /// A list file's sync failed, with Postgres' message for it, which leaves what the file holds unknown, so that the
    /// repository stops writing as Postgres PANICs.
    Failed(&'a str),
}

/// Pending is what the WAL past a repository's redo point changes in its pack table, which its open applies before
/// anything reads: the packs it adds that no later record retires, each under the number the WAL gives it, and the
/// packs it retires, by number and id, which a crash before the table's write or damage that hid its record leaves
/// listed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Pending {
    pub adds: Vec<TableEntry>,
    pub retired: Vec<(u32, PackId)>,
}

/// SyncedLists is the generation and synced length of each of a repository's files of records that a checkpoint
/// doesn't write whole, by file name, as its manifest records them.
pub type SyncedLists = BTreeMap<String, Synced>;

/// FORWARDING_MAGIC begins the forwarding table's file, in its generation header.
const FORWARDING_MAGIC: &[u8; 8] = b"DGFWD001";

/// OnChange is a repository's note of a change to its pack table.
pub type OnChange = Box<dyn Fn(&mut Io, Noted<'_>) -> Result<()> + Send + Sync>;

/// Restore restores a pack's file, by its name, from an archive into a path, and reports whether the archive had it.
pub type Restore = dyn Fn(&str, &Path) -> Result<bool>;

/// Forwarded proves which old locators calls of one repository's `Packs::forward` wrote durably to its forwarding
/// table, which only it makes, borrowing the packs and naming them by their id, so that `Packs::retire` takes packs
/// out only after the forwards that serve them. It proves that order and which locators were forwarded, not that every
/// live chunk of a pack retired was, since a forward of nothing satisfies any retirement: that is the marking's to check.
#[derive(Debug)]
pub struct Forwarded<'a> {
    packs: u64,
    froms: HashSet<(u32, u64)>,
    borrowed: std::marker::PhantomData<&'a Packs>,
}

impl<'a> Forwarded<'a> {
    /// join returns the proof of both calls' forwards, as a collection that copies chunks into several packs makes,
    /// refusing proofs of two repositories' packs.
    pub fn join(mut self, other: Forwarded<'a>) -> Result<Forwarded<'a>> {
        if other.packs != self.packs {
            return Err(Error::corrupt("forwards of two repositories' packs are joined"));
        }
        self.froms.extend(other.froms);
        Ok(self)
    }

    /// covers reports whether the chunk at an offset of a pack was forwarded.
    pub fn covers(&self, pack: u32, offset: u64) -> bool {
        self.froms.contains(&(pack, offset))
    }
}

/// ListsCompacted proves that a repository's pack table and runs files were written whole, with every pack added
/// before them, which only `Packs::compact_lists` makes, borrowing the packs so that it can't be kept past the call
/// that needed it, so that a checkpoint moves its redo point past no record they leave to the WAL.
#[derive(Debug)]
pub struct ListsCompacted<'a>(std::marker::PhantomData<&'a Packs>);

/// Retired is what a collection retired: the packs and the address-index runs that were theirs alone, whose files
/// are deleted once no reader uses them.
pub struct Retired {
    packs: Vec<Arc<PackReader>>,
    runs: Vec<Arc<Run>>,
}

impl Retired {
    /// packs returns the packs retired.
    pub fn packs(&self) -> &[Arc<PackReader>] {
        &self.packs
    }

    /// runs returns the address-index runs retired.
    pub fn runs(&self) -> &[Arc<Run>] {
        &self.runs
    }

    /// put_back leaves out the packs of the ids, which went back in the table, and their address-index runs.
    pub fn put_back(&mut self, back: &HashSet<PackId>) {
        self.packs.retain(|pack| !back.contains(&pack.id));
        let runs: HashSet<String> = back.iter().map(|id| id.file_name("idx")).collect();
        let named = |path: &Path| path.file_name().is_some_and(|name| runs.contains(name.to_string_lossy().as_ref()));
        self.runs.retain(|run| !named(run.path()));
    }
}

/// Listing is when an added pack's records go to the pack table's and runs files: `Now` at once, `Writing` with the
/// next change once its writer, which goes on into another pack, is done, and `Deferred` with the next change of them,
/// once the repository's note of the add is durable.
enum Listing {
    Now,
    Writing,
    Deferred(Logged),
}

impl Packs {
    /// pin registers a tree's root as unpublished, which a collection keeps until the pin is dropped.
    pub fn pin(&self, held: &mut Held, address: Address, locator: Locator) -> Pin {
        self.registered.add(held, (address, locator));
        Pin { registered: self.registered.clone(), root: (address, locator) }
    }

    /// pinned returns the roots registered as unpublished.
    pub fn pinned(&self, held: &mut Held) -> Vec<(Address, Locator)> {
        self.registered.roots(held)
    }

    /// open opens the packs of the directory's pack table, finding those in a tablespace in the directory the
    /// repository keeps there.
    pub fn open(io: &mut Io, dir: &Path, spaces: &[(u32, PathBuf)]) -> Result<Packs> {
        Packs::open_held(io, dir, spaces, Vec::new(), &Pending::default(), &SyncedLists::new())
    }

    /// open_held is `open` naming the other directories the repository's files may live in, a stale copy's or an
    /// undefined tablespace's, whose held directories its collections settle and its reads look in. A previous pack
    /// table read in place of a damaged newest leaves out a pack whose file is in none of its tablespaces, holding the
    /// file where one of those directories keeps it, for the next full collection to settle. A listed pack no run covers,
    /// by what the runs file says each covers, gets its run back, built from the pack at the cost of reading it whole.
    /// In a process that changes no file it settles nothing on disk and reads the packs as a settling open would leave
    /// them, with an unlisted pack held where it is and a run it would write kept in memory. A settling open lists each
    /// pack the WAL adds past its redo point, `pending`, under the number the WAL gives it, as recovery's replay would,
    /// before anything reads, so that no heal of a held pack takes that number first, and leaves out each pack the WAL
    /// retires there, whose file a settle may have deleted.
    #[expect(
        clippy::disallowed_methods,
        reason = "the pack lists's open makes the one tail of each of its files, which `Lists` holds for the files' lives"
    )]
    pub fn open_held(
        io: &mut Io,
        dir: &Path,
        spaces: &[(u32, PathBuf)],
        held_dirs: Vec<PathBuf>,
        pending: &Pending,
        synced: &SyncedLists,
    ) -> Result<Packs> {
        let settles = !read_only();
        let (settled, settled_fell_back) = match settles {
            true => match read_kept(io, &dir.join(SETTLED)) {
                Ok(read) => read.unwrap_or_default(),
                Err(_) => (Vec::new(), Some(Fallback::Unreadable)),
            },
            false => Default::default(),
        };
        let settled: HashSet<&str> =
            std::str::from_utf8(&settled).map_or_else(|_| HashSet::default(), |s| s.lines().collect());
        let (table, old_table, table_end, table_damage) = read_table(io, &dir.join(TABLE))?.unwrap_or_default();
        let mut restoring = Vec::new();
        if let Some((offset, listed)) = table_damage {
            if settles {
                rename(io, &dir.join(TABLE), &damaged_name(&dir.join(TABLE)))?;
            }
            restoring.push(Restoring::Table(dir.join(TABLE), offset, listed));
        }
        let (added, mut entries) = parse_table(&table)?;
        let listed = entries.len();
        entries.retain(|&(number, _, id)| !pending.retired.contains(&(number, id)));
        let retired_listed = entries.len() < listed;
        let spaces: BTreeMap<u32, PathBuf> =
            [(0, dir.to_path_buf())].into_iter().chain(spaces.iter().cloned()).collect();
        let mut fallbacks: Vec<_> = settled_fell_back.map(|why| (dir.join(SETTLED), why)).into_iter().collect();
        if let Some(why @ Fallback::Kept(_)) = old_table {
            fallbacks.push((dir.join(TABLE), why));
        } else if let Some(why) = old_table {
            fallbacks.push((dir.join(TABLE), why));
            let mut listed = Vec::with_capacity(entries.len());
            for entry in entries {
                let name = entry.2.file_name("pack");
                if spaces.get(&entry.1).is_none_or(|dir| !dir.is_dir() || dir.join(&name).exists()) {
                    listed.push(entry);
                    continue;
                }
                for other in held_dirs.iter().filter(|other| settles && other.join(&name).is_file()) {
                    hold_file(io, &other.join(&name), &other.join(HELD), &name)?;
                }
            }
            entries = listed;
        }
        let mut state = State {
            listed: Listed { added, ..Listed::default() },
            runtime: Runtime { reserved: added, ..Runtime::default() },
        };
        let (mut rewrite, mut unlisted, mut ends, mut removed) = (Vec::new(), Vec::new(), BTreeMap::new(), Vec::new());
        for (&space, space_dir) in &spaces {
            if !space_dir.is_dir() {
                continue;
            }
            let listed: HashSet<String> =
                entries.iter().filter(|e| e.1 == space).map(|(_, _, id)| id.file_name("pack")).collect();
            let mut dropped = HashSet::default();
            for name in file_names(io, space_dir)? {
                if name.ends_with(".pack.tmp") {
                    if settles {
                        remove_file(io, &space_dir.join(&name))?;
                    }
                    dropped.insert(name.replace(".pack.tmp", ".idx"));
                } else if name.ends_with(".pack") && !listed.contains(&name) {
                    match settles {
                        true => hold_or_delete(io, space_dir, &name, &settled, &mut removed)?,
                        false => unlisted.push((space_dir.join(&name), space)),
                    }
                    dropped.insert(name.replace(".pack", ".idx"));
                }
            }
            let (runs, old_runs, runs_end, runs_damage) = read_runs(io, &space_dir.join(RUNS))?.unwrap_or_default();
            if settles && runs_damage.is_some() {
                rename(io, &space_dir.join(RUNS), &damaged_name(&space_dir.join(RUNS)))?;
            }
            if settles && runs_end.is_none() {
                rewrite.push(space);
            }
            ends.insert(space, runs_end.map(|whole| tail(&space_dir.join(RUNS), whole)));
            if let Some(why) = old_runs {
                fallbacks.push((space_dir.join(RUNS), why));
            }
            let runs = String::from_utf8(runs).map_err(|_| Error::corrupt("a runs file is not text"))?;
            let rebuilt: Option<Vec<(String, u32)>> = old_runs.is_some().then(|| {
                entries.iter().filter(|e| e.1 == space).map(|&(number, _, id)| (id.file_name("idx"), number)).collect()
            });
            let named: Vec<(&str, Option<Vec<u32>>)> = match &rebuilt {
                Some(rebuilt) => rebuilt.iter().map(|(name, number)| (name.as_str(), Some(vec![*number]))).collect(),
                None => runs.lines().map(run_line).filter(|(name, _)| !dropped.contains(*name)).collect(),
            };
            let mut covers = Vec::with_capacity(named.len());
            let index = state.listed.indexes.entry(space).or_default();
            for (at, (name, covered)) in named.iter().enumerate() {
                let path = space_dir.join(name);
                let run = match rebuilt.as_ref().filter(|_| !path.exists()) {
                    Some(rebuilt) => {
                        let pack = space_dir.join(name.replace(".idx", ".pack"));
                        let (run, lost) = run_of(io, &pack, rebuilt[at].1, &path)?;
                        state.runtime.rebuilt_over(rebuilt[at].1, &pack, lost);
                        run
                    }
                    None if !path.exists() => {
                        if settles && !rewrite.contains(&space) {
                            rewrite.push(space);
                        }
                        continue;
                    }
                    None => Run::open(io, &path)?,
                };
                let covered = match covered {
                    Some(covered) => covered.clone(),
                    None => {
                        let packs: BTreeSet<u32> = run.entries(io)?.into_iter().map(|(_, l)| l.pack).collect();
                        if settles && !rewrite.contains(&space) {
                            rewrite.push(space);
                        }
                        packs.into_iter().collect()
                    }
                };
                covers.push((path, covered));
                index.add(run);
            }
            state.listed.covers.extend(covers);
            let unnamed = |name: &String| name.ends_with(".idx") && !named.iter().any(|(named, _)| named == name);
            let unnamed: Vec<String> =
                file_names(io, space_dir)?.into_iter().filter(|name| settles && unnamed(name)).collect();
            for name in &unnamed {
                remove_file(io, &space_dir.join(name))?;
                removed.push(space_dir.join(name));
            }
            if !unnamed.is_empty() {
                sync_dir(io, space_dir)?;
            }
            if settles && (named.len() < runs.lines().count() || rebuilt.is_some()) {
                rewrite.push(space);
            }
            if space_dir.join(HELD).is_dir() {
                state.runtime.held.extend(
                    file_names(io, &space_dir.join(HELD))?.into_iter().map(|name| space_dir.join(HELD).join(name)),
                );
            }
        }
        for (number, space, id) in entries {
            let Some(space_dir) = space_dir(&spaces, space) else {
                state.listed.unavailable.insert(number, (space, id));
                let named = || spaces.get(&space).cloned().unwrap_or_else(|| PathBuf::from(space.to_string()));
                state.runtime.missing.entry(space).or_insert_with(named);
                continue;
            };
            state.listed.table.insert(number, Arc::new(PackReader::open(io, &space_dir.join(id.file_name("pack")))?));
            state.listed.space_of.insert(number, space);
        }
        state.runtime.spaces = spaces;
        #[cfg(feature = "testing")]
        {
            state.runtime.removed = removed;
        }
        let named: HashSet<u32> = state.listed.covers.values().flatten().copied().collect();
        let unnamed: Vec<u32> = state
            .listed
            .table
            .iter()
            .filter(|(number, pack)| !named.contains(*number) && !pack.is_empty())
            .map(|e| *e.0)
            .collect();
        for number in unnamed {
            let (pack, space) = (state.listed.table[&number].clone(), state.listed.space_of[&number]);
            let (run, lost) =
                run_of(io, pack.path(), number, &state.runtime.spaces[&space].join(pack.id.file_name("idx")))?;
            state.runtime.rebuilt_over(number, pack.path(), lost);
            state.listed.covers.insert(run.path().to_path_buf(), vec![number]);
            state.listed.indexes.entry(space).or_default().add(run);
            state.runtime.rebuilt.push(pack.path().to_path_buf());
            if settles && !rewrite.contains(&space) {
                rewrite.push(space);
            }
        }
        let forwarding_path = dir.join(FORWARDING);
        let (forwarding, entries, whole, end, fell_back, after) =
            read_forwarding(io, &forwarding_path, synced.get(FORWARDING).copied())?;
        match fell_back {
            Some(Fallback::Unclear) if settles => write_file(io, &damaged_name(&forwarding_path), &forwarding)?,
            Some(Fallback::Kept(offset)) => {
                if settles {
                    rename(io, &forwarding_path, &damaged_name(&forwarding_path))?;
                }
                restoring.push(Restoring::Forwarding(forwarding_path.clone(), offset, after));
            }
            _ => {}
        }
        if let Some(why) = fell_back {
            fallbacks.push((forwarding_path.clone(), why));
        }
        let read = entries.len();
        let kept = entries.into_iter().filter(|((pack, _), _)| !state.is_pack(*pack));
        state.listed.forwarding = kept.map(|((pack, offset), copy)| (place(pack, offset), copy)).collect();
        let resolved = state.resolve_chains();
        let mut forwarding_end = end.map(|whole| tail(&forwarding_path, whole));
        if settles
            && (resolved
                || fell_back.is_some()
                || forwarding_end.is_none()
                || state.listed.forwarding.len() < read
                || whole < forwarding.len())
        {
            forwarding_end = Some(write_forwarding(io, dir, &state.listed.forwarding)?);
        }
        for held in held_dirs.iter().map(|dir| dir.join(HELD)).filter(|dir| dir.is_dir()) {
            let names = file_names(io, &held)?;
            state.runtime.held.extend(names.into_iter().map(|name| held.join(name)));
        }
        (state.runtime.held_dirs, state.runtime.fallbacks, state.runtime.restoring) = (held_dirs, fallbacks, restoring);
        state.runtime.pending = pending.adds.iter().map(|&(number, _, id)| (id, number)).collect();
        state.runtime.retired = pending.retired.clone();
        let rewrite_table = settles && (old_table.is_some() || table_end.is_none() || retired_listed);
        let packs = Packs {
            id: OPENED.fetch_add(1, Ordering::Relaxed),
            dir: dir.to_path_buf(),
            lists: LongMutex::new(Lists::new(
                table_end.map(|whole| tail(&dir.join(TABLE), whole)),
                ends.into_iter().filter_map(|(space, end)| Some((space, end?))).collect(),
                forwarding_end,
            )),
            state: StateLock::new(state),
            merging: LongMutex::new(false),
            barrier: LongMutex::new(None),
            healing: LongMutex::new(None),
            on_change: std::sync::OnceLock::new(),
            registered: Arc::default(),
            writing: Writing::default(),
            removals: Removals::default(),
        };
        {
            let mut lists = packs.lists.lock(io)?;
            for space in rewrite.into_iter().collect::<BTreeSet<u32>>() {
                packs.write_runs(&mut lists, space)?;
            }
            if rewrite_table {
                packs.write_table(&mut lists, false)?;
            }
        }
        if !settled.is_empty() {
            write_kept(io, &dir.join(SETTLED), b"")?;
        }
        for &entry in pending.adds.iter().filter(|_| settles) {
            packs.replay_add(io, entry, None)?;
        }
        let held = packs.held_packs(io)?.into_iter().map(|(path, _, space)| (path, space)).chain(unlisted);
        packs.state.runtime(io).held_packs = held.collect();
        Ok(packs)
    }

    /// merge_runs merges the address index's newest runs when a merge is due, writing the merged run without
    /// holding up readers, and reports whether it merged. The runs it merged go only if they are still in the index
    /// together, which a retirement or a removed tablespace meanwhile can change, and otherwise the merged run goes
    /// and the next merge starts over.
    /// It fails rather than replace them when a listed pack the runs cover has no entry in them, as a lost entry
    /// would leave it, and when the merged run reads back short.
    pub fn merge_runs(&self, io: &mut Io) -> Result<bool> {
        let mut closed = self.merging.lock(io)?;
        if *closed {
            return Ok(false);
        }
        let io = closed.io();
        let due = {
            let state = self.state.read(io);
            let due =
                |(&space, index): (&u32, &AddressIndex<Locator>)| Some((space, index.to_merge()?, index.runs().len()));
            state.listed.indexes.iter().find_map(due)
        };
        let Some((space, from, to)) = due else { return Ok(false) };
        self.rewrite_runs(io, space, from..to)
    }

    /// scrub_runs rewrites each listed address-index run that covers a pack no longer in the table, keeping only the
    /// listed packs' entries, so that no listed run names a retired pack's chunks, waiting for a merge of runs in
    /// progress as `merge_runs` does.
    pub fn scrub_runs(&self, io: &mut Io) -> Result<()> {
        let mut closed = self.merging.lock(io)?;
        if *closed {
            return Ok(());
        }
        let io = closed.io();
        loop {
            let stale = {
                let state = self.state.read(io);
                let stale = |(&space, index): (&u32, &AddressIndex<Locator>)| {
                    let covers = |run: &Run<Locator>| state.listed.covers.get(run.path());
                    let retired = |run: &Arc<Run>| covers(run).is_some_and(|c| c.iter().any(|&n| !state.is_pack(n)));
                    Some((space, index.runs().iter().position(retired)?))
                };
                state.listed.indexes.iter().find_map(stale)
            };
            let Some((space, at)) = stale else { return Ok(()) };
            self.rewrite_runs(io, space, at..at + 1)?;
        }
    }

    /// rewrite_runs writes the entries of a tablespace's runs in a range that name listed packs into one new run,
    /// without holding up readers, and puts it in their place, reporting whether it did. The runs go only if they are
    /// still in the index together, which a retirement or a removed tablespace meanwhile can change, and otherwise the
    /// new run goes. The caller holds `merging`.
    fn rewrite_runs(&self, io: &mut Io, space: u32, range: std::ops::Range<usize>) -> Result<bool> {
        let (index, dir) = {
            let state = self.state.read(io);
            let Some(index) = state.listed.indexes.get(&space) else { return Ok(false) };
            let Some(dir) = state.runtime.spaces.get(&space) else { return Ok(false) };
            (index.clone(), dir.join(PackId::new().file_name("idx")))
        };
        let Some(runs) = index.runs().get(range.clone()) else { return Ok(false) };
        let merged: Vec<PathBuf> = runs.iter().map(|run| run.path().to_path_buf()).collect();
        let read = index.merged(io, range.start, range.end)?;
        let (entries, path, uncovered) = {
            let state = self.state.read(io);
            let entries: Vec<(Address, Locator)> =
                read.into_iter().filter(|(_, locator)| state.is_pack(locator.pack)).collect();
            let named: HashSet<u32> = entries.iter().map(|(_, locator)| locator.pack).collect();
            let inputs = merged.iter().filter_map(|path| state.listed.covers.get(path)).flatten();
            let uncovered = inputs.copied().find(|&number| state.is_pack(number) && !named.contains(&number));
            (entries, dir, uncovered)
        };
        if let Some(number) = uncovered {
            return Err(Error::corrupt(format!(
                "a merge of address-index runs would leave pack number {number}, which its runs cover, in no run"
            )));
        }
        let run = written_run(io, &path, &entries)?;
        let covered: BTreeSet<u32> = entries.iter().map(|(_, locator)| locator.pack).collect();
        #[cfg(test)]
        {
            let hook = {
                let mut hooks = BEFORE_REPLACE.lock(io);
                hooks.iter().position(|(dir, _)| *dir == self.dir).map(|at| hooks.remove(at).1)
            };
            if let Some(hook) = hook {
                hook(io, self);
            }
        }
        let mut lists = self.lists.lock(io)?;
        let (from, change) = {
            let state = self.state.read(lists.io());
            let runs = state.listed.indexes.get(&space).map_or(&[][..], AddressIndex::runs);
            let from = runs.iter().position(|run| run.path() == merged[0]);
            let together = from.filter(|&from| {
                runs.get(from..from + merged.len()).is_some_and(|runs| runs.iter().map(|run| run.path()).eq(&merged))
            });
            let Some(from) = together else {
                drop(state);
                drop(lists);
                let path = run.path().to_path_buf();
                drop(run);
                remove_file(io, &path)?;
                return Ok(false);
            };
            let name = |path: &Path| path.file_name().map(|name| name.to_string_lossy().into_owned());
            let names: Vec<String> = merged.iter().filter_map(|path| name(path)).collect();
            let numbers: Vec<String> = covered.iter().map(u32::to_string).collect();
            let line = format!("{}:{}", name(run.path()).unwrap_or_default(), numbers.join(","));
            let record = runs_replaced(&names, &line);
            (from, Change { runs: vec![(space, state.runtime.spaces[&space].join(RUNS), record)], ..Change::default() })
        };
        let replaced = self.write_change(&mut lists, change)?.apply(|state, _| {
            state.listed.covers.retain(|path, _| !merged.contains(path));
            state.listed.covers.insert(run.path().to_path_buf(), covered.into_iter().collect());
            state.listed.indexes.entry(space).or_default().replace(from, from + merged.len(), run)
        });
        self.compact(&mut lists, false)?;
        drop(lists);
        for run in replaced {
            let path = run.path().to_path_buf();
            drop(run);
            remove_file(io, &path)?;
        }
        Ok(true)
    }

    /// with_prefix returns the addresses of the chunks whose text starts with the prefix, in address order.
    pub fn with_prefix(&self, io: &mut Io, prefix: &str) -> Result<Vec<Address>> {
        let indexes: Vec<AddressIndex> = self.state.read(io).listed.indexes.values().cloned().collect();
        let mut entries = Vec::new();
        for index in &indexes {
            entries.extend(index.with_prefix(io, prefix)?);
        }
        let state = self.state.read(io);
        let mut found: Vec<Address> = entries
            .into_iter()
            .filter(|(_, locator)| state.is_pack(locator.pack))
            .map(|(address, _)| address)
            .collect();
        found.sort_unstable();
        found.dedup();
        Ok(found)
    }

    /// hold_merges waits for a merge of runs in progress and keeps any more from starting until the guard it returns
    /// is dropped, for a pass over the repository's files that no merge may delete one under.
    pub fn hold_merges<'a>(&'a self, io: &'a mut Io) -> Result<Lending<'a, parking_lot::MutexGuard<'a, bool>>> {
        self.merging.lock(io)
    }

    /// close waits for a merge of runs in progress and keeps any more from starting, as the repository goes out of
    /// service while its files move, and removes the unfinished packs of dropped writers and appends the records their
    /// packs added while still being written left out.
    pub fn close(&self, io: &mut Io) -> Result<()> {
        *self.merging.lock(io)? = true;
        self.drain_removals(io)?;
        let mut lists = self.lists.lock(io)?;
        Packs::closed(self.flush(&mut lists)?);
        Ok(())
    }

    /// closed takes the lists out of service once they hold the records of every deferred add, which a `Drained` shows
    /// (I9e).
    fn closed(_: lists::Drained<'_>) {}

    /// dropped_writer takes the numbers of a writer dropped before it finished or abandoned them out of the packs being
    /// written, and queues the removal of its unfinished pack, for the writer's drop, which has no `Io`. The records of
    /// its packs added while still being written go with the next change of the lists or a drain.
    pub fn dropped_writer(&self, held: &mut Held, unfinished: Option<PackWriter>, numbers: &[u32]) {
        if let Some(pack) = unfinished {
            self.writing.remove(held, pack.number());
            self.removals.push(held, pack.unfinished());
        }
        for &number in numbers {
            self.writing.remove(held, number);
        }
    }

    /// drain_removals removes the unfinished packs of dropped writers, as each operation whose answer depends on which
    /// files exist does first.
    pub fn drain_removals(&self, io: &mut Io) -> Result<()> {
        let mut queued = self.removals.take(io).into_iter();
        while let Some(path) = queued.next() {
            if let Err(err) = remove_file(io, &path) {
                self.removals.push(io, path);
                queued.for_each(|path| self.removals.push(io, path));
                return Err(err);
            }
        }
        Ok(())
    }

    /// id returns the number the process gave the packs, which tells their copies of chunks from another repository's.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// offsets returns the offset of each chunk the address index finds in the packs with the numbers, by pack, for a
    /// collection that works out which chunks of the packs it keeps it found dead.
    pub fn offsets(&self, io: &mut Io, numbers: &HashSet<u32>) -> Result<HashMap<u32, Vec<u64>>> {
        let runs: Vec<Arc<Run>> = {
            let state = self.state.read(io);
            let covers = |run: &&Arc<Run>| {
                let covered = state.listed.covers.get(run.path());
                covered.is_some_and(|covered| covered.iter().any(|number| numbers.contains(number)))
            };
            state.listed.indexes.values().flat_map(|index| index.runs()).filter(covers).cloned().collect()
        };
        let mut offsets: HashMap<u32, Vec<u64>> = HashMap::default();
        for run in runs {
            for (_, locator) in run.entries(io)? {
                if numbers.contains(&locator.pack) {
                    offsets.entry(locator.pack).or_default().push(locator.offset);
                }
            }
        }
        Ok(offsets)
    }

    /// set_dead makes the chunks a full collection found dead in the packs it keeps those `locate` never answers, from
    /// within `retire`'s `keep`, while no `locate` answers.
    pub fn set_dead(&self, io: &mut Io, dead: Dead) {
        self.state.runtime(io).dead = dead;
    }

    /// is_dead reports whether the last full collection found the chunk at a locator dead.
    pub fn is_dead(&self, io: &mut Io, locator: Locator) -> bool {
        self.state.read(io).is_dead(locator)
    }

    /// dir returns the directory of the packs.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// add_space makes the directory the repository keeps its packs in in a tablespace known, for a tablespace
    /// linked while it is open.
    pub fn add_space(&self, io: &mut Io, space: u32, dir: PathBuf) {
        self.state.runtime(io).spaces.insert(space, dir);
    }

    /// missing_spaces returns the tablespaces holding packs of the table whose directory is missing, each with the
    /// directory their errors name.
    pub fn missing_spaces(&self, io: &mut Io) -> Vec<(u32, PathBuf)> {
        self.state.read(io).runtime.missing.iter().map(|(&space, dir)| (space, dir.clone())).collect()
    }

    /// missing_dir returns the directory the errors of a tablespace name while it is missing, or None for one that is
    /// not.
    pub fn missing_dir(&self, io: &mut Io, space: u32) -> Option<PathBuf> {
        self.state.read(io).runtime.missing.get(&space).cloned()
    }

    /// add_missing_space makes a tablespace linked while the repository is open known as missing, its errors naming a
    /// directory, for a tablespace whose location is gone.
    pub fn add_missing_space(&self, io: &mut Io, space: u32, named: PathBuf) {
        self.state.runtime(io).missing.insert(space, named);
    }

    /// name_missing sets the directory the errors of a missing tablespace name.
    pub fn name_missing(&self, io: &mut Io, space: u32, dir: PathBuf) {
        if let Some(named) = self.state.runtime(io).missing.get_mut(&space) {
            *named = dir;
        }
    }

    /// reserved returns the highest number a pack writer was given so far.
    pub fn reserved(&self, io: &mut Io) -> u32 {
        self.state.read(io).runtime.reserved
    }

    /// writer starts a pack in a tablespace with a number of its own in the table, which it takes when it is added.
    pub fn writer(&self, io: &mut Io, space: u32) -> Result<PackWriter> {
        let (number, space_dir) = {
            let mut state = self.state.runtime(io);
            if let Some(dir) = state.missing.get(&space) {
                return Err(missing_space(dir));
            }
            let missing = || Error::corrupt(format!("tablespace {space} is missing"));
            let space_dir = state.spaces.get(&space).ok_or_else(missing)?.clone();
            state.reserved += 1;
            let number = state.reserved;
            self.writing.insert(state.held(), number, space);
            (number, space_dir)
        };
        create_dir(io, &space_dir)?;
        let mut writer = PackWriter::create(io, &space_dir, number)?;
        writer.repo = self.id;
        trace::emit(self.id, || Event::PackOpened { pack: number });
        Ok(writer)
    }

    /// set_on_change sets what the repository does before each change to its pack table, once.
    pub fn set_on_change(&self, on_change: OnChange) {
        let _ = self.on_change.set(on_change);
    }

    /// add adds a finished pack to the table, at the number its writer gave it, and writes the table durably, after
    /// the repository's note of it.
    pub fn add(&self, io: &mut Io, pack: Pack) -> Result<()> {
        self.add_noted(io, pack, false, false)
    }

    /// add_still_writing adds a finished pack as `add` does, for a writer that goes on into another pack, and keeps it
    /// among the packs being written until `done_writing`, since what names its chunks is not written yet.
    pub fn add_still_writing(&self, io: &mut Io, pack: Pack) -> Result<()> {
        self.add_noted(io, pack, true, false)
    }

    /// add_deferred adds a finished pack as `add` does, listing it with the next change when the repository notes its
    /// adds, so recovery lists it again from that note, and at once otherwise.
    pub fn add_deferred(&self, io: &mut Io, pack: Pack) -> Result<()> {
        self.add_noted(io, pack, false, true)
    }

    /// abandon removes a pack writer's unfinished pack and takes its number out of the packs being written.
    pub fn abandon(&self, io: &mut Io, writer: PackWriter) -> Result<()> {
        let number = writer.number();
        let done = self.done_writing(io, &[number]);
        let abandoned = writer.abandon(io);
        done.and(abandoned)?;
        trace::emit(self.id, || Event::PackAbandoned { pack: number });
        Ok(())
    }

    /// done_writing takes packs `add_still_writing` added out of the packs being written, and appends the records of
    /// the packs the pack table and runs files leave out when it ends the writing of one that was added.
    pub fn done_writing(&self, io: &mut Io, numbers: &[u32]) -> Result<()> {
        let mut lists = self.lists.lock(io)?;
        let added = {
            let mut state = self.state.read(lists.io());
            let (state, held) = state.split_ref();
            numbers
                .iter()
                .any(|&number| self.writing.space(held, number).is_some() && state.listed.table.contains_key(&number))
        };
        if added {
            self.flush(&mut lists)?;
        }
        for &number in numbers {
            self.writing.remove(lists.io(), number);
        }
        self.compact(&mut lists, false)
    }

    /// add_noted adds a finished pack as `add_as` does, after the repository's note of it, made under the lists' lock
    /// so that no compaction falls between the note and the pack's records: still being written when `writing`, and
    /// left out of the list files until their next change when `deferred` and the repository's note is durable. Packs
    /// with no note are a temporary space's and those of a dropped database whose tablespace is dropped, which list
    /// their packs at once.
    fn add_noted(&self, io: &mut Io, pack: Pack, writing: bool, deferred: bool) -> Result<()> {
        let mut lists = self.lists.lock(io)?;
        let space = self.writing.space(lists.io(), pack.number);
        let logged = match (space, pack.path.parent()) {
            (Some(space), Some(dir)) => {
                self.note(&mut lists, Noted::Added(pack.number, space, pack.id, dir, deferred))?
            }
            _ => None,
        };
        let listing = match (writing, logged) {
            (true, _) => Listing::Writing,
            (false, Some(logged)) => Listing::Deferred(logged),
            (false, None) => Listing::Now,
        };
        let (number, now) = (pack.number, matches!(listing, Listing::Now));
        self.add_as(&mut lists, pack, listing)?;
        if now {
            trace::emit(self.id, || Event::ListRecorded { pack: number });
        }
        Ok(())
    }

    /// replay_add lists again a pack a repository added, as recovery replays the WAL's record of it, when the table
    /// doesn't list it: from its tablespace's directory, from the held directory `open` moved it to, or from an
    /// archive through the restore function, under a temporary name first, with its address-index run built again
    /// from the pack when its tablespace's directory lacks it. A pack found in none of those without an archive, which
    /// only damage leaves, is kept for `take_lost`, and a pack of a dropped tablespace is one its drop moved, which it
    /// leaves out, as it leaves out one the table lists under the new number a move or a put-back gave it, and one whose
    /// number a table read from its previous generation gives another pack. A pack of a tablespace whose directory is
    /// missing stays listed unread until the tablespace is back, as `open` keeps one. A number a table read whole gives
    /// another pack is corrupt.
    pub fn replay_add(
        &self,
        io: &mut Io,
        (number, space, id): (u32, u32, PackId),
        restore: Option<&Restore>,
    ) -> Result<()> {
        let name = id.file_name("pack");
        self.state.runtime(io).pending.remove(&id);
        let dir = {
            let state = self.state.read(io);
            let listed = |&(_, listed): &(u32, PackId)| listed == id;
            if state.listed.table.values().any(|pack| pack.id == id) || state.listed.unavailable.values().any(listed) {
                return Ok(());
            }
            let in_table = state.listed.table.get(&number).map(|pack| pack.id);
            let other = in_table.or(state.listed.unavailable.get(&number).map(|e| e.1));
            if let Some(other) = other {
                if state.runtime.fallbacks.iter().any(|(path, _)| *path == self.dir.join(TABLE)) {
                    return Ok(());
                }
                let other = other.file_name("pack");
                let message = format!("the WAL adds pack {name} as number {number}, which the table gives {other}");
                return Err(Error::corrupt(message));
            }
            let Some(dir) = state.runtime.spaces.get(&space) else { return Ok(()) };
            (dir.clone(), state.runtime.missing.contains_key(&space) || !dir.is_dir())
        };
        let dir = match dir {
            (dir, true) => {
                let mut lists = self.lists.lock(io)?;
                self.write_change(
                    &mut lists,
                    Change { table: vec![table_added(&(number, space, id))], ..Change::default() },
                )?
                .apply(|state, _| {
                    state.listed.unavailable.insert(number, (space, id));
                    state.runtime.missing.entry(space).or_insert(dir);
                    state.runtime.reserved = state.runtime.reserved.max(number);
                    state.listed.added = state.listed.added.max(number);
                });
                return Ok(());
            }
            (dir, false) => dir,
        };
        let (path, idx) = (dir.join(&name), dir.join(id.file_name("idx")));
        if !path.exists() {
            if let Some(held) = held_copy(io, &dir, &name, id)? {
                rename(io, &held, &path)?;
                self.state.runtime(io).held.retain(|file| file != &held);
            } else {
                let Some(restore) = restore else {
                    let mut state = self.state.runtime(io);
                    if !state.lost.contains(&path) {
                        state.lost.push(path);
                    }
                    return Ok(());
                };
                let temp = dir.join(format!("{name}.tmp"));
                if !restore(&name, &temp)? {
                    return Err(Error::corrupt(format!("could not restore file \"{name}\" from archive")));
                }
                rename(io, &temp, &path)?;
            }
            sync_dir(io, &dir)?;
        }
        let run = match idx.exists() {
            true => Run::open(io, &idx)?,
            false => {
                let (run, lost) = run_of(io, &path, number, &idx)?;
                self.state.runtime(io).rebuilt_over(number, &path, lost);
                run
            }
        };
        {
            let mut state = self.state.runtime(io);
            self.writing.insert(state.held(), number, space);
            state.reserved = state.reserved.max(number);
        }
        self.add_as(&mut self.lists.lock(io)?, Pack { id, number, path, run }, Listing::Now)
    }

    /// add_as adds a finished pack to the table, keeping it among the packs being written for `Listing::Writing`, and
    /// appends its records to the table's and runs files when its listing says, and those of every pack left out once
    /// more than `DEFERRED` are.
    fn add_as(&self, lists: &mut ListsGuard<'_>, pack: Pack, listing: Listing) -> Result<()> {
        let reader = Arc::new(PackReader::open(lists.io(), &pack.path)?);
        let (space, runs, run, table) = {
            let mut state = self.state.read(lists.io());
            let (state, held) = state.split_ref();
            if state.listed.table.contains_key(&pack.number) {
                return Err(Error::corrupt(format!("pack number {} is already in use", pack.number)));
            }
            let Some(space) = self.writing.space(held, pack.number) else {
                return Err(Error::corrupt(format!("pack number {} was retired", pack.number)));
            };
            let name = pack.run.path().file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
            let run = record(ADDED, format!("{name}:{}", pack.number).as_bytes());
            (space, state.runtime.spaces[&space].join(RUNS), run, table_added(&(pack.number, space, reader.id)))
        };
        let writing = matches!(listing, Listing::Writing);
        let appended = match listing {
            Listing::Now => self.write_change(lists, Change { runs: vec![(space, runs, run)], table: vec![table] })?,
            Listing::Deferred(logged) if logged.number() != pack.number => {
                return Err(Error::corrupt(format!("pack number {} is deferred on another pack's note", pack.number)));
            }
            Listing::Writing | Listing::Deferred(_) => self.defer(lists, (pack.number, space, runs, run, table)),
        };
        appended.apply(|state, held| {
            state.listed.covers.insert(pack.run.path().to_path_buf(), vec![pack.number]);
            state.listed.indexes.entry(space).or_default().add(pack.run);
            if !writing {
                self.writing.remove(held, pack.number);
            }
            state.listed.added = state.listed.added.max(pack.number);
            state.listed.table.insert(pack.number, reader);
            state.listed.space_of.insert(pack.number, space);
            trace::emit(self.id, || Event::PackAdded { pack: pack.number });
        });
        if lists.deferred() > DEFERRED {
            self.flush(lists)?;
        }
        self.compact(lists, false)
    }

    /// clean_runs returns the listed address-index runs every pack of which is in the set.
    pub fn clean_runs(&self, io: &mut Io, whole: &BTreeSet<u32>) -> BTreeSet<PathBuf> {
        let state = self.state.read(io);
        let covered = state.listed.covers.iter().filter(|(_, covered)| covered.iter().all(|pack| whole.contains(pack)));
        covered.map(|(path, _)| path.clone()).collect()
    }

    /// held_files returns the files `open` and `open_held` found in the held directories, which a full collection
    /// settles.
    pub fn held_files(&self, io: &mut Io) -> Vec<PathBuf> {
        self.state.read(io).runtime.held.clone()
    }

    /// numbers returns the numbers of the packs in the table, oldest first.
    pub fn numbers(&self, held: &mut Held) -> Vec<u32> {
        let state = self.state.read(held);
        state.listed.table.keys().copied().collect()
    }

    /// pack_reader returns the pack with the number, if it is in the table.
    pub fn pack_reader(&self, held: &mut Held, number: u32) -> Option<Arc<PackReader>> {
        self.pack(held, number)
    }

    /// begin_barrier starts recording the addresses `locate` finds in a pack no newer than a number, each with the
    /// tablespace of that pack, for a collection that marks those packs.
    pub fn begin_barrier(&self, io: &mut Io, newest: u32) -> Result<()> {
        *self.barrier.lock(io)? = Some((newest, Vec::new()));
        Ok(())
    }

    /// end_barrier stops recording, for a collection that ends without retiring.
    pub fn end_barrier(&self, io: &mut Io) -> Result<()> {
        *self.barrier.lock(io)? = None;
        Ok(())
    }

    /// barrier_hits takes the addresses `locate` recorded so far.
    pub fn barrier_hits(&self, io: &mut Io) -> Result<Hits> {
        Ok(self.barrier.lock(io)?.as_mut().map_or_else(Vec::new, |(_, hits)| std::mem::take(hits)))
    }

    /// retire takes packs out of the table for good, writing the table durably, with the address-index runs that
    /// were theirs alone. Under the barrier's lock, so that no `locate` answers from them in between, `keep` is told
    /// the addresses `locate` recorded since they were last taken and returns the packs it found still in use, which
    /// stay. The barrier ends with it. The repository's note of the retirement runs under the barrier's lock, before the
    /// table write, so nothing that holds the WAL may take the barrier.
    pub fn retire(
        &self,
        io: &mut Io,
        numbers: &[u32],
        forwarded: Forwarded<'_>,
        keep: impl FnOnce(&mut Io, Hits) -> Result<HashSet<u32>>,
    ) -> Result<Retired> {
        if forwarded.packs != self.id {
            return Err(Error::corrupt("a retirement is given another repository's forwards"));
        }
        if let Some((pack, _)) = forwarded.froms.iter().find(|(pack, _)| !numbers.contains(pack)) {
            return Err(Error::corrupt(format!("a forward from pack {pack} serves no pack its retirement names")));
        }
        let mut barrier = self.barrier.lock(io)?;
        let hits = barrier.as_mut().map_or_else(Vec::new, |(_, hits)| std::mem::take(hits));
        let kept = keep(barrier.io(), hits)?;
        let retiring: HashSet<u32> = numbers.iter().copied().filter(|number| !kept.contains(number)).collect();
        let mut noted: Vec<(u32, PackId)> = {
            let state = self.state.read(barrier.io());
            retiring
                .iter()
                .filter_map(|&number| state.listed.table.get(&number).map(|pack| (number, pack.id)))
                .collect()
        };
        noted.sort_unstable();
        let mut lists = self.lists.lock(barrier.io())?;
        if !noted.is_empty() {
            self.note(&mut lists, Noted::Retired(&noted))?;
        }
        let (names, spaces, change) = {
            let state = self.state.read(lists.io());
            if let Some(number) = retiring.iter().find(|number| !state.listed.table.contains_key(number)) {
                return Err(Error::corrupt(format!("pack number {number} is not in the table")));
            }
            let names: HashSet<String> = retiring
                .iter()
                .filter_map(|number| state.listed.table.get(number))
                .map(|pack| pack.id.file_name("idx"))
                .collect();
            let spaces: HashSet<u32> =
                retiring.iter().filter_map(|number| state.listed.space_of.get(number).copied()).collect();
            let mut change = Change::default();
            for &space in &spaces {
                let runs = state.listed.indexes.get(&space).map_or(&[][..], AddressIndex::runs);
                let name = |run: &Arc<Run>| run.path().file_name().map(|name| name.to_string_lossy().into_owned());
                let removed: Vec<String> = runs.iter().filter_map(name).filter(|name| names.contains(name)).collect();
                if !removed.is_empty() {
                    change.runs.push((space, state.runtime.spaces[&space].join(RUNS), runs_removed(&removed)));
                }
            }
            let mut numbers: Vec<u32> = retiring.iter().copied().collect();
            numbers.sort_unstable();
            if !numbers.is_empty() {
                change.table.push(table_retired(&numbers));
            }
            (names, spaces, change)
        };
        let (packs, runs) = self.write_change(&mut lists, change)?.apply(|state, _| {
            let packs: Vec<Arc<PackReader>> =
                retiring.iter().filter_map(|number| state.listed.table.get(number).cloned()).collect();
            let mut runs = Vec::new();
            for &space in &spaces {
                let index = state.listed.indexes.entry(space).or_default();
                runs.extend(index.remove(|run| {
                    run.path().file_name().is_some_and(|name| names.contains(name.to_string_lossy().as_ref()))
                }));
            }
            for run in &runs {
                state.listed.covers.remove(run.path());
            }
            state.listed.table.retain(|number, _| !retiring.contains(number));
            state.listed.space_of.retain(|number, _| !retiring.contains(number));
            state.listed.retired.extend(&retiring);
            state.runtime.dead.retain(|number, _| !retiring.contains(number));
            state.runtime.unindexed.retain(|(number, ..)| !retiring.contains(number));
            if !noted.is_empty() {
                trace::emit(self.id, || Event::Retired { packs: noted });
            }
            (packs, runs)
        });
        self.compact(&mut lists, false)?;
        drop(lists);
        *barrier = None;
        Ok(Retired { packs, runs })
    }

    /// check_restored refuses, naming the file and its damage's offset, a list file `open` kept only the records before
    /// damage of when the WAL's replay since left out what the records after the damage changed: a pack they list that
    /// is neither listed nor one the WAL retires, a pack they unlist that is listed, or a forward they hold that is gone
    /// while its pack is out of the table, since those records may hold what nothing else does.
    pub fn check_restored(&self, io: &mut Io) -> Result<()> {
        let state = self.state.read(io);
        for restoring in &state.runtime.restoring {
            let (path, offset, restored) = match restoring {
                Restoring::Table(path, offset, listed) => {
                    let restored = listed.iter().all(|(number, id)| match id {
                        Some(id) => {
                            state.listed.table.get(number).is_some_and(|pack| pack.id == *id)
                                || state.listed.unavailable.get(number).is_some_and(|(_, listed)| listed == id)
                                || state.runtime.retired.contains(&(*number, *id))
                        }
                        None => !state.listed.table.contains_key(number),
                    });
                    (path, *offset, restored)
                }
                Restoring::Forwarding(path, offset, entries) => {
                    let restored = entries.iter().all(|&((pack, offset), _)| {
                        state.listed.forwarding.contains_key(&place(pack, offset)) || state.is_pack(pack)
                    });
                    (path, *offset, restored)
                }
            };
            if !restored {
                let message = format!(
                    "file \"{}\" was damaged at offset {offset}, and the WAL from the redo point does not restore the \
                     records after it",
                    path.display()
                );
                return Err(Error::Damaged { path: path.clone(), offset, message });
            }
        }
        Ok(())
    }

    /// replay_forward forwards again the chunks a collection copied, as recovery replays the WAL's record of them, those
    /// the forwarding table lacks, which a crash before the forwarding table's write, or a forwarding table that lost
    /// its records past damage, leaves.
    pub fn replay_forward(&self, io: &mut Io, moves: &[(Locator, Locator)]) -> Result<()> {
        let missing: Vec<Entry> = {
            let state = self.state.read(io);
            let missing =
                |(from, _): &&(Locator, Locator)| !state.listed.forwarding.contains_key(&place(from.pack, from.offset));
            moves.iter().filter(missing).map(|(from, to)| ((from.pack, from.offset), *to)).collect()
        };
        if missing.is_empty() {
            return Ok(());
        }
        let mut lists = self.lists.lock(io)?;
        self.flush(&mut lists)?;
        let placed = missing.iter().map(|&((pack, offset), copy)| (place(pack, offset), copy));
        let placed: Vec<(u128, Locator)> = placed.collect();
        self.append_forwarding(&mut lists, &missing)?.apply(|state, _| state.listed.forwarding.extend(placed));
        Ok(())
    }

    /// unretire puts a pack back in the table under a new number, with an address-index run of its chunks under that
    /// number, for a pack a collection retired, or `open` held, in which a marking found a chunk still reachable, by
    /// the path of its file. A held pack's file moves back out of its tablespace's held directory first, under its id's
    /// name, or is copied into the tablespace from any other held directory, which keeps it on its filesystem. A file
    /// of that name already in place that the table doesn't list, as a put-back that stopped before its table write
    /// leaves, is kept when the held file's bytes equal or begin its own, and the held file goes, and is held otherwise.
    /// The file in place and its directory are made durable before any held file goes, whichever put it there.
    /// Each chunk's locator under the old number, when it is known, is forwarded to the new one, since numbers never
    /// return. It returns the new number.
    pub fn unretire(&self, io: &mut Io, path: &Path, space: u32, old: Option<u32>) -> Result<u32> {
        let (space_dir, number) = {
            let mut state = self.state.runtime(io);
            if let Some(dir) = state.missing.get(&space) {
                return Err(missing_space(dir));
            }
            let missing = || Error::corrupt(format!("tablespace {space} is missing"));
            let space_dir = state.spaces.get(&space).ok_or_else(missing)?.clone();
            state.reserved += 1;
            (space_dir, state.reserved)
        };
        let id = PackReader::open(io, path)?.id;
        let (pack_name, run_name) = (id.file_name("pack"), id.file_name("idx"));
        let in_place = space_dir.join(&pack_name);
        if path != in_place {
            if self.state.read(io).listed.table.values().any(|pack| pack.id == id) {
                return Err(Error::corrupt(format!("pack {pack_name} is both held and in place")));
            }
            if in_place.exists() && !same_or_prefix(io, path, &in_place)? {
                hold_file(io, &in_place, &space_dir.join(HELD), &pack_name)?;
            }
            if !in_place.exists() {
                match path.parent() == Some(&space_dir.join(HELD)) {
                    true => rename(io, path, &in_place)?,
                    false => copy_file(io, path, &in_place)?,
                }
                sync_dir(io, path.parent().unwrap_or(&space_dir))?;
            }
            let opened = crate::file::open_rw(io, &in_place, false)?;
            sync(io, &opened, &in_place)?;
            sync_dir(io, &space_dir)?;
            if path.exists() {
                remove_file(io, path)?;
            }
        }
        let reader = Arc::new(PackReader::open(io, &space_dir.join(&pack_name))?);
        let mut entries = Vec::new();
        let lost = reader.verified(io, number, |_, chunk| {
            entries.push((chunk.address(), chunk.locator()));
            Ok(())
        })?;
        if let Some(message) = lost.message(reader.path()) {
            return Err(Error::Damaged { path: reader.path().to_path_buf(), offset: lost.offset(), message });
        }
        let moves: Vec<(Locator, Locator)> = match old {
            Some(old) => entries.iter().map(|(_, copy)| (Locator { pack: old, ..*copy }, *copy)).collect(),
            None => Vec::new(),
        };
        entries.sort_by_key(|(address, _)| *address);
        entries.dedup_by(|a, b| a.0 == b.0);
        let run = Run::write(io, &space_dir.join(&run_name), &entries)?;
        {
            let mut lists = self.lists.lock(io)?;
            self.note(&mut lists, Noted::Added(number, space, id, &space_dir, false))?;
            let run_record = record(ADDED, format!("{run_name}:{number}").as_bytes());
            let runs = vec![(space, space_dir.join(RUNS), run_record)];
            let change = Change { runs, table: vec![table_added(&(number, space, reader.id))] };
            self.write_change(&mut lists, change)?.apply(|state, _| {
                state.listed.covers.insert(run.path().to_path_buf(), vec![number]);
                state.listed.indexes.entry(space).or_default().add(run);
                state.listed.table.insert(number, reader);
                state.listed.space_of.insert(number, space);
                state.listed.added = state.listed.added.max(number);
                let gone: Vec<u32> = state
                    .runtime
                    .borrowed
                    .iter()
                    .filter(|(_, (held, ..))| held == path)
                    .map(|(&number, _)| number)
                    .collect();
                state.runtime.borrowed.retain(|number, _| !gone.contains(number));
                state.runtime.borrowed_chunks.retain(|_, locator| !gone.contains(&locator.pack));
            });
            self.compact(&mut lists, false)?;
        }
        self.forward(io, &moves)?;
        Ok(number)
    }

    /// held_packs returns the packs in the tablespaces' held directories, each with its file's path and its
    /// tablespace, under its own name or a name `<name>.pack.N` that a collision gave it, for a collection that settles
    /// them, once the unfinished packs of dropped writers are removed.
    pub fn held_packs(&self, io: &mut Io) -> Result<Vec<(PathBuf, Arc<PackReader>, u32)>> {
        self.drain_removals(io)?;
        let spaces: Vec<(u32, PathBuf)> = {
            let state = self.state.read(io);
            let others = state.runtime.held_dirs.iter().map(|dir| (DEFAULT_SPACE, dir.clone()));
            state.runtime.spaces.iter().map(|(&space, dir)| (space, dir.clone())).chain(others).collect()
        };
        let mut held = Vec::new();
        for (space, dir) in spaces {
            let dir = dir.join(HELD);
            if !dir.is_dir() {
                continue;
            }
            for name in
                file_names(io, &dir)?.into_iter().filter(|name| name.ends_with(".pack") || name.contains(".pack."))
            {
                if let Ok(reader) = PackReader::open(io, &dir.join(&name)) {
                    held.push((dir.join(&name), Arc::new(reader), space));
                }
            }
        }
        Ok(held)
    }

    /// take_fallbacks returns, and forgets, the metadata files `open` read the previous generation of in place of a
    /// damaged or missing newest, each with why.
    pub fn take_fallbacks(&self, io: &mut Io) -> Vec<(PathBuf, Fallback)> {
        std::mem::take(&mut self.state.runtime(io).fallbacks)
    }

    /// take_lost returns, and forgets, where the files of the packs `replay_add` found nowhere belong.
    pub fn take_lost(&self, io: &mut Io) -> Vec<PathBuf> {
        std::mem::take(&mut self.state.runtime(io).lost)
    }

    /// rebuild_run builds a listed pack's address-index run again from the pack, as its tablespace's newest run, for a
    /// pack holding chunks no run names, and does nothing for a pack the table no longer lists, or lists in another
    /// tablespace by the time the run is written.
    pub fn rebuild_run(&self, io: &mut Io, number: u32) -> Result<()> {
        let (pack, space, dir) = {
            let state = self.state.read(io);
            let Some(pack) = state.listed.table.get(&number).cloned() else { return Ok(()) };
            let space = state.listed.space_of[&number];
            (pack, space, state.runtime.spaces[&space].clone())
        };
        let (run, lost) = run_of(io, pack.path(), number, &dir.join(PackId::new().file_name("idx")))?;
        self.state.runtime(io).rebuilt_over(number, pack.path(), lost);
        let mut lists = self.lists.lock(io)?;
        if self.state.read(lists.io()).listed.space_of.get(&number) != Some(&space) {
            drop(lists);
            let path = run.path().to_path_buf();
            drop(run);
            return remove_file(io, &path);
        }
        let name = run.path().file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
        let runs = vec![(space, dir.join(RUNS), record(ADDED, format!("{name}:{number}").as_bytes()))];
        self.write_change(&mut lists, Change { runs, ..Change::default() })?.apply(|state, _| {
            state.listed.covers.insert(run.path().to_path_buf(), vec![number]);
            state.listed.indexes.entry(space).or_default().add(run);
        });
        self.compact(&mut lists, false)
    }

    /// take_removed returns, and forgets, the files `open` removed without reading them.
    #[cfg(feature = "testing")]
    pub fn take_removed(&self, io: &mut Io) -> Vec<PathBuf> {
        std::mem::take(&mut self.state.runtime(io).removed)
    }

    /// synced returns the generation and durable length of each of the packs' files of records a checkpoint doesn't
    /// write whole, for the manifest a checkpoint writes.
    pub fn synced(&self, io: &mut Io) -> Result<SyncedLists> {
        Ok(self.lists.lock(io)?.synced())
    }

    /// take_unverified returns, and forgets, the warnings of what the packs whose runs were rebuilt lost.
    pub fn take_unverified(&self, io: &mut Io) -> Vec<String> {
        std::mem::take(&mut self.state.runtime(io).unverified)
    }

    /// take_rebuilt returns, and forgets, the packs `open` found no address-index run naming and rebuilt the run of.
    pub fn take_rebuilt(&self, io: &mut Io) -> Vec<PathBuf> {
        std::mem::take(&mut self.state.runtime(io).rebuilt)
    }

    /// remove_held_runs deletes the address-index runs the tablespaces' held directories keep, which no pack needs:
    /// putting a held pack back builds its run from the pack itself.
    pub fn remove_held_runs(&self, io: &mut Io) -> Result<()> {
        let spaces: Vec<PathBuf> = {
            let state = self.state.read(io);
            state.runtime.spaces.values().chain(&state.runtime.held_dirs).cloned().collect()
        };
        for dir in spaces.into_iter().map(|dir| dir.join(HELD)).filter(|dir| dir.is_dir()) {
            for name in
                file_names(io, &dir)?.into_iter().filter(|name| name.ends_with(".idx") || name.contains(".idx."))
            {
                remove_file(io, &dir.join(name))?;
            }
        }
        Ok(())
    }

    /// forward records durably where a collection copied chunks of packs it is about to retire, each from its old
    /// locator to its copy's, as one record appended to the forwarding table's file, so that its cost is its own moves.
    /// The records of packs added and left out of the pack table's and runs files go first, so that no entry leads
    /// into a pack they leave out, and then the repository's note of the forwards, so that the WAL holds every forward
    /// the file does. It returns the proof of what it forwarded, which `retire` takes.
    pub fn forward(&self, io: &mut Io, moves: &[(Locator, Locator)]) -> Result<Forwarded<'_>> {
        let froms = moves.iter().map(|(from, _)| (from.pack, from.offset)).collect();
        let forwarded = Forwarded { packs: self.id, froms, borrowed: std::marker::PhantomData };
        if moves.is_empty() {
            return Ok(forwarded);
        }
        let mut lists = self.lists.lock(io)?;
        self.flush(&mut lists)?;
        self.note(&mut lists, Noted::Forwarded(moves))?;
        let moved: Vec<Entry> = moves.iter().map(|(from, to)| ((from.pack, from.offset), *to)).collect();
        self.append_forwarding(&mut lists, &moved)?.apply(|state, _| {
            state.listed.forwarding.extend(moved.into_iter().map(|((pack, offset), copy)| (place(pack, offset), copy)));
            trace::emit(self.id, || Event::Forwarded { moves: moves.to_vec() });
        });
        Ok(forwarded)
    }

    /// resolves reports whether the table leads to the chunk a locator names, in a pack it lists or through a
    /// forward from a pack a collection retired, which every locator a stored value names must, or whether the locator
    /// doesn't say where its chunk is.
    pub fn resolves(&self, io: &mut Io, locator: Locator) -> bool {
        let state = self.state.read(io);
        !locator.is_known()
            || state.is_pack(locator.pack)
            || state.listed.forwarding.contains_key(&place(locator.pack, locator.offset))
    }

    /// forwarded returns where a collection copied the chunk a locator names, when it retired the locator's pack,
    /// following the entries of copies later collections moved again.
    pub fn forwarded(&self, io: &mut Io, locator: Locator) -> Option<Locator> {
        let state = self.state.read(io);
        match state.is_pack(locator.pack) {
            true => None,
            false => {
                state.listed.forwarding.get(&place(locator.pack, locator.offset)).map(|&copy| state.followed(copy))
            }
        }
    }

    /// forwarded_pack returns the open pack and the place of the copy a collection made of the chunk a locator names, when
    /// it retired the locator's pack, both from one look at the table, so that no retirement of the copy falls between.
    fn forwarded_pack(&self, io: &mut Io, locator: Locator) -> Option<(Arc<PackReader>, Locator)> {
        let state = self.state.read(io);
        if state.is_pack(locator.pack) {
            return None;
        }
        let copy = state.followed(*state.listed.forwarding.get(&place(locator.pack, locator.offset))?);
        Some((state.listed.table.get(&copy.pack)?.clone(), copy))
    }

    /// current returns the locators with each one into a pack a collection retired replaced by its copy's place, or
    /// None when none needs it, for a writer that stores them, since the forward a stored locator leads through goes
    /// once every snapshot that could hold the old locator ends.
    pub fn current(&self, io: &mut Io, locators: &[Locator]) -> Result<Option<Vec<Locator>>> {
        let state = self.state.read(io);
        let copy = |locator: &Locator| match locator.is_known() && !state.is_pack(locator.pack) {
            true => state.listed.forwarding.get(&place(locator.pack, locator.offset)).map(|&copy| state.followed(copy)),
            false => None,
        };
        crate::invariant!(
            locators.iter().all(|l| !l.is_known() || !state.listed.retired.contains(&l.pack) || copy(l).is_some()),
            "I7a: a writer stores a locator into a retired pack that no forward leads from: {locators:?}"
        );
        Ok(locators
            .iter()
            .any(|locator| copy(locator).is_some())
            .then(|| locators.iter().map(|locator| copy(locator).unwrap_or(*locator)).collect()))
    }

    /// writing reports whether a pack writer holds the number, whose pack is not added yet or was added by
    /// `add_still_writing`.
    pub fn writing(&self, held: &mut Held, number: u32) -> bool {
        self.writing.space(held, number).is_some()
    }

    /// forwarding_entries returns the retired pack and offset of each entry of the forwarding table.
    pub fn forwarding_entries(&self, io: &mut Io) -> Vec<(u32, u64)> {
        self.state.read(io).listed.forwarding.keys().map(|&at| unplace(at)).collect()
    }

    /// drop_forwarding forgets entries of the forwarding table, durably, after the repository's note of them, pointing
    /// every entry left at its copy's last place first so that an entry another one led through can go, and rewrites
    /// the table's file whole.
    pub fn drop_forwarding(&self, io: &mut Io, entries: &[(u32, u64)]) -> Result<()> {
        let mut lists = self.lists.lock(io)?;
        self.note(&mut lists, Noted::Unforwarded(entries))?;
        self.unforward(&mut lists, entries)
    }

    /// replay_unforward forgets again the forwarding entries a collection dropped, as recovery replays the WAL's
    /// record of them after the forwards before it, so that no forward a drop removed comes back.
    pub fn replay_unforward(&self, io: &mut Io, entries: &[(u32, u64)]) -> Result<()> {
        self.unforward(&mut self.lists.lock(io)?, entries)
    }

    /// unforward forgets entries of the forwarding table as `drop_forwarding` does, without the note.
    fn unforward(&self, lists: &mut ListsGuard<'_>, entries: &[(u32, u64)]) -> Result<()> {
        let (forwarding, changed) = {
            let state = self.state.read(lists.io());
            let mut forwarding: HashMap<u128, Locator> =
                state.listed.forwarding.iter().map(|(&at, &copy)| (at, state.followed(copy))).collect();
            let resolved = forwarding != state.listed.forwarding;
            for entry in entries {
                forwarding.remove(&place(entry.0, entry.1));
            }
            let changed = resolved || forwarding.len() < state.listed.forwarding.len();
            (forwarding, changed)
        };
        if !changed {
            return Ok(());
        }
        self.rewrite_forwarding(lists, &forwarding)?.apply(|state, _| {
            state.listed.forwarding = forwarding;
            trace::emit(self.id, || Event::ForwardsDropped { entries: entries.to_vec() });
        });
        Ok(())
    }

    /// read returns the stored bytes of the chunk with the address, from the locator when it is right, through the
    /// forwarding table when a collection retired its pack, and through the address index otherwise. A locator into a
    /// pack a collection retired since the packs were opened that the forwarding table no longer leads from finds the
    /// chunk missing, since another copy's trailer can hold other stamps and locators.
    pub fn read(&self, io: &mut Io, address: &Address, locator: Locator) -> Result<Chunk> {
        let located = match self.pack(io, locator.pack) {
            Some(pack) => Some((pack, locator)),
            None => self.forwarded_pack(io, locator),
        };
        #[cfg(test)]
        run_hook(io, &AFTER_FORWARD, self);
        let unled = located.is_none();
        if locator.is_known()
            && let Some((pack, locator)) = located
            && let Ok(stored) = pack.read(io, locator, address)
        {
            return Ok(stored);
        }
        if locator.is_known()
            && let Some(dir) = self.missing_dir_of(io, locator.pack)
        {
            return Err(missing_space(&dir));
        }
        if locator.is_known() && unled && self.state.read(io).listed.retired.contains(&locator.pack) {
            return Err(Error::Missing(*address, None));
        }
        let (pack, found) = loop {
            let Some(found) =
                self.find(io, address)?.map_or_else(|| self.heal_held(io, address), |found| Ok(Some(found)))?
            else {
                let state = self.state.read(io);
                let within = |(_, _, from, to, _): &&(u32, PathBuf, Address, Option<Address>, u64)| {
                    from <= address && to.is_none_or(|to| *address < to)
                };
                if let Some((_, pack, .., offset)) = state.runtime.unindexed.iter().find(within) {
                    let message = format!(
                        "chunk {address} lies in the address table block at offset {offset} of pack \"{}\", which fails \
                         its checksum, so no address-index run indexes it",
                        pack.display()
                    );
                    return Err(Error::Damaged { path: pack.clone(), offset: *offset, message });
                }
                return Err(state
                    .runtime
                    .missing
                    .values()
                    .next()
                    .map_or(Error::Missing(*address, None), |dir| missing_space(dir)));
            };
            #[cfg(test)]
            run_hook(io, &AFTER_FIND, self);
            let pack = match self.pack(io, found.pack) {
                Some(pack) => Some(pack),
                None => self.state.read(io).runtime.borrowed.get(&found.pack).map(|b| b.1.clone()),
            };
            if let Some(pack) = pack {
                break (pack, found);
            }
            if let Some(located) = self.forwarded_pack(io, found) {
                break located;
            }
        };
        let read = pack.read(io, found, address);
        if let Err(Error::Damaged { .. }) = read {
            VERIFICATION_FAILURES.set((VERIFICATION_FAILURES.get().0 + 1, Some(crate::host::now())));
        }
        read
    }

    /// heal_held puts back the pack in a held directory that `open` found holding a chunk no pack in the table holds,
    /// for a read that wants it, or borrows it where it is held when that fails, records the heal for `take_heals`, and
    /// returns where the chunk is then.
    fn heal_held(&self, io: &mut Io, address: &Address) -> Result<Option<Locator>> {
        let mut healing = self.healing.lock(io)?;
        if let Some(found) = self.find(healing.io(), address)? {
            return Ok(Some(found));
        }
        if let Some(&found) = self.state.read(healing.io()).runtime.borrowed_chunks.get(address) {
            return Ok(Some(found));
        }
        let packs = self.state.read(healing.io()).runtime.held_packs.clone();
        let (healing_chunks, io) = healing.split();
        let chunks = healing_chunks.get_or_insert_with(|| held_chunks(io, &packs));
        let held = chunks.get(address).map(|&at| packs[at].clone());
        let Some((path, space)) = held.filter(|(path, _)| path.exists()) else { return Ok(None) };
        let id = PackReader::open(healing.io(), &path)?.id;
        let pending = self.state.read(healing.io()).runtime.pending.get(&id).copied();
        if let Some(number) = pending {
            if read_only() {
                let why = Error::refused("a process that changes no file reads it under the number the WAL gives it");
                return self.borrow(healing.io(), &path, address, why, Some(number));
            }
            let name = id.file_name("pack");
            return Err(Error::corrupt(format!(
                "a read wants held pack {name} before recovery lists it under the number the WAL gives it"
            )));
        }
        match self.unretire(healing.io(), &path, space, None) {
            Ok(number) => {
                self.state.runtime(healing.io()).healed.push((id, Ok(number), *address));
                self.find(healing.io(), address)
            }
            Err(err) => self.borrow(healing.io(), &path, address, err, None),
        }
    }

    /// borrow lists a held pack that could not be put back in memory alone, under a number of its own that the table,
    /// the address-index runs, and the forwarding table never name, or under the number the WAL gives a pack it adds, so
    /// that reads find its chunks where it is held while no writer's `locate` answers from it. It records why the pack
    /// could not go back for `take_heals`, and returns where the chunk is.
    fn borrow(
        &self,
        io: &mut Io,
        path: &Path,
        address: &Address,
        err: Error,
        number: Option<u32>,
    ) -> Result<Option<Locator>> {
        let reader = Arc::new(PackReader::open(io, path)?);
        let number = {
            let mut state = self.state.runtime(io);
            state.reserved = state.reserved.max(number.unwrap_or(state.reserved + 1));
            number.unwrap_or(state.reserved)
        };
        let mut chunks = Vec::new();
        reader.verified(io, number, |_, chunk| {
            chunks.push((chunk.address(), chunk.locator()));
            Ok(())
        })?;
        let mut state = self.state.runtime(io);
        for (chunk, locator) in chunks {
            state.borrowed_chunks.entry(chunk).or_insert(locator);
        }
        state.healed.push((reader.id, Err(err.to_string()), *address));
        state.borrowed.insert(number, (path.to_path_buf(), reader, *address));
        Ok(state.borrowed_chunks.get(address).copied())
    }

    /// borrowed_chunk returns where a borrowed pack holds the chunk with the address, with its stored bytes, for a
    /// collection's marking that follows the chunks it names without keeping the pack.
    pub fn borrowed_chunk(&self, io: &mut Io, address: &Address) -> Result<Option<(Locator, Chunk)>> {
        let (locator, reader) = {
            let state = self.state.read(io);
            let Some(&locator) = state.runtime.borrowed_chunks.get(address) else { return Ok(None) };
            (locator, state.runtime.borrowed[&locator.pack].1.clone())
        };
        Ok(Some((locator, reader.read(io, locator, address)?)))
    }

    /// borrowed returns the held packs reads borrow where they are held, each with its file's path and the chunk the
    /// read that found it wanted, which a full collection tries again to put back.
    pub fn borrowed(&self, io: &mut Io) -> Vec<(PathBuf, Address)> {
        self.state.read(io).runtime.borrowed.values().map(|(path, _, address)| (path.clone(), *address)).collect()
    }

    /// take_heals returns the packs reads put back from the held directories since it was last called, each with the
    /// number it took or why it could not go back, and the chunk the read wanted.
    pub fn take_heals(&self, io: &mut Io) -> Vec<(PackId, std::result::Result<u32, String>, Address)> {
        std::mem::take(&mut self.state.runtime(io).healed)
    }

    /// advise tells the operating system that the chunk at the locator will be read soon.
    pub fn advise(&self, io: &mut Io, locator: Locator) {
        if locator.is_known()
            && let Some(pack) = self.pack(io, locator.pack)
        {
            pack.advise(io, locator);
        }
    }

    /// locate returns where the chunk with the address is, from the address index.
    pub fn locate(&self, io: &mut Io, address: &Address) -> Result<Option<Locator>> {
        let found = self.find(io, address)?;
        self.noted(io, address, found)
    }

    /// locate_in returns where a tablespace's packs hold the chunk with the address, from that tablespace's address
    /// index, for a writer into the tablespace that keeps a chunk it holds rather than writing it again.
    pub fn locate_in(&self, io: &mut Io, address: &Address, space: u32) -> Result<Option<Locator>> {
        let found = self.find_in(io, address, space)?;
        self.noted(io, address, found)
    }

    /// noted records an address `locate` found in a pack a collection marks, and answers nothing for a chunk the
    /// last full collection found dead, or in a pack a collection retired after the address was found, so that the
    /// writer that asked writes a copy of its own.
    fn noted(&self, io: &mut Io, address: &Address, found: Option<Locator>) -> Result<Option<Locator>> {
        let Some(locator) = found else { return Ok(None) };
        let mut barrier = self.barrier.lock(io)?;
        let state = self.state.read(barrier.io());
        if state.is_dead(locator) || !state.is_pack(locator.pack) {
            return Ok(None);
        }
        drop(state);
        let (marking, io) = barrier.split();
        if let Some((newest, hits)) = marking.as_mut()
            && locator.pack <= *newest
        {
            hits.push((*address, self.space_of(io, locator.pack).unwrap_or(DEFAULT_SPACE), locator));
        }
        Ok(Some(locator))
    }

    /// find is `locate` for a collection's own marking and for readers, which records nothing. It answers from the
    /// repository's own packs first and then each tablespace's, and a copy the last full collection found dead only
    /// when no tablespace holds another.
    pub fn find(&self, io: &mut Io, address: &Address) -> Result<Option<Locator>> {
        let spaces: Vec<u32> = self.state.read(io).listed.indexes.keys().copied().collect();
        let mut dead = None;
        for space in spaces {
            if let Some(locator) = self.find_in(io, address, space)? {
                if !self.state.read(io).is_dead(locator) {
                    return Ok(Some(locator));
                }
                dead = dead.or(Some(locator));
            }
        }
        Ok(dead)
    }

    /// find_in is `locate_in` for a collection's own marking, which records nothing. It answers a copy the last full
    /// collection found dead only when the tablespace's packs hold no other. Of records that hold other stamps it
    /// answers one without stamps, and refuses when there is none, since the address alone then names no one record.
    pub fn find_in(&self, io: &mut Io, address: &Address, space: u32) -> Result<Option<Locator>> {
        match self.named_in(io, address, space)? {
            Named::Missing => Ok(None),
            Named::One(at) => Ok(Some(at)),
            Named::Several(records) => Err(ambiguous(address, &records)),
        }
    }

    /// nameable returns the record of the address that a listed pack holds and the address alone names, as `find`
    /// answers it, or None when no listed pack holds one or the address names no one record, as a fetch asks of a
    /// chunk it would name rather than write.
    pub fn nameable(&self, io: &mut Io, address: &Address) -> Result<Option<Locator>> {
        let spaces: Vec<u32> = self.state.read(io).listed.indexes.keys().copied().collect();
        let mut dead = None;
        for space in spaces {
            if let Named::One(locator) = self.named_in(io, address, space)? {
                if !self.state.read(io).is_dead(locator) {
                    return Ok(Some(locator));
                }
                dead = dead.or(Some(locator));
            }
        }
        Ok(dead)
    }

    /// named_in returns what the address alone names among the records a tablespace's listed packs hold of it, its
    /// live ones before those the last full collection found dead.
    fn named_in(&self, io: &mut Io, address: &Address, space: u32) -> Result<Named> {
        let Some(index) = self.state.read(io).listed.indexes.get(&space).cloned() else { return Ok(Named::Missing) };
        let listed = index.all(io, address)?;
        let state = self.state.read(io);
        let listed = listed.into_iter().filter(|locator| state.is_pack(locator.pack));
        let (dead, live): (Vec<Locator>, Vec<Locator>) = listed.partition(|&at| state.is_dead(at));
        let chosen = if live.is_empty() { dead } else { live };
        let readers: Vec<(Locator, Arc<PackReader>)> =
            chosen.iter().filter_map(|&at| Some((at, state.listed.table.get(&at.pack)?.clone()))).collect();
        drop(state);
        let Some(&(first, _)) = readers.first() else { return Ok(Named::Missing) };
        if readers.len() == 1 {
            return Ok(Named::One(first));
        }
        let stamps: Vec<(Locator, crate::Stamps)> = readers
            .iter()
            .map(|(at, reader)| Ok((*at, stamps_of(&reader.read(io, *at, address)?)?)))
            .collect::<Result<_>>()?;
        Ok(named_by_address(&stamps))
    }

    /// holds_space reports whether any pack in the table is in a tablespace.
    pub fn holds_space(&self, io: &mut Io, space: u32) -> bool {
        self.state.read(io).listed.space_of.values().any(|&pack_space| pack_space == space)
    }

    /// space_of returns the tablespace of the pack with the number, if it is in the table.
    pub fn space_of(&self, io: &mut Io, number: u32) -> Option<u32> {
        self.state.read(io).listed.space_of.get(&number).copied()
    }

    /// pack returns the open pack with the number.
    fn pack(&self, held: &mut Held, number: u32) -> Option<Arc<PackReader>> {
        self.state.read(held).listed.table.get(&number).cloned()
    }

    /// check_state returns a line for each way the packs' state breaks what the list files promise: a listed pack no
    /// address-index run covers, a pack both listed and retired, a list file shorter than where its next record goes,
    /// or a deferred add of a pack the table doesn't list. A forward may lead to a retired pack, since a chunk
    /// copied once may die and be left behind by the next collection, so reads check the forwards instead.
    #[cfg(feature = "sim")]
    pub fn check_state(&self, io: &mut Io) -> Result<Vec<String>> {
        let mut guard = self.lists.lock(io)?;
        let (lists, io) = guard.split();
        let state = self.state.read(io);
        let listed = &state.listed;
        let mut found = lists.check(&self.dir, &state);
        let covered: HashSet<u32> = listed.covers.values().flatten().copied().collect();
        for number in listed.table.keys() {
            if !covered.contains(number) {
                found.push(format!("pack {number} is listed, but no address-index run covers it"));
            }
            if listed.retired.contains(number) {
                found.push(format!("pack {number} is both listed and retired"));
            }
        }
        Ok(found)
    }

    /// missing_dir_of returns the directory named for a pack whose tablespace is missing.
    fn missing_dir_of(&self, io: &mut Io, number: u32) -> Option<PathBuf> {
        let state = self.state.read(io);
        state.listed.unavailable.get(&number).and_then(|(space, _)| state.runtime.missing.get(space)).cloned()
    }
}

/// held_chunks returns where each chunk the held packs hold lies, by its address, as the position of its pack, passing
/// over a pack it can't read.
fn held_chunks(io: &mut Io, packs: &[(PathBuf, u32)]) -> HashMap<Address, usize> {
    let mut chunks = HashMap::default();
    for (at, (path, _)) in packs.iter().enumerate() {
        let Ok(reader) = PackReader::open(io, path) else { continue };
        let _ = reader.verified(io, 0, |_, chunk| {
            chunks.entry(chunk.address()).or_insert(at);
            Ok(())
        });
    }
    chunks
}

/// check reads a repository's packs as `open` would, changing nothing, and returns a line for each finding, Dolt's
/// `fsck` over its table files: the pack table, each listed pack's header, footer, address table, dictionaries, and
/// records against their addresses, each address-index run and the chunk each of its entries names, the chunks a lookup
/// through the runs misses, as `find` looks them up, and the forwarding table's copies. Apart from those it returns a
/// line for each file a crash leaves that the next open settles, and each file the held directories keep that the next full collection settles. A pack of `added`, which the
/// WAL adds and recovery lists again, counts as listed when its tablespace's directory holds it, and is a finding when
/// neither that directory nor its held directory does, or when a table read whole gives its number another pack. The
/// forwarding table's file reads as the synced length of the repository's manifest says, as `open` reads it.
pub fn check(
    io: &mut Io,
    dir: &Path,
    spaces: &[(u32, PathBuf)],
    added: &[TableEntry],
    synced: &SyncedLists,
    workers: usize,
) -> Checked {
    let (mut found, mut settled, mut notes) = (Vec::new(), Vec::new(), Vec::new());
    let unread = |found, settled| Checked { found, settled, ..Checked::default() };
    let runs = spaces.iter().map(|(_, dir)| dir.join(RUNS));
    for path in [dir.join(TABLE), dir.join(SETTLED), dir.join(RUNS)].into_iter().chain(runs) {
        match previous_damaged(io, &path) {
            Ok(false) => {}
            Ok(true) => found
                .push(format!("{} is damaged, so a read falling back to it finds nothing", previous(&path).display())),
            Err(err) => found.push(format!("could not read {}: {err}", previous(&path).display())),
        }
    }
    let forwarding_prev = previous(&dir.join(FORWARDING));
    if !matches!(forwarding_entries(io, &forwarding_prev), Ok(None | Some((.., None)))) {
        found.push(format!("{} is damaged, so a read falling back to it finds nothing", forwarding_prev.display()));
    }
    let mut table_fell_back = false;
    let table = match read_table(io, &dir.join(TABLE)) {
        Ok(Some((bytes, fell_back, ..))) => {
            if let Some(why) = fell_back {
                table_fell_back = true;
                fallen_back(&dir.join(TABLE), why, (&mut found, &mut settled));
            }
            bytes
        }
        Ok(None) => Vec::new(),
        Err(err) => {
            return unread(
                vec![format!("could not read the pack table {}: {err}", dir.join(TABLE).display())],
                settled,
            );
        }
    };
    let mut entries = match parse_table(&table) {
        Ok((_, entries)) => entries,
        Err(err) => {
            found.push(format!("the pack table {} is corrupt: {err}", dir.join(TABLE).display()));
            return unread(found, settled);
        }
    };
    let spaces: BTreeMap<u32, PathBuf> =
        [(DEFAULT_SPACE, dir.to_path_buf())].into_iter().chain(spaces.iter().cloned()).collect();
    for &(number, space, id) in added {
        if entries.iter().any(|entry| entry.2 == id) {
            continue;
        }
        if let Some(&(_, _, other)) = entries.iter().find(|entry| entry.0 == number) {
            if !table_fell_back {
                let (name, other) = (id.file_name("pack"), other.file_name("pack"));
                found.push(format!("the WAL adds pack {name} as number {number}, which the table gives {other}"));
            }
            continue;
        }
        let Some(space_dir) = space_dir(&spaces, space) else { continue };
        let path = space_dir.join(id.file_name("pack"));
        if path.is_file() {
            settled.push(format!("pack {} is in no pack table, which the next open lists it in", path.display()));
            entries.push((number, space, id));
        } else if held_copy(io, space_dir, &id.file_name("pack"), id).is_ok_and(|held| held.is_some()) {
            settled.push(format!("pack {} is held, which the next open lists again", path.display()));
        } else {
            found.push(format!("the WAL adds pack {} as number {number}, which no file holds", path.display()));
        }
    }
    let mut packs: HashMap<u32, PackReader> = HashMap::default();
    let mut stored: HashMap<Address, Locator> = HashMap::default();
    let mut several: HashMap<Address, Vec<Locator>> = HashMap::default();
    let mut copies: HashSet<(Address, Locator)> = HashSet::default();
    let numbers: HashSet<u32> = entries.iter().map(|entry| entry.0).collect();
    let mut forwarding = HashMap::default();
    match read_forwarding(io, &dir.join(FORWARDING), synced.get(FORWARDING).copied()) {
        Ok((_, forwarded, _, _, fell_back, _)) => {
            if let Some(why) = fell_back {
                fallen_back(&dir.join(FORWARDING), why, (&mut found, &mut settled));
            }
            let table: HashMap<u128, Locator> = forwarded
                .into_iter()
                .filter(|((pack, _), _)| !numbers.contains(pack))
                .map(|((pack, offset), copy)| (place(pack, offset), copy))
                .collect();
            let listed: BTreeMap<u32, ()> = numbers.iter().map(|&number| (number, ())).collect();
            forwarding = table.iter().map(|(&at, &copy)| (at, follow(&table, copy, &listed))).collect();
        }
        Err(err @ Error::Corrupt(_)) => {
            found.push(format!("the forwarding table {} is corrupt: {err}", dir.join(FORWARDING).display()))
        }
        Err(err) => {
            found.push(format!("could not read the forwarding table {}: {err}", dir.join(FORWARDING).display()))
        }
    }
    let ends: HashSet<(u32, u64)> = forwarding.values().map(|end: &Locator| (end.pack, end.offset)).collect();
    let mut held_at: HashMap<(u32, u64), Address> = HashMap::default();
    let (present, absent): (Vec<_>, Vec<_>) =
        entries.iter().copied().partition(|entry| space_dir(&spaces, entry.1).is_some());
    let missing: BTreeSet<u32> = absent.iter().map(|entry| entry.1).collect();
    for &space in &missing {
        let location = spaces.get(&space).map_or_else(|| space.to_string(), |dir| dir.display().to_string());
        notes.push(format!(
            "tablespace {space}'s location {location} is missing; its packs and the chunks in them are not checked"
        ));
    }
    let scans = scan_packs(io, &present, &spaces, workers);
    for (&(number, _, _), scan) in present.iter().zip(scans) {
        match scan {
            Scan::Unread(line) => found.push(line),
            Scan::Read(ReadPack { reader, chunks, unhashed, lost }) => {
                for (address, locator) in chunks {
                    match stored.entry(address) {
                        std::collections::hash_map::Entry::Occupied(first) => {
                            several.entry(address).or_insert_with(|| vec![*first.get()]).push(locator)
                        }
                        std::collections::hash_map::Entry::Vacant(first) => drop(first.insert(locator)),
                    }
                    copies.insert((address, locator));
                    if ends.contains(&(locator.pack, locator.offset)) {
                        held_at.insert((locator.pack, locator.offset), address);
                    }
                }
                copies.extend(unhashed);
                found.extend(lost);
                packs.insert(number, reader);
            }
        }
    }
    let (mut reached, mut indexed): (HashSet<(Address, u32)>, HashSet<u32>) = Default::default();
    for (&space, space_dir) in spaces.iter().filter(|(_, dir)| dir.is_dir()) {
        let listed: HashSet<String> =
            entries.iter().filter(|e| e.1 == space).map(|(_, _, id)| id.file_name("pack")).collect();
        let runs = match read_runs(io, &space_dir.join(RUNS)) {
            Ok(read) => {
                let (bytes, fell_back, ..) = read.unwrap_or_default();
                if let Some(why) = fell_back {
                    fallen_back(&space_dir.join(RUNS), why, (&mut found, &mut settled));
                }
                String::from_utf8(bytes).unwrap_or_else(|_| {
                    found.push(format!("{} is not text", space_dir.join(RUNS).display()));
                    String::new()
                })
            }
            Err(err) => {
                found.push(format!("could not read {}: {err}", space_dir.join(RUNS).display()));
                String::new()
            }
        };
        let named: Vec<&str> = runs.lines().map(|line| run_line(line).0).collect();
        indexed.extend(runs.lines().filter_map(|line| run_line(line).1).flatten());
        for name in file_names(io, space_dir).unwrap_or_default() {
            let path = space_dir.join(&name);
            if name.ends_with(".pack.tmp") {
                settled
                    .push(format!("{} is a pack a writer left unfinished, settled at the next open", path.display()));
            } else if name.ends_with(".pack") && !listed.contains(&name) {
                settled.push(format!("pack {} is in no pack table, settled at the next open", path.display()));
            } else if name.ends_with(".idx") && !named.contains(&name.as_str()) {
                settled.push(format!(
                    "address-index run {} is named in no runs file, settled at the next open",
                    path.display()
                ));
            }
        }
        for name in &named {
            let path = space_dir.join(name);
            let run: Run = match Run::open(io, &path) {
                Ok(run) => run,
                Err(err) => {
                    found.push(format!("address-index run {} cannot be read: {err}", path.display()));
                    continue;
                }
            };
            let run_entries = match run.entries(io) {
                Ok(run_entries) => run_entries,
                Err(err) => {
                    found.push(format!("address-index run {} is corrupt: {err}", path.display()));
                    continue;
                }
            };
            let mut stale = 0u64;
            for (address, locator) in run_entries {
                let Some(pack) = packs.get(&locator.pack) else {
                    if !entries.iter().any(|entry| entry.0 == locator.pack) {
                        stale += 1;
                    }
                    continue;
                };
                indexed.insert(locator.pack);
                if copies.contains(&(address, locator)) {
                    reached.insert((address, locator.pack));
                    continue;
                }
                found.push(format!(
                    "chunk {address} of run {} lies at offset {} for {} bytes of pack {}, which no entry of the pack's \
                     address table gives it, so a lookup of the chunk by its address reads bytes that are not its own",
                    path.display(),
                    locator.offset,
                    locator.len,
                    pack.path().display()
                ));
            }
            if stale > 0 {
                notes.push(format!(
                    "{stale} entries of address-index run {} name packs no pack table lists, dropped at the run's next merge",
                    path.display()
                ));
            }
        }
        let held = space_dir.join(HELD);
        for name in file_names(io, &held).unwrap_or_default() {
            settled.push(format!("{} is held, settled at the next full collection", held.join(name).display()));
        }
    }
    let mut unreached: BTreeMap<u32, (u64, Address)> = BTreeMap::new();
    let missed: HashSet<(Address, u32)> = copies
        .iter()
        .map(|&(address, locator)| (address, locator.pack))
        .filter(|copy| !reached.contains(copy))
        .collect();
    for &(address, pack) in &missed {
        unreached.entry(pack).or_insert((0, address)).0 += 1;
    }
    for (pack, (count, example)) in unreached {
        match indexed.contains(&pack) {
            true => found.push(format!(
                "pack number {pack} holds {count} chunks no address-index run names, such as {example}, so a lookup of \
                 them by address misses them"
            )),
            false => settled.push(format!(
                "pack number {pack} is in no address-index run, settled at the next open, which builds its run from the pack"
            )),
        }
    }
    let listed = entries.iter().map(|&(number, space, _)| (number, space)).collect();
    let missing = missing.into_iter().collect();
    Checked { found, settled, notes, listed, missing, numbers, packs, chunks: stored, several, held_at, forwarding }
}

/// Scan is what a check read of a listed pack: the line of a pack it could not read, or the pack read whole.
enum Scan {
    Unread(String),
    Read(ReadPack),
}

/// scan_packs reads the records of each listed pack on up to `workers` threads, each pack whole on one, and returns
/// what each read in the pack table's order.
fn scan_packs(
    io: &mut Io,
    entries: &[(u32, u32, PackId)],
    spaces: &BTreeMap<u32, PathBuf>,
    workers: usize,
) -> Vec<Scan> {
    map_in_parallel(io, entries, workers, |io, &(number, space, id)| scan_pack(io, number, space, id, spaces))
}

/// map_in_parallel calls a function on each item on up to `workers` threads, each item on one, and returns the results
/// in the items' order.
pub fn map_in_parallel<T: Sync, R: Send>(
    io: &mut Io,
    items: &[T],
    workers: usize,
    f: impl Fn(&mut Io, &T) -> R + Sync,
) -> Vec<R> {
    let mut results: Vec<Option<R>> = items.iter().map(|_| None).collect();
    let next = std::sync::atomic::AtomicUsize::new(0);
    crate::thread::scope(io, |scope, io| {
        let work = |io: &mut Io| {
            let mut done = Vec::new();
            loop {
                let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let Some(item) = items.get(i) else { break };
                done.push((i, f(io, item)));
            }
            done
        };
        let spawned: Vec<_> = (0..workers.clamp(1, items.len().max(1))).map(|_| scope.spawn(work)).collect();
        for worker in spawned {
            let done = worker.join(io).unwrap_or_else(|panic| std::panic::resume_unwind(panic));
            for (i, result) in done {
                results[i] = Some(result);
            }
        }
    });
    results.into_iter().collect::<Option<_>>().unwrap_or_default()
}

/// space_dir returns the directory of a tablespace's packs, or None while it is missing, the one rule by which an open
/// and a check of the packs both take a tablespace's location as missing.
fn space_dir(spaces: &BTreeMap<u32, PathBuf>, space: u32) -> Option<&PathBuf> {
    spaces.get(&space).filter(|dir| dir.is_dir())
}

/// scan_pack reads the chunks of a listed pack, hashing each.
fn scan_pack(io: &mut Io, number: u32, space: u32, id: PackId, spaces: &BTreeMap<u32, PathBuf>) -> Scan {
    let name = id.file_name("pack");
    let Some(space_dir) = space_dir(spaces, space) else {
        return Scan::Unread(format!(
            "pack {name} (number {number}) is in tablespace {space}, whose directory is missing"
        ));
    };
    let path = space_dir.join(&name);
    match read_pack(io, &path, number) {
        Ok(read) => Scan::Read(read),
        Err(err) => Scan::Unread(format!(
            "pack {} (number {number}) the pack table lists cannot be read: {err}",
            path.display()
        )),
    }
}

/// ReadPack is a pack read whole: the pack, the address and place of each chunk its address table gives whose record
/// hashes to its address, in pack order, and of each whose record doesn't, and the line of what it lost, if anything.
pub struct ReadPack {
    pub reader: PackReader,
    pub chunks: Vec<(Address, Locator)>,
    pub unhashed: Vec<(Address, Locator)>,
    pub lost: Option<String>,
}

/// read_pack opens a pack and verifies the chunks its address table names under its number and its dictionaries, or
/// returns the error of an open that fails.
pub fn read_pack(io: &mut Io, path: &Path, number: u32) -> Result<ReadPack> {
    let reader = PackReader::open(io, path)?;
    let mut chunks = Vec::new();
    let read = reader.verified(io, number, |_, chunk| {
        chunks.push((chunk.address(), chunk.locator()));
        Ok(())
    });
    let (unhashed, lost) = match reader.dictionaries(io).and(read) {
        Ok(lost) => (lost.records.clone(), lost.message(path)),
        Err(err) => {
            (Vec::new(), Some(format!("pack {} (number {number}) cannot be read whole: {err}", path.display())))
        }
    };
    Ok(ReadPack { reader, chunks, unhashed, lost })
}

/// Checked is what `check` found in a repository's packs: its findings, the files the next open or full collection
/// settles, its notes, and the packs it read with where each of their chunks lies, through which a check of the repository's trees
/// reads them.
#[derive(Default)]
pub struct Checked {
    pub found: Vec<String>,
    pub settled: Vec<String>,
    /// What it found that harms nothing and no open settles, such as run entries naming packs no table lists.
    pub notes: Vec<String>,
    /// The number and tablespace of each pack the pack table lists.
    pub listed: Vec<(u32, u32)>,
    /// The tablespaces whose location is missing, whose packs the check did not read.
    pub missing: Vec<u32>,
    numbers: HashSet<u32>,
    packs: HashMap<u32, PackReader>,
    chunks: HashMap<Address, Locator>,
    /// Every record of each address the listed packs hold more than one record of.
    several: HashMap<Address, Vec<Locator>>,
    /// The chunk at each pack number and offset of the listed packs that a chain of the forwarding table ends at.
    held_at: HashMap<(u32, u64), Address>,
    /// Where the forwarding table's chain from each retired pack and offset ends.
    forwarding: HashMap<u128, Locator>,
}

impl Checked {
    /// read returns the stored bytes of the chunk with the address, checked against it as every read checks them, or
    /// None when no listed pack holds it.
    pub fn read(&self, io: &mut Io, address: &Address) -> Result<Option<Chunk>> {
        let Some(&locator) = self.chunks.get(address) else { return Ok(None) };
        let pack = self.packs.get(&locator.pack).ok_or(Error::Missing(*address, None))?;
        pack.read(io, locator, address).map(Some)
    }

    /// in_missing_space reports whether a read through a locator lands in a tablespace whose location is missing: at the
    /// locator's pack, or for a retired pack where the forwarding table's chain from it ends, or for an unknown locator
    /// wherever a missing location might hold the chunk.
    pub fn in_missing_space(&self, locator: Locator) -> bool {
        if !locator.is_known() {
            return !self.missing.is_empty();
        }
        let pack = match self.numbers.contains(&locator.pack) {
            true => Some(locator.pack),
            false => self.forwarding.get(&place(locator.pack, locator.offset)).map(|end| end.pack),
        };
        let space = pack.and_then(|pack| self.listed.iter().find(|(number, _)| *number == pack));
        space.is_some_and(|(_, space)| self.missing.contains(space))
    }

    /// read_named returns the stored bytes of the chunk with the address and where they lie, as a read through a
    /// locator finds them: at the locator, or where the forwarding table's chain from it ends, when the chunk is there,
    /// and otherwise where the listed packs hold it first, or None when no listed pack holds it. That last copy can
    /// differ from the one `Packs::read`'s lookup through the address index takes, for copies whose trailers differ.
    pub fn read_named(&self, io: &mut Io, address: &Address, locator: Locator) -> Result<Option<(Locator, Chunk)>> {
        let at = match self.numbers.contains(&locator.pack) {
            true => Some(locator),
            false => self.forwarding.get(&place(locator.pack, locator.offset)).copied(),
        };
        if locator.is_known()
            && let Some(at) = at
            && let Some(pack) = self.packs.get(&at.pack)
            && let Ok(stored) = pack.read(io, at, address)
        {
            return Ok(Some((at, stored)));
        }
        let Some(&at) = self.chunks.get(address) else { return Ok(None) };
        let pack = self.packs.get(&at.pack).ok_or(Error::Missing(*address, None))?;
        let Some(records) = self.several.get(address) else {
            return pack.read(io, at, address).map(|stored| Some((at, stored)));
        };
        let mut stamps = Vec::with_capacity(records.len());
        for &record in records {
            let pack = self.packs.get(&record.pack).ok_or(Error::Missing(*address, None))?;
            stamps.push((record, stamps_of(&pack.read(io, record, address)?)?));
        }
        let at = match named_by_address(&stamps) {
            Named::One(at) => at,
            Named::Missing => return Ok(None),
            Named::Several(records) => return Err(ambiguous(address, &records)),
        };
        let pack = self.packs.get(&at.pack).ok_or(Error::Missing(*address, None))?;
        pack.read(io, at, address).map(|stored| Some((at, stored)))
    }

    /// leads_to reports whether a read of a chunk at a locator finds the chunk: a locator into a listed pack or none
    /// always does, and one into a retired pack does when the forwarding table's chain from it ends at the chunk.
    pub fn leads_to(&self, address: &Address, locator: Locator) -> bool {
        if !locator.is_known() || self.numbers.contains(&locator.pack) {
            return true;
        }
        let end = self.forwarding.get(&place(locator.pack, locator.offset));
        end.is_some_and(|end| self.held_at.get(&(end.pack, end.offset)) == Some(address))
    }

    /// dangling returns the retired pack and offset of each entry of the forwarding table whose chain ends in a pack no
    /// table lists.
    pub fn dangling(&self) -> impl Iterator<Item = (u32, u64)> {
        self.forwarding.iter().filter(|(_, end)| !self.numbers.contains(&end.pack)).map(|(&at, _)| unplace(at))
    }

    /// addresses returns the address of every chunk the listed packs hold.
    pub fn addresses(&self) -> impl Iterator<Item = &Address> {
        self.chunks.keys()
    }
}

/// BEFORE_REPLACE is what a merge of runs of the packs in a directory runs, each by the directory, after it writes the
/// merged run and before it replaces the runs it merged, for tests that change the index there.
#[cfg(test)]
static BEFORE_REPLACE: IoMutex<Vec<(PathBuf, ReplaceHook)>> = IoMutex::new(Vec::new());

/// ReplaceHook is what a test runs in a merge of runs before it replaces them.
#[cfg(test)]
type ReplaceHook = Box<dyn FnOnce(&mut Io, &Packs) + Send>;

/// AFTER_FIND is what a read of a chunk by address in the packs in a directory runs, each by the directory, after the
/// address index found the chunk and before the read takes its pack, for tests that retire the pack meanwhile.
#[cfg(test)]
static AFTER_FIND: IoMutex<Vec<(PathBuf, ReplaceHook)>> = IoMutex::new(Vec::new());

/// AFTER_FORWARD is what a read of a chunk through the forwarding table in the packs in a directory runs, each by the
/// directory, once the table led it to a copy, for tests that retire the copy's pack meanwhile.
#[cfg(test)]
static AFTER_FORWARD: IoMutex<Vec<(PathBuf, ReplaceHook)>> = IoMutex::new(Vec::new());

/// run_hook runs and forgets the first of a test's hooks for the packs' directory.
#[cfg(test)]
fn run_hook(io: &mut Io, hooks: &IoMutex<Vec<(PathBuf, ReplaceHook)>>, packs: &Packs) {
    let hook = {
        let mut hooks = hooks.lock(io);
        hooks.iter().position(|(dir, _)| *dir == packs.dir).map(|at| hooks.remove(at).1)
    };
    if let Some(hook) = hook {
        hook(io, packs);
    }
}

/// missing_space returns the error of a read or write in a tablespace whose directory is missing, as Postgres fails to
/// open a relation's file there.
pub fn missing_space(dir: &Path) -> Error {
    let err = std::io::Error::from(std::io::ErrorKind::NotFound);
    Error::file(Action::Open, dir)(err)
}

impl State {
    /// followed returns the last place of a copy that later collections moved again, through the forwarding table.
    fn followed(&self, copy: Locator) -> Locator {
        follow(&self.listed.forwarding, copy, &self.listed.table)
    }

    /// resolve_chains points every forwarding entry at its copy's last place, and reports whether any entry changed.
    fn resolve_chains(&mut self) -> bool {
        let followed: Vec<(u128, Locator)> =
            self.listed.forwarding.iter().map(|(&at, &copy)| (at, self.followed(copy))).collect();
        let mut changed = false;
        for (at, copy) in followed {
            if self.listed.forwarding.insert(at, copy) != Some(copy) {
                changed = true;
            }
        }
        changed
    }

    /// is_pack reports whether a number names a pack in the table.
    fn is_pack(&self, number: u32) -> bool {
        self.listed.table.contains_key(&number)
    }

    /// is_dead reports whether the last full collection found the chunk at a locator dead.
    fn is_dead(&self, locator: Locator) -> bool {
        self.runtime.dead.get(&locator.pack).is_some_and(|dead| dead.binary_search(&locator.offset).is_ok())
    }

    /// runs_lines returns the lines of a tablespace's runs file that name its address-index runs, each with the numbers
    /// of the packs it covers.
    fn runs_lines(&self, space: u32) -> Vec<String> {
        let runs = self.listed.indexes.get(&space).map_or(&[][..], AddressIndex::runs);
        runs.iter().filter_map(|run| self.run_line(run.path())).collect()
    }

    /// run_line returns the line of a runs file that names an address-index run with the numbers of the packs it
    /// covers.
    fn run_line(&self, path: &Path) -> Option<String> {
        let name = path.file_name()?;
        let numbers: Vec<String> = self.listed.covers.get(path).into_iter().flatten().map(u32::to_string).collect();
        Some(format!("{}:{}", name.to_string_lossy(), numbers.join(",")))
    }

    /// entries returns the number, tablespace, and id of each pack in the table whose number the function keeps.
    fn entries(&self, keep: impl Fn(u32) -> bool) -> Vec<(u32, u32, PackId)> {
        let entry = |(&number, pack): (&u32, &Arc<PackReader>)| (number, self.listed.space_of[&number], pack.id);
        let mut entries: Vec<_> = self.listed.table.iter().filter(|(number, _)| keep(**number)).map(entry).collect();
        let unavailable = self.listed.unavailable.iter().filter(|(number, _)| keep(**number));
        entries.extend(unavailable.map(|(&number, &(space, id))| (number, space, id)));
        entries.sort_unstable_by_key(|&(number, ..)| number);
        entries
    }
}

/// forwarding_record returns a record of the forwarding table's file: its number of entries, each entry's retired pack
/// number, offset, and locator, and a checksum of those.
fn forwarding_record(entries: &[Entry]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(4 + entries.len() * FORWARD_ENTRY + 8);
    bytes.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    for &((pack, offset), locator) in entries {
        bytes.extend_from_slice(&pack.to_le_bytes());
        bytes.extend_from_slice(&offset.to_le_bytes());
        locator.write(&mut bytes);
    }
    let checksum = xxhash_rust::xxh3::xxh3_64(&bytes);
    bytes.extend_from_slice(&checksum.to_le_bytes());
    bytes
}

/// read_forwarding reads a forwarding table's file, returning its bytes, its entries, and the length of its whole
/// records, or its previous generation's entries with no bytes in place of a newest that is missing or corrupt, with
/// whether it read that or only the records before an end it could not tell from damage, to which it adds the previous
/// generation's entries those records don't replace, since damage early in the file leaves few records before it.
fn read_forwarding(io: &mut Io, path: &Path, synced: Option<Synced>) -> Result<ForwardingRead> {
    let older = |io: &mut Io| -> Result<Vec<Entry>> {
        Ok(forwarding_entries(io, &previous(path))?.map(|read| read.1).unwrap_or_default())
    };
    let read = match forwarding_entries(io, path)? {
        Some((bytes, entries, whole, Some(end), None)) if synced.is_some_and(|synced| synced.cuts(&end)) => {
            Some((bytes, entries, whole, None, Some((end.end, Vec::new()))))
        }
        read => read,
    };
    match read {
        Some((bytes, entries, whole, _, Some((offset, after)))) => {
            Ok((bytes, entries, whole, None, Some(Fallback::Kept(offset)), after))
        }
        Some((bytes, entries, whole, Some(end), None)) => Ok((bytes, entries, whole, Some(end), None, Vec::new())),
        Some((bytes, entries, whole, None, None)) => {
            let entries = older(io)?.into_iter().chain(entries).collect();
            Ok((bytes, entries, whole, None, Some(Fallback::Unclear), Vec::new()))
        }
        None if previous(path).exists() => Ok((Vec::new(), older(io)?, 0, None, Some(Fallback::Missing), Vec::new())),
        None => Ok((Vec::new(), Vec::new(), 0, None, None, Vec::new())),
    }
}

/// ForwardingRead is what `read_forwarding` read: the file's bytes, its entries, the length of its whole records, where
/// they end when nothing may follow them but a crash's cut-short record, why it read the previous generation or only
/// some records, when it did, and the entries of the whole records after damage, which the WAL's replay must restore.
type ForwardingRead = (Vec<u8>, Vec<Entry>, usize, Option<Whole>, Option<Fallback>, Vec<Entry>);

/// fallen_back reports a metadata file `check` read the previous generation of, or neither generation of: a damaged
/// newest as a finding, and a missing one, which a crash during its write leaves, as what its next write settles.
pub fn fallen_back(path: &Path, why: Fallback, (found, settled): (&mut Vec<String>, &mut Vec<String>)) {
    match why {
        Fallback::Damaged => found.push(format!("{} is damaged; its previous generation was read", path.display())),
        Fallback::Missing => settled.push(format!(
            "{} is missing, as a crash during its write leaves it; its previous generation was read, settled at its next write",
            path.display()
        )),
        Fallback::Unclear => found.push(format!(
            "{} ends in damage that could not be told from a record a crash cut short; the records before it were read",
            path.display()
        )),
        Fallback::Unreadable => {
            found.push(format!("{} could not be read in either generation; it was taken as empty", path.display()))
        }
        Fallback::Kept(offset) => found.push(format!(
            "{} is damaged at offset {offset}; the records before it were read, which the next open keeps, restoring those after it from the WAL",
            path.display()
        )),
    }
}

/// forwarding_entries reads the forwarding table's file, returning its bytes and its entries in the order its records
/// add them, with the length of its whole records and where they end, or None when it is missing. A last record cut short or failing its checksum is one a crash left
/// half written, and is left out. A record that fails with a whole one after it is damage: the entries before it are
/// returned with the damage, and damage in the first record, which nothing restores, is refused. A search for one that
/// hashes more than twice the file's bytes stops, and the records before the one that failed are returned with no end,
/// since the failure could be damage or a last record cut short. Each record is 12 bytes and some entries of `FORWARD_ENTRY`
/// bytes, which is 24, so records start every 12 bytes.
fn forwarding_entries(io: &mut Io, path: &Path) -> Result<Option<Forwarding>> {
    let hashed = std::cell::Cell::new(0usize);
    let whole = |bytes: &[u8], at: usize| {
        if at == 0 {
            return read_generation(bytes, FORWARDING_MAGIC).map(|_| GENERATION_HEADER);
        }
        let count = u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().unwrap()) as usize;
        let end = count.checked_mul(FORWARD_ENTRY)?.checked_add(at + 12)?;
        let (body, checksum) = bytes.get(at..end)?.split_at(end - at - 8);
        hashed.set(hashed.get() + body.len());
        let within = hashed.get() <= 2 * bytes.len();
        (within && xxhash_rust::xxh3::xxh3_64(body).to_le_bytes() == checksum).then_some(end - at)
    };
    let scanned = scan(io, path, 0, 12, whole)?;
    if scanned.bytes.is_empty() && !path.exists() {
        return Ok(None);
    }
    let entries_of = |record: &Range<usize>| -> Vec<Entry> {
        let entry = |entry: &[u8]| {
            let pack = u32::from_le_bytes(entry[..4].try_into().unwrap());
            let offset = u64::from_le_bytes(entry[4..12].try_into().unwrap());
            ((pack, offset), Locator::read(&entry[12..]))
        };
        scanned.bytes[record.start + 4..record.end - 8].chunks(FORWARD_ENTRY).map(entry).collect()
    };
    let entries: Vec<Entry> =
        scanned.records.iter().skip(1).take_while(|record| record.end <= scanned.end).flat_map(entries_of).collect();
    let damage = scanned.damaged.first().map(|damaged| {
        let after = scanned.records.iter().filter(|record| record.start >= damaged.end).flat_map(entries_of);
        (scanned.end as u64, after.collect())
    });
    if let Some((offset, _)) = damage.as_ref().filter(|_| scanned.end <= GENERATION_HEADER) {
        let message = format!(
            "file \"{}\" is damaged at offset {offset} in its first record, which no WAL record restores",
            path.display()
        );
        return Err(Error::Damaged { path: path.to_path_buf(), offset: *offset, message });
    }
    let generation = read_generation(&scanned.bytes, FORWARDING_MAGIC).unwrap_or_default();
    let torn = scanned.torn.filter(|_| hashed.get() <= 2 * scanned.bytes.len());
    let torn = torn.map(|torn| torn.of_generation(generation));
    Ok(Some((scanned.bytes, entries, scanned.end, torn, damage)))
}

/// Forwarding is what `forwarding_entries` read of a forwarding table's file: its bytes, its entries, the length of its
/// whole records, where they end when nothing may follow them but a crash's cut-short record, and, for a file damaged
/// past its first record, the damage's offset with the entries of the whole records after it.
type Forwarding = (Vec<u8>, Vec<Entry>, usize, Option<Whole>, Option<(u64, Vec<Entry>)>);

/// parse_table returns the highest number a pack table says a pack was added at, and its entries: each pack's number,
/// tablespace, and id in number order.
fn parse_table(table: &[u8]) -> Result<(u32, Vec<TableEntry>)> {
    let (added, entries) = match table.split_first_chunk::<4>() {
        Some((added, entries)) if entries.len() % ENTRY == 0 => (u32::from_le_bytes(*added), entries),
        None if table.is_empty() => (0, &[][..]),
        _ => return Err(Error::corrupt("the pack table is corrupt")),
    };
    let word = |entry: &[u8], at: usize| u32::from_le_bytes(entry[at..at + 4].try_into().unwrap());
    let entries = entries
        .chunks(ENTRY)
        .map(|entry| (word(entry, 0), word(entry, 4), PackId(entry[8..].try_into().unwrap())))
        .collect();
    Ok((added, entries))
}

/// check_table refuses a pack table that would leave out a pack the directory's table on disk lists that isn't among
/// those retired, since `open` would then hold that pack's file back. A write checks before it changes anything.
fn check_table(io: &mut Io, dir: &Path, packs: &[TableEntry], retired: &HashSet<u32>) -> Result<()> {
    let (table, ..) = read_table(io, &dir.join(TABLE))?.unwrap_or_default();
    let kept: HashSet<u32> = packs.iter().map(|&(number, ..)| number).collect();
    let (_, listed) = parse_table(&table)?;
    if let Some((number, ..)) = listed.iter().find(|(number, ..)| !kept.contains(number) && !retired.contains(number)) {
        return Err(Error::corrupt(format!("a pack table write would leave out pack number {number}")));
    }
    Ok(())
}

/// is_table_file reports whether a file of a repository's packs directory is its own rather than a tablespace's packs:
/// the pack table or the forwarding table, or the previous generation of one, which stay when the packs move.
pub fn is_table_file(name: &str) -> bool {
    [TABLE, FORWARDING].iter().any(|own| name == *own || name.strip_suffix(".prev") == Some(own))
}

/// hold moves a file of a tablespace's directory of packs that its table or runs file doesn't name into the directory's
/// `HELD` directory, durably, keeping its name.
fn hold(io: &mut Io, space_dir: &Path, name: &str) -> Result<()> {
    let held = space_dir.join(HELD);
    create_dir_all(io, &held)?;
    rename(io, &space_dir.join(name), &held.join(name))?;
    sync_dir(io, &held)?;
    sync_dir(io, space_dir)
}

/// hold_or_delete deletes a file of a tablespace's directory of packs that its table or runs file doesn't name when the
/// settled file names it, as a collection verified it dead, noting it among the files removed unread, and otherwise
/// holds it.
fn hold_or_delete(
    io: &mut Io,
    space_dir: &Path,
    name: &str,
    settled: &HashSet<&str>,
    removed: &mut Vec<PathBuf>,
) -> Result<()> {
    if !settled.contains(name) {
        return hold(io, space_dir, name);
    }
    remove_file(io, &space_dir.join(name))?;
    removed.push(space_dir.join(name));
    sync_dir(io, space_dir)
}

/// run_line reads a line of a runs file: a run's file name and the numbers of the packs its entries name, or None for
/// a line of the name alone, as runs files written before they named packs have, whose run `open` reads once to learn
/// them.
fn run_line(line: &str) -> (&str, Option<Vec<u32>>) {
    match line.split_once(':') {
        Some((name, numbers)) => (name, Some(numbers.split(',').filter_map(|number| number.parse().ok()).collect())),
        None => (line, None),
    }
}

/// written_run writes an address-index run of entries and checks that the run read back holds as many, removing the
/// file and failing when a write lost some.
pub(crate) fn written_run(io: &mut Io, path: &Path, entries: &[(Address, Locator)]) -> Result<Run> {
    let run = Run::write(io, path, entries)?;
    if run.len() == entries.len() as u64 {
        return Ok(run);
    }
    let held = run.len();
    drop(run);
    remove_file(io, path)?;
    Err(Error::corrupt(format!(
        "address-index run {} holds {held} entries where {} were written",
        path.display(),
        entries.len()
    )))
}

/// held_copy returns the file of a tablespace's held directory that holds a whole pack of the id, under its own name or
/// a name `<name>.N` that a collision gave it.
fn held_copy(io: &mut Io, dir: &Path, name: &str, id: PackId) -> Result<Option<PathBuf>> {
    let held = dir.join(HELD);
    if !held.is_dir() {
        return Ok(None);
    }
    let collided = |file: &String| {
        let rest = file.strip_prefix(name).and_then(|rest| rest.strip_prefix('.'));
        rest.is_some_and(|n| n.parse::<u32>().is_ok())
    };
    let mut files: Vec<String> =
        file_names(io, &held)?.into_iter().filter(|file| file == name || collided(file)).collect();
    files.sort_by_key(|file| (file.len(), file.clone()));
    let whole = |path: &PathBuf| PackReader::open(io, path).is_ok_and(|pack| pack.id == id);
    Ok(files.into_iter().map(|file| held.join(file)).find(whole))
}

/// Named is what an address alone names among the records of it: none, one, or records that hold other stamps with
/// none without stamps, which no one record stands for.
enum Named {
    Missing,
    One(Locator),
    Several(Vec<Locator>),
}

/// named_by_address returns what an address alone names among its records with their stamps: the first when every
/// record holds the same stamps, else one without stamps.
fn named_by_address(stamps: &[(Locator, crate::Stamps)]) -> Named {
    let (first, first_stamps) = &stamps[0];
    if stamps.iter().all(|(_, other)| other == first_stamps) {
        return Named::One(*first);
    }
    match stamps.iter().find(|(_, stamps)| *stamps == crate::Stamps::default()) {
        Some((bare, _)) => Named::One(*bare),
        None => Named::Several(stamps.iter().map(|(at, _)| *at).collect()),
    }
}

/// ambiguous returns the refusal of a read by an address alone whose records hold other stamps.
fn ambiguous(address: &Address, records: &[Locator]) -> Error {
    let records: Vec<String> = records.iter().map(|at| format!("offset {} of pack {}", at.offset, at.pack)).collect();
    Error::corrupt(format!(
        "chunk {address} has records with other stamps, at {}, so its address alone names no one record",
        records.join(", ")
    ))
}

/// stamps_of returns the stamps of a chunk's stored bytes.
fn stamps_of(chunk: &Chunk) -> Result<crate::Stamps> {
    crate::trailer::Stored::split(chunk.bytes(), |hashed| Ok(crate::header::Header::read(hashed)?.0.addresses.len()))?
        .stamps()
}

/// run_of writes the address-index run of a pack under its number in the table from the entries of its address table
/// blocks that pass their checksums, for a pack whose run a runs file of an older generation leaves out or no run
/// names, keeping it in memory in a process that changes no file or when an address table block fails, so that no run
/// on disk leaves out what a damaged block names and each open rebuilds it until the pack is whole, and returns it with
/// what the pack lost. A chunk whose record doesn't hash to its address is indexed under the address its table gives,
/// which reads refuse until the pack is whole again.
fn run_of(io: &mut Io, pack: &Path, number: u32, run: &Path) -> Result<(Run, Lost)> {
    let mut entries = Vec::new();
    let lost = PackReader::open(io, pack)?.verified(io, number, |_, chunk| {
        entries.push((chunk.address(), chunk.locator()));
        Ok(())
    })?;
    entries.extend(lost.records.iter().copied());
    entries.sort_by_key(|(address, locator)| (*address, locator.offset));
    let run = match read_only() || !lost.blocks.is_empty() {
        true => Run::in_memory(io, run, &entries)?,
        false => Run::write(io, run, &entries)?,
    };
    Ok((run, lost))
}

/// table_bytes returns the pack table's file: the highest number a pack was added at, then each pack's number,
/// tablespace, and id.
fn table_bytes(added: u32, packs: &[(u32, u32, PackId)]) -> Vec<u8> {
    let mut bytes = added.to_le_bytes().to_vec();
    for (number, space, id) in packs {
        bytes.extend_from_slice(&number.to_le_bytes());
        bytes.extend_from_slice(&space.to_le_bytes());
        bytes.extend_from_slice(&id.0);
    }
    bytes
}

/// WHOLE is the kind of a record of a pack table's or runs file that holds all of it.
const WHOLE: u8 = 0;

/// ADDED is the kind of a record of a pack table's file that adds a pack, or of a runs file that adds a run.
const ADDED: u8 = 1;

/// REMOVED is the kind of a record of a pack table's file that retires packs, or of a runs file that removes runs.
const REMOVED: u8 = 2;

/// REPLACED is the kind of a record of a runs file that puts the run a merge wrote in the place of the runs it merged.
const REPLACED: u8 = 3;

/// record returns a record of a pack table's or runs file of a kind.
fn record(kind: u8, body: &[u8]) -> Vec<u8> {
    let mut record = Vec::with_capacity(1 + body.len());
    record.push(kind);
    record.extend_from_slice(body);
    record
}

/// table_added returns the record of a pack table's file that adds a pack.
fn table_added(entry: &TableEntry) -> Vec<u8> {
    record(ADDED, &table_bytes(0, std::slice::from_ref(entry))[4..])
}

/// table_retired returns the record of a pack table's file that retires packs.
fn table_retired(numbers: &[u32]) -> Vec<u8> {
    record(REMOVED, &numbers.iter().flat_map(|number| number.to_le_bytes()).collect::<Vec<u8>>())
}

/// runs_removed returns the record of a runs file that removes runs, by their file names.
fn runs_removed(names: &[String]) -> Vec<u8> {
    record(REMOVED, names.join("\n").as_bytes())
}

/// runs_replaced returns the record of a runs file that puts a merged run's line in the place of the runs it merged,
/// by their file names.
fn runs_replaced(names: &[String], line: &str) -> Vec<u8> {
    record(REPLACED, format!("{}\0{line}", names.join("\n")).as_bytes())
}

/// ListRead is what a read of a pack table's or runs file gives: what it holds, with its appended records applied, in
/// the form of a file written whole, why it is its previous generation's, where the next record goes, and, for a file
/// damaged past its first record, the damage's offset with what the table's records after it list and unlist.
type ListRead = (Vec<u8>, Option<Fallback>, Option<Whole>, Option<(u64, BTreeMap<u32, Option<PackId>>)>);

/// read_table returns the pack table its file holds, as `table_bytes` writes it, with the records appended to it
/// applied, why it is its previous generation's, and where the next record goes, or None when it has no file.
fn read_table(io: &mut Io, path: &Path) -> Result<Option<ListRead>> {
    let Some(appended) = read_appended(io, path)? else { return Ok(None) };
    if appended.kept {
        return Ok(Some((appended.records.concat(), appended.fallback, appended.end, None)));
    }
    let corrupt = || Error::corrupt(format!("the pack table {} is corrupt", path.display()));
    let damage = match &appended.damage {
        Some(damage) => {
            let mut listed = BTreeMap::new();
            for record in &damage.after {
                match record.split_first().ok_or_else(corrupt)? {
                    (&ADDED, body) => {
                        let (_, entries) = parse_table(&[&[0; 4], body].concat())?;
                        let &[(number, _, id)] = entries.as_slice() else { return Err(corrupt()) };
                        listed.insert(number, Some(id));
                    }
                    (&REMOVED, body) if body.len() % 4 == 0 => {
                        listed.extend(
                            body.chunks(4).map(|number| (u32::from_le_bytes(number.try_into().unwrap()), None)),
                        );
                    }
                    _ => return Err(corrupt()),
                }
            }
            Some((damage.offset, listed))
        }
        None => None,
    };
    let (mut added, mut packs) = (0, BTreeMap::new());
    for record in &appended.records {
        let (&kind, body) = record.split_first().ok_or_else(corrupt)?;
        match kind {
            WHOLE => {
                let (whole, entries) = parse_table(body)?;
                added = whole;
                packs = entries.into_iter().map(|(number, space, id)| (number, (space, id))).collect();
            }
            ADDED => {
                let (_, entries) = parse_table(&[&[0; 4], body].concat())?;
                let &[(number, space, id)] = entries.as_slice() else { return Err(corrupt()) };
                added = added.max(number);
                packs.insert(number, (space, id));
            }
            REMOVED if body.len() % 4 == 0 => {
                for number in body.chunks(4) {
                    packs.remove(&u32::from_le_bytes(number.try_into().unwrap()));
                }
            }
            _ => return Err(corrupt()),
        }
    }
    let packs: Vec<TableEntry> = packs.into_iter().map(|(number, (space, id))| (number, space, id)).collect();
    let fallback = appended.fallback.or(damage.as_ref().map(|(offset, _)| Fallback::Kept(*offset)));
    Ok(Some((table_bytes(added, &packs), fallback, appended.end, damage)))
}

/// read_runs returns the lines a runs file holds, with the records appended to it applied, why they are its previous
/// generation's, and where the next record goes, or None when it has no file.
fn read_runs(io: &mut Io, path: &Path) -> Result<Option<ListRead>> {
    let Some(appended) = read_appended(io, path)? else { return Ok(None) };
    if appended.kept {
        return Ok(Some((appended.records.concat(), appended.fallback, appended.end, None)));
    }
    let corrupt = || Error::corrupt(format!("the runs file {} is corrupt", path.display()));
    let mut lines: Vec<String> = Vec::new();
    for record in &appended.records {
        let (&kind, body) = record.split_first().ok_or_else(corrupt)?;
        let body = std::str::from_utf8(body).map_err(|_| corrupt())?;
        let names = |text: &str| -> HashSet<String> { text.lines().map(str::to_string).collect() };
        match kind {
            WHOLE => lines = body.lines().map(str::to_string).collect(),
            ADDED if lines.iter().any(|line| run_line(line).0 == run_line(body).0) => {}
            ADDED => lines.push(body.to_string()),
            REMOVED => {
                let removed = names(body);
                lines.retain(|line| !removed.contains(run_line(line).0));
            }
            REPLACED => {
                let (removed, line) = body.split_once('\0').ok_or_else(corrupt)?;
                let removed = names(removed);
                let at = lines.iter().position(|old| removed.contains(run_line(old).0)).unwrap_or(lines.len());
                lines.retain(|old| !removed.contains(run_line(old).0));
                lines.insert(at.min(lines.len()), line.to_string());
            }
            _ => return Err(corrupt()),
        }
    }
    let damage = appended.damage.map(|damage| (damage.offset, BTreeMap::new()));
    let fallback = appended.fallback.or(damage.as_ref().map(|(offset, _)| Fallback::Kept(*offset)));
    Ok(Some((lines.join("\n").into_bytes(), fallback, appended.end, damage)))
}

#[cfg(test)]
#[allow(clippy::disallowed_methods, clippy::disallowed_types)]
mod tests {
    use parking_lot::Mutex;

    use super::*;

    /// entries_of writes bytes as a forwarding table's file and reads its entries, the length of its whole records, and
    /// where they end.
    fn entries_of(io: &mut Io, bytes: &[u8]) -> Result<(Vec<Entry>, usize, Option<Whole>)> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FORWARDING);
        std::fs::write(&path, forwarding_file(&[bytes.to_vec()])).unwrap();
        let read = forwarding_entries(io, &path)?.unwrap();
        Ok((read.1, read.2.saturating_sub(GENERATION_HEADER), read.3))
    }

    /// forwarding_file returns a forwarding table's file of records, after a generation header.
    fn forwarding_file(records: &[Vec<u8>]) -> Vec<u8> {
        [crate::file::generation_header(FORWARDING_MAGIC).0, records.concat()].concat()
    }
    use crate::file::append;
    use crate::trailer::store;

    #[test]
    fn reads_through_locators_and_the_index() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        let mut writer = packs.writer(io, 0).unwrap();
        let stored = store(b"\x01\x00\x00\x00hello", &[], &Default::default());
        let address = Address::of(b"\x01\x00\x00\x00hello");
        let locator = writer.write(io, address, &stored, false).unwrap();
        let finished = writer.finish(io).unwrap();
        packs.add(io, finished).unwrap();
        assert_eq!(packs.read(io, &address, locator).unwrap().into_bytes(), stored);
        assert_eq!(packs.read(io, &address, Locator::default()).unwrap().into_bytes(), stored);
        assert_eq!(packs.read(io, &address, Locator { pack: 9, ..locator }).unwrap().into_bytes(), stored);
        assert!(matches!(packs.read(io, &Address::of(b"nothing"), locator), Err(Error::Missing(..))));
        let reopened = Packs::open(io, dir.path(), &[]).unwrap();
        assert_eq!(reopened.read(io, &address, locator).unwrap().into_bytes(), stored);
    }

    #[test]
    fn writers_open_together_keep_their_numbers() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        let (mut first, mut second) = (packs.writer(io, 0).unwrap(), packs.writer(io, 0).unwrap());
        let chunk = |text: &[u8]| (Address::of(text), store(text, &[], &Default::default()));
        let (a, stored_a) = chunk(b"\x01\x00\x00\x00first");
        let (b, stored_b) = chunk(b"\x01\x00\x00\x00second");
        let locator_a = first.write(io, a, &stored_a, false).unwrap();
        let locator_b = second.write(io, b, &stored_b, false).unwrap();
        assert_ne!(locator_a.pack, locator_b.pack);
        let finished = second.finish(io).unwrap();
        packs.add(io, finished).unwrap();
        let finished = first.finish(io).unwrap();
        packs.add(io, finished).unwrap();
        let reopened = Packs::open(io, dir.path(), &[]).unwrap();
        assert_eq!(reopened.read(io, &a, locator_a).unwrap().into_bytes(), stored_a);
        assert_eq!(reopened.read(io, &b, locator_b).unwrap().into_bytes(), stored_b);
    }

    #[test]
    fn runs_merge_and_find_prefixes() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        let mut chunks = Vec::new();
        for i in 0..6u32 {
            let mut writer = packs.writer(io, 0).unwrap();
            let text = format!("\x01\x00\x00\x00chunk {i}");
            let (address, stored) = (Address::of(text.as_bytes()), store(text.as_bytes(), &[], &Default::default()));
            chunks.push((address, writer.write(io, address, &stored, false).unwrap()));
            let finished = writer.finish(io).unwrap();
            packs.add(io, finished).unwrap();
            while packs.merge_runs(io).unwrap() {}
        }
        assert!(packs.state.read(io).listed.indexes[&0].runs().len() < 4);
        let reopened = Packs::open(io, dir.path(), &[]).unwrap();
        for (address, locator) in &chunks {
            assert_eq!(reopened.locate(io, address).unwrap(), Some(*locator));
            assert_eq!(reopened.with_prefix(io, &address.to_string()[..8]).unwrap(), vec![*address]);
        }
        let idx = std::fs::read_dir(dir.path())
            .unwrap()
            .filter(|e| e.as_ref().unwrap().path().extension().is_some_and(|x| x == "idx"));
        assert_eq!(idx.count(), reopened.state.read(io).listed.indexes[&0].runs().len());
    }

    #[test]
    fn packs_a_crash_left_behind_are_deleted() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        let chunk = |text: &[u8]| (Address::of(text), store(text, &[], &Default::default()));
        let (a, stored_a) = chunk(b"\x01\x00\x00\x00kept");
        let mut kept = packs.writer(io, 0).unwrap();
        let locator = kept.write(io, a, &stored_a, false).unwrap();
        let finished = kept.finish(io).unwrap();
        packs.add(io, finished).unwrap();
        let mut finished = packs.writer(io, 0).unwrap();
        let (b, stored_b) = chunk(b"\x01\x00\x00\x00finished");
        finished.write(io, b, &stored_b, false).unwrap();
        let stale = finished.finish(io).unwrap().id.file_name("idx");
        let mut unfinished = packs.writer(io, 0).unwrap();
        unfinished.write(io, b, &stored_b, false).unwrap();
        drop((packs, unfinished));
        let runs = String::from_utf8(read_runs(io, &dir.path().join(RUNS)).unwrap().unwrap().0).unwrap();
        let named = format!("{runs}\n{stale}");
        write_kept(io, &dir.path().join(RUNS), named.as_bytes()).unwrap();
        let reopened = Packs::open(io, dir.path(), &[]).unwrap();
        assert_eq!(reopened.read(io, &a, locator).unwrap().into_bytes(), stored_a);
        assert_eq!(reopened.locate(io, &b).unwrap(), None);
        assert_eq!(String::from_utf8(read_runs(io, &dir.path().join(RUNS)).unwrap().unwrap().0).unwrap(), runs);
        let mut names: Vec<String> =
            std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into()).collect();
        names.retain(|n| n.contains('.') && !n.ends_with(".prev"));
        names.sort();
        assert_eq!(names.len(), 2);
        assert!(names.iter().all(|n| n.ends_with(".idx") || n.ends_with(".pack")));
    }

    /// one_chunk_pack adds a pack of one chunk and returns its address, stored bytes, and locator.
    fn one_chunk_pack(io: &mut Io, packs: &Packs, text: &str) -> (Address, Vec<u8>, Locator) {
        let hashed = [&[1u8, 0, 0, 0][..], text.as_bytes()].concat();
        let (address, stored) = (Address::of(&hashed), store(&hashed, &[], &Default::default()));
        let mut writer = packs.writer(io, 0).unwrap();
        let locator = writer.write(io, address, &stored, false).unwrap();
        let finished = writer.finish(io).unwrap();
        packs.add(io, finished).unwrap();
        (address, stored, locator)
    }

    #[test]
    fn a_read_by_address_finds_a_chunk_whose_pack_a_collection_retires_after_the_index_found_it() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        let (address, stored, old) = one_chunk_pack(io, &packs, "moved");
        AFTER_FIND.lock(io).push((
            dir.path().to_path_buf(),
            Box::new(move |io: &mut Io, packs: &Packs| {
                let (_, _, copy) = one_chunk_pack(io, packs, "moved");
                packs.forward(io, &[(old, copy)]).unwrap();
                let forwarded = packs.forward(io, &[]).unwrap();
                drop(packs.retire(io, &[old.pack], forwarded, |_, _| Ok(HashSet::default())).unwrap());
            }),
        ));
        assert_eq!(packs.read(io, &address, Locator::default()).unwrap().into_bytes(), stored);
    }

    #[test]
    fn a_read_through_the_forwarding_table_finds_a_chunk_whose_copy_another_collection_retires_meanwhile() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        let (address, stored, old) = one_chunk_pack(io, &packs, "moved twice");
        let (_, _, copy) = one_chunk_pack(io, &packs, "moved twice");
        packs.forward(io, &[(old, copy)]).unwrap();
        let forwarded = packs.forward(io, &[]).unwrap();
        drop(packs.retire(io, &[old.pack], forwarded, |_, _| Ok(HashSet::default())).unwrap());
        AFTER_FORWARD.lock(io).push((
            dir.path().to_path_buf(),
            Box::new(move |io: &mut Io, packs: &Packs| {
                let (_, _, again) = one_chunk_pack(io, packs, "moved twice");
                packs.forward(io, &[(copy, again)]).unwrap();
                let forwarded = packs.forward(io, &[]).unwrap();
                drop(packs.retire(io, &[copy.pack], forwarded, |_, _| Ok(HashSet::default())).unwrap());
            }),
        ));
        assert_eq!(packs.read(io, &address, old).unwrap().into_bytes(), stored);
    }

    #[test]
    fn retired_packs_are_never_found_and_their_numbers_never_return() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        let (dead, _, dead_locator) = one_chunk_pack(io, &packs, "dead");
        let (live, live_stored, live_locator) = one_chunk_pack(io, &packs, "live");
        let forwarded = packs.forward(io, &[]).unwrap();
        let retired = packs.retire(io, &[dead_locator.pack], forwarded, |_, _| Ok(HashSet::default())).unwrap();
        assert_eq!(retired.packs.len(), 1);
        assert_eq!(retired.runs.len(), 1);
        assert_eq!(packs.locate(io, &dead).unwrap(), None);
        assert!(matches!(packs.read(io, &dead, dead_locator), Err(Error::Missing(..))));
        assert_eq!(packs.with_prefix(io, &dead.to_string()[..8]).unwrap(), Vec::<Address>::new());
        assert_eq!(packs.numbers(io), vec![live_locator.pack]);
        let mut reused = packs.writer(io, 0).unwrap();
        assert!(reused.id().0 != [0; 16]);
        let (address, stored) = (Address::of(b"   new"), store(b"   new", &[], &Default::default()));
        let locator = reused.write(io, address, &stored, false).unwrap();
        assert!(locator.pack > live_locator.pack);
        let finished = reused.finish(io).unwrap();
        packs.add(io, finished).unwrap();
        drop(retired);
        let reopened = Packs::open(io, dir.path(), &[]).unwrap();
        assert_eq!(reopened.locate(io, &dead).unwrap(), None);
        assert_eq!(reopened.read(io, &live, live_locator).unwrap().into_bytes(), live_stored);
        let mut writer = reopened.writer(io, 0).unwrap();
        let (again, again_stored) = (Address::of(b"   again"), store(b"   again", &[], &Default::default()));
        assert!(writer.write(io, again, &again_stored, false).unwrap().pack > locator.pack);
        let mut retired_number = reopened.writer(io, 0).unwrap();
        retired_number.write(io, again, &again_stored, false).unwrap();
        let mut pack = retired_number.finish(io).unwrap();
        pack.number = dead_locator.pack;
        assert!(matches!(reopened.add(io, pack), Err(Error::Corrupt(_))));
    }

    #[test]
    fn merges_drop_retired_entries() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        let chunks: Vec<_> = (0..6).map(|i| one_chunk_pack(io, &packs, &format!("merged {i}"))).collect();
        let forwarded = packs.forward(io, &[]).unwrap();
        let retired =
            packs.retire(io, &[chunks[0].2.pack, chunks[1].2.pack], forwarded, |_, _| Ok(HashSet::default())).unwrap();
        while packs.merge_runs(io).unwrap() {}
        let entries: usize = packs.state.read(io).listed.indexes[&0].runs().iter().map(|run| run.len() as usize).sum();
        assert_eq!(entries, 4);
        drop(retired);
        for (address, stored, locator) in &chunks[2..] {
            assert_eq!(packs.read(io, address, *locator).unwrap().into_bytes(), *stored);
        }
    }

    #[test]
    fn a_pack_a_locate_answered_from_during_a_collection_stays() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        let (chosen, stored, locator) = one_chunk_pack(io, &packs, "chosen dead");
        packs.begin_barrier(io, locator.pack).unwrap();
        assert_eq!(packs.locate(io, &chosen).unwrap(), Some(locator));
        let keep = |io: &mut Io, hits: Hits| {
            assert_eq!(hits, vec![(chosen, DEFAULT_SPACE, locator)]);
            Ok(hits.iter().filter_map(|hit| packs.find(io, &hit.0).unwrap()).map(|l| l.pack).collect())
        };
        let forwarded = packs.forward(io, &[]).unwrap();
        let retired = packs.retire(io, &[locator.pack], forwarded, keep).unwrap();
        assert!(retired.packs.is_empty());
        assert_eq!(packs.read(io, &chosen, locator).unwrap().into_bytes(), stored);
        assert_eq!(packs.barrier_hits(io).unwrap(), Hits::new());
    }

    #[test]
    fn the_table_keeps_only_the_packs_in_use() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        let chunks: Vec<_> = (0..5).map(|i| one_chunk_pack(io, &packs, &format!("table {i}"))).collect();
        let numbers: Vec<u32> = chunks[..4].iter().map(|(_, _, locator)| locator.pack).collect();
        let forwarded = packs.forward(io, &[]).unwrap();
        drop(packs.retire(io, &numbers, forwarded, |_, _| Ok(HashSet::default())).unwrap());
        assert_eq!(read_table(io, &dir.path().join(TABLE)).unwrap().unwrap().0.len(), 4 + ENTRY);
        let reopened = Packs::open(io, dir.path(), &[]).unwrap();
        assert_eq!(reopened.numbers(io), vec![chunks[4].2.pack]);
        let (_, _, locator) = one_chunk_pack(io, &reopened, "after");
        assert!(locator.pack > chunks[4].2.pack);
    }

    #[test]
    fn reads_count_the_chunks_that_fail_their_verification() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        let mut writer = packs.writer(io, 0).unwrap();
        let chunk = |text: &[u8]| (Address::of(text), store(text, &[], &Default::default()));
        let (good, stored_good) = chunk(b"\x01\x00\x00\x00good");
        let (bad, stored_bad) = chunk(b"\x01\x00\x00\x00a chunk a byte of which flips");
        let good_at = writer.write(io, good, &stored_good, false).unwrap();
        let bad_at = writer.write(io, bad, &stored_bad, false).unwrap();
        let path = dir.path().join(writer.id().file_name("pack"));
        let finished = writer.finish(io).unwrap();
        packs.add(io, finished).unwrap();
        take_verification_failures();
        assert_eq!(packs.read(io, &good, bad_at).unwrap().into_bytes(), stored_good);
        assert_eq!(take_verification_failures(), (0, None));
        drop(packs);
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[(bad_at.offset + bad_at.len as u64 / 2) as usize] ^= 0x10;
        std::fs::write(&path, bytes).unwrap();
        let reopened = Packs::open(io, dir.path(), &[]).unwrap();
        let read = reopened.read(io, &bad, bad_at);
        assert!(
            matches!(&read, Err(Error::Damaged { path: at, offset, .. }) if *at == path && *offset == bad_at.offset)
        );
        let (failures, last) = take_verification_failures();
        assert_eq!((failures, last.is_some()), (1, true));
        assert_eq!(reopened.read(io, &good, good_at).unwrap().into_bytes(), stored_good);
        assert_eq!(take_verification_failures(), (0, None));
    }

    #[test]
    fn packs_in_a_tablespace_are_read_found_merged_and_retired_there() {
        let io = &mut Io::testing();
        let (dir, elsewhere) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        std::fs::create_dir(elsewhere.path().join("DOLTGRUST")).unwrap();
        let space = elsewhere.path().join("DOLTGRUST").join("3");
        let spaces = [(7, space.clone())];
        let packs = Packs::open(io, dir.path(), &spaces).unwrap();
        let (home, home_stored, home_at) = one_chunk_pack(io, &packs, "at home");
        let chunk = |text: &str| {
            let hashed = [&[1u8, 0, 0, 0][..], text.as_bytes()].concat();
            (Address::of(&hashed), store(&hashed, &[], &Default::default()))
        };
        let mut far: Vec<(Address, Vec<u8>, Locator)> = Vec::new();
        for i in 0..6 {
            let (address, stored) = chunk(&format!("far {i}"));
            let mut writer = packs.writer(io, 7).unwrap();
            let locator = writer.write(io, address, &stored, false).unwrap();
            let finished = writer.finish(io).unwrap();
            packs.add(io, finished).unwrap();
            far.push((address, stored, locator));
        }
        while packs.merge_runs(io).unwrap() {}
        let in_space = |ext: &str| {
            std::fs::read_dir(&space)
                .unwrap()
                .filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().ends_with(ext))
                .count()
        };
        assert_eq!(in_space(".pack"), 6);
        assert!(
            std::fs::read_dir(dir.path()).unwrap().all(|e| !e
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("far"))
        );
        assert_eq!(read_table(io, &dir.path().join(TABLE)).unwrap().unwrap().0.len(), 4 + 7 * ENTRY);
        drop(packs);
        let reopened = Packs::open(io, dir.path(), &spaces).unwrap();
        assert_eq!(reopened.read(io, &home, home_at).unwrap().into_bytes(), home_stored);
        for (address, stored, locator) in &far {
            assert_eq!(reopened.read(io, address, *locator).unwrap().into_bytes(), *stored);
            assert_eq!(reopened.locate(io, address).unwrap(), Some(*locator));
            assert_eq!(reopened.read(io, address, Locator::default()).unwrap().into_bytes(), *stored);
        }
        assert_eq!(reopened.with_prefix(io, &far[0].0.to_string()[..8]).unwrap(), vec![far[0].0]);
        let forwarded = reopened.forward(io, &[]).unwrap();
        drop(reopened.retire(io, &[far[0].2.pack], forwarded, |_, _| Ok(HashSet::default())).unwrap());
        assert_eq!(reopened.locate(io, &far[0].0).unwrap(), None);
        assert_eq!(
            in_space(".idx"),
            String::from_utf8(read_runs(io, &space.join(RUNS)).unwrap().unwrap().0).unwrap().lines().count()
        );
        drop(reopened);
        assert_eq!(Packs::open(io, dir.path(), &[]).unwrap().missing_spaces(io), [(7, PathBuf::from("7"))]);
        assert!(Packs::open(io, dir.path(), &spaces).unwrap().writer(io, 8).is_err());
    }

    #[test]
    fn packs_in_a_missing_tablespace_stay_in_the_table_and_read_again_once_it_is_back() {
        let io = &mut Io::testing();
        let (dir, elsewhere) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        std::fs::create_dir(elsewhere.path().join("DOLTGRUST")).unwrap();
        let spaces = [(7, elsewhere.path().join("DOLTGRUST").join("3"))];
        let packs = Packs::open(io, dir.path(), &spaces).unwrap();
        let hashed = [&[1u8, 0, 0, 0][..], b"far"].concat();
        let (far, far_stored) = (Address::of(&hashed), store(&hashed, &[], &Default::default()));
        let mut writer = packs.writer(io, 7).unwrap();
        let far_at = writer.write(io, far, &far_stored, false).unwrap();
        let finished = writer.finish(io).unwrap();
        packs.add(io, finished).unwrap();
        drop(packs);
        let missing = Packs::open(io, dir.path(), &[]).unwrap();
        missing.name_missing(io, 7, PathBuf::from("pg_tblspc/7/DOLTGRUST/3"));
        let unread = |err: Error| match err {
            Error::Io { action: Action::Open, path, err } => (path, err.kind()),
            err => panic!("{err}"),
        };
        let expected = (PathBuf::from("pg_tblspc/7/DOLTGRUST/3"), std::io::ErrorKind::NotFound);
        assert_eq!(unread(missing.read(io, &far, far_at).unwrap_err()), expected);
        assert_eq!(unread(missing.read(io, &far, Locator::default()).unwrap_err()), expected);
        assert_eq!(unread(missing.writer(io, 7).err().unwrap()), expected);
        let (home, home_stored, home_at) = one_chunk_pack(io, &missing, "at home");
        assert_eq!(missing.read(io, &home, home_at).unwrap().into_bytes(), home_stored);
        drop(missing);
        let moved = elsewhere.path().join("DOLTGRUST").join("moved");
        std::fs::rename(&spaces[0].1, &moved).unwrap();
        let gone = Packs::open(io, dir.path(), &spaces).unwrap();
        assert_eq!(
            unread(gone.read(io, &far, far_at).unwrap_err()),
            (spaces[0].1.clone(), std::io::ErrorKind::NotFound)
        );
        drop(gone);
        std::fs::rename(&moved, &spaces[0].1).unwrap();
        let back = Packs::open(io, dir.path(), &spaces).unwrap();
        assert!(back.missing_spaces(io).is_empty());
        assert_eq!(back.read(io, &far, far_at).unwrap().into_bytes(), far_stored);
        assert_eq!(back.read(io, &home, home_at).unwrap().into_bytes(), home_stored);
    }
    /// stamped_pack adds a pack of a copy of a chunk whose trailer holds one row stamp by a transaction, and returns
    /// the copy's stored bytes and locator.
    fn stamped_pack(io: &mut Io, packs: &Packs, hashed: &[u8], txn: u64) -> (Vec<u8>, Locator) {
        let mut stamp = vec![0; crate::trailer::STAMP_LEN];
        stamp[..8].copy_from_slice(&txn.to_le_bytes());
        let stored = store(hashed, &[], &vec![crate::trailer::Stamp::read(&stamp)].into());
        let mut writer = packs.writer(io, 0).unwrap();
        let locator = writer.write(io, Address::of(hashed), &stored, true).unwrap();
        let finished = writer.finish(io).unwrap();
        packs.add(io, finished).unwrap();
        (stored, locator)
    }

    #[test]
    fn a_retired_copys_locator_reads_the_copy_a_collection_made_of_it_through_restarts() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let hashed = [&[1u8, 0, 0, 0][..], b"one address, two trailers"].concat();
        let address = Address::of(&hashed);
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        let (_, at) = stamped_pack(io, &packs, &hashed, 7);
        let (second, second_at) = stamped_pack(io, &packs, &hashed, 8);
        let (copy, copy_at) = stamped_pack(io, &packs, &hashed, 7);
        packs.forward(io, &[(at, copy_at)]).unwrap();
        drop(packs);
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        assert_eq!(packs.forwarding_entries(io), Vec::new(), "an entry of a pack not yet retired outlived a restart");
        packs.forward(io, &[(at, copy_at)]).unwrap();
        let forwarded = packs.forward(io, &[]).unwrap();
        drop(packs.retire(io, &[at.pack], forwarded, |_, _| Ok(HashSet::default())).unwrap());
        assert_eq!(packs.read(io, &address, at).unwrap().into_bytes(), copy);
        drop(packs);
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        assert_eq!(packs.forwarding_entries(io), vec![(at.pack, at.offset)]);
        assert_eq!(packs.read(io, &address, at).unwrap().into_bytes(), copy);
        assert_eq!(packs.read(io, &address, second_at).unwrap().into_bytes(), second);
        let (moved, moved_at) = stamped_pack(io, &packs, &hashed, 7);
        packs.forward(io, &[(copy_at, moved_at)]).unwrap();
        let forwarded = packs.forward(io, &[]).unwrap();
        drop(packs.retire(io, &[copy_at.pack], forwarded, |_, _| Ok(HashSet::default())).unwrap());
        assert_eq!(packs.forwarded(io, at), Some(moved_at));
        assert_eq!(packs.read(io, &address, at).unwrap().into_bytes(), moved);
        packs.drop_forwarding(io, &[(at.pack, at.offset), (copy_at.pack, copy_at.offset)]).unwrap();
        drop(packs);
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        assert_eq!(packs.forwarding_entries(io), Vec::new());
        let refused = packs.read(io, &address, at);
        assert!(matches!(&refused, Err(Error::Corrupt(why)) if why.contains("names no one record")), "{refused:?}");
    }

    #[test]
    fn a_forwarding_record_a_crash_cut_short_is_dropped_and_a_damaged_first_one_is_refused_naming_the_file() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let hashed = [&[1u8, 0, 0, 0][..], b"moved twice"].concat();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        let ((_, first_at), (_, first_copy)) =
            (stamped_pack(io, &packs, &hashed, 1), stamped_pack(io, &packs, &hashed, 1));
        let ((_, second_at), (_, second_copy)) =
            (stamped_pack(io, &packs, &hashed, 2), stamped_pack(io, &packs, &hashed, 2));
        packs.forward(io, &[(first_at, first_copy)]).unwrap();
        packs.forward(io, &[(second_at, second_copy)]).unwrap();
        let forwarded = packs.forward(io, &[]).unwrap();
        drop(packs.retire(io, &[first_at.pack, second_at.pack], forwarded, |_, _| Ok(HashSet::default())).unwrap());
        drop(packs);
        let path = dir.path().join(FORWARDING);
        let whole = std::fs::read(&path).unwrap();
        std::fs::write(&path, &whole[..whole.len() - 5]).unwrap();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        assert_eq!(packs.forwarding_entries(io), vec![(first_at.pack, first_at.offset)]);
        assert_eq!(packs.forwarded(io, first_at), Some(first_copy));
        let rewritten = GENERATION_HEADER + forwarding_record(&[((first_at.pack, first_at.offset), first_copy)]).len();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), rewritten as u64);
        drop(packs);
        let mut damaged = whole.clone();
        damaged[GENERATION_HEADER] ^= 1;
        std::fs::write(&path, &damaged).unwrap();
        let refused = Packs::open(io, dir.path(), &[]).err().unwrap();
        let first = GENERATION_HEADER as u64;
        assert!(matches!(&refused, Error::Damaged { path: named, offset, .. } if *named == path && *offset == first));
        assert_eq!(std::fs::read(&path).unwrap(), damaged);
    }

    #[test]
    fn a_forwarding_file_damaged_mid_file_keeps_its_records_before_the_damage_until_the_wal_restores_those_after_it() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let hashed = [&[1u8, 0, 0, 0][..], b"moved"].concat();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        let moves: Vec<(Locator, Locator)> =
            (1..=3).map(|n| (stamped_pack(io, &packs, &hashed, n).1, stamped_pack(io, &packs, &hashed, n).1)).collect();
        let mut ends = Vec::new();
        for &moved in &moves {
            packs.forward(io, &[moved]).unwrap();
            ends.push(std::fs::metadata(dir.path().join(FORWARDING)).unwrap().len());
        }
        let froms: Vec<u32> = moves.iter().map(|(from, _)| from.pack).collect();
        let forwarded = packs.forward(io, &[]).unwrap();
        drop(packs.retire(io, &froms, forwarded, |_, _| Ok(HashSet::default())).unwrap());
        drop(packs);
        let path = dir.path().join(FORWARDING);
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[ends[0] as usize + 5] ^= 1;
        std::fs::write(&path, &bytes).unwrap();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        assert_eq!(packs.forwarded(io, moves[0].0), Some(moves[0].1));
        assert_eq!(packs.forwarded(io, moves[2].0), None);
        assert!(packs.take_fallbacks(io).contains(&(path.clone(), Fallback::Kept(ends[0]))));
        assert_eq!(std::fs::read(dir.path().join("forwarding.damaged")).unwrap(), bytes);
        assert!(matches!(packs.check_restored(io), Err(Error::Damaged { offset, .. }) if offset == ends[0]));
        packs.replay_forward(io, &moves[1..]).unwrap();
        packs.check_restored(io).unwrap();
        assert_eq!(packs.forwarded(io, moves[2].0), Some(moves[2].1));
    }

    #[test]
    fn a_forwarding_record_written_over_a_failed_writes_bytes_leaves_none_of_them() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let hashed = [&[1u8, 0, 0, 0][..], b"written over"].concat();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        let ((_, first_at), (_, first_copy)) =
            (stamped_pack(io, &packs, &hashed, 1), stamped_pack(io, &packs, &hashed, 1));
        let ((_, second_at), (_, second_copy)) =
            (stamped_pack(io, &packs, &hashed, 2), stamped_pack(io, &packs, &hashed, 2));
        packs.forward(io, &[(first_at, first_copy)]).unwrap();
        let path = dir.path().join(FORWARDING);
        let mut bytes = std::fs::read(&path).unwrap();
        bytes.extend([7; 36].iter().chain(&[0, 0, 0, 0]).chain(&[7; 20]));
        std::fs::write(&path, &bytes).unwrap();
        packs.forward(io, &[(second_at, second_copy)]).unwrap();
        let forwarded = packs.forward(io, &[]).unwrap();
        drop(packs.retire(io, &[first_at.pack, second_at.pack], forwarded, |_, _| Ok(HashSet::default())).unwrap());
        drop(packs);
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        let mut entries = packs.forwarding_entries(io);
        entries.sort_unstable();
        assert_eq!(entries, vec![(first_at.pack, first_at.offset), (second_at.pack, second_at.offset)]);
    }

    #[test]
    fn a_forwarding_file_cut_anywhere_reads_back_its_whole_records_and_any_bytes_read_safely() {
        let io = &mut Io::testing();
        let entry = |n: u64| ((n as u32, n), Locator { pack: n as u32 + 1, offset: n * 3, len: 7 });
        let (first, second) = (forwarding_record(&[entry(1), entry(2)]), forwarding_record(&[entry(3)]));
        let file = [first.clone(), second.clone()].concat();
        for cut in 0..=file.len() {
            let (entries, whole, _) = entries_of(io, &file[..cut]).unwrap();
            let expected = match cut {
                cut if cut == file.len() => (vec![entry(1), entry(2), entry(3)], file.len()),
                cut if cut >= first.len() => (vec![entry(1), entry(2)], first.len()),
                _ => (Vec::new(), 0),
            };
            assert_eq!((entries, whole), expected, "cut at {cut}");
        }
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for _ in 0..20_000 {
            let len = (next() % 120) as usize;
            let mut bytes: Vec<u8> = (0..len).map(|_| next() as u8).collect();
            if len >= 4 && next() % 2 == 0 {
                bytes[..4].copy_from_slice(&((next() % 4) as u32).to_le_bytes());
            }
            if let Ok((_, whole, _)) = entries_of(io, &bytes) {
                assert!(whole <= bytes.len());
            }
        }
    }

    #[test]
    fn a_pack_the_table_does_not_list_is_held_at_open_and_never_deleted() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        let (kept, _, kept_at) = one_chunk_pack(io, &packs, "kept");
        let (lost, _, lost_at) = one_chunk_pack(io, &packs, "lost");
        let state = packs.state.read(io);
        let listed = state.entries(|number| number != lost_at.pack);
        let (added, id) = (state.listed.added, state.listed.table[&lost_at.pack].id);
        drop(state);
        drop(packs);
        write_kept(io, &dir.path().join(TABLE), &table_bytes(added, &listed)).unwrap();
        let reopened = Packs::open(io, dir.path(), &[]).unwrap();
        assert!(reopened.read(io, &kept, kept_at).is_ok());
        assert!(!dir.path().join(id.file_name("pack")).exists());
        let held = dir.path().join(HELD);
        assert!(held.join(id.file_name("pack")).exists());
        assert!(!dir.path().join(id.file_name("idx")).exists() && !held.join(id.file_name("idx")).exists());
        assert_eq!(PackReader::open(io, &held.join(id.file_name("pack"))).unwrap().id, id);
        assert_eq!(reopened.held_files(io), [held.join(id.file_name("pack"))]);
        drop(reopened);
        let reopened = Packs::open(io, dir.path(), &[]).unwrap();
        assert!(reopened.read(io, &lost, lost_at).is_ok());
        assert_eq!(reopened.take_heals(io).iter().map(|&(pack, ..)| pack).collect::<Vec<_>>(), [id]);
        assert!(dir.path().join(id.file_name("pack")).exists() && !held.join(id.file_name("pack")).exists());
    }

    #[test]
    fn a_table_write_that_would_leave_out_a_pack_the_table_lists_is_refused() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        let (first, _, at) = one_chunk_pack(io, &packs, "first");
        let state = packs.state.read(io);
        let (added, real) = (state.listed.added, state.entries(|_| true));
        drop(state);
        let mut listed = real.clone();
        listed.push((at.pack + 1000, DEFAULT_SPACE, PackId::new()));
        let mut lists = packs.lists.lock(io).unwrap();
        {
            let (tails, io) = lists.split();
            let (table, _) = tails.ends();
            *table = Some(append(io, table.take().unwrap(), &table_added(&listed[listed.len() - 1])).unwrap());
        }
        let err = packs.write_table(&mut lists, true).unwrap_err();
        drop(lists);
        assert!(err.to_string().contains(&format!("would leave out pack number {}", at.pack + 1000)), "{err}");
        let table = read_table(io, &dir.path().join(TABLE)).unwrap().unwrap().0;
        assert_eq!(parse_table(&table).unwrap(), (added.max(at.pack + 1000), listed));
        assert_eq!(packs.find(io, &first).unwrap(), Some(at));
        drop(packs);
        write_kept(io, &dir.path().join(TABLE), &table_bytes(added, &real)).unwrap();
        let reopened = Packs::open(io, dir.path(), &[]).unwrap();
        assert_eq!(reopened.find(io, &first).unwrap(), Some(at));
        assert!(reopened.read(io, &first, at).is_ok());
    }

    #[test]
    fn an_unretired_pack_reads_again_under_a_new_number_through_its_old_locators() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        let (retired_chunk, stored, at) = one_chunk_pack(io, &packs, "retired");
        let id = packs.pack_reader(io, at.pack).unwrap().id;
        let forwarded = packs.forward(io, &[]).unwrap();
        drop(packs.retire(io, &[at.pack], forwarded, |_, _| Ok(HashSet::default())).unwrap());
        assert!(packs.read(io, &retired_chunk, at).is_err());
        let number = packs.unretire(io, &dir.path().join(id.file_name("pack")), DEFAULT_SPACE, Some(at.pack)).unwrap();
        assert!(number > at.pack);
        assert_eq!(packs.read(io, &retired_chunk, at).unwrap().into_bytes(), stored);
        assert_eq!(packs.find(io, &retired_chunk).unwrap().map(|found| found.pack), Some(number));
        drop(packs);
        let reopened = Packs::open(io, dir.path(), &[]).unwrap();
        assert_eq!(reopened.read(io, &retired_chunk, at).unwrap().into_bytes(), stored);
        let (held_chunk, held_stored, held_at) = one_chunk_pack(io, &reopened, "held");
        let state = reopened.state.read(io);
        let (added, listed) = (state.listed.added, state.entries(|listed| listed != held_at.pack));
        drop(state);
        drop(reopened);
        write_kept(io, &dir.path().join(TABLE), &table_bytes(added, &listed)).unwrap();
        let reopened = Packs::open(io, dir.path(), &[]).unwrap();
        let held = reopened.held_packs(io).unwrap();
        assert_eq!(held.len(), 1);
        let number = reopened.unretire(io, &held[0].0, held[0].2, None).unwrap();
        assert!(!held[0].0.exists());
        assert_eq!(reopened.find(io, &held_chunk).unwrap().map(|found| found.pack), Some(number));
        let found = reopened.find(io, &held_chunk).unwrap().unwrap();
        assert_eq!(reopened.read(io, &held_chunk, found).unwrap().into_bytes(), held_stored);
    }

    #[test]
    fn a_held_pack_whose_name_a_listed_pack_has_is_refused_rather_than_put_over_it() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        let (chunk, stored, at) = one_chunk_pack(io, &packs, "listed");
        let name = packs.pack_reader(io, at.pack).unwrap().id.file_name("pack");
        create_dir_all(io, &dir.path().join(HELD)).unwrap();
        std::fs::copy(dir.path().join(&name), dir.path().join(HELD).join(&name)).unwrap();
        let refused = packs.unretire(io, &dir.path().join(HELD).join(&name), DEFAULT_SPACE, None);
        assert!(matches!(refused, Err(Error::Corrupt(_))));
        assert!(dir.path().join(HELD).join(&name).exists());
        assert_eq!(packs.read(io, &chunk, at).unwrap().into_bytes(), stored);
    }

    #[test]
    fn a_newer_run_s_entry_naming_an_unlisted_pack_hides_nothing_from_lookups_and_a_check_notes_it() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        let (address, _, locator) = one_chunk_pack(io, &packs, "shadowed");
        let (other, _, _) = one_chunk_pack(io, &packs, "found");
        assert!(check(io, dir.path(), &[], &[], &SyncedLists::new(), 1).found.is_empty());
        let stale = Locator { pack: locator.pack + 10, ..locator };
        let run = Run::write(io, &dir.path().join(PackId::new().file_name("idx")), &[(address, stale)]).unwrap();
        let path = run.path().display().to_string();
        packs.state.write(io).listed.indexes.entry(0).or_default().add(run);
        packs.write_runs(&mut packs.lists.lock(io).unwrap(), 0).unwrap();
        assert_eq!(packs.locate(io, &address).unwrap(), Some(locator));
        assert!(packs.locate(io, &other).unwrap().is_some());
        let checked = check(io, dir.path(), &[], &[], &SyncedLists::new(), 1);
        assert_eq!(checked.found, Vec::<String>::new());
        assert_eq!(
            checked.notes,
            vec![format!(
                "1 entries of address-index run {path} name packs no pack table lists, dropped at the run's next merge"
            )]
        );
        assert!(checked.settled.is_empty());
    }

    #[test]
    fn a_merge_of_runs_a_retirement_and_new_packs_meet_keeps_every_listed_packs_chunks_found_by_address() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        let mut writer = packs.writer(io, 0).unwrap();
        for i in 0..10 {
            let hashed = [&[1u8, 0, 0, 0][..], format!("old {i}").as_bytes()].concat();
            writer.write(io, Address::of(&hashed), &store(&hashed, &[], &Default::default()), false).unwrap();
        }
        let pack = writer.finish(io).unwrap();
        let old = pack.number;
        packs.add(io, pack).unwrap();
        let mut chunks: Vec<_> = ["a", "b", "c"].map(|text| one_chunk_pack(io, &packs, text)).into();
        BEFORE_REPLACE.lock(io).push((
            dir.path().to_path_buf(),
            Box::new(move |io: &mut Io, packs: &Packs| {
                let forwarded = packs.forward(io, &[]).unwrap();
                drop(packs.retire(io, &[old], forwarded, |_, _| Ok(HashSet::default())).unwrap());
                for text in ["d", "e"] {
                    let hashed = [&[1u8, 0, 0, 0][..], text.as_bytes()].concat();
                    let mut writer = packs.writer(io, 0).unwrap();
                    writer.write(io, Address::of(&hashed), &store(&hashed, &[], &Default::default()), false).unwrap();
                    let finished = writer.finish(io).unwrap();
                    packs.add(io, finished).unwrap();
                }
            }),
        ));
        packs.merge_runs(io).unwrap();
        while packs.merge_runs(io).unwrap() {}
        for text in ["d", "e"] {
            let hashed = [&[1u8, 0, 0, 0][..], text.as_bytes()].concat();
            chunks.push((Address::of(&hashed), store(&hashed, &[], &Default::default()), Locator::default()));
        }
        for (address, stored, _) in &chunks {
            assert_eq!(packs.read(io, address, Locator::default()).unwrap().into_bytes(), *stored);
        }
        drop(packs);
        let checked = check(io, dir.path(), &[], &[], &SyncedLists::new(), 1);
        assert_eq!(checked.found, Vec::<String>::new());
    }

    #[test]
    fn a_merge_of_runs_a_tablespace_removal_meets_drops_its_merged_run() {
        let io = &mut Io::testing();
        let (dir, elsewhere) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        std::fs::create_dir(elsewhere.path().join("DOLTGRUST")).unwrap();
        let space = elsewhere.path().join("DOLTGRUST").join("3");
        let packs = Packs::open(io, dir.path(), &[(7, space.clone())]).unwrap();
        let mut numbers = Vec::new();
        for i in 0..3 {
            let hashed = [&[1u8, 0, 0, 0][..], format!("far {i}").as_bytes()].concat();
            let mut writer = packs.writer(io, 7).unwrap();
            writer.write(io, Address::of(&hashed), &store(&hashed, &[], &Default::default()), false).unwrap();
            let pack = writer.finish(io).unwrap();
            numbers.push(pack.number);
            packs.add(io, pack).unwrap();
        }
        BEFORE_REPLACE.lock(io).push((
            dir.path().to_path_buf(),
            Box::new(move |io: &mut Io, packs: &Packs| {
                let forwarded = packs.forward(io, &[]).unwrap();
                drop(packs.retire(io, &numbers, forwarded, |_, _| Ok(HashSet::default())).unwrap());
                packs.remove_space(io, 7).unwrap();
            }),
        ));
        let runs = |dir: &Path| -> HashSet<String> {
            let names = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned());
            names.filter(|name| name.ends_with(".idx")).collect()
        };
        let own = runs(&space);
        assert!(!packs.merge_runs(io).unwrap());
        assert_eq!((own.len(), runs(&space)), (3, own));
    }

    #[test]
    fn a_lookup_passes_a_retired_copys_merged_entry_to_an_older_listed_copy_and_a_later_merge_keeps_that_copy() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        let chunk = |text: &str| {
            let hashed = [&[1u8, 0, 0, 0][..], text.as_bytes()].concat();
            (Address::of(&hashed), store(&hashed, &[], &Default::default()))
        };
        let pack_of = |io: &mut Io, texts: &[String]| {
            let mut writer = packs.writer(io, 0).unwrap();
            let locators: Vec<Locator> = texts
                .iter()
                .map(|text| {
                    let (address, stored) = chunk(text);
                    writer.write(io, address, &stored, false).unwrap()
                })
                .collect();
            let finished = writer.finish(io).unwrap();
            packs.add(io, finished).unwrap();
            locators
        };
        let (address, stored) = chunk("twice");
        let older =
            pack_of(io, &(0..9).map(|i| format!("older {i}")).chain(["twice".to_string()]).collect::<Vec<_>>())[9];
        let newer = pack_of(io, &["twice".to_string()])[0];
        pack_of(io, &["other".to_string()]);
        assert!(packs.merge_runs(io).unwrap());
        let forwarded = packs.forward(io, &[]).unwrap();
        drop(packs.retire(io, &[newer.pack], forwarded, |_, _| Ok(HashSet::default())).unwrap());
        assert_eq!(packs.locate(io, &address).unwrap(), Some(older));
        pack_of(io, &(0..10).map(|i| format!("newest {i}")).collect::<Vec<_>>());
        while packs.merge_runs(io).unwrap() {}
        assert_eq!(packs.state.read(io).listed.indexes[&0].runs().len(), 1);
        assert_eq!(packs.locate(io, &address).unwrap(), Some(older));
        assert_eq!(packs.read(io, &address, Locator::default()).unwrap().into_bytes(), stored);
    }

    #[test]
    fn a_listed_pack_no_run_names_gets_its_run_back_at_open() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        let (kept, ..) = one_chunk_pack(io, &packs, "kept");
        let (unnamed, stored, locator) = one_chunk_pack(io, &packs, "unnamed");
        let run = packs.pack_reader(io, locator.pack).unwrap().id.file_name("idx");
        drop(packs);
        let names = String::from_utf8(read_runs(io, &dir.path().join(RUNS)).unwrap().unwrap().0).unwrap();
        let left: Vec<&str> = names.lines().filter(|line| !line.starts_with(&run)).collect();
        write_kept(
            io,
            &dir.path().join(RUNS),
            left.join(
                "
",
            )
            .as_bytes(),
        )
        .unwrap();
        std::fs::remove_file(dir.path().join(&run)).unwrap();
        let checked = check(io, dir.path(), &[], &[], &SyncedLists::new(), 1);
        assert_eq!(checked.found, Vec::<String>::new());
        let settles = format!("pack number {} is in no address-index run, settled at the next open", locator.pack);
        assert!(checked.settled.iter().any(|line| line.starts_with(&settles)), "{:?}", checked.settled);
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        assert_eq!(packs.take_rebuilt(io), vec![packs.pack_reader(io, locator.pack).unwrap().path().to_path_buf()]);
        assert_eq!(packs.locate(io, &unnamed).unwrap(), Some(locator));
        assert_eq!(packs.read(io, &unnamed, Locator::default()).unwrap().into_bytes(), stored);
        assert!(packs.locate(io, &kept).unwrap().is_some());
        drop(packs);
        assert!(Packs::open(io, dir.path(), &[]).unwrap().take_rebuilt(io).is_empty());
    }

    #[test]
    fn an_open_finds_the_packs_each_run_covers_from_the_runs_file_alone() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        let chunks: Vec<_> = (0..12).map(|i| one_chunk_pack(io, &packs, &format!("covered {i}"))).collect();
        while packs.merge_runs(io).unwrap() {}
        assert!(packs.state.read(io).listed.indexes[&0].runs().len() < 12);
        drop(packs);
        crate::index::ENTRIES_READ.with(|read| read.set(0));
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        assert_eq!((crate::index::ENTRIES_READ.with(|read| read.get()), packs.take_rebuilt(io)), (0, Vec::new()));
        for (address, stored, locator) in &chunks {
            assert_eq!(packs.locate(io, address).unwrap(), Some(*locator));
            assert_eq!(packs.read(io, address, Locator::default()).unwrap().into_bytes(), *stored);
        }
    }

    #[test]
    fn an_open_learns_the_packs_a_run_of_a_name_alone_covers_once_and_writes_them_down() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        let chunks: Vec<_> = (0..3).map(|i| one_chunk_pack(io, &packs, &format!("named alone {i}"))).collect();
        drop(packs);
        let runs = String::from_utf8(read_runs(io, &dir.path().join(RUNS)).unwrap().unwrap().0).unwrap();
        let names: Vec<&str> = runs.lines().map(|line| run_line(line).0).collect();
        write_kept(io, &dir.path().join(RUNS), names.join("\n").as_bytes()).unwrap();
        crate::index::ENTRIES_READ.with(|read| read.set(0));
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        assert_eq!((crate::index::ENTRIES_READ.with(|read| read.get()), packs.take_rebuilt(io)), (3, Vec::new()));
        drop(packs);
        assert_eq!(String::from_utf8(read_runs(io, &dir.path().join(RUNS)).unwrap().unwrap().0).unwrap(), runs);
        crate::index::ENTRIES_READ.with(|read| read.set(0));
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        assert_eq!(crate::index::ENTRIES_READ.with(|read| read.get()), 0);
        for (address, stored, _) in &chunks {
            assert_eq!(packs.read(io, address, Locator::default()).unwrap().into_bytes(), *stored);
        }
    }

    #[test]
    fn a_pack_or_merged_run_that_reads_back_short_is_refused() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        *crate::index::SHORT_WRITE.lock(io) = Some(dir.path().to_path_buf());
        let mut writer = packs.writer(io, 0).unwrap();
        let hashed = [&[1u8, 0, 0, 0][..], b"short"].concat();
        writer.write(io, Address::of(&hashed), &store(&hashed, &[], &Default::default()), false).unwrap();
        let refused = writer.finish(io).map(drop).unwrap_err().to_string();
        assert!(refused.contains("holds 0 entries where 1 were written"), "{refused}");
        assert!(packs.numbers(io).is_empty());
    }

    #[test]
    fn a_merge_that_would_leave_a_covered_pack_in_no_run_is_refused() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        let chunks: Vec<_> = (0..3).map(|i| one_chunk_pack(io, &packs, &format!("covered {i}"))).collect();
        {
            let mut state = packs.state.write(io);
            let (lost, kept) = (chunks[0].2.pack, chunks[1].2.pack);
            let lost_run = state.listed.covers.iter().find(|(_, covered)| **covered == [lost]).unwrap().0.clone();
            drop(state.listed.indexes.get_mut(&0).unwrap().remove(|run| run.path() == lost_run));
            state.listed.covers.remove(&lost_run);
            state.listed.covers.values_mut().find(|covered| covered.contains(&kept)).unwrap().push(lost);
        }
        let refused = packs.merge_runs(io).unwrap_err().to_string();
        assert!(refused.contains(&format!("would leave pack number {}", chunks[0].2.pack)), "{refused}");
        assert_eq!(packs.state.read(io).listed.indexes[&0].runs().len(), 2);
    }

    #[test]
    fn a_merge_keeps_both_listed_copies_of_a_chunk() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        let (address, _, older) = one_chunk_pack(io, &packs, "copied");
        let (_, _, newer) = one_chunk_pack(io, &packs, "copied");
        assert!(packs.merge_runs(io).unwrap());
        assert!(packs.state.read(io).listed.covers.values().flatten().any(|&number| number == older.pack));
        assert!(packs.state.read(io).listed.covers.values().flatten().any(|&number| number == newer.pack));
        assert_eq!(packs.find(io, &address).unwrap().map(|found| found.pack), Some(newer.pack));
        drop(packs);
        let reopened = Packs::open(io, dir.path(), &[]).unwrap();
        assert!(reopened.take_rebuilt(io).is_empty());
    }

    #[test]
    fn a_merge_of_both_copies_runs_keeps_the_older_copy_found_by_address_once_the_newer_retires() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        let (address, _, older) = one_chunk_pack(io, &packs, "twice");
        let (_, _, newer) = one_chunk_pack(io, &packs, "twice");
        assert!(packs.merge_runs(io).unwrap());
        let forwarded = packs.forward(io, &[]).unwrap();
        drop(packs.retire(io, &[newer.pack], forwarded, |_, _| Ok(HashSet::default())).unwrap());
        assert_eq!(packs.locate(io, &address).unwrap(), Some(older));
    }

    #[test]
    fn three_copies_in_one_merged_run_are_each_found_by_address_while_listed_as_the_others_retire() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        let (address, stored, first) = one_chunk_pack(io, &packs, "thrice");
        let (_, _, second) = one_chunk_pack(io, &packs, "thrice");
        let (_, _, third) = one_chunk_pack(io, &packs, "thrice");
        while packs.merge_runs(io).unwrap() {}
        assert_eq!(packs.state.read(io).listed.indexes[&0].runs().len(), 1);
        assert_eq!(packs.locate(io, &address).unwrap(), Some(third));
        let forwarded = packs.forward(io, &[]).unwrap();
        drop(packs.retire(io, &[third.pack], forwarded, |_, _| Ok(HashSet::default())).unwrap());
        assert_eq!(packs.locate(io, &address).unwrap(), Some(second));
        let forwarded = packs.forward(io, &[]).unwrap();
        drop(packs.retire(io, &[first.pack], forwarded, |_, _| Ok(HashSet::default())).unwrap());
        assert_eq!(packs.locate(io, &address).unwrap(), Some(second));
        one_chunk_pack(io, &packs, "other");
        while packs.merge_runs(io).unwrap() {}
        assert_eq!(packs.locate(io, &address).unwrap(), Some(second));
        assert_eq!(packs.read(io, &address, Locator::default()).unwrap().into_bytes(), stored);
        drop(packs);
        assert_eq!(check(io, dir.path(), &[], &[], &SyncedLists::new(), 1).found, Vec::<String>::new());
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        assert_eq!(packs.locate(io, &address).unwrap(), Some(second));
    }

    #[test]
    fn a_listed_copy_whose_run_entry_is_lost_is_a_finding_while_another_copy_is_indexed() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        let (address, _, older) = one_chunk_pack(io, &packs, "twice");
        one_chunk_pack(io, &packs, "twice");
        assert!(packs.merge_runs(io).unwrap());
        let path = packs.state.read(io).listed.indexes[&0].runs()[0].path().to_path_buf();
        drop(packs);
        let kept: Vec<_> = Run::<Locator>::open(io, &path).unwrap().entries(io).unwrap();
        let kept: Vec<_> = kept.into_iter().filter(|(_, locator)| locator.pack != older.pack).collect();
        Run::write(io, &path, &kept).unwrap();
        let found = check(io, dir.path(), &[], &[], &SyncedLists::new(), 1).found;
        let lost = format!(
            "pack number {} holds 1 chunks no address-index run names, such as {address}, so a lookup of them by \
             address misses them",
            older.pack
        );
        assert_eq!(found, vec![lost]);
    }

    #[test]
    fn a_check_names_the_fault_of_a_record_whose_body_a_flipped_byte_changed() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        let (address, _, locator) = one_chunk_pack(io, &packs, "a chunk whose body a byte flips");
        drop(packs);
        let name = file_names(io, dir.path()).unwrap().into_iter().find(|name| name.ends_with(".pack")).unwrap();
        let path = dir.path().join(name);
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[(locator.offset + locator.len as u64 - 3) as usize] ^= 0x20;
        std::fs::write(&path, bytes).unwrap();
        let found = check(io, dir.path(), &[], &[], &SyncedLists::new(), 1).found;
        let lost = format!("pack \"{}\" lost chunk {address} at offset {}", path.display(), locator.offset);
        assert_eq!(found, vec![lost]);
    }

    #[test]
    fn a_retired_copys_locator_the_forwarding_table_no_longer_leads_from_finds_the_chunk_missing() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let hashed = [&[1u8, 0, 0, 0][..], b"one address, two trailers"].concat();
        let address = Address::of(&hashed);
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        let (_, at) = stamped_pack(io, &packs, &hashed, 7);
        let (other, other_at) = stamped_pack(io, &packs, &hashed, 8);
        let (copy, copy_at) = stamped_pack(io, &packs, &hashed, 7);
        packs.forward(io, &[(at, copy_at)]).unwrap();
        let forwarded = packs.forward(io, &[]).unwrap();
        drop(packs.retire(io, &[at.pack], forwarded, |_, _| Ok(HashSet::default())).unwrap());
        assert_eq!(packs.read(io, &address, at).unwrap().into_bytes(), copy);
        packs.drop_forwarding(io, &[(at.pack, at.offset)]).unwrap();
        assert!(matches!(packs.read(io, &address, at), Err(Error::Missing(..))));
        assert_eq!(packs.read(io, &address, other_at).unwrap().into_bytes(), other);
        let refused = packs.read(io, &address, Locator::default());
        assert!(matches!(&refused, Err(Error::Corrupt(why)) if why.contains("names no one record")), "{refused:?}");
    }

    #[test]
    fn an_abandoned_pack_is_no_longer_being_written() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        let mut writer = packs.writer(io, 0).unwrap();
        let number = writer.number();
        writer.write(io, Address::of(b"   gone"), &store(b"   gone", &[], &Default::default()), false).unwrap();
        assert!(packs.writing(io, number));
        packs.abandon(io, writer).unwrap();
        assert!(!packs.writing(io, number));
    }

    #[test]
    fn a_pack_closed_mid_build_is_held_after_a_crash_before_its_writer_is_done() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        let mut kept = packs.writer(io, 0).unwrap();
        kept.write(io, Address::of(b"   kept"), &store(b"   kept", &[], &Default::default()), false).unwrap();
        let finished = kept.finish(io).unwrap();
        packs.add(io, finished).unwrap();
        let mut closed = packs.writer(io, 0).unwrap();
        closed.write(io, Address::of(b" closed"), &store(b" closed", &[], &Default::default()), false).unwrap();
        let closed = closed.finish(io).unwrap();
        let number = closed.number;
        packs.add_still_writing(io, closed).unwrap();
        assert!(packs.numbers(io).contains(&number));
        drop(packs);
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        assert_eq!(packs.numbers(io).len(), 1, "the table names the closed pack");
        assert!(!packs.numbers(io).contains(&number));
        assert!(packs.held_files(io).iter().any(|path| path.extension().is_some_and(|e| e == "pack")));
        drop(packs);
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        let mut closed = packs.writer(io, 0).unwrap();
        closed.write(io, Address::of(b" closed"), &store(b" closed", &[], &Default::default()), false).unwrap();
        let number = closed.number();
        let finished = closed.finish(io).unwrap();
        packs.add_still_writing(io, finished).unwrap();
        packs.done_writing(io, &[number]).unwrap();
        drop(packs);
        assert!(Packs::open(io, dir.path(), &[]).unwrap().numbers(io).contains(&number), "done_writing left it out");
    }

    #[test]
    fn a_table_write_in_one_tablespace_names_the_runs_of_a_pack_closed_mid_build_in_another() {
        let io = &mut Io::testing();
        let (dir, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let spaces = [(7, other.path().to_path_buf())];
        let packs = Packs::open(io, dir.path(), &spaces).unwrap();
        let mut retired = packs.writer(io, 0).unwrap();
        retired.write(io, Address::of(b"retired"), &store(b"retired", &[], &Default::default()), false).unwrap();
        let retired = retired.finish(io).unwrap();
        let number = retired.number;
        packs.add(io, retired).unwrap();
        let mut closed = packs.writer(io, 7).unwrap();
        closed.write(io, Address::of(b" closed"), &store(b" closed", &[], &Default::default()), false).unwrap();
        let closed = closed.finish(io).unwrap();
        let (closed_number, stem) = (closed.number, closed.path.file_stem().unwrap().to_owned());
        packs.add_still_writing(io, closed).unwrap();
        let forwarded = packs.forward(io, &[]).unwrap();
        drop(packs.retire(io, &[number], forwarded, |_, _| Ok(HashSet::default())).unwrap());
        drop(packs);
        let packs = Packs::open(io, dir.path(), &spaces).unwrap();
        assert_eq!(packs.numbers(io), [closed_number]);
        let held = packs.held_files(io);
        assert!(
            !held.iter().any(|path| path.file_stem() == Some(&stem)),
            "the closed pack's run was left out: {held:?}"
        );
    }

    #[test]
    fn a_replayed_addition_lists_a_pack_again_from_its_directory_the_held_one_or_an_archive() {
        let io = &mut Io::testing();
        let (dir, archive) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let written = |io: &mut Io, packs: &Packs, text: &[u8]| {
            let mut writer = packs.writer(io, 0).unwrap();
            writer.write(io, Address::of(text), &store(text, &[], &Default::default()), false).unwrap();
            writer.finish(io).unwrap()
        };
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        let noted = Arc::new(Mutex::new(Vec::new()));
        let notes = noted.clone();
        packs.set_on_change(Box::new(move |_, noted| {
            if let Noted::Added(number, space, id, ..) = noted {
                notes.lock().push((number, space, id));
            }
            Ok(())
        }));
        let pack = written(io, &packs, b" listed");
        let listed = (pack.number, 0, pack.id);
        packs.add(io, pack).unwrap();
        assert_eq!(*noted.lock(), [listed]);
        let first = listed;
        packs.replay_add(io, first, None).unwrap();
        let crashed = written(io, &packs, b"crashed");
        let crashed = (crashed.number, 0, crashed.id);
        let archived = written(io, &packs, b"archive");
        let archived = (archived.number, 0, archived.id);
        let name = archived.2.file_name("pack");
        std::fs::rename(dir.path().join(&name), archive.path().join(&name)).unwrap();
        std::fs::remove_file(dir.path().join(archived.2.file_name("idx"))).unwrap();
        drop(packs);
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        assert_eq!(packs.numbers(io), [first.0]);
        packs.replay_add(io, listed, None).unwrap();
        packs.replay_add(io, archived, None).unwrap();
        assert!(!packs.numbers(io).contains(&archived.0), "a pack in no directory came back without an archive");
        packs.replay_add(io, crashed, None).unwrap();
        let from = archive.path().to_path_buf();
        let restore = move |name: &str, to: &Path| -> Result<bool> {
            std::fs::copy(from.join(name), to).map(|_| true).map_err(Error::file(Action::Read, to))
        };
        packs.replay_add(io, archived, Some(&restore)).unwrap();
        assert_eq!(packs.numbers(io), [first.0, crashed.0, archived.0]);
        assert!(packs.read(io, &Address::of(b"crashed"), Locator::default()).is_ok());
        drop(packs);
        assert_eq!(Packs::open(io, dir.path(), &[]).unwrap().numbers(io), [first.0, crashed.0, archived.0]);
    }

    #[test]
    fn a_replayed_addition_skips_a_dropped_tablespace_takes_a_collided_held_copy_and_refuses_another_packs_number() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let written = |io: &mut Io, packs: &Packs, text: &[u8]| {
            let mut writer = packs.writer(io, 0).unwrap();
            writer.write(io, Address::of(text), &store(text, &[], &Default::default()), false).unwrap();
            writer.finish(io).unwrap()
        };
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        let noted = Arc::new(Mutex::new(Vec::new()));
        let notes = noted.clone();
        packs.set_on_change(Box::new(move |_, noted| {
            if let Noted::Retired(retired) = noted {
                notes.lock().extend_from_slice(retired);
            }
            Ok(())
        }));
        let pack = written(io, &packs, b"   kept");
        let kept = (pack.number, 0, pack.id);
        packs.add(io, pack).unwrap();
        let pack = written(io, &packs, b"retired");
        let retired = (pack.number, 0, pack.id);
        packs.add(io, pack).unwrap();
        let forwarded = packs.forward(io, &[]).unwrap();
        drop(packs.retire(io, &[retired.0], forwarded, |_, _| Ok(HashSet::default())).unwrap());
        assert_eq!(*noted.lock(), [(retired.0, retired.2)]);
        packs.replay_add(io, (retired.0 + 100, 9, PackId([9; 16])), None).unwrap();
        assert!(packs.replay_add(io, (kept.0, 0, retired.2), None).is_err(), "another pack's number was taken");
        packs.replay_add(io, (retired.0 + 100, 0, kept.2), None).unwrap();
        assert!(!packs.numbers(io).contains(&(retired.0 + 100)), "a listed pack was listed again");
        let pack = written(io, &packs, b"collide");
        let collided = (pack.number, 0, pack.id);
        drop(pack);
        drop(packs);
        let (name, held) = (collided.2.file_name("pack"), dir.path().join(HELD));
        std::fs::create_dir_all(&held).unwrap();
        std::fs::rename(dir.path().join(&name), held.join(format!("{name}.1"))).unwrap();
        std::fs::write(held.join(&name), b"partial").unwrap();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        packs.replay_add(io, collided, None).unwrap();
        assert!(packs.numbers(io).contains(&collided.0));
        assert!(packs.read(io, &Address::of(b"collide"), Locator::default()).is_ok());
        assert!(
            !packs.held_files(io).contains(&held.join(format!("{name}.1"))),
            "a held file put back is still listed"
        );
    }

    #[test]
    fn a_replayed_addition_in_a_tablespace_whose_directory_is_missing_stays_listed_until_it_is_back() {
        let io = &mut Io::testing();
        let (dir, located) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (space, aside) = (located.path().join("space"), located.path().join("aside"));
        std::fs::create_dir(&space).unwrap();
        let spaces = [(7, space.clone())];
        let packs = Packs::open(io, dir.path(), &spaces).unwrap();
        let mut writer = packs.writer(io, 7).unwrap();
        writer.write(io, Address::of(b"  later"), &store(b"  later", &[], &Default::default()), false).unwrap();
        let pack = writer.finish(io).unwrap();
        let added = (pack.number, 7, pack.id);
        drop((pack, packs));
        std::fs::rename(&space, &aside).unwrap();
        let packs = Packs::open(io, dir.path(), &spaces).unwrap();
        packs.replay_add(io, added, None).unwrap();
        assert_eq!(packs.missing_spaces(io), [(7, space.clone())]);
        let mut writer = packs.writer(io, 0).unwrap();
        writer.write(io, Address::of(b"   home"), &store(b"   home", &[], &Default::default()), false).unwrap();
        let finished = writer.finish(io).unwrap();
        packs.add(io, finished).unwrap();
        drop(packs);
        std::fs::rename(&aside, &space).unwrap();
        let packs = Packs::open(io, dir.path(), &spaces).unwrap();
        assert_eq!(packs.pack_reader(io, added.0).map(|pack| pack.id), Some(added.2), "the deferred pack was lost");
    }

    #[test]
    fn locate_answers_no_chunk_a_full_collection_found_dead_until_its_pack_is_retired() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        let mut writer = packs.writer(io, 0).unwrap();
        let (live, dead) = (Address::of(b"   live"), Address::of(b"   dead"));
        let live_at = writer.write(io, live, &store(b"   live", &[], &Default::default()), false).unwrap();
        let dead_at = writer.write(io, dead, &store(b"   dead", &[], &Default::default()), false).unwrap();
        let finished = writer.finish(io).unwrap();
        packs.add(io, finished).unwrap();
        let offsets = packs.offsets(io, &HashSet::from_iter([live_at.pack])).unwrap();
        let mut found = offsets[&live_at.pack].clone();
        found.sort_unstable();
        assert_eq!(found, vec![live_at.offset, dead_at.offset]);
        packs.begin_barrier(io, live_at.pack).unwrap();
        let keep = |io: &mut Io, _| {
            packs.set_dead(io, HashMap::from_iter([(dead_at.pack, vec![dead_at.offset])]));
            Ok(HashSet::default())
        };
        let forwarded = packs.forward(io, &[]).unwrap();
        drop(packs.retire(io, &[], forwarded, keep).unwrap());
        assert_eq!(packs.locate(io, &live).unwrap(), Some(live_at));
        assert_eq!(packs.locate(io, &dead).unwrap(), None);
        assert!(packs.read(io, &dead, dead_at).is_ok(), "a locator a reader holds no longer reads its chunk");
        let forwarded = packs.forward(io, &[]).unwrap();
        drop(packs.retire(io, &[live_at.pack], forwarded, |_, _| Ok(HashSet::default())).unwrap());
        assert!(packs.state.read(io).runtime.dead.is_empty(), "a retired pack's dead chunks outlived it");
    }

    #[test]
    fn a_lookup_by_address_answers_a_copy_a_full_collection_found_dead_only_when_no_other_is_listed() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        let hashed = [&[1u8, 0, 0, 0][..], b"one address, a dead copy and a live one"].concat();
        let address = Address::of(&hashed);
        let (older, older_at) = stamped_pack(io, &packs, &hashed, 1);
        let (_, newer_at) = stamped_pack(io, &packs, &hashed, 2);
        packs.begin_barrier(io, newer_at.pack).unwrap();
        let keep = |io: &mut Io, _| {
            packs.set_dead(io, HashMap::from_iter([(newer_at.pack, vec![newer_at.offset])]));
            Ok(HashSet::default())
        };
        let forwarded = packs.forward(io, &[]).unwrap();
        drop(packs.retire(io, &[], forwarded, keep).unwrap());
        assert_eq!(packs.find(io, &address).unwrap(), Some(older_at));
        assert_eq!(packs.locate(io, &address).unwrap(), Some(older_at));
        assert_eq!(packs.read(io, &address, Locator::default()).unwrap().into_bytes(), older);
        let forwarded = packs.forward(io, &[]).unwrap();
        drop(packs.retire(io, &[older_at.pack], forwarded, |_, _| Ok(HashSet::default())).unwrap());
        assert_eq!(packs.find(io, &address).unwrap(), Some(newer_at));
        assert_eq!(packs.locate(io, &address).unwrap(), None);
    }

    #[test]
    fn a_lookup_by_address_answers_another_tablespaces_live_copy_over_a_dead_one() {
        let io = &mut Io::testing();
        let (dir, elsewhere) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let packs = Packs::open(io, dir.path(), &[(7, elsewhere.path().join("7"))]).unwrap();
        let hashed = [&[1u8, 0, 0, 0][..], b"a dead copy at home and a live one elsewhere"].concat();
        let address = Address::of(&hashed);
        let (_, dead_at) = stamped_pack(io, &packs, &hashed, 1);
        let live = store(&hashed, &[], &vec![crate::trailer::Stamp { txn: 2, tuple: 1 }].into());
        let mut writer = packs.writer(io, 7).unwrap();
        let live_at = writer.write(io, address, &live, true).unwrap();
        let finished = writer.finish(io).unwrap();
        packs.add(io, finished).unwrap();
        packs.begin_barrier(io, live_at.pack).unwrap();
        let keep = |io: &mut Io, _| {
            packs.set_dead(io, HashMap::from_iter([(dead_at.pack, vec![dead_at.offset])]));
            Ok(HashSet::default())
        };
        let forwarded = packs.forward(io, &[]).unwrap();
        drop(packs.retire(io, &[], forwarded, keep).unwrap());
        assert_eq!(packs.find(io, &address).unwrap(), Some(live_at));
        assert_eq!(packs.locate(io, &address).unwrap(), Some(live_at));
        assert_eq!(packs.read(io, &address, Locator::default()).unwrap().into_bytes(), live);
    }

    #[test]
    fn each_pack_added_appends_one_record_to_the_table_and_the_runs_file() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        one_chunk_pack(io, &packs, "first");
        let (table, runs) = (dir.path().join(TABLE), dir.path().join(RUNS));
        let (table_before, runs_before) = (std::fs::read(&table).unwrap(), std::fs::read(&runs).unwrap());
        for i in 0..10 {
            one_chunk_pack(io, &packs, &format!("more {i}"));
        }
        let (table_after, runs_after) = (std::fs::read(&table).unwrap(), std::fs::read(&runs).unwrap());
        assert!(table_after.starts_with(&table_before) && runs_after.starts_with(&runs_before));
        assert_eq!(table_after.len() - table_before.len(), 10 * (4 + 1 + ENTRY + 8));
        assert!(!previous(&table).exists() && !previous(&runs).exists());
        drop(packs);
        assert_eq!(Packs::open(io, dir.path(), &[]).unwrap().numbers(io).len(), 11);
    }

    #[test]
    fn a_table_a_crash_cut_short_mid_record_lists_the_packs_before_it_and_holds_the_rest() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        let (kept, _, at) = one_chunk_pack(io, &packs, "kept");
        one_chunk_pack(io, &packs, "torn");
        drop(packs);
        let table = dir.path().join(TABLE);
        let bytes = std::fs::read(&table).unwrap();
        std::fs::write(&table, &bytes[..bytes.len() - 5]).unwrap();
        let reopened = Packs::open(io, dir.path(), &[]).unwrap();
        assert_eq!(reopened.numbers(io), vec![at.pack]);
        assert!(reopened.read(io, &kept, at).is_ok());
        let pack = |path: &PathBuf| path.extension().is_some_and(|extension| extension == "pack");
        assert_eq!(reopened.held_files(io).iter().filter(|path| pack(path)).count(), 1);
    }

    #[test]
    fn a_retirements_table_record_holds_up_no_read_and_a_locate_until_the_retirement_is_done() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let packs = Arc::new(Packs::open(io, dir.path(), &[]).unwrap());
        let (address, stored, old) = one_chunk_pack(io, &packs, "retiring");
        packs.begin_barrier(io, old.pack).unwrap();
        let locating: Arc<Mutex<Option<crate::thread::Joining<Option<Locator>>>>> = Arc::default();
        let (inside, slot) = (packs.clone(), locating.clone());
        crate::file::APPEND_HOOKS.lock(io).push((
            dir.path().join(TABLE),
            Box::new(move |_: &mut crate::thread::Held| {
                let io = &mut Io::testing();
                assert_eq!(inside.current(io, &[old]).unwrap(), None);
                assert_eq!(inside.read(io, &address, old).unwrap().into_bytes(), stored);
                let locator = inside.clone();
                let thread = crate::thread::spawn("locate", crate::stop::Stop::new(), move |io| {
                    locator.locate(io, &address).unwrap()
                })
                .unwrap();
                std::thread::sleep(std::time::Duration::from_millis(100));
                assert!(!thread.is_finished(), "a locate answered during a retirement's table record");
                *slot.lock() = Some(thread);
            }),
        ));
        let forwarded = packs.forward(io, &[]).unwrap();
        drop(packs.retire(io, &[old.pack], forwarded, |_, _| Ok(HashSet::default())).unwrap());
        let thread = locating.lock().take().unwrap();
        assert_eq!(thread.join(io).unwrap(), None);
    }

    #[test]
    fn a_retirement_a_crash_stopped_after_its_records_leaves_the_pack_retired_and_its_chunks_forwarded() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        let (address, stored, old) = one_chunk_pack(io, &packs, "forwarded");
        let (_, _, copy) = one_chunk_pack(io, &packs, "forwarded");
        packs.forward(io, &[(old, copy)]).unwrap();
        let name = packs.pack_reader(io, old.pack).unwrap().id.file_name("idx");
        {
            let mut lists = packs.lists.lock(io).unwrap();
            let (tails, io) = lists.split();
            let (table, runs) = tails.ends();
            let end = append(io, runs.remove(&0).unwrap(), &runs_removed(&[name])).unwrap();
            runs.insert(0, end);
            *table = Some(append(io, table.take().unwrap(), &table_retired(&[old.pack])).unwrap());
        }
        drop(packs);
        let reopened = Packs::open(io, dir.path(), &[]).unwrap();
        assert!(!reopened.numbers(io).contains(&old.pack));
        assert_eq!(reopened.forwarded(io, old), Some(copy));
        assert_eq!(reopened.read(io, &address, old).unwrap().into_bytes(), stored);
        drop(reopened);
        let checked = check(io, dir.path(), &[], &[], &SyncedLists::new(), 1);
        assert!(checked.found.is_empty(), "{:?}", checked.found);
    }

    #[test]
    fn adds_and_retirements_that_race_leave_the_table_file_as_the_state_has_it() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let packs = Arc::new(Packs::open(io, dir.path(), &[]).unwrap());
        let olds: Vec<Locator> = (0..20).map(|i| one_chunk_pack(io, &packs, &format!("old {i}")).2).collect();
        let retiring = packs.clone();
        let retirer = crate::thread::spawn("test", crate::stop::Stop::new(), move |io| {
            for old in olds {
                let forwarded = retiring.forward(io, &[]).unwrap();
                drop(retiring.retire(io, &[old.pack], forwarded, |_, _| Ok(HashSet::default())).unwrap());
            }
        })
        .unwrap();
        for i in 0..20 {
            one_chunk_pack(io, &packs, &format!("new {i}"));
        }
        retirer.join(io).unwrap();
        let in_memory = {
            let state = packs.state.read(io);
            table_bytes(state.listed.added, &state.entries(|_| true))
        };
        assert_eq!(read_table(io, &dir.path().join(TABLE)).unwrap().unwrap().0, in_memory);
        drop(packs);
        assert_eq!(Packs::open(io, dir.path(), &[]).unwrap().numbers(io).len(), 20);
    }

    /// retired_and_deleted retires the first of two one-chunk packs, forwarding its chunk to the second, and deletes
    /// its files as a collection does once no reader holds them, after the table's file was last written whole and one
    /// more pack was added, returning the retired chunk's address, bytes, and locator, and where that added pack's record
    /// begins.
    fn retired_and_deleted(io: &mut Io, dir: &Path) -> (Address, Vec<u8>, Locator, u64, PackId) {
        let packs = Packs::open(io, dir, &[]).unwrap();
        let (address, stored, old) = one_chunk_pack(io, &packs, "retired");
        let (_, _, copy) = one_chunk_pack(io, &packs, "retired");
        packs.compact_lists(io).unwrap();
        let added = packs.lists.lock(io).unwrap().ends().0.as_ref().unwrap().end();
        one_chunk_pack(io, &packs, "after");
        packs.forward(io, &[(old, copy)]).unwrap();
        let forwarded = packs.forward(io, &[]).unwrap();
        let retired = packs.retire(io, &[old.pack], forwarded, |_, _| Ok(HashSet::default())).unwrap();
        let files: Vec<PathBuf> = (retired.packs.iter().map(|pack| pack.path().to_path_buf()))
            .chain(retired.runs.iter().map(|run| run.path().to_path_buf()))
            .collect();
        let id = retired.packs[0].id;
        drop((retired, packs));
        for file in files {
            std::fs::remove_file(file).unwrap();
        }
        (address, stored, old, added, id)
    }

    #[test]
    fn a_table_whose_first_record_is_damaged_is_refused_naming_it_since_nothing_restores_a_whole_write() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        retired_and_deleted(io, dir.path());
        let path = dir.path().join(TABLE);
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[b"DGRECS01".len() + 6] ^= 0xff;
        std::fs::write(&path, &bytes).unwrap();
        let refused = Packs::open(io, dir.path(), &[]).err().unwrap();
        assert!(matches!(&refused, Error::Damaged { path: named, .. } if *named == path), "{refused:?}");
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }

    #[test]
    fn a_table_damaged_before_a_retirements_record_keeps_its_records_before_the_damage_and_the_wal_restores_the_rest() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let (address, stored, old, added, id) = retired_and_deleted(io, dir.path());
        let path = dir.path().join(TABLE);
        let (table, ..) = read_table(io, &path).unwrap().unwrap();
        let after = *parse_table(&table).unwrap().1.last().unwrap();
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[added as usize + 6] ^= 0xff;
        std::fs::write(&path, &bytes).unwrap();
        let checked = check(io, dir.path(), &[], &[], &SyncedLists::new(), 1);
        let kept = format!("{} is damaged at offset {added}", path.display());
        assert!(checked.found.iter().any(|found| found.contains(&kept)), "{:?}", checked.found);
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        let pending = Pending { adds: vec![after], retired: vec![(old.pack, id)] };
        let reopened = Packs::open_held(io, dir.path(), &[], Vec::new(), &pending, &SyncedLists::new()).unwrap();
        reopened.check_restored(io).unwrap();
        assert!(!reopened.numbers(io).contains(&old.pack) && reopened.numbers(io).contains(&after.0));
        assert_eq!(reopened.read(io, &address, old).unwrap().into_bytes(), stored);
        assert!(reopened.take_fallbacks(io).contains(&(path.clone(), Fallback::Kept(added))));
        assert!(dir.path().join("table.damaged").exists());
    }

    #[test]
    fn a_compaction_asked_for_during_a_changes_note_waits_for_the_changes_records() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let packs = Arc::new(Packs::open(io, dir.path(), &[]).unwrap());
        let (to_compactor, noted) = std::sync::mpsc::channel::<()>();
        let (to_note, compacted) = std::sync::mpsc::channel::<()>();
        let (armed, rounds) =
            (Arc::new(std::sync::atomic::AtomicBool::new(false)), Arc::new(std::sync::atomic::AtomicUsize::new(0)));
        let compacted = Arc::new(Mutex::new(compacted));
        let (to_compactor, waiting, arming) = (Mutex::new(to_compactor), compacted.clone(), armed.clone());
        packs.set_on_change(Box::new(move |_, _| {
            if arming.load(Ordering::Acquire) {
                to_compactor.lock().send(()).unwrap();
                waiting.lock().recv_timeout(std::time::Duration::from_millis(200)).ok();
            }
            Ok(())
        }));
        let (compacting, counted) = (Arc::downgrade(&packs), rounds.clone());
        let compactor = crate::thread::spawn("test", crate::stop::Stop::new(), move |io| {
            for () in noted {
                compacting.upgrade().unwrap().compact_lists(io).unwrap();
                counted.fetch_add(1, Ordering::AcqRel);
                to_note.send(()).unwrap();
            }
        })
        .unwrap();
        let records = |io: &mut Io, round: usize| {
            while rounds.load(Ordering::Acquire) < round {
                std::thread::yield_now();
            }
            while compacted.lock().try_recv().is_ok() {}
            read_appended(io, &dir.path().join(TABLE)).unwrap().unwrap().records.len()
        };
        armed.store(true, Ordering::Release);
        let (_, _, old) = one_chunk_pack(io, &packs, "noted");
        assert_eq!(records(io, 1), 1);
        let forwarded = packs.forward(io, &[]).unwrap();
        drop(packs.retire(io, &[old.pack], forwarded, |_, _| Ok(HashSet::default())).unwrap());
        assert_eq!(records(io, 2), 1);
        drop(packs);
        compactor.join(io).unwrap();
    }

    /// deferred_pack writes a pack of one chunk and adds it as a statement's writer does, returning its locator.
    fn deferred_pack(io: &mut Io, packs: &Packs, text: &str) -> Locator {
        let hashed = [&[1u8, 0, 0, 0][..], text.as_bytes()].concat();
        let (address, stored) = (Address::of(&hashed), store(&hashed, &[], &Default::default()));
        let mut writer = packs.writer(io, 0).unwrap();
        let locator = writer.write(io, address, &stored, false).unwrap();
        let finished = writer.finish(io).unwrap();
        packs.add_deferred(io, finished).unwrap();
        locator
    }

    /// on_disk returns the numbers of the packs the pack table's file lists.
    fn on_disk(io: &mut Io, dir: &Path) -> Vec<u32> {
        let (table, ..) = read_table(io, &dir.join(TABLE)).unwrap().unwrap();
        parse_table(&table).unwrap().1.into_iter().map(|(number, ..)| number).collect()
    }

    #[test]
    fn a_deferred_pack_is_read_at_once_and_listed_with_the_next_change() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        packs.set_on_change(Box::new(|_, _| Ok(())));
        let deferred = deferred_pack(io, &packs, "deferred");
        assert!(packs.pack_reader(io, deferred.pack).is_some());
        assert_eq!(on_disk(io, dir.path()), Vec::<u32>::new());
        let writer = packs.writer(io, 0).unwrap();
        packs.abandon(io, writer).unwrap();
        assert_eq!(on_disk(io, dir.path()), Vec::<u32>::new());
        let (_, _, listed) = one_chunk_pack(io, &packs, "listed");
        assert_eq!(on_disk(io, dir.path()), vec![deferred.pack, listed.pack]);
        let copy = deferred_pack(io, &packs, "copy");
        packs.forward(io, &[(listed, copy)]).unwrap();
        assert_eq!(on_disk(io, dir.path()), vec![deferred.pack, listed.pack, copy.pack]);
        let more: Vec<u32> = (0..=DEFERRED).map(|i| deferred_pack(io, &packs, &format!("more {i}")).pack).collect();
        assert_eq!(on_disk(io, dir.path()).len(), 3 + more.len());
        drop(packs);
        let reopened = Packs::open(io, dir.path(), &[]).unwrap();
        assert_eq!(reopened.numbers(io).len(), 3 + more.len());
    }

    #[test]
    fn a_deferred_add_of_packs_whose_adds_go_unnoted_lists_the_pack_at_once() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        let deferred = deferred_pack(io, &packs, "unnoted");
        assert_eq!(on_disk(io, dir.path()), vec![deferred.pack]);
    }

    #[test]
    fn a_pack_the_wal_adds_at_a_number_the_table_gives_another_pack_fails_the_open_and_is_a_finding() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        let (_, _, listed) = one_chunk_pack(io, &packs, "listed");
        let added = (listed.pack, DEFAULT_SPACE, PackId::new());
        assert!(packs.replay_add(io, added, None).is_err());
        drop(packs);
        let found = check(io, dir.path(), &[], &[added], &SyncedLists::new(), 1).found;
        let line =
            format!("the WAL adds pack {} as number {}, which the table gives", added.2.file_name("pack"), added.0);
        assert!(found.iter().any(|found| found.starts_with(&line)), "{found:?}");
    }

    #[test]
    fn a_pack_the_wal_adds_that_is_held_is_settled_at_the_next_open() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        packs.set_on_change(Box::new(|_, _| Ok(())));
        let deferred = deferred_pack(io, &packs, "held");
        let id = packs.pack_reader(io, deferred.pack).unwrap().id;
        drop(packs);
        let name = id.file_name("pack");
        std::fs::create_dir(dir.path().join(HELD)).unwrap();
        std::fs::rename(dir.path().join(&name), dir.path().join(HELD).join(&name)).unwrap();
        let checked = check(io, dir.path(), &[], &[(deferred.pack, DEFAULT_SPACE, id)], &SyncedLists::new(), 1);
        assert!(checked.found.is_empty(), "{:?}", checked.found);
        let line = format!("pack {} is held, which the next open lists again", dir.path().join(&name).display());
        assert!(checked.settled.contains(&line), "{:?}", checked.settled);
    }

    #[test]
    fn a_forwarding_file_whose_middle_record_has_a_damaged_count_keeps_the_records_before_it_rather_than_cut_there() {
        let io = &mut Io::testing();
        let entry = |n: u64| ((n as u32, n), Locator { pack: n as u32 + 1, offset: n * 3, len: 7 });
        let records = [forwarding_record(&[entry(1)]), forwarding_record(&[entry(2)]), forwarding_record(&[entry(3)])];
        let mut file = forwarding_file(&records);
        let second = GENERATION_HEADER + records[0].len();
        file[second..second + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FORWARDING);
        std::fs::write(&path, &file).unwrap();
        let (_, entries, _, end, damage) = forwarding_entries(io, &path).unwrap().unwrap();
        assert_eq!((entries, end, damage), (vec![entry(1)], None, Some((second as u64, vec![entry(3)]))));
    }

    #[test]
    fn a_large_forwarding_record_damaged_at_its_start_is_unclear_without_hashing_without_end() {
        let io = &mut Io::testing();
        let entry = ((1000, 1000), Locator { pack: 1000, offset: 1000, len: 1000 });
        let mut file = [forwarding_record(&vec![entry; 1 << 20]), forwarding_record(&[entry])].concat();
        file[5] ^= 0xff;
        assert!(matches!(entries_of(io, &file), Ok((entries, 0, None)) if entries.is_empty()));
    }

    #[test]
    fn a_large_last_forwarding_record_cut_short_keeps_the_records_before_it_and_the_file_as_it_was() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        drop(Packs::open(io, dir.path(), &[]).unwrap());
        let kept = ((7, 7), Locator { pack: 8, offset: 8, len: 8 });
        let entry = ((1000, 1000), Locator { pack: 1000, offset: 1000, len: 1000 });
        let first = forwarding_record(&[kept]);
        let whole = forwarding_file(&[first.clone(), forwarding_record(&vec![entry; 1 << 20])]);
        let path = dir.path().join(FORWARDING);
        std::fs::write(&path, &whole[..whole.len() - 100]).unwrap();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        assert_eq!(packs.forwarding_entries(io), vec![(7, 7)]);
        assert!(packs.take_fallbacks(io).contains(&(path.clone(), Fallback::Unclear)));
        assert_eq!(std::fs::read(&path).unwrap()[GENERATION_HEADER..], first);
        assert_eq!(std::fs::read(dir.path().join("forwarding.damaged")).unwrap(), &whole[..whole.len() - 100]);
        assert!(!previous(&path).exists());
    }

    #[test]
    fn a_large_forwarding_record_damaged_at_its_start_keeps_the_previous_generations_entries() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        drop(Packs::open(io, dir.path(), &[]).unwrap());
        let older = ((7, 7), Locator { pack: 8, offset: 8, len: 8 });
        let entry = ((1000, 1000), Locator { pack: 1000, offset: 1000, len: 1000 });
        let path = dir.path().join(FORWARDING);
        std::fs::write(previous(&path), forwarding_file(&[forwarding_record(&[older])])).unwrap();
        let mut damaged = forwarding_file(&[forwarding_record(&vec![entry; 1 << 20]), forwarding_record(&[entry])]);
        damaged[GENERATION_HEADER + 5] ^= 0xff;
        std::fs::write(&path, &damaged).unwrap();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        assert_eq!(packs.forwarding_entries(io), vec![(7, 7)]);
        assert!(packs.take_fallbacks(io).contains(&(path.clone(), Fallback::Unclear)));
        assert_eq!(std::fs::read(dir.path().join("forwarding.damaged")).unwrap(), damaged);
        drop(packs);
        assert_eq!(Packs::open(io, dir.path(), &[]).unwrap().forwarding_entries(io), vec![(7, 7)]);
    }

    #[test]
    fn a_retirement_refuses_a_forward_from_a_pack_it_does_not_name() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        let hashed = [&[1u8, 0, 0, 0][..], b"forwarded"].concat();
        let ((_, at), (_, copy)) = (stamped_pack(io, &packs, &hashed, 1), stamped_pack(io, &packs, &hashed, 1));
        let (_, other) = stamped_pack(io, &packs, &hashed, 2);
        let forwarded = packs.forward(io, &[(at, copy)]).unwrap();
        assert!(matches!(
            packs.retire(io, &[other.pack], forwarded, |_, _| Ok(HashSet::default())),
            Err(Error::Corrupt(_))
        ));
        assert!(packs.pack_reader(io, other.pack).is_some());
    }

    #[test]
    fn a_retirement_refuses_another_repositorys_forwards() {
        let io = &mut Io::testing();
        let (dir, other_dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (packs, other) =
            (Packs::open(io, dir.path(), &[]).unwrap(), Packs::open(io, other_dir.path(), &[]).unwrap());
        let hashed = [&[1u8, 0, 0, 0][..], b"forwarded"].concat();
        let (_, retiring) = stamped_pack(io, &other, &hashed, 1);
        let forwarded = packs.forward(io, &[]).unwrap();
        assert!(matches!(
            other.retire(io, &[retiring.pack], forwarded, |_, _| Ok(HashSet::default())),
            Err(Error::Corrupt(_))
        ));
        assert!(packs.forward(io, &[]).unwrap().join(other.forward(io, &[]).unwrap()).is_err());
        assert!(other.pack_reader(io, retiring.pack).is_some());
    }

    #[test]
    fn a_deferred_add_on_another_packs_note_is_refused() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        packs.set_on_change(Box::new(|_, _| Ok(())));
        let pack = |io: &mut Io, text: &str| {
            let hashed = [&[1u8, 0, 0, 0][..], text.as_bytes()].concat();
            let (address, stored) = (Address::of(&hashed), store(&hashed, &[], &Default::default()));
            let mut writer = packs.writer(io, 0).unwrap();
            writer.write(io, address, &stored, false).unwrap();
            writer.finish(io).unwrap()
        };
        let (noted, other) = (pack(io, "noted"), pack(io, "other"));
        let mut lists = packs.lists.lock(io).unwrap();
        let dir = noted.path.parent().unwrap();
        let logged = packs.note(&mut lists, Noted::Added(noted.number, 0, noted.id, dir, true)).unwrap().unwrap();
        let number = other.number;
        assert!(matches!(packs.add_as(&mut lists, other, Listing::Deferred(logged)), Err(Error::Corrupt(_))));
        assert!(packs.pack_reader(lists.io(), number).is_none());
    }

    #[cfg(feature = "trace")]
    #[test]
    fn a_pack_s_writing_adding_forwarding_and_retirement_are_traced_in_order() {
        let io = &mut Io::testing();
        use crate::trace::{Event, take};
        let dir = tempfile::tempdir().unwrap();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        let (address, _, old) = one_chunk_pack(io, &packs, "traced");
        let (_, _, copy) = one_chunk_pack(io, &packs, "traced");
        let id = packs.pack_reader(io, old.pack).unwrap().id;
        let forwarded = packs.forward(io, &[(old, copy)]).unwrap();
        drop(packs.retire(io, &[old.pack], forwarded, |_, _| Ok(HashSet::default())).unwrap());
        let written = |locator: Locator| {
            let names = Some(Vec::new());
            [
                Event::PackOpened { pack: locator.pack },
                Event::ChunkWritten { address, locator, names },
                Event::PackSynced { pack: locator.pack },
                Event::PackAdded { pack: locator.pack },
                Event::ListRecorded { pack: locator.pack },
            ]
        };
        let mut expected: Vec<Event> = written(old).into_iter().chain(written(copy)).collect();
        expected.push(Event::Forwarded { moves: vec![(old, copy)] });
        expected.push(Event::Retired { packs: vec![(old.pack, id)] });
        assert_eq!(take(packs.id()), expected);
        let mut writer = packs.writer(io, 0).unwrap();
        let hashed = [&[1u8, 0, 0, 0][..], b"refused"].concat();
        let locator = writer.write(io, Address::of(&hashed), &store(&hashed, &[], &Default::default()), false).unwrap();
        let pack = writer.finish(io).unwrap();
        packs.done_writing(io, &[pack.number]).unwrap();
        assert!(packs.add(io, pack).is_err());
        let refused = take(packs.id());
        assert!(!refused.iter().any(|event| matches!(event, Event::PackAdded { .. })), "{refused:?}");
        assert_eq!(refused.last(), Some(&Event::PackSynced { pack: locator.pack }));
    }

    #[cfg(feature = "sim")]
    #[test]
    fn the_state_check_finds_a_pack_both_listed_and_retired_and_a_list_file_cut_short_of_the_lists() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        let (_, _, old) = one_chunk_pack(io, &packs, "moved");
        let (_, _, copy) = one_chunk_pack(io, &packs, "moved");
        packs.forward(io, &[(old, copy)]).unwrap();
        let forwarded = packs.forward(io, &[]).unwrap();
        drop(packs.retire(io, &[old.pack], forwarded, |_, _| Ok(HashSet::default())).unwrap());
        assert_eq!(packs.check_state(io).unwrap(), Vec::<String>::new());
        packs.state.write(io).listed.retired.insert(copy.pack);
        let found = packs.check_state(io).unwrap();
        assert!(found.iter().any(|line| line.contains("both listed and retired")), "{found:?}");
        packs.state.write(io).listed.retired.remove(&copy.pack);
        let table = dir.path().join(TABLE);
        let len = std::fs::metadata(&table).unwrap().len();
        std::fs::OpenOptions::new().write(true).open(&table).unwrap().set_len(len - 1).unwrap();
        let found = packs.check_state(io).unwrap();
        assert!(found.iter().any(|line| line.contains("short of where its next record goes")), "{found:?}");
    }

    #[test]
    fn a_process_that_changes_no_file_reads_a_pack_the_wal_adds_under_the_wal_s_number() {
        let io = &mut Io::testing();
        let name = "packs::tests::a_process_that_changes_no_file_reads_a_pack_the_wal_adds_under_the_wal_s_number";
        if let Some(dir) = std::env::var_os("DOLTGRUST_PACKS_READ_ONLY_DIR") {
            let dir = Path::new(&dir);
            let read = |name: &str| std::fs::read_to_string(dir.join(name)).unwrap().trim().parse::<u32>().unwrap();
            let id =
                PackReader::open(io, &dir.join(std::fs::read_to_string(dir.join("pack")).unwrap().trim())).unwrap().id;
            let (number, offset, len) = (read("number"), read("offset"), read("len"));
            crate::file::set_read_only();
            let packs = Packs::open_held(
                io,
                dir,
                &[],
                Vec::new(),
                &Pending { adds: vec![(number, 0, id)], ..Pending::default() },
                &SyncedLists::new(),
            )
            .unwrap();
            let hashed = [&[1u8, 0, 0, 0][..], b"pending"].concat();
            let stored = store(&hashed, &[], &Default::default());
            let address = Address::of(&hashed);
            assert_eq!(
                packs.read(io, &address, Locator { pack: number, offset: offset as u64, len }).unwrap().into_bytes(),
                stored
            );
            assert!(packs.state.read(io).runtime.borrowed.contains_key(&number), "borrowed under another number");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        drop(one_chunk_pack(io, &packs, "listed"));
        let hashed = [&[1u8, 0, 0, 0][..], b"pending"].concat();
        let mut writer = packs.writer(io, 0).unwrap();
        let locator = writer.write(io, Address::of(&hashed), &store(&hashed, &[], &Default::default()), false).unwrap();
        let pack = writer.finish(io).unwrap();
        let write = |name: &str, text: String| std::fs::write(dir.path().join(name), text).unwrap();
        write("pack", pack.path.file_name().unwrap().to_string_lossy().into_owned());
        write("number", pack.number.to_string());
        write("offset", locator.offset.to_string());
        write("len", locator.len.to_string());
        drop(packs);
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([name, "--exact", "--nocapture"])
            .env("DOLTGRUST_PACKS_READ_ONLY_DIR", dir.path())
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&output.stdout) + String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success() && said.contains("1 passed"), "{said}");
    }

    #[test]
    fn clean_runs_are_the_listed_runs_whose_every_pack_is_in_the_set() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        for i in 0..12 {
            one_chunk_pack(io, &packs, &format!("clean {i}"));
        }
        while packs.merge_runs(io).unwrap() {}
        std::fs::write(dir.path().join("unlisted.idx"), b"a run the table doesn't list").unwrap();
        let covers = packs.state.read(io).listed.covers.clone();
        let (merged, covered) = covers.iter().find(|(_, covered)| covered.len() > 1).unwrap();
        let every: BTreeSet<u32> = packs.numbers(io).into_iter().collect();
        let listed: BTreeSet<PathBuf> = covers.keys().cloned().collect();
        assert_eq!(packs.clean_runs(io, &every), listed);
        let missing: BTreeSet<u32> = every.iter().copied().filter(|pack| *pack != covered[0]).collect();
        let clean = packs.clean_runs(io, &missing);
        assert!(!clean.contains(merged) && !clean.contains(&dir.path().join("unlisted.idx")));
    }

    #[test]
    fn a_scrub_of_runs_rewrites_a_run_covering_a_retired_pack_to_name_only_listed_packs() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        let chunks: Vec<_> = (0..12).map(|i| one_chunk_pack(io, &packs, &format!("scrubbed {i}"))).collect();
        while packs.merge_runs(io).unwrap() {}
        let covers = packs.state.read(io).listed.covers.clone();
        let (run, covered) = covers.iter().find(|(_, covered)| covered.len() > 1).unwrap();
        let (gone, kept) = (covered[0], covered[1]);
        let forwarded = packs.forward(io, &[]).unwrap();
        drop(packs.retire(io, &[gone], forwarded, |_, _| Ok(HashSet::default())).unwrap());
        assert!(packs.state.read(io).listed.covers.contains_key(run));
        packs.scrub_runs(io).unwrap();
        let covers = packs.state.read(io).listed.covers.clone();
        assert!(!covers.contains_key(run) && !run.exists());
        assert!(covers.values().all(|covered| !covered.contains(&gone)));
        assert!(covers.values().any(|covered| covered.contains(&kept)));
        let (address, _, locator) = chunks.iter().find(|(_, _, locator)| locator.pack == kept).unwrap();
        assert_eq!(packs.locate(io, address).unwrap(), Some(*locator));
        let reopened = Packs::open(io, dir.path(), &[]).unwrap();
        assert!(reopened.state.read(io).listed.covers.values().all(|covered| !covered.contains(&gone)));
    }

    #[test]
    fn a_pack_restored_from_an_archive_with_a_damaged_address_table_entry_is_never_indexed_under_it() {
        let io = &mut Io::testing();
        let (dir, archive) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        let mut writer = packs.writer(io, 0).unwrap();
        for text in [&b"archived"[..], b"restored"] {
            writer.write(io, Address::of(text), &store(text, &[], &Default::default()), false).unwrap();
        }
        let pack = writer.finish(io).unwrap();
        let added = (pack.number, 0, pack.id);
        let name = pack.id.file_name("pack");
        drop(pack);
        drop(packs);
        let mut bytes = std::fs::read(dir.path().join(&name)).unwrap();
        let footer = bytes.len() - 56;
        let at = u64::from_le_bytes(bytes[footer + 24..footer + 32].try_into().unwrap()) as usize + 8;
        let first = Address(bytes[at..at + 32].try_into().unwrap());
        bytes[at] ^= 1;
        let damaged = Address(bytes[at..at + 32].try_into().unwrap());
        std::fs::write(archive.path().join(&name), &bytes).unwrap();
        std::fs::remove_file(dir.path().join(&name)).unwrap();
        std::fs::remove_file(dir.path().join(added.2.file_name("idx"))).unwrap();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        let from = archive.path().to_path_buf();
        let restore = move |name: &str, to: &Path| -> Result<bool> {
            std::fs::copy(from.join(name), to).map(|_| true).map_err(Error::file(Action::Read, to))
        };
        packs.replay_add(io, added, Some(&restore)).unwrap();
        assert!(packs.numbers(io).contains(&added.0));
        let warned = packs.take_unverified(io);
        assert!(warned.iter().any(|line| line.contains(&name) && line.contains("address table block")), "{warned:?}");
        assert_eq!(packs.find(io, &damaged).unwrap(), None, "a damaged table entry's address was indexed");
        assert_eq!(packs.find(io, &first).unwrap(), None, "an entry of a damaged table block was indexed");
    }
    #[test]
    fn a_run_entry_its_packs_address_table_does_not_give_and_a_table_entry_no_run_names_are_found_by_address() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        let (address, _, locator) = one_chunk_pack(io, &packs, "misplaced");
        assert!(check(io, dir.path(), &[], &[], &SyncedLists::new(), 1).found.is_empty());
        let wrong = Locator { len: locator.len - 1, ..locator };
        let run = Run::write(io, &dir.path().join(PackId::new().file_name("idx")), &[(address, wrong)]).unwrap();
        let path = run.path().display().to_string();
        let mut state = packs.state.write(io);
        let index = state.listed.indexes.entry(0).or_default();
        *index = AddressIndex::default();
        index.add(run);
        drop(state);
        packs.write_runs(&mut packs.lists.lock(io).unwrap(), 0).unwrap();
        let found = check(io, dir.path(), &[], &[], &SyncedLists::new(), 1).found;
        let misplaced =
            format!("chunk {address} of run {path} lies at offset {} for {} bytes", wrong.offset, wrong.len);
        assert!(found.iter().any(|line| line.starts_with(&misplaced)), "{found:#?}");
        let missed =
            format!("pack number {} holds 1 chunks no address-index run names, such as {address}", locator.pack);
        assert!(found.iter().any(|line| line.starts_with(&missed)), "{found:#?}");
    }
    #[test]
    fn two_writes_of_an_address_with_other_stamps_in_one_pack_each_read_back_by_locator_and_the_address_names_neither()
    {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        let hashed = [&[1u8, 0, 0, 0][..], b"one leaf, two writes"].concat();
        let address = Address::of(&hashed);
        let stamped = |txn: u64| {
            let mut stamp = vec![0; crate::trailer::STAMP_LEN];
            stamp[..8].copy_from_slice(&txn.to_le_bytes());
            store(&hashed, &[], &vec![crate::trailer::Stamp::read(&stamp)].into())
        };
        let (earlier, folded) = (stamped(0), stamped(200));
        let mut writer = packs.writer(io, 0).unwrap();
        let at_earlier = writer.write(io, address, &earlier, true).unwrap();
        let at_folded = writer.write(io, address, &folded, true).unwrap();
        let finished = writer.finish(io).unwrap();
        packs.add(io, finished).unwrap();
        let reads = |io: &mut Io, packs: &Packs| {
            assert_eq!(packs.read(io, &address, at_earlier).unwrap().into_bytes(), earlier);
            assert_eq!(packs.read(io, &address, at_folded).unwrap().into_bytes(), folded);
            assert!(packs.locate(io, &address).is_err());
            assert!(packs.read(io, &address, Locator::default()).is_err());
        };
        reads(io, &packs);
        drop(packs);
        let opened = Packs::open(io, dir.path(), &[]).unwrap();
        reads(io, &opened);
        let checked = check(io, dir.path(), &[], &[], &SyncedLists::new(), 1);
        assert!(checked.found.is_empty());
        assert!(checked.read_named(io, &address, Locator::default()).is_err());
        assert_eq!(
            checked.read_named(io, &address, at_folded).unwrap().map(|(at, chunk)| (at, chunk.into_bytes())),
            Some((at_folded, folded.clone()))
        );
    }

    #[test]
    fn a_run_rebuilt_over_a_damaged_address_table_block_stays_off_disk_until_an_open_finds_the_pack_whole() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        let (address, _, locator) = one_chunk_pack(io, &packs, "rebuilt");
        drop(packs);
        let mut files = file_names(io, dir.path()).unwrap();
        files.retain(|name| name.ends_with(".pack"));
        let pack = dir.path().join(&files[0]);
        let idx = pack.with_extension("idx");
        std::fs::remove_file(&idx).unwrap();
        let mut bytes = std::fs::read(&pack).unwrap();
        let footer = bytes.len() - 56;
        let at = u64::from_le_bytes(bytes[footer + 24..footer + 32].try_into().unwrap()) as usize + 8;
        bytes[at] ^= 1;
        std::fs::write(&pack, &bytes).unwrap();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        assert!(!idx.exists(), "a run rebuilt over a damaged address table block was written");
        assert_eq!(packs.find(io, &address).unwrap(), None);
        drop(packs);
        bytes[at] ^= 1;
        std::fs::write(&pack, &bytes).unwrap();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        assert_eq!(packs.find(io, &address).unwrap(), Some(locator));
        assert!(idx.exists());
        drop(packs);
        assert!(check(io, dir.path(), &[], &[], &SyncedLists::new(), 1).found.is_empty());
    }

    #[test]
    fn a_read_of_a_chunk_a_rebuilt_run_left_out_with_its_damaged_table_block_names_the_pack_and_the_block() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        let (address, _, locator) = one_chunk_pack(io, &packs, "unindexed");
        let path = packs.pack_reader(io, locator.pack).unwrap().path().to_path_buf();
        drop(packs);
        let run = path.with_extension("idx").file_name().unwrap().to_string_lossy().into_owned();
        let names = String::from_utf8(read_runs(io, &dir.path().join(RUNS)).unwrap().unwrap().0).unwrap();
        let left: Vec<&str> = names.lines().filter(|line| !line.starts_with(&run)).collect();
        write_kept(
            io,
            &dir.path().join(RUNS),
            left.join(
                "
",
            )
            .as_bytes(),
        )
        .unwrap();
        std::fs::remove_file(path.with_extension("idx")).unwrap();
        let mut bytes = std::fs::read(&path).unwrap();
        let footer = bytes.len() - 56;
        let at = u64::from_le_bytes(bytes[footer + 24..footer + 32].try_into().unwrap()) + 8;
        bytes[at as usize] ^= 1;
        std::fs::write(&path, bytes).unwrap();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        let read = packs.read(io, &address, Locator::default());
        let named = |message: &String| message.contains(&path.display().to_string());
        assert!(
            matches!(&read, Err(Error::Damaged { path: from, offset, message }) if *from == path && *offset == at && named(message)),
            "{:?}",
            read.err()
        );
        let forwarded = packs.forward(io, &[]).unwrap();
        drop(packs.retire(io, &[locator.pack], forwarded, |_, _| Ok(HashSet::default())).unwrap());
        assert!(packs.state.read(io).runtime.unindexed.is_empty());
        assert!(matches!(packs.read(io, &address, Locator::default()), Err(Error::Missing(..))));
    }
    #[test]
    fn an_address_whose_records_hold_equal_stamps_or_differ_only_in_child_locators_answers_by_address() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        let hashed = [&[1u8, 0, 0, 0][..], b"one address, equal stamps"].concat();
        let address = Address::of(&hashed);
        let (stored, first) = stamped_pack(io, &packs, &hashed, 7);
        let (_, again) = stamped_pack(io, &packs, &hashed, 7);
        let index = packs.state.read(io).listed.indexes[&0].clone();
        assert_eq!(index.all(io, &address).unwrap().len(), 2);
        assert!([first, again].contains(&packs.locate(io, &address).unwrap().unwrap()));
        assert_eq!(packs.read(io, &address, Locator::default()).unwrap().into_bytes(), stored);
        let (_, _, child) = one_chunk_pack(io, &packs, "child");
        let addresses = crate::header::Addresses::Offsets(vec![0]);
        let header = crate::header::Header { kind: crate::header::FIRST_RECORD, flags: 0, addresses };
        let commit = header.write(&[0u8; 32]);
        let named = |child: Locator| store(&commit, &[child], &Default::default());
        let mut writer = packs.writer(io, 0).unwrap();
        let old = writer.write(io, Address::of(&commit), &named(child), false).unwrap();
        let finished = writer.finish(io).unwrap();
        packs.add(io, finished).unwrap();
        let (_, _, moved) = one_chunk_pack(io, &packs, "child");
        let mut writer = packs.writer(io, 0).unwrap();
        let copy = writer.write(io, Address::of(&commit), &named(moved), false).unwrap();
        let finished = writer.finish(io).unwrap();
        packs.add(io, finished).unwrap();
        packs.forward(io, &[(old, copy)]).unwrap();
        let read = packs.read(io, &Address::of(&commit), Locator::default()).unwrap().into_bytes();
        assert!([named(child), named(moved)].contains(&read));
    }
    #[test]
    fn damage_in_the_last_forwarding_record_a_checkpoint_synced_is_kept_aside_rather_than_cut_as_torn() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let hashed = [&[1u8, 0, 0, 0][..], b"forwarded"].concat();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        let ((_, first_at), (_, first_copy)) =
            (stamped_pack(io, &packs, &hashed, 1), stamped_pack(io, &packs, &hashed, 1));
        let ((_, last_at), (_, last_copy)) =
            (stamped_pack(io, &packs, &hashed, 2), stamped_pack(io, &packs, &hashed, 2));
        packs.forward(io, &[(first_at, first_copy)]).unwrap();
        let last = packs.synced(io).unwrap()[FORWARDING].len;
        packs.forward(io, &[(last_at, last_copy)]).unwrap();
        let synced = packs.synced(io).unwrap();
        drop(packs);
        let path = dir.path().join(FORWARDING);
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[last as usize + 8] ^= 1;
        std::fs::write(&path, &bytes).unwrap();
        let (_, _, _, end, fell_back, _) = read_forwarding(io, &path, None).unwrap();
        assert!(end.is_some_and(|end| end.end == last) && fell_back.is_none());
        let (_, _, _, end, fell_back, _) = read_forwarding(io, &path, synced.get(FORWARDING).copied()).unwrap();
        assert!(end.is_none() && fell_back == Some(Fallback::Kept(last)));
        let packs = Packs::open_held(io, dir.path(), &[], Vec::new(), &Pending::default(), &synced).unwrap();
        assert!(packs.take_fallbacks(io).contains(&(path.clone(), Fallback::Kept(last))));
        assert!(dir.path().join("forwarding.damaged").exists());
    }

    #[test]
    fn a_drop_of_forwards_is_noted_before_it_and_replayed_after_the_forwards_it_follows_leaves_them_dropped() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let hashed = [&[1u8, 0, 0, 0][..], b"dropped"].concat();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        let moved = (stamped_pack(io, &packs, &hashed, 1).1, stamped_pack(io, &packs, &hashed, 1).1);
        drop(packs.forward(io, &[moved]).unwrap());
        let noted = Arc::new(Mutex::new(Vec::new()));
        let notes = noted.clone();
        packs.set_on_change(Box::new(move |_, change| {
            if let Noted::Unforwarded(entries) = change {
                notes.lock().extend_from_slice(entries);
            }
            Ok(())
        }));
        let entry = (moved.0.pack, moved.0.offset);
        packs.drop_forwarding(io, &[entry]).unwrap();
        assert_eq!(*noted.lock(), [entry]);
        packs.replay_forward(io, &[moved]).unwrap();
        assert!(packs.forwarding_entries(io).contains(&entry));
        packs.replay_unforward(io, &noted.lock()).unwrap();
        assert!(!packs.forwarding_entries(io).contains(&entry));
    }

    /// mid_build_writer returns a pack writer holding a chunk, given the number of a pack it closed and added still
    /// being written.
    fn mid_build_writer(io: &mut Io, packs: &Packs) -> (PackWriter, u32) {
        let mut closed = packs.writer(io, 0).unwrap();
        closed.write(io, Address::of(b" closed"), &store(b" closed", &[], &Default::default()), false).unwrap();
        let closed = closed.finish(io).unwrap();
        let number = closed.number;
        packs.add_still_writing(io, closed).unwrap();
        let mut unfinished = packs.writer(io, 0).unwrap();
        unfinished.write(io, Address::of(b"   open"), &store(b"   open", &[], &Default::default()), false).unwrap();
        (unfinished, number)
    }

    #[test]
    fn a_pack_closed_by_a_writer_dropped_mid_build_is_listed_after_a_compaction_and_a_crash() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        let (unfinished, number) = mid_build_writer(io, &packs);
        packs.dropped_writer(io, Some(unfinished), &[number]);
        packs.compact_lists(io).unwrap();
        let names = file_names(io, dir.path()).unwrap();
        assert!(!names.iter().any(|name| name.ends_with(".pack.tmp")), "{names:?}");
        drop(packs);
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        assert!(packs.numbers(io).contains(&number), "the compaction left out a pack its dropped writer closed");
    }

    #[test]
    fn a_writer_dropped_mid_build_and_drained_leaves_its_packs_as_an_abandoned_one_does() {
        let io = &mut Io::testing();
        let ended = |io: &mut Io, abandoned: bool| {
            let dir = tempfile::tempdir().unwrap();
            let packs = Packs::open(io, dir.path(), &[]).unwrap();
            let (unfinished, number) = mid_build_writer(io, &packs);
            match abandoned {
                true => {
                    packs.abandon(io, unfinished).unwrap();
                    packs.done_writing(io, &[number]).unwrap();
                }
                false => {
                    packs.dropped_writer(io, Some(unfinished), &[number]);
                    packs.drain_removals(io).unwrap();
                }
            }
            packs.compact_lists(io).unwrap();
            let kind = |name: String| name.split_once('.').map_or(name.clone(), |(_, kind)| kind.to_string());
            let mut kinds: Vec<String> = file_names(io, dir.path()).unwrap().into_iter().map(kind).collect();
            kinds.sort_unstable();
            let writing = [number].map(|number| packs.writing.space(io, number));
            let numbers = packs.numbers(io);
            drop(packs);
            (kinds, writing, numbers, Packs::open(io, dir.path(), &[]).unwrap().numbers(io))
        };
        assert_eq!(ended(io, false), ended(io, true));
    }

    #[test]
    fn a_close_after_a_writer_is_dropped_mid_build_removes_its_pack_and_lists_the_pack_it_closed() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        let (unfinished, number) = mid_build_writer(io, &packs);
        packs.dropped_writer(io, Some(unfinished), &[number]);
        packs.close(io).unwrap();
        let names = file_names(io, dir.path()).unwrap();
        assert!(!names.iter().any(|name| name.ends_with(".pack.tmp")), "{names:?}");
        drop(packs);
        assert!(Packs::open(io, dir.path(), &[]).unwrap().numbers(io).contains(&number), "the close left it out");
    }
}
