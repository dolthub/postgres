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

#![forbid(unsafe_code)]
#![deny(clippy::disallowed_macros)]

//! Repositories. Each database is one repository: a directory holding its descriptor (identity, local
//! configuration, and the features it uses), its packs, its manifest (the state its last checkpoint left: the ref
//! table's tree and each branch's base), its reflog, and its commit graph.

pub mod graph;
pub mod records;
mod reflog;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use chunks::file::Synced;
use chunks::file::{
    Fallback, create_dir_all, read_file, read_kept, read_only, read_previous, remove_file, write_file, write_kept,
};
use chunks::lock::{IoMutex, LongMutex};
use chunks::record::{Record, RecordWriter};
use chunks::thread::{Held, Io};
use chunks::varint::{put_varint, read_varint};
use chunks::{Error, Locator, Packs, Pending, Result, SyncedLists};
use trees::{BufferPool, LocalBuffers, Named, Published, Reader, RepoId};

pub use graph::CommitGraph;
pub use reflog::{Reflog, ReflogEntry, read_entries};

/// DESCRIPTOR_MAGIC starts a repository's descriptor file.
const DESCRIPTOR_MAGIC: [u8; 8] = [0x31, 0xa7, 0x5e, 0x0c, 0xd9, 0x84, 0x22, 0xbf];

/// MANIFEST_MAGIC starts a repository's manifest file.
const MANIFEST_MAGIC: [u8; 8] = [0xc4, 0x19, 0x6e, 0xf3, 0x58, 0x0a, 0x97, 0x2d];

/// FIRST_NORMAL_OBJECT_ID is the first OID that objects created after initdb take, where a new repository's counter
/// starts, Postgres' `FirstNormalObjectId`.
/// The engine's copy is `types::syscache::FIRST_NORMAL_OBJECT_ID`, which the server checks equals this one.
pub const FIRST_NORMAL_OBJECT_ID: u32 = 16384;

/// Remote is a configured remote or backup: its name, URL, and parameters.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Remote {
    pub name: String,
    pub url: String,
    pub params: Vec<(String, String)>,
}

/// Upstream is a branch's upstream, by the branch's id: the remote, empty for a local branch, and the full ref name of
/// the branch that a push or pull of the branch without them names, Dolt's `BranchConfig`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Upstream {
    pub branch: u64,
    pub remote: String,
    pub merge: String,
}

/// Locale is the locale of a database, which its default collation and its index keys follow, Postgres'
/// `pg_database` columns of it: the provider (`b` builtin, `c` libc, `i` ICU), LC_COLLATE and LC_CTYPE, the builtin
/// provider's or ICU's locale, and ICU's rules, each empty when NULL.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Locale {
    pub provider: char,
    pub collate: String,
    pub ctype: String,
    pub locale: String,
    pub icu_rules: String,
}

impl Default for Locale {
    /// default returns the locale of initdb's databases, the builtin provider's `C.UTF-8`.
    fn default() -> Locale {
        Locale {
            provider: 'b',
            collate: "C.UTF-8".into(),
            ctype: "C.UTF-8".into(),
            locale: "C.UTF-8".into(),
            icu_rules: String::new(),
        }
    }
}

/// DOOR_VERSION is the install door's rule version, raised whenever the door adds or tightens a validator, so that a
/// repository validated under an older one is validated again before anything trusts it (I15c).
pub const DOOR_VERSION: u64 = 1;

/// Descriptor is a repository's descriptor: its identity, its default branch, its remotes, backups, and branches'
/// upstreams, which are local configuration, and its database's locale, which recovery reads before it replays the WAL.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Descriptor {
    pub id: [u8; 16],
    pub default_branch: String,
    pub remotes: Vec<Remote>,
    pub backups: Vec<Remote>,
    pub locale: Locale,
    pub upstreams: Vec<Upstream>,
    /// The install door's rule version the repository's history and working sets were last validated under, 0 for none.
    pub door: u64,
}

