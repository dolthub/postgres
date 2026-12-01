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

//! The pack table's, runs, and forwarding table's files and the part of the packs' state they hold, which only a change
//! that appended its records first writes, through `Appended`, so that the files change in the order the state does.

use crate::hash::{HashMap, HashSet};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use parking_lot::{MappedRwLockWriteGuard, MutexGuard, RwLockReadGuard, RwLockWriteGuard};

use super::{
    COMPACT_SLACK, Dead, Entry, FORWARDING, FORWARDING_MAGIC, ListsCompacted, Noted, Packs, RUNS, SyncedLists, TABLE,
    WHOLE, check_table, forwarding_entries, forwarding_record, record, table_bytes,
};
use crate::file::{Fallback, Synced, TornTail, append, generation_header, replace_records, write_appended, write_end};
use crate::lock::{IoRwLock, Lending, Locked};
use crate::thread::{Held, Io};
use crate::trace::{self, Event};
use crate::{Action, Address, AddressIndex, Error, Locator, Lost, PackId, PackReader, Result};

/// StateLock is the lock on the packs' state, whose guards hold their taker's `Held`, so that no file I/O runs under
/// it.
#[derive(Default)]
pub(super) struct StateLock(IoRwLock<State>);

impl StateLock {
    /// new shares a state `open` built.
    pub(super) fn new(state: State) -> StateLock {
        StateLock(IoRwLock::new(state))
    }

    /// read takes the state shared.
    pub(super) fn read<'a>(&'a self, held: &'a mut Held) -> Locked<'a, RwLockReadGuard<'a, State>> {
        self.0.read(held)
    }

    /// runtime takes the state exclusively for a change to the part of it that no file holds.
    pub(super) fn runtime<'a>(&'a self, held: &'a mut Held) -> Locked<'a, MappedRwLockWriteGuard<'a, Runtime>> {
        self.0.write(held).map(|state| &mut state.runtime)
    }

    /// exclusive takes the state exclusively.
    fn exclusive<'a>(&'a self, held: &'a mut Held) -> Locked<'a, RwLockWriteGuard<'a, State>> {
        self.0.write(held)
    }

    /// write takes the state exclusively, for tests that change what the list files hold without writing them.
    #[cfg(test)]
    pub(super) fn write<'a>(&'a self, held: &'a mut Held) -> Locked<'a, RwLockWriteGuard<'a, State>> {
        self.exclusive(held)
    }
}

/// Unwritten is a pack added that the pack table's and runs files leave out until their next change: its number, its
/// tablespace, its tablespace's runs file, and its records for that file and the pack table's.
pub(super) type Unwritten = (u32, u32, PathBuf, Vec<u8>, Vec<u8>);

/// Lists are where the next record of the pack table's file, of each tablespace's runs file, and of the forwarding
/// table's file goes, with how many records the pack table's and runs files hold past their whole, by path, and the
/// records of the packs `add_still_writing` added, which the files leave out until the next change appends them. They
/// hold the one tail of each file for the file's life.
#[derive(Default)]
pub(super) struct Lists {
    table: Option<TornTail>,
    runs: BTreeMap<u32, TornTail>,
    appended: HashMap<PathBuf, usize>,
    unwritten: Vec<Unwritten>,
    forwarding: Option<TornTail>,
}

impl Lists {
    /// new returns where the next record of the pack table's file, of each tablespace's runs file, and of the
    /// forwarding table's file goes, as `open` read them, none for a file it found damaged or missing, which is written
    /// whole before any record is appended to it.
    pub(super) fn new(table: Option<TornTail>, runs: BTreeMap<u32, TornTail>, forwarding: Option<TornTail>) -> Lists {
        Lists { table, runs, forwarding, ..Lists::default() }
    }

    /// synced returns the generation and durable length of the forwarding table's file, where its next record goes,
    /// for the manifest a checkpoint writes.
    pub(super) fn synced(&self) -> SyncedLists {
        let synced = |end: &TornTail| Synced { generation: end.generation(), len: end.end() };
        self.forwarding.iter().map(|end| (FORWARDING.to_string(), synced(end))).collect()
    }

    /// deferred returns how many added packs the pack table's and runs files leave out until their next change.
    pub(super) fn deferred(&self) -> usize {
        self.unwritten.len()
    }

