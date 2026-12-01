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

//! The commit graph index (§IV.2): derived, unversioned data, like git's commit-graph file, that answers questions
//! about history without reading commit records. Each commit has one fixed-size entry, in the order commits were
//! added: its address and root's, its generation (Dolt's height), its author time, its parents' positions, and a
//! filter of the ids of the objects it changed from its first parent. The log streams entries in Dolt's order, a
//! filter skips commits that left an object alone, and merge bases and ancestry stop at generation numbers. Runs of
//! the address index find a commit's position by its address. A commit missing from the graph, as after a crash,
//! is added again from its records.

use chunks::hash::{HashMap, HashSet};
use std::collections::BinaryHeap;
use std::fs::File;
use std::path::{Path, PathBuf};

use chunks::file::{
    GENERATION_HEADER, Synced, TornTail, create_dir_all, cut, damaged_name, generation_header, open_rw, read_at,
    read_generation, read_only, remove_file, rename, replace_records, scan, sync, tail, write_at, write_end,
    write_file,
};
use chunks::{Action, Address, AddressIndex, Error, Locator, PackId, Result, Run};
use trees::{Named, NodeStore, Published, RepoId};

use crate::checksum;
use crate::records::{COMMIT, Commit, read_chunk};
use chunks::lock::{IoRwLock, LongMutex};
use chunks::thread::Io;

/// ENTRY is the size of an entry: the commit's address and locator, the root's address and locator, the generation,
/// the author time, the first two parents' positions, the filter, and a checksum of the rest.
const ENTRY: usize = 32 + 12 + 32 + 12 + 4 + 8 + 4 + 4 + 16 + 4;

/// NONE is the parent position of a commit that has no such parent.
const NONE: u32 = u32::MAX;

/// MANY is the second parent position of a commit with more than two parents, whose others are in the overflow list.
const MANY: u32 = u32::MAX - 1;

/// PENDING is how many recently added commits the graph keeps in memory before it writes their run.
const PENDING: usize = 4096;

/// Entry is a commit's entry: the commit and its root, its generation, its author time in milliseconds, its parents'
/// positions, and the filter of the objects it changed from its first parent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub commit: Published,
    pub root: Published,
    pub generation: u32,
    pub time: i64,
    pub parents: Vec<u32>,
    pub filter: u128,
}

/// filter_of returns the filter of a set of object ids: one of 128 bits for each.
#[cfg(test)]
pub fn filter_of(ids: impl IntoIterator<Item = u64>) -> u128 {
    ids.into_iter().fold(0, |filter, id| filter | 1 << (xxhash_rust::xxh3::xxh3_64(&id.to_le_bytes()) % 128))
}

/// State is what changes as commits are added: how many entries there are, the runs of the address table and how
/// many entries they cover, the positions of the commits added since, and the parents past the second of octopus
/// merges.
struct State {
    count: u32,
    /// The address table's runs, which hold each commit once, as `add` keeps a held commit's entry, so that their
    /// merges never grow them.
    index: AddressIndex<u64>,
    indexed: u32,
    pending: HashMap<Address, u32>,
    overflow: HashMap<u32, Vec<u32>>,
    /// Where the overflow file's whole records end, none once an append to it failed, the file's one tail.
    overflow_end: Option<TornTail>,
}

/// damaged is the error of a commit graph file whose scan from a place found damage, naming the file and where the
/// damage starts.
fn damaged(path: &Path, start: u64, damaged: &[std::ops::Range<usize>]) -> Error {
    let at = start + damaged.first().map_or(0, |range| range.start as u64);
    Error::corrupt(format!("the commit graph's file \"{}\" is damaged at offset {at}", path.display()))
}

/// Verified is a commit graph entry's bytes whose checksum matched as they were read, which only `verified` makes, so
/// that no entry is decoded or rewritten from damaged bytes.
struct Verified([u8; ENTRY]);

/// verified returns an entry's bytes, read from the entries file at an offset, once their checksum matches, or the
/// damage, naming the file and the offset.
fn verified(bytes: &[u8], path: &Path, offset: u64) -> Result<Verified> {
    let entry: [u8; ENTRY] = bytes.try_into().map_err(|_| Error::corrupt("a commit graph entry was read short"))?;
    if entry[ENTRY - 4..] == checksum(&entry[..ENTRY - 4]).to_le_bytes() {
        return Ok(Verified(entry));
    }
    let message = format!("commit graph entry at offset {offset} of file \"{}\" fails its checksum", path.display());
    Err(Error::Damaged { path: path.to_path_buf(), offset, message })
}

/// CommitGraph is a repository's open commit graph.
pub struct CommitGraph {
    dir: PathBuf,
    entries: File,
    /// The path of `entries`.
    entries_path: PathBuf,
    /// The generation `entries`' header names.
    generation: u64,
    state: IoRwLock<State>,
    /// Held while a commit is added, so additions happen one at a time.
    adding: LongMutex<()>,
    /// What damage set the graph's files aside when it opened, from which it is built again as commits are read.
    damage: Option<String>,
    /// The repository whose commits the graph holds, which the names its entries give are bound to.
    repo: RepoId,
}

/// ENTRIES_MAGIC begins the graph's entries file, in its generation header.
const ENTRIES_MAGIC: &[u8; 8] = b"DGGEN001";

/// OVERFLOW_MAGIC begins the graph's overflow file, in its generation header.
const OVERFLOW_MAGIC: &[u8; 8] = b"DGGOV001";

/// ENTRIES is the graph's entries file, and its key in the manifest's synced lengths.
pub const ENTRIES: &str = "entries";

/// at returns where the entry at a position lies in the entries file, past its generation header.
fn at(position: usize) -> u64 {
    (GENERATION_HEADER + position * ENTRY) as u64
}

