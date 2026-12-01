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

//! Stored chunks: the hashed bytes followed by a hint trailer that the address does not cover, holding a locator for
//! each address the chunk refers to and, for table leaves, each row's stamp, or for internal tree nodes each child's
//! subtree's highest tuple id, with a checksum of its own.

use vstd::prelude::*;

use crate::varint::{Malformed, decode, put_varint, read_varint};
use crate::{Error, Result};

/// LOCATOR_LEN is the length of a stored locator.
pub const LOCATOR_LEN: usize = 12;

/// STAMP_LEN is the length of a stored row stamp.
pub const STAMP_LEN: usize = 14;

/// CHECKSUM_LEN is the length of a trailer's checksum.
const CHECKSUM_LEN: usize = 8;

/// HAS_LOCATORS is the trailer flag of a trailer with locators.
const HAS_LOCATORS: u8 = 1;

/// HAS_STAMPS is the trailer flag of a trailer with row stamps.
const HAS_STAMPS: u8 = 2;

/// HAS_STAMP_RUNS is the trailer flag of a trailer whose entries do not each have one row stamp, which then gives how
/// many each has and the stamps as runs.
const HAS_STAMP_RUNS: u8 = 4;

/// HAS_MAX_TUPLES is the trailer flag of an internal tree node's trailer, which gives each child's subtree's highest
/// tuple id.
const HAS_MAX_TUPLES: u8 = 8;

verus! {

/// Locator is where a chunk was stored when the chunk that refers to it was written: the pack's number in the
/// repository's pack table, the offset of the chunk's record in the pack, and the record's stored length. A locator
/// whose length is zero is unknown.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Locator {
    pub pack: u32,
    /// The offset, below 2^40.
    pub offset: u64,
    /// The stored length, below 2^24.
    pub len: u32,
}

/// subtree_maxes reads an internal node's subtrees' highest tuple ids, varints each below 2^48, failing with why a
/// varint is malformed, or with None for one of 2^48 or more.
fn subtree_maxes(bytes: &[u8]) -> (maxes: core::result::Result<Vec<u64>, Option<Malformed>>)
    ensures
        maxes matches Ok(m) ==> m@.len() <= bytes@.len() && forall|i: int|
            0 <= i < m@.len() ==> m@[i] < 0x1_0000_0000_0000,
        crate::varint::sdec(bytes@, 0) matches Some((v, _)) ==> v >= 0x1_0000_0000_0000
            ==> maxes is Err,
{
    let mut at: usize = 0;
    let mut maxes: Vec<u64> = Vec::new();
    while at < bytes.len()
        invariant
            maxes@.len() <= at <= bytes@.len(),
            forall|i: int| 0 <= i < maxes@.len() ==> maxes@[i] < 0x1_0000_0000_0000,
            at == 0 ==> maxes@.len() == 0,
            at > 0 ==> (crate::varint::sdec(bytes@, 0) matches Some((v, _)) && v
                < 0x1_0000_0000_0000),
        decreases bytes@.len() - at,
    {
        let ghost before = at;
        proof {
            crate::varint::lemma_sdec_takes(bytes@.subrange(at as int, bytes@.len() as int), 0);
            if at == 0 {
                assert(bytes@.subrange(0, bytes@.len() as int) =~= bytes@);
            }
        }
        let max = match decode(bytes, &mut at) {
            Ok(max) => max,
            Err(malformed) => return Err(Some(malformed)),
        };
        if max >= 1 << 48 {
            return Err(None);
        }
        proof {
            let s = bytes@.subrange(before as int, bytes@.len() as int);
            assert(s.len() == bytes@.len() - before);
            if before == 0 {
                assert(s =~= bytes@);
            }
            match crate::varint::sdec(s, 0) {
                Some((v, k)) => {
                    crate::varint::lemma_sdec_takes(s, 0);
                    assert((1u64 << 48u64) == 0x1_0000_0000_0000) by (bit_vector);
                    assert(0 < k <= s.len());
                    assert(at == before + k);
                    assert(max == v as u64 && v <= u64::MAX);
                    assert(v < 0x1_0000_0000_0000);
                },
                None => {
                    assert(false);
                },
            }
        }
        maxes.push(max);
    }
    Ok(maxes)
}

} // verus!

impl Locator {
    /// is_known reports whether the locator says where a chunk is.
    pub fn is_known(&self) -> bool {
        self.len != 0
    }