/// write_remotes writes remotes as a list of records.
fn write_remotes(remotes: &[Remote]) -> Vec<RecordWriter> {
    remotes
        .iter()
        .map(|r| {
            let mut w = RecordWriter::new();
            let params = r
                .params
                .iter()
                .map(|(k, v)| {
                    let mut p = RecordWriter::new();
                    p.field(1, k.as_bytes()).field(2, v.as_bytes());
                    p
                })
                .collect();
            w.field(1, r.name.as_bytes()).field(2, r.url.as_bytes()).list(3, params);
            w
        })
        .collect()
}

/// string reads a field as text, empty when absent.
fn string(record: &Record, number: u32) -> Result<String> {
    String::from_utf8(record.bytes(number).unwrap_or_default().to_vec())
        .map_err(|_| Error::corrupt(format!("record field {number} is not UTF-8")))
}

/// read_remotes reads a list of remotes.
fn read_remotes(record: &Record, number: u32) -> Result<Vec<Remote>> {
    let Some(field) = record.field(number) else { return Ok(Vec::new()) };
    record
        .list(field)?
        .iter()
        .map(|r| {
            let params = match r.field(3) {
                Some(f) => r.list(f)?.iter().map(|p| Ok((string(p, 1)?, string(p, 2)?))).collect::<Result<_>>()?,
                None => Vec::new(),
            };
            Ok(Remote { name: string(r, 1)?, url: string(r, 2)?, params })
        })
        .collect()
}

impl Descriptor {
    /// encode returns the descriptor file's bytes.
    fn encode(&self) -> Vec<u8> {
        let mut w = RecordWriter::new();
        w.field(1, &self.id).field(2, self.default_branch.as_bytes());
        w.list(4, write_remotes(&self.remotes)).list(5, write_remotes(&self.backups));
        let mut locale = RecordWriter::new();
        locale.uint(1, self.locale.provider as u64).field(2, self.locale.collate.as_bytes());
        locale.field(3, self.locale.ctype.as_bytes()).field(4, self.locale.locale.as_bytes());
        locale.field(5, self.locale.icu_rules.as_bytes());
        w.list(6, vec![locale]);
        let upstreams = self.upstreams.iter().map(|u| {
            let mut w = RecordWriter::new();
            w.uint(1, u.branch).field(2, u.remote.as_bytes()).field(3, u.merge.as_bytes());
            w
        });
        w.list(7, upstreams.collect()).uint(8, self.door);
        let mut out = DESCRIPTOR_MAGIC.to_vec();
        out.extend(w.finish());
        out
    }

    /// decode reads a descriptor file's bytes.
    fn decode(bytes: &[u8]) -> Result<Descriptor> {
        if !bytes.starts_with(&DESCRIPTOR_MAGIC) {
            return Err(Error::corrupt("repository descriptor is corrupt"));
        }
        let record = Record::value(&bytes[8..], &[])?;
        let id =
            record.bytes(1).and_then(|b| b.try_into().ok()).ok_or_else(|| Error::corrupt("descriptor lacks an id"))?;
        let locale = match record.field(6) {
            Some(f) => {
                let list = record.list(f)?;
                let r = list.first().ok_or_else(|| Error::corrupt("descriptor's locale is empty"))?;
                Locale {
                    provider: char::from_u32(r.uint(1)? as u32).ok_or_else(|| Error::corrupt("bad locale provider"))?,
                    collate: string(r, 2)?,
                    ctype: string(r, 3)?,
                    locale: string(r, 4)?,
                    icu_rules: string(r, 5)?,
                }
            }
            None => Locale::default(),
        };
        let upstreams = match record.field(7) {
            Some(f) => record
                .list(f)?
                .iter()
                .map(|u| Ok(Upstream { branch: u.uint(1)?, remote: string(u, 2)?, merge: string(u, 3)? }))
                .collect::<Result<_>>()?,
            None => Vec::new(),
        };
        Ok(Descriptor {
            id,
            default_branch: string(&record, 2)?,
            remotes: read_remotes(&record, 4)?,
            backups: read_remotes(&record, 5)?,
            locale,
            upstreams,
            door: record.uint(8)?,
        })
    }
}

/// REFLOG is the repository's reflog file, and its key in the manifest's synced lengths.
pub const REFLOG: &str = "reflog";