    /// check returns a line for each list file shorter than where its next record goes, and for each deferred add of a
    /// pack the table doesn't list. A file may run past that end, where a failed append left bytes the next one writes
    /// over.
    #[cfg(feature = "sim")]
    pub(super) fn check(&self, dir: &Path, state: &State) -> Vec<String> {
        let mut found = Vec::new();
        let _ = (dir, &state.runtime.spaces);
        let ends = self.table.iter().chain(&self.forwarding).chain(self.runs.values());
        for (path, end) in ends.map(|end| (end.path(), end.end())) {
            let len = std::fs::metadata(path).map_or(0, |meta| meta.len());
            if len < end {
                found.push(format!(
                    "{} is {len} bytes long, short of where its next record goes, {end}",
                    path.display()
                ));
            }
        }
        for (number, ..) in &self.unwritten {
            if !state.listed.table.contains_key(number) {
                found.push(format!(
                    "pack {number} waits to be written to the list files, but the table doesn't list it"
                ));
            }
        }
        found
    }

    /// ends returns where the next record of the pack table's file and of each tablespace's runs file goes, for tests
    /// that append records the state doesn't know of.
    #[cfg(test)]
    pub(super) fn ends(&mut self) -> (&mut Option<TornTail>, &mut BTreeMap<u32, TornTail>) {
        (&mut self.table, &mut self.runs)
    }
}

/// Change is the records a change appends to the runs files, each with its tablespace and file, and then to the pack
/// table's file.
#[derive(Default)]
pub(super) struct Change {
    pub(super) runs: Vec<(u32, PathBuf, Vec<u8>)>,
    pub(super) table: Vec<Vec<u8>>,
}

/// State is what changes as packs are added.
#[derive(Default)]
pub(super) struct State {
    /// What the pack table's, runs, and forwarding table's files hold.
    pub(super) listed: Listed,
    /// What no file holds.
    pub(super) runtime: Runtime,
}

/// Listed is the part of the packs' state that the pack table's, runs, and forwarding table's files hold, which only
/// `Appended::apply`, `open`, and `remove_space` change.
#[derive(Default)]
pub(super) struct Listed {
    /// The numbers of the packs each address-index run's entries name, by the run's path.
    pub(super) covers: HashMap<PathBuf, Vec<u32>>,
    /// The pack table: each pack by its number. A number up to `added` that names no pack and no open writer was
    /// retired.
    pub(super) table: BTreeMap<u32, Arc<PackReader>>,
    /// The tablespace of each pack in the table.
    pub(super) space_of: HashMap<u32, u32>,
    /// The highest number a pack was added at.
    pub(super) added: u32,
    /// Each tablespace's address index.
    pub(super) indexes: BTreeMap<u32, AddressIndex>,
    /// The packs of the table in tablespaces whose directory is missing, each with its tablespace and id, which stay
    /// in the table unread until the tablespace is back.
    pub(super) unavailable: BTreeMap<u32, (u32, PackId)>,
    /// Where a collection copied each live chunk of a pack it retired, by the pack's number and the chunk's offset.
    pub(super) forwarding: HashMap<u128, Locator>,
    /// The numbers of the packs collections retired since the packs were opened, whose chunks only the forwarding
    /// table leads to by their locators.
    pub(super) retired: HashSet<u32>,
}

