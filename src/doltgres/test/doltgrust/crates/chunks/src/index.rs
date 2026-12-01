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

//! The address index, which finds a chunk by its address alone. It is a set of runs, each a file of entries sorted
//! by address in 4 KB blocks, each ending in a checksum of its entries, of which only the first address of each block
//! stays in memory. Each pack writes its
//! entries as a run, and runs are merged so that a lookup reads few of them. An address repeats in a run once for each
//! pack holding a copy of its chunk, the newest first in the order a merge gives them (a newer run's entries first),
//! so that retiring one copy hides no other. Runs can hold any fixed-size value for an address, such as a commit's
//! position in the commit graph.

use std::fs::File;
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::file::{read_at, write_file};
use crate::thread::Io;
use crate::{Action, Address, Error, Locator, Result};

/// SHORT_WRITE is the directory whose next run write leaves its last entry out, for tests of what reads a run back.
#[cfg(test)]
pub(crate) static SHORT_WRITE: crate::lock::IoMutex<Option<PathBuf>> = crate::lock::IoMutex::new(None);

/// MAGIC starts and ends every run file.
const MAGIC: [u8; 8] = [0x5d, 0x0b, 0xc6, 0x92, 0x3f, 0x7e, 0x18, 0xe8];

/// BLOCK is the size of a run's blocks.
const BLOCK: usize = 4096;

/// Fixed is a value of fixed size that a run keeps for each address.
pub trait Fixed: Copy + PartialEq {
    /// LEN is the value's size.
    const LEN: usize;

    /// write appends the value's bytes.
    fn write(&self, out: &mut Vec<u8>);

    /// read reads the value's bytes.
    fn read(bytes: &[u8]) -> Self;
}

impl Fixed for Locator {
    const LEN: usize = crate::trailer::LOCATOR_LEN;

    fn write(&self, out: &mut Vec<u8>) {
        Locator::write(self, out);
    }

    fn read(bytes: &[u8]) -> Locator {
        Locator::read(bytes)
    }
}

impl Fixed for u64 {
    const LEN: usize = 8;

    fn write(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.to_le_bytes());
    }

    fn read(bytes: &[u8]) -> u64 {
        u64::from_le_bytes(bytes[..8].try_into().unwrap())
    }
}

/// entry returns the size of an entry of a run of the value: the address and the value.
const fn entry<V: Fixed>() -> usize {
    32 + V::LEN
}

/// SUM is the size of the checksum that ends each block.
const SUM: usize = 8;

/// per_block returns the number of entries in a block of a run of the value.
const fn per_block<V: Fixed>() -> usize {
    (BLOCK - SUM) / entry::<V>()
}

/// FOOTER is the size of a run's footer: the entry count, the checksum, and the magic.
const FOOTER: usize = 24;

/// Backing is where a run's bytes are read from: its file, or memory for a run a process that changes no file built.
enum Backing {
    File(File),
    Memory(Vec<u8>),
}

impl Backing {
    /// read reads bytes at an offset.
    fn read(&self, io: &mut Io, path: &Path, offset: u64, len: usize) -> Result<Vec<u8>> {
        match self {
            Backing::File(file) => read_at(io, file, path, offset, len),
            Backing::Memory(bytes) => {
                let read = bytes.get(offset as usize..offset as usize + len).map(<[u8]>::to_vec);
                read.ok_or_else(|| Error::corrupt(format!("address index run {} is corrupt", path.display())))
            }
        }
    }
}

/// Run is an open run file of a value for each address, by default a chunk's locator.
pub struct Run<V: Fixed = Locator> {
    path: PathBuf,
    backing: Backing,
    count: u64,
    /// The first address of each block.
    fences: Vec<Address>,
    /// Where the run's bytes begin in its file, past its start for the address table a pack holds.
    at: u64,
    value: PhantomData<V>,
}

impl<V: Fixed> Run<V> {
    /// write writes a run of entries sorted by address to the path and opens it.
    pub fn write(io: &mut Io, path: &Path, entries: &[(Address, V)]) -> Result<Run<V>> {
        #[cfg(test)]
        let entries = match SHORT_WRITE.lock(io).take_if(|dir| path.parent() == Some(dir.as_path())) {
            Some(_) => &entries[..entries.len().saturating_sub(1)],
            None => entries,
        };
        write_file(io, path, &Run::<V>::encode(entries)?)?;
        Run::open(io, path)
    }