/// Manifest is what a repository's last checkpoint left: the tree of each branch's base record (the ref table is a
/// tree of the repository's own branch), the next OID the repository's counter hands out, the id its next branch
/// takes, one past every branch id it has used, and the generation and synced length of each of its files of records
/// that a checkpoint doesn't write whole, which `save_manifest` takes from them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Manifest {
    pub bases: Option<Published>,
    pub next_oid: u32,
    pub next_branch: u64,
    pub synced: SyncedLists,
    /// Where recovery replays the WAL from for the bases to hold everything committed to the repository, 0 for the
    /// whole WAL.
    pub replay_from: u64,
}

impl Manifest {
    /// read returns the manifest of the repository in a directory, or its previous generation in place of a damaged
    /// newest, with why it read that.
    pub fn read(io: &mut Io, dir: &Path) -> Result<(Manifest, Option<Fallback>)> {
        let (bytes, fell_back) = Manifest::read_bytes(io, dir)?;
        Ok((Manifest::decode(&bytes, &dir.join("manifest"), RepoId::unique())?, fell_back))
    }

    /// read_bytes returns the bytes of the manifest of the repository in a directory, or of its previous generation in
    /// place of a damaged newest, with why it read those.
    fn read_bytes(io: &mut Io, dir: &Path) -> Result<(Vec<u8>, Option<Fallback>)> {
        let path = dir.join("manifest");
        let missing = || Error::corrupt(format!("{} is missing", path.display()));
        read_kept(io, &path)?.ok_or_else(missing)
    }

    /// read_previous returns the previous generation of the manifest of the repository in a directory, when it is
    /// whole.
    pub fn read_previous(io: &mut Io, dir: &Path) -> Result<Option<Manifest>> {
        Manifest::read_previous_in(io, dir, RepoId::unique())
    }

    /// read_previous_in is `read_previous` for the repository's own open, its bases bound to the repository.
    fn read_previous_in(io: &mut Io, dir: &Path, repo: RepoId) -> Result<Option<Manifest>> {
        let path = dir.join("manifest");
        read_previous(io, &path)?.map(|bytes| Manifest::decode(&bytes, &path, repo)).transpose()
    }

    /// encode returns the manifest file's bytes: the magic, the record, and its address table with locators.
    fn encode(&self) -> Vec<u8> {
        let mut w = RecordWriter::new();
        if let Some(bases) = &self.bases {
            w.addresses(2, &[(bases.address(), bases.parts().1)]);
        }
        w.uint(4, self.next_oid as u64);
        w.uint(5, self.next_branch);
        let synced = self.synced.iter().map(|(file, synced)| {
            let mut item = RecordWriter::new();
            item.field(1, file.as_bytes()).uint(2, synced.generation).uint(3, synced.len);
            item
        });
        w.list(6, synced.collect());
        w.uint(7, self.replay_from);
        let (bytes, addresses) = w.finish_value();
        let mut out = MANIFEST_MAGIC.to_vec();
        put_varint(&mut out, bytes.len() as u64);
        out.extend_from_slice(&bytes);
        put_varint(&mut out, addresses.len() as u64);
        for (offset, locator) in addresses {
            out.extend_from_slice(&offset.to_le_bytes());
            locator.write(&mut out);
        }
        out
    }