/// Runtime is the part of the packs' state that no file holds.
#[derive(Default)]
pub(super) struct Runtime {
    /// The highest number given to a pack writer, which may be past `added` while writers are open.
    pub(super) reserved: u32,
    /// The directory of the repository's packs in each tablespace, its own packs directory for tablespace 0.
    pub(super) spaces: BTreeMap<u32, PathBuf>,
    /// The tablespaces whose directory is missing, each with the directory their errors name.
    pub(super) missing: BTreeMap<u32, PathBuf>,
    /// The offsets of the chunks the last full collection found dead in each pack it kept, sorted, which `locate`
    /// never answers, since the forwarding entries their references follow may go.
    pub(super) dead: Dead,
    /// The files `open` and `open_held` found in the held directories.
    pub(super) held: Vec<PathBuf>,
    /// The other directories the repository's files may live in, a stale copy's or an undefined tablespace's, whose
    /// held directories its collections settle and its reads look in, putting a pack found there back by copying it.
    pub(super) held_dirs: Vec<PathBuf>,
    /// The packs `open` and `open_held` found in the held directories, each with its tablespace, which a read that
    /// finds a chunk in no pack of the table looks in.
    pub(super) held_packs: Vec<(PathBuf, u32)>,
    /// The metadata files `open` read the previous generation of in place of a damaged or missing newest, each with
    /// why, for the store to warn of.
    pub(super) fallbacks: Vec<(PathBuf, Fallback)>,
    /// Where the files of the packs the WAL adds that `replay_add` found nowhere belong, for the store to warn of.
    pub(super) lost: Vec<PathBuf>,
    /// The packs `open` found no address-index run naming and rebuilt the run of, for the store to warn of.
    pub(super) rebuilt: Vec<PathBuf>,
    /// The packs reads put back from the held directories, each with the number it took or why it could not go back,
    /// and the chunk the read wanted.
    pub(super) healed: Vec<(PackId, std::result::Result<u32, String>, Address)>,
    /// The held packs that could not be put back, read where they are held under numbers of their own that the table,
    /// the address-index runs, and the forwarding table never name, each with its file's path and the chunk the read
    /// that found it wanted.
    pub(super) borrowed: HashMap<u32, (PathBuf, Arc<PackReader>, Address)>,
    /// Where each chunk of the borrowed packs lies, by its address.
    pub(super) borrowed_chunks: HashMap<Address, Locator>,
    /// The packs the WAL adds past the redo point whose adds recovery has not replayed yet, each with the number the WAL
    /// gives it, which alone may list it, so that no heal or borrow numbers them first.
    pub(super) pending: HashMap<PackId, u32>,
    /// The list files `open` kept only the records before damage of, with what the records after it changed, which
    /// the WAL's replay must restore.
    pub(super) restoring: Vec<Restoring>,
    /// The packs the WAL past the redo point retires, which `open` left out of the table.
    pub(super) retired: Vec<(u32, PackId)>,
    /// The warnings of what the packs whose runs were rebuilt lost, for the store to warn of.
    pub(super) unverified: Vec<String>,
    /// The address table blocks that runs rebuilt from damaged packs left out, by pack number and file, the first
    /// address of the block's entries and of the next block's, and the block's offset, which a read of a chunk no run
    /// indexes names, kept while the pack is listed and its run is not rebuilt again.
    pub(super) unindexed: Vec<(u32, PathBuf, Address, Option<Address>, u64)>,
    /// The files `open` removed without reading them, since no table or runs file names them: address-index runs,
    /// which a pack's address table rebuilds, and packs a collection verified dead.
    #[cfg(feature = "testing")]
    pub(super) removed: Vec<PathBuf>,
}

/// Restoring is what the records after the damage in a list file changed, by the file and the damage's offset.
pub(super) enum Restoring {
    /// The pack table's: each pack number they list, with its id, or unlist.
    Table(PathBuf, u64, BTreeMap<u32, Option<PackId>>),
    /// The forwarding table's entries.
    Forwarding(PathBuf, u64, Vec<Entry>),
}

/// Logged proves that the repository noted the add of a pack, by its number, durably and under the lists' lock, which
/// only `note` makes, so that a pack the list files leave out is one a recovery lists again from the WAL.
pub(super) struct Logged {
    number: u32,
}

impl Runtime {
    /// rebuilt_over notes what a pack lost when its run was rebuilt from it under its number: the warning, and the
    /// address table blocks the run left out, in place of those an earlier rebuild of its run left out.
    pub(super) fn rebuilt_over(&mut self, number: u32, pack: &Path, lost: Lost) {
        self.unverified.extend(lost.message(pack));
        self.unindexed.retain(|(of, ..)| *of != number);
        let blocks = lost.blocks.into_iter().map(|(from, to, at)| (number, pack.to_path_buf(), from, to, at));
        self.unindexed.extend(blocks);
    }
}

impl Logged {
    /// number returns the number of the pack whose add was noted.
    pub(super) fn number(&self) -> u32 {
        self.number
    }
}