    /// write appends the locator's 12 bytes.
    pub fn write(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.pack.to_le_bytes());
        out.extend_from_slice(&self.offset.to_le_bytes()[..5]);
        out.extend_from_slice(&self.len.to_le_bytes()[..3]);
    }

    /// read reads a locator's 12 bytes.
    pub fn read(bytes: &[u8]) -> Locator {
        let mut offset = [0u8; 8];
        offset[..5].copy_from_slice(&bytes[4..9]);
        let mut len = [0u8; 4];
        len[..3].copy_from_slice(&bytes[9..12]);
        Locator {
            pack: u32::from_le_bytes(bytes[..4].try_into().unwrap()),
            offset: u64::from_le_bytes(offset),
            len: u32::from_le_bytes(len),
        }
    }
}

/// Stamp is a row version's stamp: the id of the transaction that wrote it and its tuple id.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stamp {
    pub txn: u64,
    /// The tuple id, below 2^48.
    pub tuple: u64,
}

impl Stamp {
    /// write appends the stamp's 14 bytes.
    pub fn write(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.txn.to_le_bytes());
        out.extend_from_slice(&self.tuple.to_le_bytes()[..6]);
    }

    /// read reads a stamp's 14 bytes.
    pub fn read(bytes: &[u8]) -> Stamp {
        let mut tuple = [0u8; 8];
        tuple[..6].copy_from_slice(&bytes[8..14]);
        Stamp { txn: u64::from_le_bytes(bytes[..8].try_into().unwrap()), tuple: u64::from_le_bytes(tuple) }
    }
}

/// Stamps are the row stamps of a leaf's entries, each entry's in order: one for an entry that holds a row, and one
/// for each copy of a row an entry of a table without a primary key counts. While every entry has exactly one they are
/// kept one by one, and otherwise as maximal runs of one transaction's consecutive tuple ids, so that what they take is
/// bounded by their stored bytes however many copies an entry counts.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Stamps {
    /// Each entry's stamp, while every entry has exactly one.
    single: Vec<Stamp>,
    /// Otherwise each run's first stamp and where it ends, counted through the runs.
    runs: Vec<(Stamp, u64)>,
    /// Where each entry's stamps end, counted through the runs, once some entry does not have exactly one.
    ends: Option<Vec<u64>>,
    /// For an internal tree node, each child's subtree's highest tuple id, 0 for a subtree without stamps.
    max_tuples: Vec<u64>,
}

impl Stamps {
    /// subtrees returns an internal tree node's stamps: each child's subtree's highest tuple id.
    pub fn subtrees(max_tuples: Vec<u64>) -> Stamps {
        Stamps { max_tuples, ..Stamps::default() }
    }

    /// heap_bytes returns the bytes the stamps take beside their own struct.
    pub fn heap_bytes(&self) -> usize {
        self.single.capacity() * size_of::<Stamp>()
            + self.runs.capacity() * size_of::<(Stamp, u64)>()
            + self.ends.as_ref().map_or(0, |ends| ends.capacity() * size_of::<u64>())
            + self.max_tuples.capacity() * size_of::<u64>()
    }

    /// subtree_max returns the highest tuple id of an internal tree node's child's subtree, or None when the node's
    /// trailer gives none.
    pub fn subtree_max(&self, i: usize) -> Option<u64> {
        self.max_tuples.get(i).copied()
    }

    /// entries returns how many entries the stamps are of.
    pub fn entries(&self) -> usize {
        self.ends.as_ref().map_or(self.single.len(), Vec::len)
    }

    /// span returns where an entry's stamps start and end, counted through the runs, none past the last entry.
    fn span(&self, i: usize) -> Option<(u64, u64)> {
        let ends = self.ends.as_ref()?;
        Some((i.checked_sub(1).map_or(0, |prev| ends[prev]), *ends.get(i)?))
    }

    /// entry_len returns how many stamps an entry has, none past the last entry.
    pub fn entry_len(&self, i: usize) -> u64 {
        match self.span(i) {
            Some((start, end)) => end - start,
            None => u64::from(self.ends.is_none() && i < self.single.len()),
        }
    }

    /// first returns an entry's first stamp.
    pub fn first(&self, i: usize) -> Option<Stamp> {
        match self.span(i) {
            Some((start, end)) if start < end => self.runs_between(start, end).next().map(|(first, _)| first),
            Some(_) => None,
            None => self.single.get(i).copied().filter(|_| self.ends.is_none()),
        }
    }