    /// in_memory returns a run of entries sorted by address kept in memory under the path its file would have, for a
    /// process that changes no file.
    pub fn in_memory(io: &mut Io, path: &Path, entries: &[(Address, V)]) -> Result<Run<V>> {
        let bytes = Run::<V>::encode(entries)?;
        Run::read(io, path, bytes.len(), Backing::Memory(bytes))
    }

    /// decode returns the run whose bytes another file holds at an offset, as a pack holds its own run, named by that
    /// file.
    pub fn decode(io: &mut Io, path: &Path, at: u64, bytes: Vec<u8>) -> Result<Run<V>> {
        Ok(Run { at, ..Run::read(io, path, bytes.len(), Backing::Memory(bytes))? })
    }

    /// encode returns the bytes of a run of entries sorted by address.
    pub(crate) fn encode(entries: &[(Address, V)]) -> Result<Vec<u8>> {
        crate::invariant!(entries.windows(2).all(|w| w[0].0 <= w[1].0), "I1d: a run's entries are written unsorted");
        let blocks = entries.len().div_ceil(per_block::<V>());
        let mut out = Vec::with_capacity(8 + blocks * (BLOCK + 32) + FOOTER);
        out.extend_from_slice(&MAGIC);
        for block in entries.chunks(per_block::<V>()) {
            let start = out.len();
            for (address, value) in block {
                out.extend_from_slice(&address.0);
                value.write(&mut out);
            }
            out.resize(start + BLOCK - SUM, 0);
            let sum = xxhash_rust::xxh3::xxh3_64(&out[start..]);
            out.extend_from_slice(&sum.to_le_bytes());
        }
        let fences_at = out.len();
        for block in entries.chunks(per_block::<V>()) {
            out.extend_from_slice(&block[0].0.0);
        }
        out.extend_from_slice(&(entries.len() as u64).to_le_bytes());
        let checksum = xxhash_rust::xxh3::xxh3_64(&out[fences_at..]);
        out.extend_from_slice(&checksum.to_le_bytes());
        out.extend_from_slice(&MAGIC);
        Ok(out)
    }

    /// open opens a run file, reading its fences.
    pub fn open(io: &mut Io, path: &Path) -> Result<Run<V>> {
        let file = File::open(path).map_err(Error::file(Action::Open, path))?;
        let size = file.metadata().map_err(Error::file(Action::Stat, path))?.len() as usize;
        Run::read(io, path, size, Backing::File(file))
    }

    /// read opens a run of a size from where its bytes are, reading its fences.
    fn read(io: &mut Io, path: &Path, size: usize, backing: Backing) -> Result<Run<V>> {
        let corrupt = || Error::corrupt(format!("address index run {} is corrupt", path.display()));
        if size < 8 + FOOTER {
            return Err(corrupt());
        }
        let footer = backing.read(io, path, (size - FOOTER) as u64, FOOTER)?;
        if footer[16..] != MAGIC {
            return Err(corrupt());
        }
        let count = u64::from_le_bytes(footer[..8].try_into().unwrap());
        let blocks = (count as usize).div_ceil(per_block::<V>());
        let fences_at = 8 + blocks * BLOCK;
        if fences_at + blocks * 32 + FOOTER != size {
            return Err(corrupt());
        }
        let tail = backing.read(io, path, fences_at as u64, size - fences_at)?;
        let checksum = u64::from_le_bytes(footer[8..16].try_into().unwrap());
        if xxhash_rust::xxh3::xxh3_64(&tail[..blocks * 32 + 8]) != checksum {
            return Err(corrupt());
        }
        let fences = tail[..blocks * 32].chunks(32).map(|f| Address(f.try_into().unwrap())).collect();
        Ok(Run { path: path.to_path_buf(), backing, count, fences, at: 0, value: PhantomData })
    }

    /// path returns the run's file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// len returns the number of entries.
    pub fn len(&self) -> u64 {
        self.count
    }

    /// is_empty reports whether the run has no entries.
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// per_block returns the number of entries a block holds.
    pub(crate) fn per_block() -> usize {
        per_block::<V>()
    }

    /// blocks returns the number of blocks.
    pub fn blocks(&self) -> usize {
        self.fences.len()
    }

    /// fence returns the first address of the block at the position.
    pub fn fence(&self, i: usize) -> Address {
        self.fences[i]
    }

