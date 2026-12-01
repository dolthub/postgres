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

//! The reflog: an append-only, unversioned log of every move of a branch or tag, kept within its limits by
//! rewriting it without its oldest entries.

use chunks::hash::HashSet;
use std::path::{Path, PathBuf};

use chunks::file::{
    GENERATION_HEADER, Synced, TornTail, Whole, cut, damaged_name, file_names, generation_header, open_through,
    read_at, read_generation, read_only, remove_file, rename, replace_records, scan, sync_dir, tail, writable,
    write_end,
};
use chunks::lock::{LongMutex, ShortMutex};
use chunks::record::{Record, RecordWriter};
use chunks::varint::{put_varint, read_varint};
use chunks::{Action, Address, Error, Result};

use crate::checksum;
use chunks::thread::Io;

/// ReflogEntry is one move of a ref: its name, the commit it pointed to before (none when it was created) and after
/// (none when it was deleted), and when.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReflogEntry {
    pub name: String,
    pub old: Option<Address>,
    pub new: Option<Address>,
    pub millis: i64,
}

impl ReflogEntry {
    /// encode returns the entry's bytes, preceded by their length.
    fn encode(&self) -> Vec<u8> {
        let mut w = RecordWriter::new();
        w.field(1, self.name.as_bytes());
        if let Some(old) = &self.old {
            w.field(2, &old.0);
        }
        if let Some(new) = &self.new {
            w.field(3, &new.0);
        }
        w.int(4, self.millis);
        let bytes = w.finish();
        let mut out = Vec::with_capacity(bytes.len() + 6);
        put_varint(&mut out, bytes.len() as u64);
        out.extend_from_slice(&bytes);
        out.extend_from_slice(&checksum(&bytes).to_le_bytes());
        out
    }

    /// decode reads an entry's bytes.
    fn decode(bytes: &[u8]) -> Result<ReflogEntry> {
        let record = Record::value(bytes, &[])?;
        let text = |n| String::from_utf8(record.bytes(n).unwrap_or_default().to_vec());
        let address = |n| record.bytes(n).map(|b| b.try_into().map(Address)).transpose();
        let corrupt = |_| Error::corrupt("reflog entry is corrupt");
        Ok(ReflogEntry {
            name: text(1).map_err(|_| Error::corrupt("reflog entry is corrupt"))?,
            old: address(2).map_err(corrupt)?,
            new: address(3).map_err(corrupt)?,
            millis: record.int(4)?,
        })
    }
}

/// REFLOG_MAGIC begins a reflog, in its generation header.
const REFLOG_MAGIC: &[u8; 8] = b"DGREF001";

/// entry_at returns where the bytes of the entry at an offset are, when a whole entry with its checksum is there.
fn entry_at(bytes: &[u8], at: usize) -> Option<std::ops::Range<usize>> {
    let mut start = at;
    let len = usize::try_from(read_varint(bytes, &mut start).ok()?).ok()?;
    let end = start.checked_add(len)?;
    let (entry, sum) = (bytes.get(start..end)?, bytes.get(end..end.checked_add(4)?)?);
    (sum == checksum(entry).to_le_bytes()).then_some(start..end)
}

/// Entry is the bytes of an entry and where it ends in its file.
type Entry = (Vec<u8>, u64);

/// whole_entries reads a reflog that must exist, returning the bytes of each whole entry with where it ends, oldest
/// first, where they end, and the file's length, refusing damage, which a whole entry after one that fails shows, since
/// a crash leaves only the last cut short or zeroed, and refusing a header that fails or whole entries of the generation
/// `synced` names that end short of its length, which a checkpoint knew durable.
fn whole_entries(io: &mut Io, path: &Path, synced: Option<Synced>) -> Result<(Vec<Entry>, Whole, u64)> {
    let whole = |bytes: &[u8], at: usize| match at {
        0 => read_generation(bytes, REFLOG_MAGIC).map(|_| GENERATION_HEADER),
        _ => entry_at(bytes, at).map(|entry| entry.end + 4 - at),
    };
    let scanned = scan(io, path, 0, 1, whole)?;
    if scanned.bytes.is_empty() && !path.exists() {
        return Err(Error::file(Action::Read, path)(std::io::ErrorKind::NotFound.into()));
    }
    let damaged = |at: u64| Error::corrupt(format!("the reflog \"{}\" is damaged at offset {at}", path.display()));
    let Some(generation) = read_generation(&scanned.bytes, REFLOG_MAGIC) else { return Err(damaged(0)) };
    let Some(end) = scanned.torn else {
        return Err(damaged(scanned.damaged.first().map_or(0, |damaged| damaged.start) as u64));
    };
    let end = end.of_generation(generation);
    if synced.is_some_and(|synced| synced.cuts(&end)) {
        return Err(damaged(end.end));
    }
    let bytes = &scanned.bytes;
    let records = scanned.records.iter().skip(1);
    let entries = records
        .filter_map(|record| entry_at(bytes, record.start).map(|at| (bytes[at.clone()].to_vec(), at.end as u64 + 4)));
    Ok((entries.collect(), end, bytes.len() as u64))
}