    /// entry returns an entry's stamps, none past the last entry.
    pub fn entry(&self, i: usize) -> Vec<Stamp> {
        match self.span(i) {
            Some((start, end)) => self
                .runs_between(start, end)
                .flat_map(|(first, len)| (0..len).map(move |n| Stamp { txn: first.txn, tuple: first.tuple + n }))
                .collect(),
            None => self.single.get(i).filter(|_| self.ends.is_none()).copied().into_iter().collect(),
        }
    }

    /// runs_between returns the runs of the stamps from one place to another, counted through the runs, cut at both.
    fn runs_between(&self, start: u64, end: u64) -> impl Iterator<Item = (Stamp, u64)> + '_ {
        let from = self.runs.partition_point(|&(_, run_end)| run_end <= start);
        (from..self.runs.len()).map_while(move |at| {
            let run_start = at.checked_sub(1).map_or(0, |prev| self.runs[prev].1);
            let (first, run_end) = self.runs[at];
            (run_start < end).then(|| {
                let skip = start.saturating_sub(run_start);
                (Stamp { txn: first.txn, tuple: first.tuple + skip }, run_end.min(end) - run_start - skip)
            })
        })
    }

    /// holds reports whether an entry has a stamp of a tuple id, by a search of its stamps, which are in tuple id order
    /// as a fold writes them.
    pub fn holds(&self, i: usize, tuple: u64) -> bool {
        let Some((start, end)) = self.span(i) else {
            return self.ends.is_none() && self.single.get(i).is_some_and(|stamp| stamp.tuple == tuple);
        };
        let from = self.runs.partition_point(|&(_, run_end)| run_end <= start);
        let to = self.runs.partition_point(|&(_, run_end)| run_end < end).saturating_add(1).min(self.runs.len());
        let Some(at) = self.runs[from..to].partition_point(|&(first, _)| first.tuple <= tuple).checked_sub(1) else {
            return false;
        };
        let (first, run_end) = self.runs[from + at];
        let run_start = (from + at).checked_sub(1).map_or(0, |prev| self.runs[prev].1);
        let at = run_start.saturating_add(tuple - first.tuple);
        at >= start.max(run_start) && at < end.min(run_end)
    }

    /// max_tuple returns the largest tuple id of any stamp, or of an internal tree node's subtrees, or 0 for none.
    pub fn max_tuple(&self) -> u64 {
        let singles = self.single.iter().map(|s| s.tuple).chain(self.max_tuples.iter().copied());
        let mut start = 0;
        let runs = self.runs.iter().map(|&(first, end)| {
            let last = first.tuple + (end - start) - 1;
            start = end;
            last
        });
        singles.chain(runs).max().unwrap_or(0)
    }

    /// push adds the next entry's stamps.
    pub fn push(&mut self, entry: &[Stamp]) {
        if entry.len() == 1 && self.ends.is_none() {
            self.single.push(entry[0]);
            return;
        }
        self.keep_runs();
        entry.iter().for_each(|&stamp| self.append(stamp, 1));
        self.end_entry();
    }

    /// push_entry_of adds another's entry's stamps as the next entry's, run by run.
    pub fn push_entry_of(&mut self, other: &Stamps, i: usize) {
        match other.span(i) {
            Some((start, end)) => {
                if end - start == 1 && self.ends.is_none() {
                    self.single.extend(other.first(i));
                    return;
                }
                self.keep_runs();
                other.runs_between(start, end).for_each(|(first, len)| self.append(first, len));
                self.end_entry();
            }
            None => self.push(&other.entry(i)),
        }
    }

    /// keep_runs keeps the stamps as runs from now on.
    fn keep_runs(&mut self) {
        if self.ends.is_some() {
            return;
        }
        self.ends = Some((1..=self.single.len() as u64).collect());
        for stamp in std::mem::take(&mut self.single) {
            self.append(stamp, 1);
        }
    }

    /// append adds a run of stamps after the last, joining the last run when it continues it.
    fn append(&mut self, first: Stamp, len: u64) {
        let end = self.runs.last().map_or(0, |run| run.1) + len;
        if let Some(&(last, last_end)) = self.runs.last() {
            let last_len = last_end - self.runs.len().checked_sub(2).map_or(0, |prev| self.runs[prev].1);
            if last.txn == first.txn && last.tuple + last_len == first.tuple {
                self.runs.last_mut().expect("a last run").1 = end;
                return;
            }
        }
        self.runs.push((first, end));
    }

    /// end_entry ends the entry whose stamps were appended last.
    fn end_entry(&mut self) {
        let end = self.runs.last().map_or(0, |run| run.1);
        self.ends.get_or_insert_with(Vec::new).push(end);
    }

    /// write appends the stamps' stored form: each stamp in turn while every entry has one, and otherwise how many each
    /// entry has followed by the runs, each its first stamp and its length, or an internal tree node's subtrees' highest
    /// tuple ids in turn.
    fn write(&self, out: &mut Vec<u8>) {
        if !self.max_tuples.is_empty() {
            self.max_tuples.iter().for_each(|&max| put_varint(out, max));
            return;
        }
        let Some(ends) = &self.ends else {
            self.single.iter().for_each(|s| s.write(out));
            return;
        };
        put_varint(out, ends.len() as u64);
        let mut start = 0;
        for &end in ends {
            put_varint(out, end - start);
            start = end;
        }
        start = 0;
        for &(first, end) in &self.runs {
            first.write(out);
            put_varint(out, end - start);
            start = end;
        }
    }

    /// read reads stamps' stored form, as runs when `runs`, failing for any form a writer does not produce.
    fn read(bytes: &[u8], runs: bool) -> Result<Stamps> {
        let corrupt = || Error::corrupt("chunk trailer's stamps are malformed");
        if !runs {
            if !bytes.len().is_multiple_of(STAMP_LEN) {
                return Err(corrupt());
            }
            return Ok(Stamps { single: bytes.chunks(STAMP_LEN).map(Stamp::read).collect(), ..Stamps::default() });
        }
        let mut at = 0;
        let entries = read_varint(bytes, &mut at)?;
        let mut ends = Vec::with_capacity(entries.min(bytes.len() as u64) as usize);
        let mut end = 0u64;
        for _ in 0..entries {
            end = end.checked_add(read_varint(bytes, &mut at)?).ok_or_else(corrupt)?;
            ends.push(end);
        }
        let mut stamps = Stamps { ends: Some(ends), ..Stamps::default() };
        let mut total = 0u64;
        while at < bytes.len() {
            let first = Stamp::read(bytes.get(at..at + STAMP_LEN).ok_or_else(corrupt)?);
            at += STAMP_LEN;
            let len = read_varint(bytes, &mut at)?;
            let last = first.tuple.checked_add(len).filter(|&past| len > 0 && past <= 1 << 48);
            total = total.checked_add(len).filter(|&total| last.is_some() && total <= end).ok_or_else(corrupt)?;
            stamps.runs.push((first, total));
        }
        if total != end {
            return Err(corrupt());
        }
        Ok(stamps)
    }
}