    /// decode reads the bytes of a manifest file at a path, refusing one written by an older Doltgrust, which names no
    /// position its bases need the WAL from.
    #[expect(clippy::disallowed_methods, reason = "decodes the bases tree a manifest stores")]
    fn decode(bytes: &[u8], path: &Path, repo: RepoId) -> Result<Manifest> {
        let corrupt = || Error::corrupt("repository manifest is corrupt");
        if !bytes.starts_with(&MANIFEST_MAGIC) {
            return Err(corrupt());
        }
        let mut at = 8;
        let len = read_varint(bytes, &mut at)? as usize;
        let body = bytes.get(at..at + len).ok_or_else(corrupt)?;
        at += len;
        let count = read_varint(bytes, &mut at)? as usize;
        let mut addresses = Vec::with_capacity(count.min(16));
        for _ in 0..count {
            let entry = bytes.get(at..at + 16).ok_or_else(corrupt)?;
            addresses.push((u32::from_le_bytes(entry[..4].try_into().unwrap()), Locator::read(&entry[4..])));
            at += 16;
        }
        let record = Record::value(body, &addresses)?;
        let tree =
            |n| record.address(n).map(|a| a.map(|(address, locator)| Published::decoded(repo, address, locator)));
        let mut synced = SyncedLists::new();
        for item in record.field(6).map(|field| record.list(field)).transpose()?.unwrap_or_default() {
            let file = String::from_utf8(item.bytes(1).ok_or_else(corrupt)?.to_vec()).map_err(|_| corrupt())?;
            synced.insert(file, Synced { generation: item.uint(2)?, len: item.uint(3)? });
        }
        let older = || {
            let message = "was written by an older Doltgrust, which names no position its bases need the WAL from";
            Error::corrupt(format!("manifest \"{}\" {message}", path.display()))
        };
        let replay_from = record.field(7).ok_or_else(older).and_then(chunks::record::uint)?;
        let (next_oid, next_branch) = (record.uint(4)? as u32, record.uint(5)?);
        Ok(Manifest { bases: tree(2)?, next_oid, next_branch, synced, replay_from })
    }
}

/// Repo is an open repository, which threads share.
pub struct Repo {
    dir: PathBuf,
    pub packs: Packs,
    descriptor: IoMutex<Descriptor>,
    /// Held across a write of the descriptor's file, so that one write at a time runs while readers take only the value.
    describing: LongMutex<()>,
    manifest: IoMutex<Manifest>,
    /// Held across a write of the manifest's file, so that one save at a time runs while readers take only the values.
    saving: LongMutex<()>,
    /// The manifest the last save replaced, or the one `open` fell back to, which collections keep as roots.
    previous: IoMutex<Option<Manifest>>,
    /// The manifest, when `open` read its previous generation in place of the newest, for the store to warn of.
    fell_back: IoMutex<Option<(PathBuf, Fallback)>>,
    pub reflog: Reflog,
    pub graph: CommitGraph,
    /// The session's own pool the repository reads its nodes through, a temporary space's, or None for the server's.
    local: Option<Arc<LocalBuffers>>,
}

impl Repo {
    /// create makes a repository in the directory, which must not exist yet.
    pub fn create(io: &mut Io, dir: &Path, descriptor: Descriptor) -> Result<Repo> {
        if dir.exists() {
            return Err(Error::corrupt(format!("{} already exists", dir.display())));
        }
        create_dir_all(io, &dir.join("packs"))?;
        write_file(io, &dir.join("repo"), &descriptor.encode())?;
        let manifest = Manifest { next_oid: FIRST_NORMAL_OBJECT_ID, ..Manifest::default() };
        write_kept(io, &dir.join("manifest"), &manifest.encode())?;
        Reflog::create(io, &dir.join(REFLOG))?;
        Repo::open(io, dir, &[])
    }

    /// open opens the repository in the directory, with the directories it keeps its packs in in tablespaces.
    pub fn open(io: &mut Io, dir: &Path, spaces: &[(u32, PathBuf)]) -> Result<Repo> {
        Repo::open_held(io, dir, spaces, Vec::new(), &Pending::default())
    }