/// Drained shows that the pack table's and runs files hold the records of every deferred add, which only `flush` makes,
/// and keeps the lists' lock borrowed so that no add is deferred while it lives (I9e).
pub(super) struct Drained<'g>(std::marker::PhantomData<&'g mut ()>);

/// Appended proves that a change's records are appended durably to the list files, or kept to go first in their next
/// change for a deferred add, borrowing their lock's guard so that no other change appends before the state changes as
/// they say.
#[must_use = "the state must change as the records appended say"]
pub(super) struct Appended<'a> {
    state: &'a StateLock,
    held: &'a mut Held,
}

impl Appended<'_> {
    /// apply changes the state as the appended records say, under its exclusive lock, and returns what the change does.
    pub(super) fn apply<R>(self, change: impl FnOnce(&mut State, &mut Held) -> R) -> R {
        let mut state = self.state.exclusive(self.held);
        let (state, held) = state.split();
        change(state, held)
    }
}

/// ListsGuard is the lists' lock held, which lends its taker's `Io` to the writes of the list files under it.
pub(super) type ListsGuard<'a> = Lending<'a, MutexGuard<'a, Lists>>;

impl Packs {
    /// note runs the repository's note of a change to its pack table under the lists' lock, outside the table's, so
    /// that no compaction falls between the note and the change's records, and returns the proof of the note of a pack
    /// whose add the list files leave out until their next change, which the repository makes durable before it returns.
    pub(super) fn note(&self, lists: &mut ListsGuard<'_>, noted: Noted<'_>) -> Result<Option<Logged>> {
        let Some(on_change) = self.on_change.get() else { return Ok(None) };
        let logged = match noted {
            Noted::Added(number, .., true) => Some(Logged { number }),
            _ => None,
        };
        on_change(lists.io(), noted)?;
        Ok(logged)
    }

    /// listed passes on a write of a list file, first telling the repository when a sync failed, which leaves what the
    /// file holds unknown, so that the repository stops writing as Postgres PANICs on a failed fsync. The `SETTLED` file
    /// goes without it, since both its generations name only packs retired and verified dead, which a settling open only
    /// deletes or finds gone, so nothing a reader depends on can disagree with it.
    fn listed<T>(&self, io: &mut Io, written: Result<T>) -> Result<T> {
        if let Err(Error::Io { action: Action::Sync, path, err }) = &written
            && let Some(on_change) = self.on_change.get()
        {
            let message = format!("could not fsync file \"{}\": {}", path.display(), crate::file::strerror(err));
            let _ = on_change(io, Noted::Failed(&message));
        }
        written
    }

    /// remove_space forgets a tablespace that holds none of the repository's packs any more, as it is dropped. It is
    /// the one change to the state the lists hold that writes no record: it runs only once no pack of the tablespace is
    /// listed or unavailable, and the only file that state mirrors is the tablespace's runs file, which goes with the
    /// tablespace's directory, so that an open after a crash before the directory goes reads it again.
    pub fn remove_space(&self, io: &mut Io, space: u32) -> Result<()> {
        let mut guard = self.lists.lock(io)?;
        let (lists, io) = guard.split();
        let mut state = self.state.exclusive(io);
        if state
            .listed
            .space_of
            .values()
            .chain(state.listed.unavailable.values().map(|(held, _)| held))
            .any(|&held| held == space)
        {
            return Err(Error::refused(format!("tablespace {space} still holds packs")));
        }
        if let Some(dir) = state.runtime.spaces.remove(&space) {
            lists.appended.remove(&dir.join(RUNS));
        }
        lists.runs.remove(&space);
        if let Some(index) = state.listed.indexes.remove(&space) {
            for run in index.runs() {
                state.listed.covers.remove(run.path());
            }
        }
        Ok(())
    }