/// read_entries returns every entry of the reflog at a path, oldest first, without opening it to write, reading it as
/// the synced length of its repository's manifest says.
pub fn read_entries(io: &mut Io, path: &Path, synced: Option<Synced>) -> Result<Vec<ReflogEntry>> {
    whole_entries(io, path, synced)?.0.iter().map(|(entry, _)| ReflogEntry::decode(entry)).collect()
}

/// REWRITE is the suffix of the name a rewrite builds the reflog's new file under, beside it, until it renames it into
/// place.
const REWRITE: &str = "rewrite";

/// Reflog is a repository's open reflog, which commits append to while a rewrite builds its new file with no lock held,
/// taking the lock only to add what was appended since and rename the new file into place.
pub struct Reflog {
    path: PathBuf,
    /// The file's tail and the damage that set an earlier reflog aside, which an append holds for its one write and a
    /// rewrite for its rename.
    state: ShortMutex<Tail>,
    /// Held by a rewrite while it builds the new file, so that one rewrite runs at a time.
    rewriting: LongMutex<()>,
}

/// Tail is where a reflog's whole entries end and what damage set an earlier reflog aside.
struct Tail {
    /// Where its whole entries end, none in a process that changes no file, the file's one tail.
    end: Option<TornTail>,
    /// What damage set an earlier reflog aside, whose entries reads refuse to leave out until a collection asked for
    /// empties the reflog.
    damage: Option<String>,
}

/// damaged_copies returns the earlier reflogs that damage set aside beside a reflog, in name order.
fn damaged_copies(io: &mut Io, path: &Path) -> Result<Vec<PathBuf>> {
    let (dir, name) = (path.parent().unwrap_or(Path::new(".")), path.file_name().unwrap_or_default().to_string_lossy());
    let names = file_names(io, dir)?.into_iter().filter(|copy| copy.starts_with(&format!("{name}.damaged")));
    Ok(names.map(|copy| dir.join(copy)).collect())
}

/// rewrite_path returns where a rewrite builds a reflog's new file.
fn rewrite_path(path: &Path) -> PathBuf {
    path.with_file_name(format!("{}.{REWRITE}", path.file_name().unwrap_or_default().to_string_lossy()))
}

/// RewriteStep is a step of a rewrite after which a test's crash stops it.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RewriteStep {
    Built,
    Appended,
    Renamed,
}

/// Hook is what a test runs inside a rewrite.
#[cfg(test)]
type Hook = Box<dyn FnOnce(&mut Io)>;

#[cfg(test)]
thread_local! {
    /// CRASH_AFTER is the step after which this thread's next rewrite stops as a crash would, leaving its files as
    /// they are.
    static CRASH_AFTER: std::cell::Cell<Option<RewriteStep>> = const { std::cell::Cell::new(None) };
    /// WHILE_BUILDING runs on this thread once its next rewrite built the new file, before it takes the lock.
    static WHILE_BUILDING: std::cell::Cell<Option<Hook>> = const { std::cell::Cell::new(None) };
}

/// crashed reports whether a test's crash stops this thread's rewrite after the step.
#[cfg(test)]
fn crashed(step: RewriteStep) -> bool {
    CRASH_AFTER.with(|crash| crash.get() == Some(step))
}