    /// open_held is `open` naming the other directories the repository's packs may live in, `Packs::open_held`'s.
    pub fn open_held(
        io: &mut Io,
        dir: &Path,
        spaces: &[(u32, PathBuf)],
        held_dirs: Vec<PathBuf>,
        pending: &Pending,
    ) -> Result<Repo> {
        let descriptor = Descriptor::decode(&read_file(io, &dir.join("repo"))?)?;
        let path = dir.join("manifest");
        let (bytes, mut fell_back) = Manifest::read_bytes(io, dir)?;
        let synced = Manifest::decode(&bytes, &path, RepoId::unique())?.synced;
        let packs = Packs::open_held(io, &dir.join("packs"), spaces, held_dirs, pending, &synced)?;
        let newest = Manifest::decode(&bytes, &path, RepoId::of(&packs))?;
        let mut previous = Manifest::read_previous_in(io, dir, RepoId::of(&packs))?;
        let readable = |io: &mut Io, manifest: &Manifest| {
            let read = manifest.bases.as_ref().map(|bases| packs.read(io, &bases.address(), bases.parts().1));
            !matches!(read, Some(Err(Error::Missing(..) | Error::Corrupt(_) | Error::Damaged { .. })))
        };
        let manifest =
            match previous.clone().filter(|good| fell_back.is_none() && !readable(io, &newest) && readable(io, good)) {
                Some(good) => {
                    let good = Manifest { synced: synced.clone(), ..good };
                    if !read_only() {
                        remove_file(io, &path)?;
                        write_kept(io, &path, &good.encode())?;
                    }
                    fell_back = Some(Fallback::Damaged);
                    good
                }
                None => newest,
            };
        if fell_back.is_some() {
            previous = Some(manifest.clone());
        }
        let reflog = Reflog::open(io, &dir.join(REFLOG), synced.get(REFLOG).copied())?;
        let graph = CommitGraph::open(io, &dir.join("graph"), RepoId::of(&packs), &synced)?;
        Ok(Repo {
            dir: dir.to_path_buf(),
            packs,
            descriptor: IoMutex::new(descriptor),
            describing: LongMutex::new(()),
            manifest: IoMutex::new(manifest),
            saving: LongMutex::new(()),
            previous: IoMutex::new(previous),
            fell_back: IoMutex::new(fell_back.map(|why| (path.clone(), why))),
            reflog,
            graph,
            local: None,
        })
    }

    /// id returns the repository's id, which the names it decodes are bound to.
    pub fn id(&self) -> RepoId {
        RepoId::of(&self.packs)
    }

    /// dir returns the repository's directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// with_local_buffers returns the repository reading its nodes through a session's own pool instead of the
    /// server's, as a temporary space does.
    pub fn with_local_buffers(self, local: Arc<LocalBuffers>) -> Repo {
        Repo { local: Some(local), ..self }
    }

    /// local_buffers returns the session's own pool the repository reads its nodes through, if it has one.
    pub fn local_buffers(&self) -> Option<&LocalBuffers> {
        self.local.as_deref()
    }

    /// pool returns the pool the repository reads its nodes through: its session's own, or else the server's.
    pub fn pool<'a>(&'a self, shared: &'a Arc<BufferPool>) -> &'a Arc<BufferPool> {
        self.local.as_ref().map_or(shared, |local| local.pool())
    }

    /// reader returns a reader of the repository's chunks through its pool.
    pub fn reader<'a>(&'a self, shared: &'a Arc<BufferPool>) -> Reader<'a> {
        Reader { packs: &self.packs, pool: self.pool(shared) }
    }

    /// descriptor returns the descriptor.
    pub fn descriptor(&self, io: &mut Io) -> Descriptor {
        self.descriptor.lock(io).clone()
    }

    /// manifest returns the manifest as last saved.
    pub fn manifest(&self, held: &mut Held) -> Manifest {
        self.manifest.lock(held).clone()
    }

    /// update_descriptor changes the descriptor and writes it durably, one change at a time, writing nothing when the
    /// change fails or leaves it as it was.
    pub fn update_descriptor<E>(
        &self,
        io: &mut Io,
        change: impl FnOnce(&mut Descriptor) -> std::result::Result<(), E>,
    ) -> Result<std::result::Result<(), E>> {
        let mut describing = self.describing.lock(io)?;
        let current = self.descriptor.lock(describing.io()).clone();
        let mut descriptor = current.clone();
        if let Err(err) = change(&mut descriptor) {
            return Ok(Err(err));
        }
        if descriptor != current {
            write_file(describing.io(), &self.dir.join("repo"), &descriptor.encode())?;
            *self.descriptor.lock(describing.io()) = descriptor;
        }
        Ok(Ok(()))
    }

    /// previous_manifest returns the manifest the last save replaced, which `open` falls back to when the newest is
    /// damaged or its bases can't be read, so its bases stay roots of collections.
    pub fn previous_manifest(&self, held: &mut Held) -> Option<Manifest> {
        self.previous.lock(held).clone()
    }