    /// write_change appends a change's records durably, those of the packs added while still being written first and
    /// each runs file's before the pack table's, so that the table never names a pack no runs file names. A runs file
    /// that has no record yet is written whole from the state first.
    pub(super) fn write_change<'a>(&'a self, lists: &'a mut ListsGuard<'_>, change: Change) -> Result<Appended<'a>> {
        let unwritten = lists.unwritten.iter().map(|(_, space, path, run, _)| (*space, path.clone(), run.clone()));
        let runs: Vec<(u32, PathBuf, Vec<u8>)> = unwritten.chain(change.runs).collect();
        let table: Vec<Vec<u8>> = lists.unwritten.iter().map(|(.., table)| table.clone()).chain(change.table).collect();
        for (space, path, record) in runs {
            if !lists.runs.contains_key(&space) {
                self.write_runs(lists, space)?;
            }
            let end = lists.runs.remove(&space).ok_or_else(|| not_whole(&path))?;
            let written = append(lists.io(), end, &record);
            let appended = self.listed(lists.io(), written)?;
            lists.runs.insert(space, appended);
            *lists.appended.entry(path).or_default() += 1;
        }
        let path = self.dir.join(TABLE);
        for record in table {
            let end = lists.table.take().ok_or_else(|| not_whole(&path))?;
            let written = append(lists.io(), end, &record);
            lists.table = Some(self.listed(lists.io(), written)?);
            *lists.appended.entry(path.clone()).or_default() += 1;
        }
        for &(number, ..) in &lists.unwritten {
            trace::emit(self.id, || Event::ListRecorded { pack: number });
        }
        lists.unwritten.clear();
        Ok(Appended { state: &self.state, held: lists.io() })
    }

    /// write_runs writes a tablespace's runs file whole from the state, as one record.
    #[expect(
        clippy::disallowed_methods,
        reason = "a whole rewrite of a list file by its owner makes the file's one tail anew, which `Lists` holds"
    )]
    pub(super) fn write_runs(&self, lists: &mut ListsGuard<'_>, space: u32) -> Result<()> {
        let (path, lines) = {
            let state = self.state.read(lists.io());
            (state.runtime.spaces[&space].join(RUNS), state.runs_lines(space))
        };
        let written = write_appended(lists.io(), &path, &record(WHOLE, lines.join("\n").as_bytes()));
        let written = self.listed(lists.io(), written)?;
        lists.runs.insert(space, written);
        lists.appended.insert(path, 0);
        Ok(())
    }

    /// write_table writes the pack table's file whole from the state, as one record, after the runs files of the
    /// packs added while still being written, refusing a table that would leave out a pack the file lists when it is
    /// to check, as all but an open's write of a table it read from its previous generation is.
    #[expect(
        clippy::disallowed_methods,
        reason = "a whole rewrite of a list file by its owner makes the file's one tail anew, which `Lists` holds"
    )]
    pub(super) fn write_table(&self, lists: &mut ListsGuard<'_>, check: bool) -> Result<()> {
        let spaces: BTreeSet<u32> = lists.unwritten.iter().map(|(_, space, ..)| *space).collect();
        for space in spaces {
            self.write_runs(lists, space)?;
        }
        let (added, packs) = {
            let state = self.state.read(lists.io());
            (state.listed.added, state.entries(|_| true))
        };
        if check {
            check_table(lists.io(), &self.dir, &packs, &HashSet::default())?;
        }
        let path = self.dir.join(TABLE);
        let written = write_appended(lists.io(), &path, &record(WHOLE, &table_bytes(added, &packs)));
        lists.table = Some(self.listed(lists.io(), written)?);
        lists.appended.insert(path, 0);
        for &(number, ..) in &lists.unwritten {
            trace::emit(self.id, || Event::ListRecorded { pack: number });
        }
        lists.unwritten.clear();
        Ok(())
    }

    /// compact writes whole each of the pack table's and runs files that holds more than `COMPACT_SLACK` records past
    /// what its whole would hold, or any record past it when `all` is set.
    pub(super) fn compact(&self, lists: &mut ListsGuard<'_>, all: bool) -> Result<()> {
        let (table, runs) = {
            let (lists, io) = lists.split();
            let state = self.state.read(io);
            let bound = |whole: usize| if all { 0 } else { whole + COMPACT_SLACK };
            let over = |path: &PathBuf, whole: usize| lists.appended.get(path).is_some_and(|&n| n > bound(whole));
            let table = over(&self.dir.join(TABLE), state.listed.table.len());
            let runs: Vec<u32> = (lists.runs.keys().copied())
                .filter(|space| {
                    state
                        .runtime
                        .spaces
                        .get(space)
                        .is_some_and(|dir| over(&dir.join(RUNS), state.runs_lines(*space).len()))
                })
                .collect();
            (table, runs)
        };
        for space in runs {
            self.write_runs(lists, space)?;
        }
        match table {
            true => self.write_table(lists, true),
            false => Ok(()),
        }
    }

    /// compact_lists writes whole each of the pack table's and runs files that holds records appended since it was
    /// last written whole, or leaves out a pack added, as a checkpoint does before its redo point passes the WAL records
    /// that would list them again.
    pub fn compact_lists(&self, io: &mut Io) -> Result<ListsCompacted<'_>> {
        self.drain_removals(io)?;
        let mut lists = self.lists.lock(io)?;
        crate::invariant!(
            {
                let (lists, io) = lists.split();
                let state = self.state.read(io);
                lists.unwritten.iter().all(|(number, ..)| state.listed.table.contains_key(number))
            },
            "I10: a pack added before its lists are compacted is missing from the table they are written from"
        );
        self.flush(&mut lists)?;
        self.compact(&mut lists, true)?;
        trace::emit(self.id, || Event::ListsCompacted);
        Ok(ListsCompacted(std::marker::PhantomData))
    }

    /// flush appends the records the list files leave out for deferred adds, whose state their adds changed already.
    pub(super) fn flush<'g>(&self, lists: &'g mut ListsGuard<'_>) -> Result<Drained<'g>> {
        let flushed = self.write_change(lists, Change::default())?;
        drop(flushed);
        Ok(Drained(std::marker::PhantomData))
    }

    /// defer leaves an added pack's records out of the pack table's and runs files until their next change.
    pub(super) fn defer<'a>(&'a self, lists: &'a mut ListsGuard<'_>, unwritten: Unwritten) -> Appended<'a> {
        lists.unwritten.push(unwritten);
        Appended { state: &self.state, held: lists.io() }
    }

    /// append_forwarding appends moves to the forwarding table's file durably, as one record.
    pub(super) fn append_forwarding<'a>(
        &'a self,
        lists: &'a mut ListsGuard<'_>,
        moved: &[Entry],
    ) -> Result<Appended<'a>> {
        let record = forwarding_record(moved);
        let end = lists.forwarding.take().ok_or_else(|| not_whole(&self.dir.join(FORWARDING)))?;
        let written = write_end(lists.io(), end, &record, true);
        lists.forwarding = Some(self.listed(lists.io(), written)?);
        Ok(Appended { state: &self.state, held: lists.io() })
    }

    /// rewrite_forwarding writes the forwarding table's file whole from its entries.
    pub(super) fn rewrite_forwarding<'a>(
        &'a self,
        lists: &'a mut ListsGuard<'_>,
        forwarding: &HashMap<u128, Locator>,
    ) -> Result<Appended<'a>> {
        let written = write_forwarding(lists.io(), &self.dir, forwarding);
        lists.forwarding = Some(self.listed(lists.io(), written)?);
        Ok(Appended { state: &self.state, held: lists.io() })
    }
}