/// write_entry returns an entry's bytes.
fn write_entry(entry: &Entry) -> Vec<u8> {
    let mut out = Vec::with_capacity(ENTRY);
    out.extend_from_slice(&entry.commit.address().0);
    entry.commit.parts().1.write(&mut out);
    out.extend_from_slice(&entry.root.address().0);
    entry.root.parts().1.write(&mut out);
    out.extend_from_slice(&entry.generation.to_le_bytes());
    out.extend_from_slice(&entry.time.to_le_bytes());
    let first = entry.parents.first().copied().unwrap_or(NONE);
    let second = match entry.parents.len() {
        0 | 1 => NONE,
        2 => entry.parents[1],
        _ => MANY,
    };
    out.extend_from_slice(&first.to_le_bytes());
    out.extend_from_slice(&second.to_le_bytes());
    out.extend_from_slice(&entry.filter.to_le_bytes());
    out.extend_from_slice(&checksum(&out).to_le_bytes());
    out
}

/// OVERFLOW is the file of octopus merges' parents past the first: each a position, a count, the positions, and a
/// checksum of them.
pub const OVERFLOW: &str = "overflow";

/// RUNS is the file naming the address table's runs, after the number of entries they cover.
const RUNS: &str = "runs";

impl CommitGraph {
    /// open opens the commit graph in the directory, creating it when missing, and cuts torn entries off, which a
    /// process that changes no file leaves in place, reading the graph as if they were cut. A damaged graph, which
    /// holds only what the commits' records say, has its entries moved aside and its other files removed, and starts
    /// empty, built again from the commits as `ensure` reads them.
    pub(crate) fn open(io: &mut Io, dir: &Path, repo: RepoId, synced: &crate::SyncedLists) -> Result<CommitGraph> {
        match CommitGraph::open_whole(io, dir, repo, synced) {
            Err(Error::Corrupt(found)) if !read_only() => {
                let aside = damaged_name(&dir.join("entries"));
                rename(io, &dir.join("entries"), &aside)?;
                let runs = std::fs::read_to_string(dir.join(RUNS)).unwrap_or_default();
                for derived in
                    runs.lines().skip(1).map(|name| dir.join(name)).chain([dir.join(RUNS), dir.join(OVERFLOW)])
                {
                    if derived.exists() {
                        remove_file(io, &derived)?;
                    }
                }
                let mut graph = CommitGraph::open_whole(io, dir, repo, &crate::SyncedLists::new())?;
                graph.damage = Some(format!(
                    "{found}, so the commit graph's entries were moved to \"{}\" and it is built again from the commits",
                    aside.display()
                ));
                Ok(graph)
            }
            opened => opened,
        }
    }

    /// synced syncs the entries file and returns the generation and durable length of the graph's entries and overflow
    /// files, where their next records go, for the manifest a checkpoint writes.
    pub fn synced(&self, io: &mut Io) -> Result<Vec<(String, Synced)>> {
        let mut adding = self.adding.lock(io)?;
        sync(adding.io(), &self.entries, &self.entries_path)?;
        let state = self.state.read(adding.io());
        let mut synced =
            vec![(ENTRIES.to_string(), Synced { generation: self.generation, len: at(state.count as usize) })];
        if let Some(end) = &state.overflow_end {
            synced.push((OVERFLOW.to_string(), Synced { generation: end.generation(), len: end.end() }));
        }
        Ok(synced)
    }

    /// damage returns what damage set the graph's files aside when it opened.
    pub fn damage(&self) -> Option<&str> {
        self.damage.as_deref()
    }