    /// damage returns what damage set the reflog's or the commit graph's files aside, for the open's warnings.
    pub fn damage(&self, io: &mut Io) -> Result<Vec<String>> {
        let reflog = self.reflog.damage(io)?;
        Ok(reflog.into_iter().chain(self.graph.damage().map(str::to_string)).collect())
    }

    /// take_fallbacks returns, and forgets, the metadata files `open` read the previous generation of in place of a
    /// damaged newest: the manifest's and its packs'.
    pub fn take_fallbacks(&self, io: &mut Io) -> Vec<(PathBuf, Fallback)> {
        let mut fallbacks: Vec<(PathBuf, Fallback)> = self.fell_back.lock(io).take().into_iter().collect();
        fallbacks.extend(self.packs.take_fallbacks(io));
        fallbacks
    }

    /// save_manifest writes the manifest durably, with the generation and durable length of each of the repository's
    /// files of records a checkpoint doesn't write whole as they are now, keeping the one it replaces as its previous
    /// generation. The values a capture reads change only once the file is written, so the caller's pin of the new
    /// bases (I4) is dropped only after this returns.
    pub fn save_manifest(&self, io: &mut Io, manifest: Manifest) -> Result<()> {
        let mut saving = self.saving.lock(io)?;
        let mut synced = self.packs.synced(saving.io())?;
        synced.extend(self.reflog.synced(saving.io())?.map(|reflog| (REFLOG.to_string(), reflog)));
        synced.extend(self.graph.synced(saving.io())?);
        let manifest = Manifest { synced, ..manifest };
        write_kept(saving.io(), &self.dir.join("manifest"), &manifest.encode())?;
        #[cfg(test)]
        run_hold_hook(saving.io(), &self.dir);
        let mut current = self.manifest.lock(saving.io());
        let (current, held) = current.split();
        *self.previous.lock(held) = Some(std::mem::replace(current, manifest));
        Ok(())
    }
}

/// HOLD_HOOKS are the functions the next taker of a serializing lock of the repository or commit graph in a directory
/// runs while it holds the lock, for the tests that another taker waits for it.
#[cfg(test)]
static HOLD_HOOKS: IoMutex<Vec<HoldHook>> = IoMutex::new(Vec::new());

/// HoldHook is a test's function for the next taker of a serializing lock in a directory.
#[cfg(test)]
type HoldHook = (PathBuf, Box<dyn FnOnce() + Send>);

/// run_hold_hook runs and drops the first hold hook for a directory.
#[cfg(test)]
pub(crate) fn run_hold_hook(held: &mut Held, dir: &Path) {
    let hook = {
        let mut hooks = HOLD_HOOKS.lock(held);
        hooks.iter().position(|(hooked, _)| hooked == dir).map(|at| hooks.remove(at).1)
    };
    if let Some(hook) = hook {
        hook();
    }
}

/// checksum returns the checksum of a commit graph's or reflog's entry bytes: the low 32 bits of their xxh3 hash.
pub(crate) fn checksum(bytes: &[u8]) -> u32 {
    xxhash_rust::xxh3::xxh3_64(bytes) as u32
}

#[cfg(test)]
#[allow(clippy::disallowed_methods, clippy::disallowed_types)]
mod tests {
    use super::*;
    use crate::records::{COMMIT, Commit, Signature, read_chunk, write_chunk};
    use trees::Writer;

    /// stored returns a writer's name as a stored one, for tests alone.
    fn stored(name: &impl trees::Named) -> Published {
        let (address, locator) = name.parts();
        Published::decoded(RepoId::unique(), address, locator)
    }