impl From<Vec<Stamp>> for Stamps {
    fn from(single: Vec<Stamp>) -> Stamps {
        Stamps { single, ..Stamps::default() }
    }
}

/// store returns a chunk's stored bytes: its hashed bytes, then a trailer with the locators of its addresses (in
/// address table order), the stamps of its rows or its subtrees' highest tuple ids, and the trailer's checksum when
/// there are any locators or stamps.
pub fn store(hashed: &[u8], locators: &[Locator], stamps: &Stamps) -> Vec<u8> {
    let has_locators = locators.iter().any(Locator::is_known);
    let has_stamps = stamps.entries() > 0;
    let has_max_tuples = !stamps.max_tuples.is_empty();
    crate::contract!(!(has_stamps && has_max_tuples), "a node with both row stamps and subtrees");
    if !has_locators && !has_stamps && !has_max_tuples {
        let mut out = Vec::with_capacity(hashed.len() + 4);
        out.extend_from_slice(hashed);
        out.extend_from_slice(&0u32.to_le_bytes());
        return out;
    }
    let len =
        5 + CHECKSUM_LEN + locators.len() * LOCATOR_LEN + stamps.entries() * STAMP_LEN + stamps.max_tuples.len() * 7;
    let mut out = Vec::with_capacity(hashed.len() + len);
    out.extend_from_slice(hashed);
    let start = out.len();
    let runs = if stamps.ends.is_some() { HAS_STAMP_RUNS } else { 0 };
    let max_tuples = if has_max_tuples { HAS_MAX_TUPLES } else { 0 };
    out.push(if has_locators { HAS_LOCATORS } else { 0 } | if has_stamps { HAS_STAMPS | runs } else { 0 } | max_tuples);
    if has_locators {
        locators.iter().for_each(|l| l.write(&mut out));
    }
    if has_stamps || has_max_tuples {
        stamps.write(&mut out);
    }
    let len = (out.len() - start + CHECKSUM_LEN) as u32;
    out.extend_from_slice(&trailer_checksum(&out[start..], len).to_le_bytes());
    out.extend_from_slice(&len.to_le_bytes());
    out
}