/// write_forwarding writes the forwarding table's file whole, as one record of every entry, and returns where the next
/// record goes.
#[expect(
    clippy::disallowed_methods,
    reason = "a whole rewrite of a list file by its owner makes the file's one tail anew, which `Lists` holds"
)]
pub(super) fn write_forwarding(io: &mut Io, dir: &Path, forwarding: &HashMap<u128, Locator>) -> Result<TornTail> {
    let mut entries: Vec<Entry> = forwarding.iter().map(|(&at, &copy)| (super::unplace(at), copy)).collect();
    entries.sort_unstable_by_key(|(at, _)| *at);
    let (mut bytes, generation) = generation_header(FORWARDING_MAGIC);
    bytes.extend_from_slice(&forwarding_record(&entries));
    let path = dir.join(FORWARDING);
    let keep = matches!(forwarding_entries(io, &path), Ok(Some((_, _, _, Some(_), None))));
    Ok(replace_records(io, &path, &bytes, keep)?.of_generation(generation))
}

/// not_whole is the error of an append to a list file that `open` found damaged or whose last append failed, which
/// only a write of the whole file can follow.
fn not_whole(path: &Path) -> Error {
    Error::corrupt(format!(
        "could not append to file \"{}\": it was not written whole since it was found damaged or an append failed",
        path.display()
    ))
}