    #[test]
    fn repositories_keep_their_descriptor_manifest_and_chunks() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db");
        let descriptor = Descriptor {
            id: [9; 16],
            default_branch: "main".into(),
            remotes: vec![Remote {
                name: "origin".into(),
                url: "file:///r".into(),
                params: vec![("a".into(), "b".into())],
            }],
            backups: Vec::new(),
            locale: Locale { provider: 'i', locale: "en-US".into(), icu_rules: "&a < g".into(), ..Locale::default() },
            upstreams: vec![Upstream { branch: 7, remote: "origin".into(), merge: "refs/heads/main".into() }],
            door: 3,
        };
        let repo = Repo::create(io, &path, descriptor.clone()).unwrap();
        assert!(Repo::create(io, &path, descriptor.clone()).is_err());
        let pool = Arc::new(BufferPool::new(1 << 20));
        let mut writer = Writer::new(io, repo.reader(&pool), chunks::DEFAULT_SPACE).unwrap();
        let empty = stored(&trees::empty(io, &mut writer).unwrap());
        #[expect(clippy::disallowed_methods, reason = "the test's commit names an empty root no door wrote")]
        let root = records::Checked::validated(empty.clone());
        let commit = Commit {
            root,
            parents: Vec::new(),
            height: 1,
            author: Signature::default(),
            committer: Signature::default(),
            message: "init".into(),
            roles: empty.clone(),
        };
        let written = stored(&write_chunk(io, &mut writer, COMMIT, &commit).unwrap());
        assert_eq!(read_chunk::<_, Commit<_>>(io, &writer, COMMIT, &written).unwrap(), commit);
        writer.finish(io).unwrap();
        let bases = Published::decoded(repo.id(), written.address(), written.parts().1);
        repo.save_manifest(
            io,
            Manifest { bases: Some(bases.clone()), next_oid: 20000, next_branch: 7, ..Manifest::default() },
        )
        .unwrap();
        drop(repo);
        let repo = Repo::open(io, &path, &[]).unwrap();
        assert_eq!(repo.descriptor(io), descriptor);
        let manifest = repo.manifest(io);
        assert_eq!((manifest.bases, manifest.next_oid, manifest.next_branch), (Some(bases), 20000, 7));
        let reader = repo.reader(&pool);
        assert_eq!(read_chunk::<_, Commit<_>>(io, &reader, COMMIT, &written).unwrap(), commit);
        assert_eq!(reader.read(io, &empty.address(), empty.parts().1).unwrap().len(), 0);
    }

    #[test]
    fn a_manifest_whose_newest_bases_cannot_be_read_opens_the_previous_one() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db");
        let repo = Repo::create(io, &path, Descriptor::default()).unwrap();
        let pool = Arc::new(BufferPool::new(1 << 20));
        let mut writer = Writer::new(io, repo.reader(&pool), chunks::DEFAULT_SPACE).unwrap();
        let empty = stored(&trees::empty(io, &mut writer).unwrap());
        writer.finish(io).unwrap();
        let bases = Some(Published::decoded(repo.id(), empty.address(), empty.parts().1));
        let readable = Manifest { bases, next_oid: 20000, next_branch: 7, ..Manifest::default() };
        repo.save_manifest(io, readable.clone()).unwrap();
        let lost = Published::decoded(repo.id(), chunks::Address([7; 32]), Locator::default());
        repo.save_manifest(io, Manifest { bases: Some(lost), ..readable.clone() }).unwrap();
        drop(repo);
        let repo = Repo::open(io, &path, &[]).unwrap();
        let unsynced = |manifest: Manifest| Manifest { synced: SyncedLists::new(), ..manifest };
        let previous = repo.previous_manifest(io).map(unsynced);
        assert_eq!((unsynced(repo.manifest(io)), previous), (readable.clone(), Some(readable.clone())));
        assert!(repo.manifest(io).synced.contains_key(REFLOG));
        drop(repo);
        assert_eq!(unsynced(Repo::open(io, &path, &[]).unwrap().manifest(io)), readable);
    }

    #[test]
    fn an_open_that_takes_the_previous_bases_judges_the_reflog_by_the_lengths_the_newest_manifest_knew_synced() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db");
        let repo = Repo::create(io, &path, Descriptor::default()).unwrap();
        let pool = Arc::new(BufferPool::new(1 << 20));
        let mut writer = Writer::new(io, repo.reader(&pool), chunks::DEFAULT_SPACE).unwrap();
        let empty = stored(&trees::empty(io, &mut writer).unwrap());
        writer.finish(io).unwrap();
        let bases = Some(Published::decoded(repo.id(), empty.address(), empty.parts().1));
        let readable = Manifest { bases, next_oid: 20000, next_branch: 7, ..Manifest::default() };
        let entry = |i: u8| ReflogEntry { name: format!("refs/heads/b{i}"), old: None, new: None, millis: i as i64 };
        repo.reflog.append(io, &[entry(0)]).unwrap();
        repo.save_manifest(io, readable.clone()).unwrap();
        let last = repo.reflog.synced(io).unwrap().unwrap().len;
        repo.reflog.append(io, &[entry(1)]).unwrap();
        let lost = Published::decoded(repo.id(), chunks::Address([7; 32]), Locator::default());
        repo.save_manifest(io, Manifest { bases: Some(lost), ..readable.clone() }).unwrap();
        drop(repo);
        let reflog = path.join(REFLOG);
        let mut bytes = std::fs::read(&reflog).unwrap();
        bytes[last as usize + 4] ^= 1;
        std::fs::write(&reflog, &bytes).unwrap();
        let repo = Repo::open(io, &path, &[]).unwrap();
        assert_eq!(repo.manifest(io).bases, readable.bases);
        let damage = repo.damage(io).unwrap();
        assert!(damage.iter().any(|damage| damage.contains(&format!("offset {last}"))), "{damage:?}");
    }

    #[test]
    fn a_manifest_an_older_doltgrust_wrote_without_where_its_bases_need_the_wal_from_is_refused_naming_it() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db");
        drop(Repo::create(io, &path, Descriptor::default()).unwrap());
        let mut w = RecordWriter::new();
        w.uint(4, 20000).uint(5, 7);
        let (bytes, _) = w.finish_value();
        let mut older = MANIFEST_MAGIC.to_vec();
        put_varint(&mut older, bytes.len() as u64);
        older.extend_from_slice(&bytes);
        put_varint(&mut older, 0);
        write_kept(io, &path.join("manifest"), &older).unwrap();
        let refused = Repo::open(io, &path, &[]).err().map(|err| err.to_string()).unwrap_or_default();
        let named = format!("manifest \"{}\" was written by an older Doltgrust", path.join("manifest").display());
        assert!(refused.contains(&named), "{refused}");
    }

    #[test]
    fn a_descriptor_update_waits_for_one_under_way_and_both_changes_stay() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let repo = Repo::create(io, &dir.path().join("db"), Descriptor::default()).unwrap();
        let hook = parking_lot::Mutex::new(None);
        let finished = chunks::thread::finished_while_paused(
            io,
            |_, pause| *hook.lock() = Some(pause),
            |io| {
                let changed = repo.update_descriptor(io, |descriptor| {
                    hook.lock().take().unwrap()();
                    descriptor.door = 1;
                    Ok::<_, ()>(())
                });
                changed.unwrap().unwrap();
            },
            |io| {
                let changed = repo.update_descriptor(io, |descriptor| {
                    descriptor.default_branch = "other".into();
                    Ok::<_, ()>(())
                });
                changed.unwrap().unwrap();
            },
        );
        assert!(!finished, "a descriptor update ran beside another");
        let descriptor = repo.descriptor(io);
        assert_eq!((descriptor.door, descriptor.default_branch.as_str()), (1, "other"));
    }

    #[test]
    fn a_manifest_save_waits_for_one_under_way_so_the_file_and_the_value_agree() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db");
        let repo = Repo::create(io, &path, Descriptor::default()).unwrap();
        let manifest = |replay_from| Manifest { replay_from, ..repo.manifest(&mut Io::testing()) };
        let (first, second) = (manifest(1), manifest(2));
        let finished = chunks::thread::finished_while_paused(
            io,
            |io, pause| HOLD_HOOKS.lock(io).push((path.clone(), pause)),
            |io| repo.save_manifest(io, first).unwrap(),
            |io| repo.save_manifest(io, second).unwrap(),
        );
        assert!(!finished, "a manifest save ran beside another");
        assert_eq!(repo.manifest(io).replay_from, Manifest::read(io, &path).unwrap().0.replay_from);
    }
}