impl Reflog {
    /// create writes a new repository's empty reflog, which every open then expects.
    #[expect(
        clippy::disallowed_methods,
        reason = "a new reflog's file is written whole by its owner, whose open makes its tail"
    )]
    pub fn create(io: &mut Io, path: &Path) -> Result<()> {
        replace_records(io, path, &generation_header(REFLOG_MAGIC).0, false).map(drop)
    }

    /// open opens the reflog at the path and cuts a torn last entry off, which a process that changes no file leaves to
    /// the reads, since they stop at it. A damaged reflog is set aside and a new one started, which later entries go
    /// to, while reads refuse until a collection asked for empties it. Whole entries ending short of the length `synced`
    /// gives in its generation are damage, not a cut-short entry. It removes the new file of a rewrite a crash stopped
    /// before it renamed it into place.
    #[expect(clippy::disallowed_methods, reason = "the reflog's open makes the one tail of its file, which it holds")]
    pub fn open(io: &mut Io, path: &Path, synced: Option<Synced>) -> Result<Reflog> {
        let copies = damaged_copies(io, path)?;
        let mut damage = copies.last().map(|copy| {
            format!("the reflog's damaged copy \"{}\" waits for a collection asked for to empty it", copy.display())
        });
        let opened = |end, damage| Reflog {
            path: path.to_path_buf(),
            state: ShortMutex::new(Tail { end, damage }),
            rewriting: LongMutex::default(),
        };
        if read_only() {
            return Ok(opened(None, damage));
        }
        if rewrite_path(path).exists() {
            remove_file(io, &rewrite_path(path))?;
        }
        let (end, len) = match whole_entries(io, path, synced) {
            Ok((_, end, len)) => (end, len),
            Err(Error::Corrupt(found)) => {
                let aside = damaged_name(path);
                rename(io, path, &aside)?;
                Reflog::create(io, path)?;
                damage = Some(format!(
                    "{found}, so it was moved to \"{}\", and reads of the reflog refuse until a collection asked for \
                     empties it",
                    aside.display()
                ));
                let (_, end, len) = whole_entries(io, path, None)?;
                (end, len)
            }
            Err(err) => return Err(err),
        };
        let end = match end.end < len {
            true => cut(io, tail(path, end))?,
            false => tail(path, end),
        };
        Ok(opened(Some(end), damage))
    }

    /// synced returns the reflog's generation and durable length, where its next entry goes, for the manifest a
    /// checkpoint writes.
    pub fn synced(&self, io: &mut Io) -> Result<Option<Synced>> {
        let state = self.state.lock(io);
        Ok(state.end.as_ref().map(|end| Synced { generation: end.generation(), len: end.end() }))
    }

    /// damage returns what damage set an earlier reflog aside, while reads refuse, copied out of the lock it is kept
    /// under.
    pub fn damage(&self, io: &mut Io) -> Result<Option<String>> {
        Ok(self.state.lock(io).damage.clone())
    }

    /// empty drops every entry appended before it began, the set-aside copies included, as a collection asked for
    /// does.
    pub fn empty(&self, io: &mut Io) -> Result<()> {
        self.keep(io, |_, _| false)?;
        for copy in damaged_copies(io, &self.path)? {
            remove_file(io, &copy)?;
        }
        self.state.lock(io).damage = None;
        Ok(())
    }

    /// append adds entries durably, holding the lock for its one write, which no rewrite waits out.
    pub fn append(&self, io: &mut Io, entries: &[ReflogEntry]) -> Result<()> {
        let mut state = self.state.lock(io);
        let (state, io) = state.split();
        let Some(end) = state.end.take() else { return writable(Action::Write, &self.path) };
        let bytes: Vec<u8> = entries.iter().flat_map(ReflogEntry::encode).collect();
        state.end = Some(write_end(io, end, &bytes, true)?);
        Ok(())
    }

    /// entries returns every entry, oldest first, refusing while damage set an earlier reflog aside. It takes where the
    /// entries end under the lock and reads them without it, since the file only grows until a rewrite renames a new
    /// one into place, after which it takes the new end and reads again.
    pub fn entries(&self, io: &mut Io) -> Result<Vec<ReflogEntry>> {
        loop {
            let end = {
                let state = self.state.lock(io);
                if let Some(damage) = &state.damage {
                    return Err(Error::corrupt(damage.clone()));
                }
                state.end.as_ref().map(|end| Whole { end: end.end(), generation: end.generation() })
            };
            let Some(end) = end else { return read_entries(io, &self.path, None) };
            if let Some(entries) = self.entries_to(io, end)? {
                return entries.iter().map(|entry| ReflogEntry::decode(entry)).collect();
            }
        }
    }

    /// entries_to returns the bytes of the entries that end by where an end found under the lock says, or None when a
    /// rewrite renamed a file of another generation into place since.
    fn entries_to(&self, io: &mut Io, end: Whole) -> Result<Option<Vec<Vec<u8>>>> {
        let (entries, read, _) = whole_entries(io, &self.path, None)?;
        if read.generation != end.generation {
            return Ok(None);
        }
        Ok(Some(entries.into_iter().filter(|(_, at)| *at <= end.end).map(|(entry, _)| entry).collect()))
    }

    /// keep rewrites the reflog with only the entries the function keeps of those appended before it began, the oldest
    /// kept entry of a ref whose older entries went naming no commit it moved from, and every entry appended since, and
    /// returns how many it kept. It builds the new file with no lock held, then under the lock adds the entries
    /// appended since, renames the file into place, and syncs the directory, one bounded step that appends never wait
    /// behind for long. It keeps a set-aside copy as it is.
    #[expect(
        clippy::disallowed_methods,
        reason = "a whole rewrite of the reflog makes its one tail anew, which the reflog holds"
    )]
    pub fn keep(&self, io: &mut Io, keep: impl Fn(usize, &ReflogEntry) -> bool) -> Result<usize> {
        let mut rewriting = self.rewriting.lock(io)?;
        let io = rewriting.io();
        let begun = {
            let state = self.state.lock(io);
            let Some(end) = &state.end else { return writable(Action::Write, &self.path).map(|()| 0) };
            Whole { end: end.end(), generation: end.generation() }
        };
        let Some(entries) = self.entries_to(io, begun)? else {
            return Err(Error::corrupt(format!(
                "the reflog \"{}\" was rewritten under a rewrite",
                self.path.display()
            )));
        };
        let mut trimmed = HashSet::default();
        let mut kept = Vec::new();
        for (i, entry) in entries.iter().enumerate() {
            let mut entry = ReflogEntry::decode(entry)?;
            if !keep(i, &entry) {
                trimmed.insert(entry.name.clone());
                continue;
            }
            if trimmed.remove(&entry.name) {
                entry.old = None;
            }
            kept.push(entry);
        }
        let (mut bytes, generation) = generation_header(REFLOG_MAGIC);
        bytes.extend(kept.iter().flat_map(ReflogEntry::encode));
        let rewrite = rewrite_path(&self.path);
        let built = replace_records(io, &rewrite, &bytes, false)?.of_generation(generation);
        #[cfg(test)]
        if crashed(RewriteStep::Built) {
            return Ok(kept.len());
        }
        #[cfg(test)]
        if let Some(hook) = WHILE_BUILDING.take() {
            hook(io);
        }
        let mut state = self.state.lock(io);
        let (state, io) = state.split();
        let Some(end) = &state.end else { return writable(Action::Write, &self.path).map(|()| 0) };
        let file = open_through(io, &self.path, false, None)?;
        let since = read_at(io, &file, &self.path, begun.end, (end.end() - begun.end) as usize)?;
        drop(file);
        let (mut at, mut appended) = (0, 0);
        while let Some(entry) = entry_at(&since, at) {
            (at, appended) = (entry.end + 4, appended + 1);
        }
        let built = write_end(io, built, &since, false)?;
        #[cfg(test)]
        if crashed(RewriteStep::Appended) {
            return Ok(kept.len() + appended);
        }
        rename(io, &rewrite, &self.path)?;
        state.end = Some(tail(&self.path, Whole { end: built.end(), generation }));
        #[cfg(test)]
        if crashed(RewriteStep::Renamed) {
            return Ok(kept.len() + appended);
        }
        sync_dir(io, self.path.parent().unwrap_or(Path::new(".")))?;
        Ok(kept.len() + appended)
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;

    #[test]
    fn appends_reads_and_trims() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reflog");
        Reflog::create(io, &path).unwrap();
        let reflog = Reflog::open(io, &path, None).unwrap();
        let entry = |i: u8| ReflogEntry {
            name: format!("refs/heads/b{i}"),
            old: (i > 0).then(|| Address::of(&[i - 1])),
            new: Some(Address::of(&[i])),
            millis: i as i64,
        };
        reflog.append(io, &[entry(0), entry(1)]).unwrap();
        reflog.append(io, &[entry(2)]).unwrap();
        assert_eq!(reflog.entries(io).unwrap(), vec![entry(0), entry(1), entry(2)]);
        reflog.keep(io, |i, _| i >= 1).unwrap();
        reflog.append(io, &[entry(3)]).unwrap();
        assert_eq!(Reflog::open(io, &path, None).unwrap().entries(io).unwrap(), vec![entry(1), entry(2), entry(3)]);
        let mut torn = std::fs::read(&path).unwrap();
        torn.extend_from_slice(&[40, 1, 2]);
        std::fs::write(&path, torn).unwrap();
        assert_eq!(Reflog::open(io, &path, None).unwrap().entries(io).unwrap().len(), 3);
    }

    #[test]
    fn a_ref_trimmed_of_older_entries_names_no_commit_it_moved_from() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reflog");
        Reflog::create(io, &path).unwrap();
        let reflog = Reflog::open(io, &path, None).unwrap();
        let entry = |i: u8| ReflogEntry {
            name: "refs/heads/main".into(),
            old: (i > 0).then(|| Address::of(&[i - 1])),
            new: Some(Address::of(&[i])),
            millis: i as i64,
        };
        reflog.append(io, &[entry(0), entry(1), entry(2)]).unwrap();
        reflog.keep(io, |i, _| i >= 1).unwrap();
        assert_eq!(reflog.entries(io).unwrap(), vec![ReflogEntry { old: None, ..entry(1) }, entry(2)]);
    }

    #[test]
    fn appends_after_a_torn_or_zeroed_tail_stay_readable() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reflog");
        Reflog::create(io, &path).unwrap();
        let entry = |i: u8| ReflogEntry {
            name: format!("refs/heads/b{i}"),
            old: None,
            new: Some(Address::of(&[i])),
            millis: i as i64,
        };
        Reflog::open(io, &path, None).unwrap().append(io, &[entry(0)]).unwrap();
        for tail in [&[0u8; 9][..], &[40, 1, 2]] {
            let mut bytes = std::fs::read(&path).unwrap();
            bytes.extend_from_slice(tail);
            std::fs::write(&path, bytes).unwrap();
            let reflog = Reflog::open(io, &path, None).unwrap();
            reflog.append(io, &[entry(1)]).unwrap();
            assert_eq!(reflog.entries(io).unwrap(), vec![entry(0), entry(1)]);
            reflog.keep(io, |i, _| i == 0).unwrap();
        }
    }

    #[test]
    fn a_reflog_that_went_missing_is_reported_rather_than_started_over() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reflog");
        Reflog::create(io, &path).unwrap();
        Reflog::open(io, &path, None)
            .unwrap()
            .append(io, &[ReflogEntry { name: "refs/heads/main".into(), ..ReflogEntry::default() }])
            .unwrap();
        std::fs::remove_file(&path).unwrap();
        assert!(Reflog::open(io, &path, None).is_err());
        assert!(read_entries(io, &path, None).is_err());
    }

    #[test]
    fn case_reflog_damage_fails_only_what_reads_it() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reflog");
        Reflog::create(io, &path).unwrap();
        let entry = |i: u8| ReflogEntry {
            name: format!("refs/heads/b{i}"),
            new: Some(Address::of(&[i])),
            ..ReflogEntry::default()
        };
        Reflog::open(io, &path, None).unwrap().append(io, &[entry(0), entry(1)]).unwrap();
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[3] ^= 1;
        std::fs::write(&path, &bytes).unwrap();
        let reflog = Reflog::open(io, &path, None).unwrap();
        let Err(err) = reflog.entries(io) else { panic!("a damaged reflog read as whole") };
        assert!(err.to_string().contains("reflog") && err.to_string().contains("offset 0"), "{err}");
        let names = chunks::file::file_names(io, dir.path()).unwrap();
        assert!(names.iter().any(|name| name.starts_with("reflog") && name.contains("damaged")), "{names:?}");
        reflog.append(io, &[entry(2)]).unwrap();
        assert!(Reflog::open(io, &path, None).unwrap().entries(io).is_err());
        reflog.empty(io).unwrap();
        assert_eq!(Reflog::open(io, &path, None).unwrap().entries(io).unwrap(), Vec::new());
        assert!(chunks::file::file_names(io, dir.path()).unwrap().iter().all(|name| !name.contains("damaged")));
    }
    #[test]
    fn damage_in_the_last_entry_a_checkpoint_synced_sets_the_reflog_aside_rather_than_cut_it_as_torn() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reflog");
        Reflog::create(io, &path).unwrap();
        let reflog = Reflog::open(io, &path, None).unwrap();
        let entry = |i: u8| ReflogEntry { name: format!("refs/heads/b{i}"), old: None, new: None, millis: i as i64 };
        reflog.append(io, &[entry(0)]).unwrap();
        let last = reflog.synced(io).unwrap().unwrap().len;
        reflog.append(io, &[entry(1)]).unwrap();
        let synced = reflog.synced(io).unwrap().unwrap();
        drop(reflog);
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[last as usize + 4] ^= 1;
        std::fs::write(&path, &bytes).unwrap();
        let other = Synced { generation: synced.generation + 1, ..synced };
        assert_eq!(read_entries(io, &path, Some(other)).unwrap(), vec![entry(0)]);
        let refused = read_entries(io, &path, Some(synced)).unwrap_err();
        assert!(refused.to_string().contains(&format!("offset {last}")), "{refused}");
        let reflog = Reflog::open(io, &path, Some(synced)).unwrap();
        assert!(reflog.damage(io).unwrap().is_some_and(|damage| damage.contains("reflog")));
        assert!(chunks::file::file_names(io, dir.path()).unwrap().iter().any(|name| name.contains("damaged")));
    }

    /// numbered returns an entry of its own ref, moved from the commit before it.
    fn numbered(i: u8) -> ReflogEntry {
        ReflogEntry {
            name: format!("refs/heads/b{i}"),
            old: (i > 0).then(|| Address::of(&[i - 1])),
            new: Some(Address::of(&[i])),
            millis: i as i64,
        }
    }

    #[test]
    fn a_commits_append_completes_while_a_rewrite_builds_and_the_rewrite_keeps_it() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reflog");
        Reflog::create(io, &path).unwrap();
        let reflog = std::sync::Arc::new(Reflog::open(io, &path, None).unwrap());
        reflog.append(io, &[numbered(0), numbered(1), numbered(2)]).unwrap();
        let appending = reflog.clone();
        WHILE_BUILDING.set(Some(Box::new(move |io: &mut Io| {
            let (done, finished) = std::sync::mpsc::channel();
            let appender = chunks::thread::spawn("appender", chunks::stop::Stop::new(), move |io| {
                appending.append(io, &[numbered(3)]).unwrap();
                done.send(()).unwrap();
            })
            .unwrap();
            let waited = finished.recv_timeout(std::time::Duration::from_secs(10)).is_err();
            assert!(!waited, "a commit's append waited behind a rewrite building its file");
            appender.join(io).unwrap();
        })));
        assert_eq!(reflog.keep(io, |i, _| i >= 1).unwrap(), 3);
        let kept = vec![numbered(1), numbered(2), numbered(3)];
        assert_eq!(reflog.entries(io).unwrap(), kept);
        reflog.append(io, &[numbered(4)]).unwrap();
        let reopened = Reflog::open(io, &path, None).unwrap().entries(io).unwrap();
        assert_eq!(reopened, [kept, vec![numbered(4)]].concat());
    }

    #[test]
    fn a_crash_at_each_step_of_a_rewrite_leaves_the_old_entries_or_the_new_ones_and_the_reflog_writable() {
        let io = &mut Io::testing();
        for step in [RewriteStep::Built, RewriteStep::Appended, RewriteStep::Renamed] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("reflog");
            Reflog::create(io, &path).unwrap();
            let reflog = std::sync::Arc::new(Reflog::open(io, &path, None).unwrap());
            reflog.append(io, &[numbered(0), numbered(1), numbered(2)]).unwrap();
            let appending = reflog.clone();
            WHILE_BUILDING.set(Some(Box::new(move |io: &mut Io| appending.append(io, &[numbered(3)]).unwrap())));
            CRASH_AFTER.set(Some(step));
            reflog.keep(io, |i, _| i >= 1).unwrap();
            CRASH_AFTER.set(None);
            WHILE_BUILDING.set(None);
            drop(reflog);
            let reflog = Reflog::open(io, &path, None).unwrap();
            assert!(!rewrite_path(&path).exists(), "{step:?}: an open left a stopped rewrite's file");
            let expected = match step {
                RewriteStep::Built => vec![numbered(0), numbered(1), numbered(2)],
                RewriteStep::Appended => vec![numbered(0), numbered(1), numbered(2), numbered(3)],
                RewriteStep::Renamed => vec![numbered(1), numbered(2), numbered(3)],
            };
            assert_eq!(reflog.entries(io).unwrap(), expected, "{step:?}");
            reflog.append(io, &[numbered(4)]).unwrap();
            assert_eq!(reflog.keep(io, |_, _| true).unwrap(), expected.len() + 1, "{step:?}");
            let reopened = Reflog::open(io, &path, None).unwrap().entries(io).unwrap();
            assert_eq!(reopened, [expected, vec![numbered(4)]].concat(), "{step:?}");
        }
    }
}