    /// open_whole opens the commit graph in the directory as `open` does, refusing damage, a header that fails among it,
    /// and whole entries or overflow records of the generation the manifest's synced length names that end short of
    /// it, which a checkpoint knew durable.
    #[expect(
        clippy::disallowed_methods,
        reason = "the commit graph's open makes the one tail of its entries and overflow files, which it holds"
    )]
    fn open_whole(io: &mut Io, dir: &Path, repo: RepoId, synced: &crate::SyncedLists) -> Result<CommitGraph> {
        create_dir_all(io, dir)?;
        let entries_path = dir.join("entries");
        let entries = match read_only() {
            true => File::open(&entries_path).map_err(Error::file(Action::Open, &entries_path))?,
            false => open_rw(io, &entries_path, true)?,
        };
        let size =
            |entries: &File| entries.metadata().map(|m| m.len()).map_err(Error::file(Action::Stat, &entries_path));
        let damaged_at = |path: &Path, at: u64| {
            Error::corrupt(format!("the commit graph's file \"{}\" is damaged at offset {at}", path.display()))
        };
        if size(&entries)? == 0 && !read_only() {
            write_at(io, &entries, &entries_path, 0, &generation_header(ENTRIES_MAGIC).0)?;
            sync(io, &entries, &entries_path)?;
        }
        let header = read_at(io, &entries, &entries_path, 0, GENERATION_HEADER.min(size(&entries)? as usize))?;
        let generation = match read_generation(&header, ENTRIES_MAGIC) {
            Some(generation) => generation,
            None if header.is_empty() => 0,
            None => return Err(damaged_at(&entries_path, 0)),
        };
        let mut count = (size(&entries)?.saturating_sub(GENERATION_HEADER as u64) as usize / ENTRY) as u32;
        let (mut index, mut indexed) = (AddressIndex::default(), 0);
        if let Ok(text) = std::fs::read_to_string(dir.join(RUNS)) {
            let mut lines = text.lines();
            indexed = lines.next().and_then(|n| n.parse().ok()).unwrap_or(0);
            if indexed > count {
                return Err(Error::corrupt(format!(
                    "the commit graph's file \"{}\" holds {count} entries, fewer than its index covers, {indexed}",
                    entries_path.display()
                )));
            }
            for name in lines {
                index.add(Run::open(io, &dir.join(name))?);
            }
        }
        let start = at(indexed as usize);
        let whole = |bytes: &[u8], at: usize| {
            let entry = bytes.get(at..at + ENTRY)?;
            (entry[ENTRY - 4..] == checksum(&entry[..ENTRY - 4]).to_le_bytes()).then_some(ENTRY)
        };
        let scanned = scan(io, &entries_path, start, ENTRY, whole)?;
        let end = scanned.torn.ok_or_else(|| damaged(&entries_path, start, &scanned.damaged))?;
        let end = end.of_generation(generation);
        if synced.get(ENTRIES).is_some_and(|synced| synced.cuts(&end)) {
            return Err(damaged_at(&entries_path, end.end));
        }
        count = (end.end.saturating_sub(GENERATION_HEADER as u64) / ENTRY as u64) as u32;
        if !read_only() && size(&entries)? > end.end {
            cut(io, tail(&entries_path, end))?;
        }
        let overflow_path = dir.join(OVERFLOW);
        if !overflow_path.exists() && !read_only() {
            replace_records(io, &overflow_path, &generation_header(OVERFLOW_MAGIC).0, false)?;
        }
        let whole = |bytes: &[u8], at: usize| {
            if at == 0 {
                return read_generation(bytes, OVERFLOW_MAGIC).map(|_| GENERATION_HEADER);
            }
            let len = (u32::from_le_bytes(bytes.get(at + 4..at + 8)?.try_into().unwrap()) as usize).checked_add(2)? * 4;
            let (body, sum) = (bytes.get(at..at.checked_add(len)?)?, bytes.get(at + len..at + len + 4)?);
            (sum == checksum(body).to_le_bytes()).then_some(len + 4)
        };
        let scanned = scan(io, &overflow_path, 0, 4, whole)?;
        let overflow_end = scanned.torn.ok_or_else(|| damaged(&overflow_path, 0, &scanned.damaged))?;
        let bytes = scanned.bytes;
        let overflow_generation = match read_generation(&bytes, OVERFLOW_MAGIC) {
            Some(generation) => generation,
            None if bytes.is_empty() => 0,
            None => return Err(damaged_at(&overflow_path, 0)),
        };
        let overflow_end = overflow_end.of_generation(overflow_generation);
        if synced.get(OVERFLOW).is_some_and(|synced| synced.cuts(&overflow_end)) {
            return Err(damaged_at(&overflow_path, overflow_end.end));
        }
        let mut overflow = HashMap::default();
        for record in scanned.records.iter().skip(1) {
            let words: Vec<u32> =
                bytes[record.start..record.end - 4].as_chunks::<4>().0.iter().map(|w| u32::from_le_bytes(*w)).collect();
            if let [position, _, parents @ ..] = words.as_slice()
                && *position < count
            {
                overflow.insert(*position, parents.to_vec());
            }
        }
        let overflow_end = match !read_only() && (bytes.len() as u64) > overflow_end.end {
            true => cut(io, tail(&overflow_path, overflow_end))?,
            false => tail(&overflow_path, overflow_end),
        };
        let graph = CommitGraph {
            dir: dir.to_path_buf(),
            entries,
            entries_path,
            generation,
            state: IoRwLock::new(State {
                count,
                index,
                indexed,
                pending: HashMap::default(),
                overflow,
                overflow_end: Some(overflow_end),
            }),
            adding: LongMutex::new(()),
            damage: None,
            repo,
        };
        for position in indexed..count {
            let commit = graph.entry(io, position)?.commit.address();
            graph.state.write(io).pending.insert(commit, position);
        }
        Ok(graph)
    }

    /// len returns how many commits the graph holds.
    pub fn len(&self, io: &mut Io) -> u32 {
        self.state.read(io).count
    }

    /// is_empty reports whether the graph holds no commits.
    pub fn is_empty(&self, io: &mut Io) -> bool {
        self.len(io) == 0
    }

    /// position returns a commit's position, if the graph holds it.
    pub fn position(&self, io: &mut Io, commit: &Address) -> Result<Option<u32>> {
        let state = self.state.read(io);
        if let Some(&position) = state.pending.get(commit) {
            return Ok(Some(position));
        }
        let (index, count) = (state.index.clone(), state.count);
        drop(state);
        Ok(index.get(io, commit)?.map(|p| p as u32).filter(|&p| p < count))
    }

    /// entry returns the entry at a position.
    #[expect(clippy::disallowed_methods, reason = "decodes the names a commit graph entry stores")]
    pub fn entry(&self, io: &mut Io, position: u32) -> Result<Entry> {
        let at = at(position as usize);
        let read = |io: &mut Io| read_at(io, &self.entries, &self.entries_path, at, ENTRY);
        let Verified(bytes) = match verified(&read(io)?, &self.entries_path, at) {
            Ok(verified) => verified,
            Err(_) => {
                let mut adding = self.adding.lock(io)?;
                verified(&read(adding.io())?, &self.entries_path, at)?
            }
        };
        let address = |at: usize| Address(bytes[at..at + 32].try_into().unwrap());
        let word = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
        let commit = Published::decoded(self.repo, address(0), Locator::read(&bytes[32..44]));
        let root = Published::decoded(self.repo, address(44), Locator::read(&bytes[76..88]));
        let (first, second) = (word(100), word(104));
        let mut parents: Vec<u32> = [first, second].into_iter().filter(|&p| p != NONE && p != MANY).collect();
        if second == MANY {
            let overflow = self.state.read(io).overflow.get(&position).cloned();
            parents.extend(overflow.ok_or_else(|| {
                let path = self.dir.join(OVERFLOW);
                Error::corrupt(format!(
                    "commit graph entry {position} names parents \"{}\" holds none of",
                    path.display()
                ))
            })?);
        }
        Ok(Entry {
            commit,
            root,
            generation: word(88),
            time: i64::from_le_bytes(bytes[92..100].try_into().unwrap()),
            parents,
            filter: u128::from_le_bytes(bytes[108..124].try_into().unwrap()),
        })
    }

    /// relocate rewrites, durably, each locator of an entry's commit or root that a function gives a new place for,
    /// and returns the locators it replaced, refusing an entry whose checksum fails rather than sum its damage anew.
    pub fn relocate(
        &self,
        io: &mut Io,
        mut moved: impl FnMut(&mut Io, Locator) -> Option<Locator>,
    ) -> Result<Vec<Locator>> {
        let mut adding = self.adding.lock(io)?;
        let count = self.len(adding.io()) as usize;
        let mut replaced = Vec::new();
        for start in (0..count).step_by(PENDING) {
            let len = (count - start).min(PENDING) * ENTRY;
            let bytes = read_at(adding.io(), &self.entries, &self.entries_path, at(start), len)?;
            for (i, read) in bytes.as_chunks::<ENTRY>().0.iter().enumerate() {
                let Verified(mut entry) = verified(read, &self.entries_path, at(start + i))?;
                let entry = &mut entry;
                let before = replaced.len();
                for field in [32..44, 76..88] {
                    let locator = Locator::read(&entry[field.clone()]);
                    if let Some(copy) = moved(adding.io(), locator) {
                        let mut written = Vec::with_capacity(12);
                        copy.write(&mut written);
                        entry[field].copy_from_slice(&written);
                        replaced.push(locator);
                    }
                }
                if replaced.len() > before {
                    let sum = checksum(&entry[..ENTRY - 4]).to_le_bytes();
                    entry[ENTRY - 4..].copy_from_slice(&sum);
                    write_at(adding.io(), &self.entries, &self.entries_path, at(start + i), entry)?;
                }
            }
        }
        if !replaced.is_empty() {
            sync(adding.io(), &self.entries, &self.entries_path)?;
        }
        Ok(replaced)
    }

    /// add adds a commit whose parents the graph already holds, with the filter of the objects it changed from its
    /// first parent, and returns its position. A commit it holds already keeps its entry.
    pub fn add(&self, io: &mut Io, commit: &Published, record: &Commit, filter: u128) -> Result<u32> {
        self.repo.accept(commit, "the commit graph")?;
        self.repo.accept(&record.root, "the commit graph")?;
        let mut adding = self.adding.lock(io)?;
        if let Some(position) = self.position(adding.io(), &commit.address())? {
            return Ok(position);
        }
        let mut parents = Vec::with_capacity(record.parents.len());
        for parent in &record.parents {
            let position = self.position(adding.io(), &parent.address())?;
            parents.push(
                position.ok_or_else(|| Error::corrupt(format!("commit {} is not in the graph", parent.address())))?,
            );
        }
        let generation = u32::try_from(record.height).map_err(|_| Error::corrupt("a commit's height is too large"))?;
        let (time, root) = (record.author.millis, (*record.root).clone());
        let entry = Entry { commit: commit.clone(), root, generation, time, parents, filter };
        let position = self.state.read(adding.io()).count;
        #[cfg(test)]
        crate::run_hold_hook(adding.io(), &self.dir);
        let mut overflow_end = None;
        if entry.parents.len() > 2 {
            let mut bytes = Vec::new();
            for word in [position, entry.parents.len() as u32 - 1].into_iter().chain(entry.parents[1..].iter().copied())
            {
                bytes.extend_from_slice(&word.to_le_bytes());
            }
            bytes.extend_from_slice(&checksum(&bytes).to_le_bytes());
            let end = self.state.write(adding.io()).overflow_end.take().ok_or_else(|| {
                let path = self.dir.join(OVERFLOW);
                Error::corrupt(format!("could not append to file \"{}\": an earlier append failed", path.display()))
            })?;
            overflow_end = Some(write_end(adding.io(), end, &bytes, true)?);
        }
        write_at(adding.io(), &self.entries, &self.entries_path, at(position as usize), &write_entry(&entry))?;
        let mut state = self.state.write(adding.io());
        if let Some(end) = overflow_end {
            state.overflow.insert(position, entry.parents[1..].to_vec());
            state.overflow_end = Some(end);
        }
        state.count = position + 1;
        state.pending.insert(commit.address(), position);
        let full = state.pending.len() >= PENDING;
        drop(state);
        if full {
            self.write_run(adding.io())?;
        }
        Ok(position)
    }

    /// write_run writes the pending commits' positions as a run of the address table, merging runs as the address
    /// index merges them, and names the runs durably.
    fn write_run(&self, io: &mut Io) -> Result<()> {
        let (mut entries, mut index, count) = {
            let state = self.state.read(io);
            let entries: Vec<(Address, u64)> = state.pending.iter().map(|(&a, &p)| (a, p as u64)).collect();
            (entries, state.index.clone(), state.count)
        };
        entries.sort();
        index.add(Run::write(io, &self.dir.join(PackId::new().file_name("idx")), &entries)?);
        let mut replaced = Vec::new();
        while let Some(from) = index.to_merge() {
            let to = index.runs().len();
            let merged = index.merged(io, from, to)?;
            let run = Run::write(io, &self.dir.join(PackId::new().file_name("idx")), &merged)?;
            replaced.extend(index.replace(from, to, run));
        }
        sync(io, &self.entries, &self.entries_path)?;
        let mut text = count.to_string();
        for run in index.runs() {
            text.push('\n');
            text.push_str(&run.path().file_name().unwrap_or_default().to_string_lossy());
        }
        write_file(io, &self.dir.join(RUNS), text.as_bytes())?;
        {
            let mut state = self.state.write(io);
            for (address, _) in &entries {
                state.pending.remove(address);
            }
            state.index = index;
            state.indexed = count;
        }
        for run in replaced {
            let path = run.path().to_path_buf();
            drop(run);
            remove_file(io, &path)?;
        }
        Ok(())
    }

    /// ensure returns a commit's position, adding it and every ancestor the graph lacks from their records, parents
    /// first, with filters that match every object, since which objects they changed is unknown.
    pub fn ensure(&self, io: &mut Io, store: &dyn NodeStore, commit: &Published) -> Result<u32> {
        if let Some(position) = self.position(io, &commit.address())? {
            return Ok(position);
        }
        let mut stack = vec![(commit.clone(), false)];
        let mut records: HashMap<Address, Commit> = HashMap::default();
        while let Some((tree, expanded)) = stack.pop() {
            if self.position(io, &tree.address())?.is_some() {
                continue;
            }
            if expanded {
                let record = records.remove(&tree.address()).ok_or(Error::Missing(tree.address(), None))?;
                self.add(io, &tree, &record, u128::MAX)?;
                continue;
            }
            let record: Commit = read_chunk(io, store, COMMIT, &tree)?;
            let address = tree.address();
            stack.push((tree, true));
            for parent in record.parents.iter().rev() {
                stack.push((parent.clone(), false));
            }
            records.insert(address, record);
        }
        self.position(io, &commit.address())?.ok_or(Error::Missing(commit.address(), None))
    }

    /// log calls the function with each commit reachable from the heads and from none of the excluded commits, in
    /// Dolt's log order: generation first, then author time, newest first, so a commit comes before its parents. It
    /// stops when the function returns false.
    pub fn log(
        &self,
        io: &mut Io,
        heads: &[u32],
        excluded: &[u32],
        mut visit: impl FnMut(&mut Io, u32, &Entry) -> Result<bool>,
    ) -> Result<()> {
        let mut walk = Walk { graph: self, heap: BinaryHeap::new(), hidden: HashMap::default(), visible: 0 };
        for &position in heads {
            walk.push(io, position, false)?;
        }
        for &position in excluded {
            walk.push(io, position, true)?;
        }
        while walk.visible > 0 {
            let Some((_, _, position)) = walk.heap.pop() else { break };
            let hidden = walk.hidden[&position];
            let entry = self.entry(io, position)?;
            if !hidden {
                walk.visible -= 1;
                if !visit(io, position, &entry)? {
                    return Ok(());
                }
            }
            for parent in entry.parents {
                walk.push(io, parent, hidden)?;
            }
        }
        Ok(())
    }

    /// merge_bases returns the common ancestors of two commits that no other common ancestor descends from, newest
    /// committer time first and then lowest address, reading their commits from a store, as Dolt's `MergeBases` sorts
    /// them, whose first is the base Dolt's three-dot forms use.
    pub fn merge_bases(&self, io: &mut Io, store: &dyn NodeStore, a: u32, b: u32) -> Result<Vec<u32>> {
        const STALE: u8 = 4;
        let mut marks: HashMap<u32, u8> = HashMap::from_iter([(a, 1)]);
        *marks.entry(b).or_default() |= 2;
        let mut heap = BinaryHeap::new();
        for &position in marks.keys() {
            let entry = self.entry(io, position)?;
            heap.push((entry.generation, entry.commit.address(), position));
        }
        let mut found = Vec::new();
        while heap.iter().any(|&(_, _, position)| marks[&position] & STALE == 0) {
            let Some((_, _, position)) = heap.pop() else { break };
            let mut mark = marks[&position];
            if mark == 3 {
                found.push(position);
                mark |= STALE;
            }
            for parent in self.entry(io, position)?.parents {
                let old = marks.get(&parent).copied().unwrap_or(0);
                marks.insert(parent, old | mark);
                if old == 0 {
                    let entry = self.entry(io, parent)?;
                    heap.push((entry.generation, entry.commit.address(), parent));
                }
            }
        }
        let mut dated = Vec::with_capacity(found.len());
        for &base in &found {
            let mut descended = false;
            for &other in found.iter().filter(|&&other| other != base) {
                descended |= self.is_ancestor(io, base, other)?;
            }
            if !descended {
                let commit = self.entry(io, base)?.commit;
                let committed: Commit = read_chunk(io, store, COMMIT, &commit)?;
                let committed = committed.committer.millis;
                dated.push((std::cmp::Reverse(committed), commit.address(), base));
            }
        }
        dated.sort_unstable();
        Ok(dated.into_iter().map(|(.., base)| base).collect())
    }

    /// is_ancestor reports whether a commit is the other or one of its ancestors, walking no lower than its
    /// generation.
    pub fn is_ancestor(&self, io: &mut Io, ancestor: u32, of: u32) -> Result<bool> {
        let floor = self.entry(io, ancestor)?.generation;
        let mut pending = vec![of];
        let mut seen = HashSet::from_iter([of]);
        while let Some(position) = pending.pop() {
            if position == ancestor {
                return Ok(true);
            }
            let entry = self.entry(io, position)?;
            if entry.generation <= floor {
                continue;
            }
            pending.extend(entry.parents.into_iter().filter(|p| seen.insert(*p)));
        }
        Ok(false)
    }

    /// count returns how many commits are reachable from the heads.
    pub fn count(&self, io: &mut Io, heads: &[u32]) -> Result<u64> {
        let mut seen: HashSet<u32> = heads.iter().copied().collect();
        let mut pending: Vec<u32> = seen.iter().copied().collect();
        while let Some(position) = pending.pop() {
            pending.extend(self.entry(io, position)?.parents.into_iter().filter(|p| seen.insert(*p)));
        }
        Ok(seen.len() as u64)
    }
}