/// trailer_checksum returns the checksum of a trailer's flags, locators, and stamps with its stored length.
fn trailer_checksum(trailer: &[u8], len: u32) -> u64 {
    let mut hasher = xxhash_rust::xxh3::Xxh3::new();
    hasher.update(trailer);
    hasher.update(&len.to_le_bytes());
    hasher.digest()
}

/// Stored is a stored chunk split into its hashed bytes and its trailer.
#[derive(Clone, Copy, Debug)]
pub struct Stored<'a> {
    pub hashed: &'a [u8],
    locators: &'a [u8],
    stamps: &'a [u8],
    /// Whether the stamps are runs after how many each entry has.
    runs: bool,
    /// Whether the stamps are an internal tree node's subtrees' highest tuple ids.
    max_tuples: bool,
}

impl<'a> Stored<'a> {
    /// split reads a stored chunk's trailer, whose hashed bytes hold `addresses` addresses, after checking its
    /// checksum.
    pub(crate) fn split(stored: &'a [u8], addresses: impl FnOnce(&[u8]) -> Result<usize>) -> Result<Stored<'a>> {
        let short = || Error::corrupt("stored chunk is shorter than its trailer");
        let len_at = stored.len().checked_sub(4).ok_or_else(short)?;
        let len = u32::from_le_bytes(stored[len_at..].try_into().unwrap()) as usize;
        if len == 0 {
            return Ok(Stored {
                hashed: &stored[..len_at],
                locators: &[],
                stamps: &[],
                runs: false,
                max_tuples: false,
            });
        }
        let start = len_at.checked_sub(len).filter(|_| len > CHECKSUM_LEN).ok_or_else(short)?;
        let checksum_at = len_at - CHECKSUM_LEN;
        let checksum = u64::from_le_bytes(stored[checksum_at..len_at].try_into().unwrap());
        if trailer_checksum(&stored[start..checksum_at], len as u32) != checksum {
            return Err(Error::corrupt("chunk trailer does not match its checksum"));
        }
        let (hashed, trailer) = (&stored[..start], &stored[start + 1..checksum_at]);
        let flags = stored[start];
        let locators_len = if flags & HAS_LOCATORS != 0 { addresses(hashed)? * LOCATOR_LEN } else { 0 };
        let sections = flags & (HAS_STAMPS | HAS_MAX_TUPLES);
        if locators_len > trailer.len() || (sections == 0 && locators_len != trailer.len()) {
            return Err(Error::corrupt("chunk trailer has the wrong length"));
        }
        if sections == HAS_STAMPS | HAS_MAX_TUPLES {
            return Err(Error::corrupt("chunk trailer has both row stamps and subtree tuple ids"));
        }
        let (stamps, runs) = (&trailer[locators_len..], flags & HAS_STAMP_RUNS != 0);
        let max_tuples = flags & HAS_MAX_TUPLES != 0;
        Ok(Stored { hashed, locators: &trailer[..locators_len], stamps, runs, max_tuples })
    }

    /// locator returns the locator of the chunk's address at the position, which is unknown when the trailer has
    /// none.
    pub fn locator(&self, i: usize) -> Locator {
        self.locators.get(i * LOCATOR_LEN..(i + 1) * LOCATOR_LEN).map(Locator::read).unwrap_or_default()
    }

    /// stamps returns the row stamps of the chunk's entries, or an internal tree node's subtrees' highest tuple ids.
    pub fn stamps(&self) -> Result<Stamps> {
        if !self.max_tuples {
            return Stamps::read(self.stamps, self.runs);
        }
        match subtree_maxes(self.stamps) {
            Ok(max_tuples) => Ok(Stamps::subtrees(max_tuples)),
            Err(Some(malformed)) => Err(malformed.error()),
            Err(None) => Err(Error::corrupt("chunk trailer's subtree tuple ids are malformed")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips() {
        let locators = [Locator { pack: 3, offset: (1 << 40) - 1, len: (1 << 24) - 1 }, Locator::default()];
        let stamps = Stamps::from(vec![Stamp { txn: u64::MAX, tuple: (1 << 48) - 1 }, Stamp { txn: 7, tuple: 9 }]);
        let none = Stamps::default();
        for (locators, stamps) in [(&locators[..], &stamps), (&locators[..], &none), (&[][..], &stamps)] {
            let stored = store(b"hashed bytes", locators, stamps);
            let split = Stored::split(&stored, |_| Ok(locators.len())).unwrap();
            assert_eq!(split.hashed, b"hashed bytes");
            for (i, l) in locators.iter().enumerate() {
                assert_eq!(split.locator(i), *l);
            }
            assert_eq!(split.stamps().unwrap(), *stamps);
        }
        let bare = store(b"x", &[Locator::default()], &none);
        assert_eq!(bare.len(), 5);
        assert!(!Stored::split(&bare, |_| Ok(1)).unwrap().locator(0).is_known());
    }

    /// copies returns the stamps of a run of copies one transaction inserted.
    fn copies(txn: u64, first: u64, count: u64) -> Vec<Stamp> {
        (first..first + count).map(|tuple| Stamp { txn, tuple }).collect()
    }

    #[test]
    fn entries_with_many_stamps_store_maximal_runs() {
        let mut stamps = Stamps::default();
        stamps.push(&copies(5, 10, 1));
        stamps.push(&[copies(5, 11, 3), copies(6, 14, 1), copies(5, 20, 2)].concat());
        stamps.push(&copies(5, 22, 1));
        let stored = store(b"h", &[], &stamps);
        let golden = [
            b"h".to_vec(),
            vec![HAS_STAMPS | HAS_STAMP_RUNS, 3, 1, 6, 1],
            vec![5, 0, 0, 0, 0, 0, 0, 0, 10, 0, 0, 0, 0, 0, 4],
            vec![6, 0, 0, 0, 0, 0, 0, 0, 14, 0, 0, 0, 0, 0, 1],
            vec![5, 0, 0, 0, 0, 0, 0, 0, 20, 0, 0, 0, 0, 0, 3],
            vec![198, 246, 182, 77, 63, 175, 210, 204],
            58u32.to_le_bytes().to_vec(),
        ]
        .concat();
        assert_eq!(stored, golden);
        let read = Stored::split(&stored, |_| Ok(0)).unwrap().stamps().unwrap();
        assert_eq!(read, stamps);
        assert_eq!(read.entry(1), [copies(5, 11, 3), copies(6, 14, 1), copies(5, 20, 2)].concat());
        assert_eq!((read.entry_len(1), read.first(1)), (6, Some(Stamp { txn: 5, tuple: 11 })));
        assert_eq!(read.entry(2), copies(5, 22, 1));
        assert_eq!(read.max_tuple(), 22);
        assert!(read.holds(1, 11) && read.holds(1, 13) && read.holds(1, 14) && read.holds(1, 21));
        assert!(!read.holds(1, 10) && !read.holds(1, 15) && !read.holds(1, 22) && !read.holds(0, 11));
        assert!(read.holds(0, 10) && read.holds(2, 22) && !read.holds(3, 22));
        assert!(Stamps::from(copies(9, 1, 3)).holds(1, 2) && !Stamps::from(copies(9, 1, 3)).holds(1, 3));
        let mut copied = Stamps::default();
        (0..3).for_each(|i| copied.push_entry_of(&read, i));
        assert_eq!(copied, stamps);
        let keyed = store(b"h", &[], &Stamps::from(copies(9, 1, 1000)));
        assert_eq!(keyed.len(), 1 + 1 + 1000 * STAMP_LEN + CHECKSUM_LEN + 4);
    }

    #[test]
    fn the_same_stamps_store_the_same_bytes_however_they_were_pushed() {
        let all = [copies(3, 1, 2), copies(3, 3, 1), copies(4, 7, 2)].concat();
        let mut whole = Stamps::default();
        whole.push(&all[..3]);
        whole.push(&all[3..]);
        let mut parts = Stamps::default();
        parts.push(&all[..3]);
        parts.push_entry_of(&whole, 1);
        assert_eq!(store(b"h", &[], &whole), store(b"h", &[], &parts));
        let keyed: Vec<Stamp> = copies(3, 1, 4);
        let mut pushed = Stamps::default();
        keyed.iter().for_each(|s| pushed.push(std::slice::from_ref(s)));
        assert_eq!(store(b"h", &[], &pushed), store(b"h", &[], &Stamps::from(keyed)));
    }

    #[test]
    fn corrupt_runs_fail_without_overflowing_or_allocating() {
        let read = |runs: &[u8]| Stamps::read(runs, true);
        let run = |tuple: u64, len: &[u8]| [&[1, 0, 0, 0, 0, 0, 0, 0][..], &tuple.to_le_bytes()[..6], len].concat();
        let huge = [0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x01];
        assert!(read(&[[1, 2].as_slice(), &run(1, &huge)].concat()).is_err());
        assert!(read(&[[1, 0xff, 0xff, 0xff, 0xff, 0x0f].as_slice(), &run(1, &huge)].concat()).is_err());
        assert!(read(&[[1, 3].as_slice(), &run((1 << 48) - 1, &[3])].concat()).is_err());
        assert!(read(&[[1, 3].as_slice(), &run(1, &[2])].concat()).is_err());
        assert!(read(&[[1, 3].as_slice(), &run(1, &[0]), &run(1, &[3])].concat()).is_err());
        assert!(read(&[[1, 3].as_slice(), &run(1, &[3])].concat()).is_ok());
    }

    #[test]
    fn a_flipped_byte_anywhere_in_a_trailer_fails_the_split() {
        let locators = [Locator { pack: 3, offset: 77, len: 900 }];
        let stamps = Stamps::from(vec![Stamp { txn: 41, tuple: 9 }, Stamp { txn: 42, tuple: 10 }]);
        let stored = store(b"hashed bytes", &locators, &stamps);
        let start = b"hashed bytes".len();
        let stamp_at = start + 1 + LOCATOR_LEN;
        for at in [start, start + 1, start + 5, stamp_at, stamp_at + 3, stored.len() - 6, stored.len() - 2] {
            let mut flipped = stored.clone();
            flipped[at] ^= 0x10;
            assert!(Stored::split(&flipped, |_| Ok(locators.len())).is_err(), "byte {at}");
        }
        assert!(Stored::split(&stored, |_| Ok(locators.len())).is_ok());
    }

    #[test]
    fn internal_nodes_store_their_subtrees_highest_tuple_ids() {
        let locators = [Locator { pack: 3, offset: 77, len: 900 }, Locator::default()];
        let subtrees = Stamps::subtrees(vec![0, (1 << 48) - 1]);
        for locators in [&locators[..], &[][..]] {
            let stored = store(b"hashed bytes", locators, &subtrees);
            let split = Stored::split(&stored, |_| Ok(locators.len())).unwrap();
            let read = split.stamps().unwrap();
            assert_eq!(read, subtrees);
            assert_eq!(
                (read.subtree_max(0), read.subtree_max(1), read.subtree_max(2)),
                (Some(0), Some((1 << 48) - 1), None)
            );
            assert_eq!((read.max_tuple(), read.entries()), ((1 << 48) - 1, 0));
        }
        let leaf = store(b"h", &[], &Stamps::from(vec![Stamp { txn: 1, tuple: 5 }]));
        assert_eq!(Stored::split(&leaf, |_| Ok(0)).unwrap().stamps().unwrap().subtree_max(0), None);
        let mut both = store(b"h", &[], &Stamps::subtrees(vec![7]));
        both[1] |= HAS_STAMPS;
        let len = (both.len() - 1 - 4) as u32;
        let checksum = trailer_checksum(&both[1..both.len() - 12], len);
        let at = both.len() - 12;
        both[at..at + 8].copy_from_slice(&checksum.to_le_bytes());
        assert!(Stored::split(&both, |_| Ok(0)).is_err());
        let mut too_high = store(b"h", &[], &Stamps::subtrees(vec![0]));
        too_high.splice(2..3, [0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x40]);
        let len = (too_high.len() - 1 - 4) as u32;
        let at = too_high.len() - 12;
        let checksum = trailer_checksum(&too_high[1..at], len);
        too_high[at..at + 8].copy_from_slice(&checksum.to_le_bytes());
        too_high.splice(too_high.len() - 4.., len.to_le_bytes());
        assert!(Stored::split(&too_high, |_| Ok(0)).unwrap().stamps().is_err());
    }
}