    /// block reads the entries of the block at the position once its checksum matches, refusing a damaged block by
    /// the run's file and the block's offset.
    pub fn block(&self, io: &mut Io, i: usize) -> Result<Vec<(Address, V)>> {
        let entries = (self.count as usize - i * per_block::<V>()).min(per_block::<V>());
        let offset = (8 + i * BLOCK) as u64;
        let bytes = self.backing.read(io, &self.path, offset, BLOCK)?;
        let offset = self.at + offset;
        if xxhash_rust::xxh3::xxh3_64(&bytes[..BLOCK - SUM]).to_le_bytes() != bytes[BLOCK - SUM..] {
            let message = format!(
                "address index block at offset {offset} of file \"{}\" fails its checksum",
                self.path.display()
            );
            return Err(Error::Damaged { path: self.path.clone(), offset, message });
        }
        let bytes = &bytes[..entries * entry::<V>()];
        Ok(bytes.chunks(entry::<V>()).map(|e| (Address(e[..32].try_into().unwrap()), V::read(&e[32..]))).collect())
    }

    /// get returns the first value of the address that the function keeps, if the run has one.
    pub fn get(&self, io: &mut Io, address: &Address, keep: impl Fn(&V) -> bool) -> Result<Option<V>> {
        let first = self.fences.partition_point(|f| f < address).saturating_sub(1);
        for i in first..self.fences.partition_point(|f| f <= address) {
            let block = self.block(io, i)?;
            let at = block.partition_point(|e| e.0 < *address);
            if let Some(found) = block[at..].iter().take_while(|e| e.0 == *address).map(|e| e.1).find(|v| keep(v)) {
                return Ok(Some(found));
            }
        }
        Ok(None)
    }

    /// range returns the entries whose addresses lie between the two, inclusive, in address order.
    pub fn range(&self, io: &mut Io, low: &Address, high: &Address) -> Result<Vec<(Address, V)>> {
        let first = self.fences.partition_point(|f| f < low).saturating_sub(1);
        let end = self.fences.partition_point(|f| f <= high);
        let mut out = Vec::new();
        for i in first..end {
            out.extend(self.block(io, i)?.into_iter().filter(|(a, _)| a >= low && a <= high));
        }
        Ok(out)
    }

    /// entries returns every entry in address order.
    pub fn entries(&self, io: &mut Io) -> Result<Vec<(Address, V)>> {
        #[cfg(test)]
        ENTRIES_READ.with(|read| read.set(read.get() + 1));
        let mut out = Vec::with_capacity(self.count as usize);
        for i in 0..self.fences.len() {
            out.extend(self.block(io, i)?);
        }
        Ok(out)
    }
}