/// Walk is a log walk: the commits waiting, highest first, whether each commit seen is hidden by an excluded commit,
/// and how many waiting commits are not.
struct Walk<'a> {
    graph: &'a CommitGraph,
    heap: BinaryHeap<(u32, i64, u32)>,
    hidden: HashMap<u32, bool>,
    visible: usize,
}

impl Walk<'_> {
    /// push adds a commit to the walk, or hides one already waiting. A commit's children always come off the heap
    /// before it, since its generation is lower, so it is hidden before it comes off itself.
    fn push(&mut self, io: &mut Io, position: u32, hidden: bool) -> Result<()> {
        match self.hidden.get(&position) {
            Some(true) => {}
            Some(false) => {
                if hidden {
                    self.hidden.insert(position, true);
                    self.visible -= 1;
                }
            }
            None => {
                self.hidden.insert(position, hidden);
                if !hidden {
                    self.visible += 1;
                }
                let entry = self.graph.entry(io, position)?;
                self.heap.push((entry.generation, entry.time, position));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;
    use crate::records::{Signature, write_chunk};
    use trees::MemoryStore;

    /// stored returns a writer's name as a stored one of a repository, for tests alone.
    fn stored(repo: RepoId, name: &impl trees::Named) -> Published {
        let (address, locator) = name.parts();
        Published::decoded(repo, address, locator)
    }

    /// commit writes a commit of the parents with the author time and returns it with its record.
    fn commit(
        io: &mut Io,
        store: &mut MemoryStore,
        parents: &[&(Published, Commit)],
        millis: i64,
    ) -> (Published, Commit) {
        let height = parents.iter().map(|p| p.1.height).max().unwrap_or(0) + 1;
        let root = Published::decoded(store.repo(), Address::of(&millis.to_le_bytes()), Locator::default());
        let author = Signature { millis, ..Signature::default() };
        #[expect(clippy::disallowed_methods, reason = "the test's commits name made-up roots")]
        let checked = crate::records::Checked::validated(root.clone());
        let record = Commit {
            roles: root,
            root: checked,
            parents: parents.iter().map(|p| p.0.clone()).collect(),
            height,
            committer: author.clone(),
            author,
            message: String::new(),
        };
        let repo = store.repo();
        (stored(repo, &write_chunk(io, store, COMMIT, &record).unwrap()), record)
    }

    #[test]
    fn logs_merge_bases_and_ancestry_follow_dolt() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let mut store = MemoryStore::new();
        let c0 = commit(io, &mut store, &[], 0);
        let c1 = commit(io, &mut store, &[&c0], 10);
        let c2 = commit(io, &mut store, &[&c1], 20);
        let s1 = commit(io, &mut store, &[&c1], 25);
        let m = commit(io, &mut store, &[&c2, &s1], 30);
        let graph = CommitGraph::open(io, dir.path(), store.repo(), &crate::SyncedLists::new()).unwrap();
        let at = graph.ensure(io, &store, &m.0).unwrap();
        assert_eq!(graph.len(io), 5);
        let position = |io: &mut Io, c: &(Published, Commit)| graph.position(io, &c.0.address()).unwrap().unwrap();
        let log = |io: &mut Io, heads: &[u32], excluded: &[u32]| {
            let mut out = Vec::new();
            graph
                .log(io, heads, excluded, |_, p, _| {
                    out.push(p);
                    Ok(true)
                })
                .unwrap();
            out
        };
        let [p0, p1, p2, ps] = [&c0, &c1, &c2, &s1].map(|c| position(io, c));
        assert_eq!(log(io, &[at], &[]), [at, ps, p2, p1, p0]);
        assert_eq!(log(io, &[at], &[p2]), [at, ps]);
        assert_eq!(graph.merge_bases(io, &store, p2, ps).unwrap(), [p1]);
        assert!(graph.is_ancestor(io, p1, at).unwrap());
        assert!(!graph.is_ancestor(io, ps, p2).unwrap());
        assert_eq!(graph.count(io, &[at]).unwrap(), 5);
        assert_eq!(graph.entry(io, at).unwrap().parents, [p2, ps]);
        drop(graph);
        let reopened = CommitGraph::open(io, dir.path(), store.repo(), &crate::SyncedLists::new()).unwrap();
        assert_eq!(reopened.position(io, &s1.0.address()).unwrap(), Some(position_of(io, &reopened, &s1)));
        assert_eq!(reopened.len(io), 5);
    }

    /// position_of returns a commit's position in a graph.
    fn position_of(io: &mut Io, graph: &CommitGraph, c: &(Published, Commit)) -> u32 {
        graph.position(io, &c.0.address()).unwrap().unwrap()
    }

    #[test]
    fn long_histories_index_their_addresses_in_runs() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let mut store = MemoryStore::new();
        let graph = CommitGraph::open(io, dir.path(), store.repo(), &crate::SyncedLists::new()).unwrap();
        let mut last = commit(io, &mut store, &[], 0);
        let first = last.clone();
        graph.add(io, &last.0, &last.1, filter_of([1])).unwrap();
        for i in 1..10_000 {
            last = commit(io, &mut store, &[&last], i);
            graph.add(io, &last.0, &last.1, filter_of([i as u64])).unwrap();
        }
        drop(graph);
        let graph = CommitGraph::open(io, dir.path(), store.repo(), &crate::SyncedLists::new()).unwrap();
        assert_eq!(position_of(io, &graph, &first), 0);
        assert_eq!(position_of(io, &graph, &last), 9_999);
        assert_eq!(graph.count(io, &[9_999]).unwrap(), 10_000);
        assert!(graph.state.read(io).index.runs().len() <= 2);
        assert_eq!(graph.entry(io, 9_999).unwrap().filter, filter_of([9_999]));
    }

    #[test]
    fn torn_entries_are_dropped_and_added_again() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let mut store = MemoryStore::new();
        let c0 = commit(io, &mut store, &[], 0);
        let c1 = commit(io, &mut store, &[&c0], 10);
        let c2 = commit(io, &mut store, &[&c0], 20);
        let c3 = commit(io, &mut store, &[&c0], 30);
        let m = commit(io, &mut store, &[&c1, &c2, &c3], 40);
        let graph = CommitGraph::open(io, dir.path(), store.repo(), &crate::SyncedLists::new()).unwrap();
        let at = graph.ensure(io, &store, &m.0).unwrap();
        drop(graph);
        let path = dir.path().join("entries");
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[GENERATION_HEADER + at as usize * ENTRY + 40] ^= 1;
        bytes.extend_from_slice(&[0; 7]);
        std::fs::write(&path, bytes).unwrap();
        let graph = CommitGraph::open(io, dir.path(), store.repo(), &crate::SyncedLists::new()).unwrap();
        assert_eq!(graph.len(io), at);
        assert_eq!(graph.ensure(io, &store, &m.0).unwrap(), at);
        let parents = [position_of(io, &graph, &c1), position_of(io, &graph, &c2), position_of(io, &graph, &c3)];
        assert_eq!(graph.entry(io, at).unwrap().parents, parents);
        drop(graph);
        let graph = CommitGraph::open(io, dir.path(), store.repo(), &crate::SyncedLists::new()).unwrap();
        assert_eq!(graph.len(io), at + 1);
        assert_eq!(graph.entry(io, at).unwrap().parents, parents);
    }

    #[test]
    fn criss_cross_merges_have_two_merge_bases() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let mut store = MemoryStore::new();
        let root = commit(io, &mut store, &[], 0);
        let a = commit(io, &mut store, &[&root], 10);
        let b = commit(io, &mut store, &[&root], 20);
        let (a, b) = if a.0.address() > b.0.address() { (a, b) } else { (b, a) };
        let ab = commit(io, &mut store, &[&a, &b], 30);
        let ba = commit(io, &mut store, &[&b, &a], 40);
        let graph = CommitGraph::open(io, dir.path(), store.repo(), &crate::SyncedLists::new()).unwrap();
        let (x, y) = (graph.ensure(io, &store, &ab.0).unwrap(), graph.ensure(io, &store, &ba.0).unwrap());
        let (newer, older) = match a.1.committer.millis > b.1.committer.millis {
            true => (position_of(io, &graph, &a), position_of(io, &graph, &b)),
            false => (position_of(io, &graph, &b), position_of(io, &graph, &a)),
        };
        assert_eq!(graph.merge_bases(io, &store, x, y).unwrap(), vec![newer, older]);
        assert_eq!(graph.merge_bases(io, &store, y, x).unwrap(), vec![newer, older]);
        assert_eq!(graph.merge_bases(io, &store, x, older).unwrap(), vec![older]);
    }

    #[test]
    fn a_damaged_overflow_record_with_a_whole_one_after_it_sets_the_graph_aside_to_build_again() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let mut store = MemoryStore::new();
        let c0 = commit(io, &mut store, &[], 0);
        let (c1, c2, c3) = (
            commit(io, &mut store, &[&c0], 10),
            commit(io, &mut store, &[&c0], 20),
            commit(io, &mut store, &[&c0], 30),
        );
        let (m1, m2) = (commit(io, &mut store, &[&c1, &c2, &c3], 40), commit(io, &mut store, &[&c3, &c2, &c1], 50));
        let graph = CommitGraph::open(io, dir.path(), store.repo(), &crate::SyncedLists::new()).unwrap();
        graph.ensure(io, &store, &m1.0).unwrap();
        graph.ensure(io, &store, &m2.0).unwrap();
        drop(graph);
        let path = dir.path().join(OVERFLOW);
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[8] ^= 1;
        std::fs::write(&path, &bytes).unwrap();
        let graph = CommitGraph::open(io, dir.path(), store.repo(), &crate::SyncedLists::new()).unwrap();
        let damage = graph.damage().unwrap_or_default();
        assert!(damage.contains("overflow\" is damaged at offset 0"), "{damage}");
        let at = graph.ensure(io, &store, &m1.0).unwrap();
        let parents = [&c1, &c2, &c3].map(|c| position_of(io, &graph, c));
        assert_eq!(graph.entry(io, at).unwrap().parents, parents);
    }

    #[test]
    fn a_missing_overflow_file_sets_the_graph_aside_rather_than_dropping_the_parents_it_held() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let mut store = MemoryStore::new();
        let c0 = commit(io, &mut store, &[], 0);
        let (c1, c2, c3) = (
            commit(io, &mut store, &[&c0], 10),
            commit(io, &mut store, &[&c0], 20),
            commit(io, &mut store, &[&c0], 30),
        );
        let m = commit(io, &mut store, &[&c1, &c2, &c3], 40);
        let graph = CommitGraph::open(io, dir.path(), store.repo(), &crate::SyncedLists::new()).unwrap();
        graph.ensure(io, &store, &m.0).unwrap();
        drop(graph);
        std::fs::remove_file(dir.path().join(OVERFLOW)).unwrap();
        let graph = CommitGraph::open(io, dir.path(), store.repo(), &crate::SyncedLists::new()).unwrap();
        assert!(graph.damage().is_some_and(|damage| damage.contains("overflow")), "{:?}", graph.damage());
        let at = graph.ensure(io, &store, &m.0).unwrap();
        let parents = [&c1, &c2, &c3].map(|c| position_of(io, &graph, c));
        assert_eq!(graph.entry(io, at).unwrap().parents, parents);
    }

    #[test]
    fn case_graph_damage_rebuilds_the_graph() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let mut store = MemoryStore::new();
        let c0 = commit(io, &mut store, &[], 0);
        let c1 = commit(io, &mut store, &[&c0], 10);
        let graph = CommitGraph::open(io, dir.path(), store.repo(), &crate::SyncedLists::new()).unwrap();
        let at = graph.ensure(io, &store, &c1.0).unwrap();
        drop(graph);
        let path = dir.path().join("entries");
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[40] ^= 1;
        std::fs::write(&path, &bytes).unwrap();
        let graph = CommitGraph::open(io, dir.path(), store.repo(), &crate::SyncedLists::new()).unwrap();
        let names: Vec<String> = chunks::file::file_names(io, dir.path()).unwrap();
        assert!(names.iter().any(|name| name.starts_with("entries") && name.contains("damaged")), "{names:?}");
        assert_eq!(graph.ensure(io, &store, &c1.0).unwrap(), at);
        assert_eq!(graph.entry(io, at).unwrap().parents, [position_of(io, &graph, &c0)]);
    }

    #[test]
    fn an_entry_damaged_after_the_open_is_refused_by_reads_and_relocations_naming_its_offset() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let mut store = MemoryStore::new();
        let c0 = commit(io, &mut store, &[], 0);
        let c1 = commit(io, &mut store, &[&c0], 10);
        let graph = CommitGraph::open(io, dir.path(), store.repo(), &crate::SyncedLists::new()).unwrap();
        let at = graph.ensure(io, &store, &c1.0).unwrap();
        let path = dir.path().join("entries");
        let mut bytes = std::fs::read(&path).unwrap();
        let offset = GENERATION_HEADER + at as usize * ENTRY;
        bytes[offset + 40] ^= 1;
        std::fs::write(&path, &bytes).unwrap();
        let read = graph.entry(io, at);
        assert!(matches!(&read, Err(Error::Damaged { offset: o, .. }) if *o == offset as u64), "{read:?}");
        let relocated = graph.relocate(io, |_, locator| Some(Locator { pack: locator.pack + 1, ..locator }));
        assert!(matches!(&relocated, Err(Error::Damaged { offset: o, .. }) if *o <= offset as u64), "{relocated:?}");
        assert_eq!(std::fs::read(&path).unwrap()[offset..offset + ENTRY], bytes[offset..offset + ENTRY]);
    }

    #[test]
    fn damage_in_the_last_entry_a_checkpoint_synced_sets_the_graph_aside_rather_than_cut_it_as_torn() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let mut store = MemoryStore::new();
        let c0 = commit(io, &mut store, &[], 0);
        let c1 = commit(io, &mut store, &[&c0], 10);
        let c2 = commit(io, &mut store, &[&c1], 20);
        let graph = CommitGraph::open(io, dir.path(), store.repo(), &crate::SyncedLists::new()).unwrap();
        graph.ensure(io, &store, &c2.0).unwrap();
        let synced: crate::SyncedLists = graph.synced(io).unwrap().into_iter().collect();
        drop(graph);
        let path = dir.path().join(ENTRIES);
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[at(2) as usize + 40] ^= 1;
        std::fs::write(&path, &bytes).unwrap();
        let cut = CommitGraph::open_whole(io, dir.path(), store.repo(), &crate::SyncedLists::new());
        assert!(cut.is_ok_and(|graph| graph.len(io) == 2));
        std::fs::write(&path, &bytes).unwrap();
        let refused = CommitGraph::open_whole(io, dir.path(), store.repo(), &synced).err().unwrap();
        assert!(refused.to_string().contains(&format!("offset {}", at(2))), "{refused}");
        let graph = CommitGraph::open(io, dir.path(), store.repo(), &synced).unwrap();
        assert!(graph.damage().is_some() && graph.is_empty(io));
    }

    #[test]
    fn a_commit_added_while_another_is_being_added_waits_and_both_keep_their_entries() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let mut store = MemoryStore::new();
        let c0 = commit(io, &mut store, &[], 0);
        let (left, right) = (commit(io, &mut store, &[&c0], 10), commit(io, &mut store, &[&c0], 20));
        let graph = CommitGraph::open(io, dir.path(), store.repo(), &crate::SyncedLists::new()).unwrap();
        graph.ensure(io, &store, &c0.0).unwrap();
        let finished = chunks::thread::finished_while_paused(
            io,
            |io, pause| crate::HOLD_HOOKS.lock(io).push((dir.path().to_path_buf(), pause)),
            |io| _ = graph.add(io, &left.0, &left.1, 0).unwrap(),
            |io| _ = graph.add(io, &right.0, &right.1, 0).unwrap(),
        );
        assert!(!finished, "a commit was added beside another");
        assert_eq!(graph.len(io), 3);
        let at = |io: &mut Io, c: &(Published, Commit)| graph.position(io, &c.0.address()).unwrap().unwrap();
        let (l, r) = (at(io, &left), at(io, &right));
        assert_ne!(l, r);
        assert_eq!(graph.entry(io, l).unwrap().commit, left.0);
        assert_eq!(graph.entry(io, r).unwrap().commit, right.0);
    }
}