#[cfg(test)]
thread_local! {
    /// ENTRIES_READ counts the runs whose entries the thread read whole, for tests of what reads them.
    pub(crate) static ENTRIES_READ: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// AddressIndex is a set of runs, newest last, which a clone shares, so that a reader searches it outside the lock it
/// is kept under.
pub struct AddressIndex<V: Fixed = Locator> {
    runs: Vec<Arc<Run<V>>>,
}

impl<V: Fixed> Default for AddressIndex<V> {
    fn default() -> AddressIndex<V> {
        AddressIndex { runs: Vec::new() }
    }
}

impl<V: Fixed> Clone for AddressIndex<V> {
    fn clone(&self) -> AddressIndex<V> {
        AddressIndex { runs: self.runs.clone() }
    }
}

impl<V: Fixed> AddressIndex<V> {
    /// new returns an index of the runs, newest last.
    pub fn new(runs: Vec<Run<V>>) -> AddressIndex<V> {
        AddressIndex { runs: runs.into_iter().map(Arc::new).collect() }
    }

    /// add adds a run as the newest.
    pub fn add(&mut self, run: Run<V>) {
        self.runs.push(Arc::new(run));
    }

    /// runs returns the runs, newest last.
    pub fn runs(&self) -> &[Arc<Run<V>>] {
        &self.runs
    }

    /// get returns the value of the address from the newest run that has one.
    pub fn get(&self, io: &mut Io, address: &Address) -> Result<Option<V>> {
        for run in self.runs.iter().rev() {
            if let Some(locator) = run.get(io, address, |_| true)? {
                return Ok(Some(locator));
            }
        }
        Ok(None)
    }

    /// all returns every value of the address, each once, from the newest run to the oldest.
    pub fn all(&self, io: &mut Io, address: &Address) -> Result<Vec<V>> {
        let mut out = Vec::new();
        for run in self.runs.iter().rev() {
            for (_, value) in run.range(io, address, address)? {
                if !out.contains(&value) {
                    out.push(value);
                }
            }
        }
        Ok(out)
    }

    /// with_prefix returns the entries in the index whose address's text starts with the prefix.
    pub fn with_prefix(&self, io: &mut Io, prefix: &str) -> Result<Vec<(Address, V)>> {
        let Some((low, high)) = Address::prefix_range(prefix) else { return Ok(Vec::new()) };
        let mut out = Vec::new();
        for run in &self.runs {
            out.extend(run.range(io, &low, &high)?.into_iter().filter(|(a, _)| a.has_prefix(prefix)));
        }
        Ok(out)
    }

    /// to_merge returns where the newest runs that the next merge combines begin: each older run joins while it is
    /// at most twice the size of the newer ones it would join, so the index keeps a number of runs that grows with
    /// the logarithm of its size. It returns None when no merge is due.
    pub fn to_merge(&self) -> Option<usize> {
        let mut from = self.runs.len().checked_sub(1)?;
        let mut newer = self.runs[from].len();
        while from > 0 && self.runs[from - 1].len() <= 2 * newer {
            newer += self.runs[from - 1].len();
            from -= 1;
        }
        (from + 1 < self.runs.len()).then_some(from)
    }

    /// merged returns the entries of the runs at the positions `from..to`, each once, in address order with a newer
    /// run's entries for an address first.
    pub fn merged(&self, io: &mut Io, from: usize, to: usize) -> Result<Vec<(Address, V)>> {
        let mut entries: Vec<(Address, V)> = Vec::new();
        for run in self.runs[from..to].iter().rev() {
            entries.extend(run.entries(io)?);
        }
        entries.sort_by_key(|a| a.0);
        let mut merged: Vec<(Address, V)> = Vec::with_capacity(entries.len());
        for entry in entries {
            if !merged.iter().rev().take_while(|kept| kept.0 == entry.0).any(|kept| *kept == entry) {
                merged.push(entry);
            }
        }
        Ok(merged)
    }

    /// remove takes the runs out of the index that a test picks and returns them, whose files can be removed once no
    /// reader uses them.
    pub fn remove(&mut self, pick: impl Fn(&Run<V>) -> bool) -> Vec<Arc<Run<V>>> {
        let (removed, kept) = std::mem::take(&mut self.runs).into_iter().partition(|run| pick(run));
        self.runs = kept;
        removed
    }

    /// replace puts one run in place of the runs at the positions `from..to` and returns the runs it replaced, whose
    /// files can be removed once no reader uses them.
    pub fn replace(&mut self, from: usize, to: usize, run: Run<V>) -> Vec<Arc<Run<V>>> {
        self.runs.splice(from..to, [Arc::new(run)]).collect()
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;

    fn entries(range: std::ops::Range<u32>, pack: u32) -> Vec<(Address, Locator)> {
        let mut out: Vec<_> = range
            .map(|i| (Address::of(&i.to_le_bytes()), Locator { pack, offset: i as u64 * 10, len: i + 1 }))
            .collect();
        out.sort_by_key(|a| a.0);
        out
    }

    #[test]
    fn finds_entries_and_merges_runs() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let first = entries(0..1000, 1);
        let mut index = AddressIndex::new(vec![Run::write(io, &dir.path().join("a.idx"), &first).unwrap()]);
        index.add(Run::write(io, &dir.path().join("b.idx"), &entries(500..1500, 2)).unwrap());
        index.add(Run::write(io, &dir.path().join("c.idx"), &[]).unwrap());
        for i in [0u32, 499, 500, 999, 1000, 1499] {
            let found = index.get(io, &Address::of(&i.to_le_bytes())).unwrap().unwrap();
            assert_eq!(found.pack, if i < 500 { 1 } else { 2 });
            assert_eq!(found.offset, i as u64 * 10);
        }
        assert_eq!(index.get(io, &Address::of(b"absent")).unwrap(), None);
        let some = Address::of(&600u32.to_le_bytes()).to_string();
        let addresses = |io: &mut Io, prefix: &str| {
            let mut found: Vec<Address> = index.with_prefix(io, prefix).unwrap().into_iter().map(|(a, _)| a).collect();
            found.sort();
            found.dedup();
            found
        };
        assert_eq!(addresses(io, &some[..8]), vec![Address::of(&600u32.to_le_bytes())]);
        assert!(addresses(io, "").len() == 1500);
        let merged = index.merged(io, 0, 3).unwrap();
        let replaced = index.replace(0, 3, Run::write(io, &dir.path().join("m.idx"), &merged).unwrap());
        assert_eq!(replaced.len(), 3);
        assert_eq!(index.runs().len(), 1);
        assert_eq!(index.runs()[0].len(), 2000);
        assert_eq!(index.get(io, &Address::of(&700u32.to_le_bytes())).unwrap().unwrap().pack, 2);
        assert_eq!(index.get(io, &Address::of(&7u32.to_le_bytes())).unwrap().unwrap().pack, 1);
        let reopened = Run::open(io, &dir.path().join("m.idx")).unwrap();
        assert_eq!(reopened.entries(io).unwrap(), index.runs()[0].entries(io).unwrap());
        std::fs::write(dir.path().join("m.idx"), b"garbage that is long enough to have a footer").unwrap();
        assert!(Run::<Locator>::open(io, &dir.path().join("m.idx")).is_err());
    }

    #[test]
    fn a_run_kept_in_memory_answers_as_its_file_would() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let entries = entries(0..500, 3);
        let path = dir.path().join("kept.idx");
        let kept = Run::in_memory(io, &path, &entries).unwrap();
        assert!(!path.exists());
        let written = Run::write(io, &path, &entries).unwrap();
        assert_eq!(kept.entries(io).unwrap(), written.entries(io).unwrap());
        for (address, locator) in entries.iter().step_by(37) {
            assert_eq!(kept.get(io, address, |_| true).unwrap(), Some(*locator));
        }
    }

    #[test]
    fn a_run_finds_each_copy_of_an_address_whose_entries_span_blocks() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let repeated = Address::of(b"repeated");
        let mut entries = entries(0..300, 1);
        let at = entries.partition_point(|e| e.0 < repeated);
        let copies =
            (2..2 + 3 * per_block::<Locator>() as u32).map(|pack| (repeated, Locator { pack, offset: 0, len: 1 }));
        entries.splice(at..at, copies);
        let run = Run::write(io, &dir.path().join("r.idx"), &entries).unwrap();
        for pack in (2..2 + 3 * per_block::<Locator>() as u32).step_by(7) {
            assert_eq!(run.get(io, &repeated, |l| l.pack == pack).unwrap().map(|l| l.pack), Some(pack));
        }
        assert_eq!(run.get(io, &repeated, |_| true).unwrap().map(|l| l.pack), Some(2));
        assert_eq!(run.get(io, &repeated, |l| l.pack == 1).unwrap(), None);
        for (address, locator) in entries.iter().filter(|e| e.0 != repeated) {
            assert_eq!(run.get(io, address, |_| true).unwrap(), Some(*locator));
        }
    }

    #[test]
    fn a_run_finds_a_copy_in_the_block_before_a_block_that_starts_with_its_address() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let repeated = Address::of(b"repeated");
        let below = entries(0..10_000, 1).into_iter().filter(|e| e.0 < repeated).take(per_block::<Locator>() - 1);
        let copies = (2..3 + per_block::<Locator>() as u32).map(|pack| (repeated, Locator { pack, offset: 0, len: 1 }));
        let entries: Vec<_> = below.chain(copies).collect();
        let run = Run::write(io, &dir.path().join("r.idx"), &entries).unwrap();
        assert_eq!(run.fences, vec![entries[0].0, repeated]);
        assert_eq!(run.get(io, &repeated, |l| l.pack == 2).unwrap().map(|l| l.pack), Some(2));
        assert_eq!(run.get(io, &repeated, |l| l.pack != 2).unwrap().map(|l| l.pack), Some(3));
        let last = 2 + per_block::<Locator>() as u32;
        assert_eq!(run.get(io, &repeated, |l| l.pack == last).unwrap().map(|l| l.pack), Some(last));
        assert_eq!(run.range(io, &repeated, &repeated).unwrap().len(), per_block::<Locator>() + 1);
    }
}
