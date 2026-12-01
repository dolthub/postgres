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

//! The records of version control: commits, which are chunks, and the values of the ref table.

use chunks::header::{FIRST_RECORD, Kind};
use chunks::record::{Record, RecordWriter};
use chunks::thread::Io;
use chunks::{Address, Error, Locator, Result};
use trees::{Branded, Fresh, Named, NodeStore, Published, RepoId, TreeRef, write_root};

/// COMMIT is the chunk kind of a commit.
pub const COMMIT: Kind = FIRST_RECORD;

/// ROOT is the chunk kind of a root value.
pub const ROOT: Kind = FIRST_RECORD + 1;

/// DATABASE is the chunk kind of a version of a database tree.
pub const DATABASE: Kind = FIRST_RECORD + 2;

/// Encode writes a record.
pub trait Encode {
    /// write returns the record's writer, holding its fields.
    fn write(&self) -> RecordWriter;

    /// encode returns the record as a tree value: its bytes and its addresses.
    fn encode(&self) -> (Vec<u8>, Vec<(u32, chunks::Locator)>) {
        self.write().finish_value()
    }
}

/// Source is the name a record was read through, which gives the names the record holds their kind: a published
/// name's records name trees that carry its registration (I4), a name a writer just wrote reads back names it wrote,
/// and `Stored` gives the names of a record no published name leads to.
pub trait Source {
    /// Name is the kind of name the record's names take.
    type Name: Named + Clone;

    /// name returns the name of a tree the record names.
    fn name(&self, address: Address, locator: Locator) -> Self::Name;
}

impl Source for Published {
    type Name = Published;

    #[expect(clippy::disallowed_methods, reason = "a record read through a published name names its children")]
    fn name(&self, address: Address, locator: Locator) -> Published {
        self.child(address, locator)
    }
}

impl Source for TreeRef {
    type Name = TreeRef;

    #[expect(clippy::disallowed_methods, reason = "a record a writer just wrote names chunks it wrote or built on")]
    fn name(&self, address: Address, locator: Locator) -> TreeRef {
        TreeRef::written(address, locator)
    }
}

/// Stored is the source of a record no published name leads to: a ref's record, a graph or alias lookup, the WAL, or
/// the manifest, whose names carry no registration since storage names them already.
pub struct Stored(RepoId);

impl Stored {
    /// of returns the source for an entry point's decoder, which clippy's `disallowed-methods` allows it in, so that
    /// no record a writer just wrote is read as stored.
    pub fn of(repo: RepoId) -> Stored {
        Stored(repo)
    }
}

impl Source for Stored {
    type Name = Published;

    #[expect(clippy::disallowed_methods, reason = "decodes the names a record no published name leads to stores")]
    fn name(&self, address: Address, locator: Locator) -> Published {
        Published::decoded(self.0, address, locator)
    }
}

/// Decode reads a record whose names its source gives.
pub trait Decode<S: Source>: Encode + Sized {
    /// read reads the record.
    fn read(record: &Record, source: &S) -> Result<Self>;

    /// decode reads the record from a tree value.
    fn decode(bytes: &[u8], addresses: &[(u32, Locator)], source: &S) -> Result<Self> {
        Self::read(&Record::value(bytes, addresses)?, source)
    }
}

/// Codec writes and reads a record.
pub trait Codec: Encode + Sized {
    /// read reads the record.
    fn read(record: &Record, stored: &Stored) -> Result<Self>;

    /// names returns every name the record holds.
    fn names(&self) -> Vec<RecordName>;

    /// decode reads the record from a tree value.
    fn decode(bytes: &[u8], addresses: &[(u32, chunks::Locator)], stored: &Stored) -> Result<Self> {
        Self::read(&Record::value(bytes, addresses)?, stored)
    }
}

/// RecordName is a name a ref's record holds: what it is to the ref, the name, and what it names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordName {
    pub what: &'static str,
    pub name: Published,
    pub names: Names,
}

/// Names is what a name a ref's record holds names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Names {
    Commit,
    /// A root value, checked against the commit `Against` gives.
    Root(Against),
    DatabaseVersion,
    /// The commit alias map's tree.
    Tree,
}

/// Against is the commit a root value a ref's record holds is checked against.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Against {
    /// The head of the branch whose working set holds the root.
    BranchHead,
    /// A commit the record itself holds.
    Commit(Published),
}

/// commit returns a commit a ref's record holds.
fn commit(what: &'static str, name: &Published) -> RecordName {
    RecordName { what, name: name.clone(), names: Names::Commit }
}

/// root returns a root value a ref's record holds, checked against a commit.
fn root(what: &'static str, name: &Published, against: Against) -> RecordName {
    RecordName { what, name: name.clone(), names: Names::Root(against) }
}

/// text reads a field as UTF-8 text, empty when absent.
fn text(record: &Record, number: u32) -> Result<String> {
    let bytes = record.bytes(number).unwrap_or_default();
    String::from_utf8(bytes.to_vec()).map_err(|_| Error::corrupt(format!("record field {number} is not UTF-8")))
}

/// published reads a field holding one address as the name of a tree a ref record stores.
fn published(record: &Record, number: u32, stored: &Stored) -> Result<Published> {
    named(record, number, stored)
}

/// named reads a field holding one address as the name its source gives.
fn named<S: Source>(record: &Record, number: u32, source: &S) -> Result<S::Name> {
    let (address, locator) = record.address(number)?.ok_or_else(|| missing(number))?;
    Ok(source.name(address, locator))
}

/// optional reads a field holding one address, when present, as the name its source gives.
fn optional<S: Source>(record: &Record, number: u32, source: &S) -> Result<Option<S::Name>> {
    Ok(record.address(number)?.map(|(address, locator)| source.name(address, locator)))
}

/// missing returns the error of a record without a field it needs.
fn missing(number: u32) -> Error {
    Error::corrupt(format!("record lacks field {number}"))
}

/// one returns a tree name as the one address of a field.
fn one(tree: &impl Named) -> [(chunks::Address, chunks::Locator); 1] {
    [tree.parts()]
}

/// reference returns a name to build further chunks with or read through, which never becomes a stored name again.
#[expect(clippy::disallowed_methods, reason = "a name composes further chunks as a written one does")]
fn reference(tree: &impl Named) -> TreeRef {
    let (address, locator) = tree.parts();
    TreeRef::written(address, locator)
}

/// Signature is who did something and when: a name, an email, a time in milliseconds since the Unix epoch, and the
/// zone's offset from UTC in minutes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Signature {
    pub name: String,
    pub email: String,
    pub millis: i64,
    pub zone: i32,
}

impl Encode for Signature {
    fn write(&self) -> RecordWriter {
        let mut w = RecordWriter::new();
        w.field(1, self.name.as_bytes()).field(2, self.email.as_bytes()).int(3, self.millis);
        w.int(4, self.zone as i64);
        w
    }
}

impl Signature {
    /// read reads a signature's record.
    fn read(record: &Record) -> Result<Signature> {
        Ok(Signature {
            name: text(record, 1)?,
            email: text(record, 2)?,
            millis: record.int(3)?,
            zone: record.int(4)? as i32,
        })
    }
}

/// nested reads a field holding a record of the codec.
fn nested<T: Codec>(record: &Record, number: u32, stored: &Stored) -> Result<Option<T>> {
    record.field(number).map(|f| T::read(&record.nested(f)?, stored)).transpose()
}

/// signature reads a field holding a signature, the default one when absent.
fn signature(record: &Record, number: u32) -> Result<Signature> {
    Ok(record.field(number).map(|f| Signature::read(&record.nested(f)?)).transpose()?.unwrap_or_default())
}

/// Checked is a root the install door validated, which every stored working set and commit holds by induction: only
/// the door's `validated`, a stored record's decoder, and `empty` make one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Checked<N = Published>(N);

impl<N> Checked<N> {
    /// validated returns a root the install door validated, which only the door calls.
    pub fn validated(root: N) -> Checked<N> {
        Checked(root)
    }

    /// into_inner returns the root, which a reader no longer needs checked.
    pub fn into_inner(self) -> N {
        self.0
    }

    /// root returns the root.
    pub fn root(&self) -> &N {
        &self.0
    }
}

impl<N: Named> Checked<N> {
    /// checked_ref returns the root's name to build further chunks with, still checked.
    pub fn checked_ref(&self) -> Checked<TreeRef> {
        Checked(reference(&self.0))
    }

    /// named returns another name of the root, checked, when it names the same tree.
    pub fn named<M: Named>(&self, other: M) -> Option<Checked<M>> {
        (other.parts().0 == self.0.parts().0).then_some(Checked(other))
    }
}

impl Checked<TreeRef> {
    /// empty writes the canonical empty root value, every tree of it empty, which breaks no invariant, and returns it
    /// to publish with its checked name.
    pub fn empty<S: Branded + ?Sized>(io: &mut Io, writer: &mut S) -> Result<(Fresh<S::Brand>, Checked<TreeRef>)> {
        let blank = trees::empty(io, writer)?.as_ref();
        let root = write_chunk(
            io,
            writer,
            ROOT,
            &RootValue { catalog: blank, tables: blank, sequences: blank, aliases: None },
        )?;
        let checked = Checked(root.as_ref());
        Ok((root, checked))
    }
}

impl<N: Source> Source for Checked<N> {
    type Name = N::Name;

    fn name(&self, address: Address, locator: Locator) -> N::Name {
        self.0.name(address, locator)
    }
}

impl<N> std::ops::Deref for Checked<N> {
    type Target = N;

    fn deref(&self) -> &N {
        &self.0
    }
}

impl<N: Named> Named for Checked<N> {
    fn parts(&self) -> (chunks::Address, chunks::Locator) {
        self.0.parts()
    }
}

/// Commit is a commit: its root value, its parents, its height (one more than its highest parent's, so a root commit
/// has height 1), its author and committer, its message, and the roles in effect when it was made (§V.1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Commit<N = Published> {
    pub root: Checked<N>,
    pub parents: Vec<N>,
    pub height: u64,
    pub author: Signature,
    pub committer: Signature,
    pub message: String,
    /// The database tree when the commit was made, without its credentials, which history names roles from.
    pub roles: N,
}

impl<N: Named> Encode for Commit<N> {
    fn write(&self) -> RecordWriter {
        let mut w = RecordWriter::new();
        let parents: Vec<_> = self.parents.iter().map(Named::parts).collect();
        w.addresses(1, &one(&self.root)).addresses(2, &parents).uint(3, self.height);
        w.record(4, self.author.write()).record(5, self.committer.write()).field(6, self.message.as_bytes());
        w.addresses(7, &one(&self.roles));
        w
    }
}

impl<N: Named> Commit<N> {
    /// as_ref returns the commit with its trees' names to build another commit with.
    pub fn as_ref(&self) -> Commit<TreeRef> {
        Commit {
            root: self.root.checked_ref(),
            parents: self.parents.iter().map(reference).collect(),
            height: self.height,
            author: self.author.clone(),
            committer: self.committer.clone(),
            message: self.message.clone(),
            roles: reference(&self.roles),
        }
    }
}

impl<S: Source> Decode<S> for Commit<S::Name> {
    fn read(record: &Record, source: &S) -> Result<Commit<S::Name>> {
        let parents = match record.field(2) {
            Some(f) => {
                record.addresses(f)?.into_iter().map(|(address, locator)| source.name(address, locator)).collect()
            }
            None => Vec::new(),
        };
        Ok(Commit {
            root: Checked(named(record, 1, source)?),
            parents,
            height: record.uint(3)?,
            author: signature(record, 4)?,
            committer: signature(record, 5)?,
            message: text(record, 6)?,
            roles: named(record, 7, source)?,
        })
    }
}

/// Tag is a tag ref: the commit it names, who made it and when, and its message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tag {
    pub commit: Published,
    pub tagger: Signature,
    pub message: String,
}

impl Encode for Tag {
    fn write(&self) -> RecordWriter {
        let mut w = RecordWriter::new();
        w.addresses(1, &one(&self.commit)).record(2, self.tagger.write()).field(3, self.message.as_bytes());
        w
    }
}

impl Codec for Tag {
    fn read(record: &Record, stored: &Stored) -> Result<Tag> {
        Ok(Tag { commit: published(record, 1, stored)?, tagger: signature(record, 2)?, message: text(record, 3)? })
    }

    fn names(&self) -> Vec<RecordName> {
        let Tag { commit: tagged, tagger: _, message: _ } = self;
        vec![commit("commit", tagged)]
    }
}

/// Branch is a branch ref: its head commit and its internal id, which stays when the branch is renamed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Branch {
    pub head: Published,
    pub id: u64,
}

impl Encode for Branch {
    fn write(&self) -> RecordWriter {
        let mut w = RecordWriter::new();
        w.addresses(1, &one(&self.head)).uint(2, self.id);
        w
    }
}

impl Codec for Branch {
    fn read(record: &Record, stored: &Stored) -> Result<Branch> {
        Ok(Branch { head: published(record, 1, stored)?, id: record.uint(2)? })
    }

    fn names(&self) -> Vec<RecordName> {
        let Branch { head, id: _ } = self;
        vec![commit("head commit", head)]
    }
}

/// RemoteBranch is a remote-tracking branch's ref: the commit the remote's branch was last seen at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteBranch {
    pub head: Published,
}

impl Encode for RemoteBranch {
    fn write(&self) -> RecordWriter {
        let mut w = RecordWriter::new();
        w.addresses(1, &one(&self.head));
        w
    }
}

impl Codec for RemoteBranch {
    fn read(record: &Record, stored: &Stored) -> Result<RemoteBranch> {
        Ok(RemoteBranch { head: published(record, 1, stored)? })
    }

    fn names(&self) -> Vec<RecordName> {
        let RemoteBranch { head } = self;
        vec![commit("head commit", head)]
    }
}

/// AliasMap is the commit alias map's ref: its tree from old commit addresses to new commits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AliasMap {
    pub map: Published,
}

impl Encode for AliasMap {
    fn write(&self) -> RecordWriter {
        let mut w = RecordWriter::new();
        w.addresses(1, &one(&self.map));
        w
    }
}

impl Codec for AliasMap {
    fn read(record: &Record, stored: &Stored) -> Result<AliasMap> {
        Ok(AliasMap { map: published(record, 1, stored)? })
    }

    fn names(&self) -> Vec<RecordName> {
        let AliasMap { map } = self;
        vec![RecordName { what: "alias map", name: map.clone(), names: Names::Tree }]
    }
}

/// RootValue is a database's state at a commit, a working set's staged state, or its working state once
/// materialized: the addresses of its catalog tree, its table data tree, and its sequence state tree (§II.11).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RootValue<N = Published> {
    pub catalog: N,
    pub tables: N,
    pub sequences: N,
    /// The identity aliases merges recorded, the ids two branches gave one object or column that now mean the one
    /// kept (§II.12), when there are any.
    pub aliases: Option<N>,
}

impl<N: Named> Encode for RootValue<N> {
    fn write(&self) -> RecordWriter {
        let mut w = RecordWriter::new();
        w.addresses(1, &one(&self.catalog)).addresses(2, &one(&self.tables));
        w.addresses(3, &one(&self.sequences));
        if let Some(aliases) = &self.aliases {
            w.addresses(4, &one(aliases));
        }
        w
    }
}

impl<N: Named> RootValue<N> {
    /// as_ref returns the root value with its trees' names to build another root value with.
    pub fn as_ref(&self) -> RootValue<TreeRef> {
        let (catalog, tables, sequences) =
            (reference(&self.catalog), reference(&self.tables), reference(&self.sequences));
        RootValue { catalog, tables, sequences, aliases: self.aliases.as_ref().map(reference) }
    }
}

impl<S: Source> Decode<S> for RootValue<S::Name> {
    fn read(record: &Record, source: &S) -> Result<RootValue<S::Name>> {
        let (catalog, tables) = (named(record, 1, source)?, named(record, 2, source)?);
        let (sequences, aliases) = (named(record, 3, source)?, optional(record, 4, source)?);
        Ok(RootValue { catalog, tables, sequences, aliases })
    }
}

/// TableData is a table's entry in a root value's table data tree (§II.11): its primary tree, which holds its rows,
/// and the tree of its artifacts, the conflicts and constraint violations a merge left on its rows, when it has any,
/// and the layout its rows were stored in, the ids of its live columns in column number order, which its rows' fields
/// follow.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableData<N = Published> {
    pub primary: N,
    pub artifacts: Option<N>,
    pub layout: Vec<u64>,
}

impl<N: Named> Encode for TableData<N> {
    fn write(&self) -> RecordWriter {
        let mut w = RecordWriter::new();
        w.addresses(1, &one(&self.primary));
        if let Some(artifacts) = &self.artifacts {
            w.addresses(2, &one(artifacts));
        }
        if !self.layout.is_empty() {
            w.field(3, &self.layout.iter().flat_map(|column| column.to_be_bytes()).collect::<Vec<_>>());
        }
        w
    }
}

impl<N: Named> TableData<N> {
    /// as_ref returns the table data with its trees' names to build another table data with.
    pub fn as_ref(&self) -> TableData<TreeRef> {
        let artifacts = self.artifacts.as_ref().map(reference);
        TableData { primary: reference(&self.primary), artifacts, layout: self.layout.clone() }
    }
}

impl<S: Source> Decode<S> for TableData<S::Name> {
    fn read(record: &Record, source: &S) -> Result<TableData<S::Name>> {
        let artifacts = optional(record, 2, source)?;
        let (ids, rest) = record.bytes(3).unwrap_or_default().as_chunks::<8>();
        if !rest.is_empty() {
            return Err(Error::corrupt("a table's layout is not a list of column ids"));
        }
        let layout = ids.iter().map(|id| u64::from_be_bytes(*id)).collect();
        Ok(TableData { primary: named(record, 1, source)?, artifacts, layout })
    }
}

/// WorkingSet is a branch's working set ref: its staged root value and the merge in progress, if any. Its working
/// root is the branch's base and delta (§IV.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkingSet {
    pub staged: Checked,
    pub merge: Option<MergeState>,
    /// The rebase the branch is the temporary branch of, if any.
    pub rebase: Option<RebaseState>,
    /// The objects the working state took from commits since the branch's last commit, by object id, which its next
    /// commit keeps under the ids those commits hold them by (STORAGE_DESIGN §II.12).
    pub held: Vec<u64>,
}

impl Encode for WorkingSet {
    fn write(&self) -> RecordWriter {
        let mut w = RecordWriter::new();
        w.addresses(1, &one(&self.staged));
        if let Some(merge) = &self.merge {
            w.record(2, merge.write());
        }
        if let Some(rebase) = &self.rebase {
            w.record(3, rebase.write());
        }
        if !self.held.is_empty() {
            w.field(4, &self.held.iter().flat_map(|object| object.to_be_bytes()).collect::<Vec<_>>());
        }
        w
    }
}

impl Codec for WorkingSet {
    fn read(record: &Record, stored: &Stored) -> Result<WorkingSet> {
        let (ids, rest) = record.bytes(4).unwrap_or_default().as_chunks::<8>();
        if !rest.is_empty() {
            return Err(Error::corrupt("a working set's held objects are not a list of object ids"));
        }
        Ok(WorkingSet {
            staged: Checked(published(record, 1, stored)?),
            merge: nested(record, 2, stored)?,
            rebase: nested(record, 3, stored)?,
            held: ids.iter().map(|id| u64::from_be_bytes(*id)).collect(),
        })
    }

    fn names(&self) -> Vec<RecordName> {
        let WorkingSet { staged, merge, rebase, held: _ } = self;
        let mut names = vec![root("staged root", staged, Against::BranchHead)];
        names.extend(merge.iter().flat_map(Codec::names));
        names.extend(rebase.iter().flat_map(Codec::names));
        names
    }
}

/// RebaseState is a rebase in progress, kept on its temporary branch's working set: the branch it rebases, that
/// branch's working root from before it, whether a commit that becomes empty is kept, Dolt's `--empty=keep`, the order
/// of the last step `--continue` ran, none before the first, and the plan's steps in order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RebaseState {
    pub branch: String,
    pub pre_rebase_working: Published,
    pub keep_becomes_empty: bool,
    pub last_attempted: Option<i64>,
    pub plan: Vec<PlanStep>,
    /// Whether the rebase's commits skip commit verification, as its `--skip-verification` asked.
    pub skip_verification: bool,
}

/// PlanStep is a step of a rebase plan: its order in hundredths, its action, the commit it applies, and its message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanStep {
    pub order: i64,
    pub action: String,
    pub commit: StepCommit,
    pub message: String,
}

/// StepCommit is the commit a rebase plan step applies, named by its address so that collections keep it, or the text
/// written for it when that names no commit, which `--continue` refuses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StepCommit {
    Commit(Published),
    Unresolved(String),
}

impl RebaseState {
    /// plan_commits returns the commits the plan's steps name by address.
    pub fn plan_commits(&self) -> impl Iterator<Item = &Published> + '_ {
        self.plan.iter().filter_map(|step| match &step.commit {
            StepCommit::Commit(commit) => Some(commit),
            StepCommit::Unresolved(_) => None,
        })
    }
}

impl Encode for RebaseState {
    fn write(&self) -> RecordWriter {
        let mut w = RecordWriter::new();
        w.field(1, self.branch.as_bytes());
        w.addresses(2, &one(&self.pre_rebase_working));
        if self.keep_becomes_empty {
            w.uint(3, 1);
        }
        if let Some(order) = self.last_attempted {
            w.int(4, order);
        }
        if !self.plan.is_empty() {
            let items = self.plan.iter().map(|step| {
                let mut item = RecordWriter::new();
                item.int(1, step.order).field(2, step.action.as_bytes());
                if let StepCommit::Unresolved(text) = &step.commit {
                    item.field(3, text.as_bytes());
                }
                item.field(4, step.message.as_bytes());
                if let StepCommit::Commit(commit) = &step.commit {
                    item.addresses(5, &one(commit));
                }
                item
            });
            w.list(5, items.collect());
        }
        if self.skip_verification {
            w.uint(6, 1);
        }
        w
    }
}

impl Codec for RebaseState {
    fn read(record: &Record, stored: &Stored) -> Result<RebaseState> {
        let mut plan = Vec::new();
        if let Some(field) = record.field(5) {
            for item in record.list(field)? {
                let (order, action) = (item.int(1)?, text(&item, 2)?);
                let commit = match item.field(5) {
                    Some(_) => StepCommit::Commit(published(&item, 5, stored)?),
                    None => StepCommit::Unresolved(text(&item, 3)?),
                };
                plan.push(PlanStep { order, action, commit, message: text(&item, 4)? });
            }
        }
        Ok(RebaseState {
            branch: text(record, 1)?,
            pre_rebase_working: published(record, 2, stored)?,
            keep_becomes_empty: record.uint(3)? != 0,
            last_attempted: record.field(4).map(|_| record.int(4)).transpose()?,
            plan,
            skip_verification: record.uint(6)? != 0,
        })
    }

    fn names(&self) -> Vec<RecordName> {
        let RebaseState {
            branch: _,
            pre_rebase_working,
            keep_becomes_empty: _,
            last_attempted: _,
            plan,
            skip_verification: _,
        } = self;
        let mut names = vec![root("working root from before its rebase", pre_rebase_working, Against::BranchHead)];
        for PlanStep { order: _, action: _, commit: step, message: _ } in plan {
            match step {
                StepCommit::Commit(picked) => names.push(commit("commit its rebase plan picks", picked)),
                StepCommit::Unresolved(_) => {}
            }
        }
        names
    }
}

/// MergeState is a merge that stopped before its commit: the commit it merged, the revision as the merge named it,
/// the root of the working state before it, which `dolt_merge('--abort')` restores, and the tables whose definitions
/// the merge could not reconcile, by object id with the conflict's description, which keep ours' definition and rows
/// until they are resolved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MergeState {
    pub commit: Published,
    pub spec: String,
    pub pre_merge_working: Published,
    pub schema_conflicts: Vec<(u64, String)>,
    /// The tables whose schema conflicts were resolved, by object id, which the merge's status shows as merged until it
    /// is committed, as Dolt's merge state's merged tables.
    pub merged_tables: Vec<u64>,
    /// The cherry-pick or revert the merge is a step of, none for a merge, as Dolt's merge state marks them.
    pub sequence: Option<Sequence>,
}

/// Sequence is a cherry-pick or a revert of commits one after another that stopped at one: whether it reverts, the
/// commits still to apply after it, in order, the branch's head before the first, which `--abort` puts back, the parent
/// of a merge commit each is applied against, 0 for the default, Git's `--mainline`, and whether commits that were
/// already empty are picked, Dolt's `--allow-empty`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sequence {
    pub revert: bool,
    pub pending: Vec<Published>,
    pub head_before: Published,
    pub mainline: u64,
    pub allow_empty: bool,
    /// Whether the sequence's commits skip commit verification, as its `--skip-verification` asked.
    pub skip_verification: bool,
}

impl Encode for Sequence {
    fn write(&self) -> RecordWriter {
        let mut w = RecordWriter::new();
        if !self.pending.is_empty() {
            let pending: Vec<_> = self.pending.iter().map(|commit| (commit.address(), commit.parts().1)).collect();
            w.addresses(1, &pending);
        }
        if self.mainline != 0 {
            w.uint(2, self.mainline);
        }
        if self.allow_empty {
            w.uint(3, 1);
        }
        if self.revert {
            w.uint(4, 1);
        }
        w.addresses(5, &one(&self.head_before));
        if self.skip_verification {
            w.uint(6, 1);
        }
        w
    }
}

impl Codec for Sequence {
    fn read(record: &Record, stored: &Stored) -> Result<Sequence> {
        let pending = match record.field(1) {
            Some(f) => {
                record.addresses(f)?.into_iter().map(|(address, locator)| stored.name(address, locator)).collect()
            }
            None => Vec::new(),
        };
        Ok(Sequence {
            revert: record.uint(4)? != 0,
            pending,
            head_before: published(record, 5, stored)?,
            mainline: record.uint(2)?,
            allow_empty: record.uint(3)? != 0,
            skip_verification: record.uint(6)? != 0,
        })
    }

    fn names(&self) -> Vec<RecordName> {
        let Sequence { revert: _, pending, head_before, mainline: _, allow_empty: _, skip_verification: _ } = self;
        let mut names = vec![commit("head from before its sequence", head_before)];
        names.extend(pending.iter().map(|pending| commit("pending commit", pending)));
        names
    }
}

impl Encode for MergeState {
    fn write(&self) -> RecordWriter {
        let mut w = RecordWriter::new();
        w.addresses(1, &one(&self.commit)).field(2, self.spec.as_bytes());
        w.addresses(3, &one(&self.pre_merge_working));
        if !self.schema_conflicts.is_empty() {
            let items = self.schema_conflicts.iter().map(|(id, description)| {
                let mut item = RecordWriter::new();
                item.uint(1, *id).field(2, description.as_bytes());
                item
            });
            w.list(4, items.collect());
        }
        if !self.merged_tables.is_empty() {
            let items = self.merged_tables.iter().map(|id| {
                let mut item = RecordWriter::new();
                item.uint(1, *id);
                item
            });
            w.list(5, items.collect());
        }
        if let Some(sequence) = &self.sequence {
            w.record(6, sequence.write());
        }
        w
    }
}

impl Codec for MergeState {
    fn read(record: &Record, stored: &Stored) -> Result<MergeState> {
        let mut schema_conflicts = Vec::new();
        if let Some(field) = record.field(4) {
            for item in record.list(field)? {
                schema_conflicts.push((item.uint(1)?, text(&item, 2)?));
            }
        }
        let mut merged_tables = Vec::new();
        if let Some(field) = record.field(5) {
            for item in record.list(field)? {
                merged_tables.push(item.uint(1)?);
            }
        }
        Ok(MergeState {
            commit: published(record, 1, stored)?,
            spec: text(record, 2)?,
            pre_merge_working: published(record, 3, stored)?,
            schema_conflicts,
            merged_tables,
            sequence: nested(record, 6, stored)?,
        })
    }

    fn names(&self) -> Vec<RecordName> {
        let MergeState { commit: merged, spec: _, pre_merge_working, schema_conflicts: _, merged_tables: _, sequence } =
            self;
        let mut names = vec![
            commit("merged commit", merged),
            root("working root from before its merge", pre_merge_working, Against::BranchHead),
        ];
        names.extend(sequence.iter().flat_map(Codec::names));
        names
    }
}

/// StashList is a named list of stashes, newest first.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StashList {
    pub entries: Vec<StashEntry>,
}

/// StashEntry is a stash: the staged root it saved, the head commit of the branch it was made on and the branch's name,
/// and the objects that were new in its staged root, by object id, which applying it stages again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StashEntry {
    pub root: Published,
    pub head: Published,
    pub branch: String,
    pub to_stage: Vec<u64>,
    /// The objects the working set held from commits when it was stashed, by object id, which applying it holds again.
    pub held: Vec<u64>,
}

impl Encode for StashList {
    fn write(&self) -> RecordWriter {
        let mut w = RecordWriter::new();
        let items = self.entries.iter().map(|entry| {
            let mut item = RecordWriter::new();
            item.addresses(1, &one(&entry.root)).addresses(2, &one(&entry.head)).field(3, entry.branch.as_bytes());
            let ids: Vec<u8> = entry.to_stage.iter().flat_map(|id| id.to_be_bytes()).collect();
            if !ids.is_empty() {
                item.field(4, &ids);
            }
            let held: Vec<u8> = entry.held.iter().flat_map(|id| id.to_be_bytes()).collect();
            if !held.is_empty() {
                item.field(5, &held);
            }
            item
        });
        w.list(1, items.collect());
        w
    }
}

impl Codec for StashList {
    fn read(record: &Record, stored: &Stored) -> Result<StashList> {
        let mut entries = Vec::new();
        if let Some(field) = record.field(1) {
            for item in record.list(field)? {
                let (ids, rest) = item.bytes(4).unwrap_or_default().as_chunks::<8>();
                if !rest.is_empty() {
                    return Err(Error::corrupt("a stash's objects to stage are not whole ids"));
                }
                let (held, rest) = item.bytes(5).unwrap_or_default().as_chunks::<8>();
                if !rest.is_empty() {
                    return Err(Error::corrupt("a stash's held objects are not whole ids"));
                }
                entries.push(StashEntry {
                    root: published(&item, 1, stored)?,
                    head: published(&item, 2, stored)?,
                    branch: text(&item, 3)?,
                    to_stage: ids.iter().map(|id| u64::from_be_bytes(*id)).collect(),
                    held: held.iter().map(|id| u64::from_be_bytes(*id)).collect(),
                });
            }
        }
        Ok(StashList { entries })
    }

    fn names(&self) -> Vec<RecordName> {
        let StashList { entries } = self;
        let named = |StashEntry { root: stashed, head, branch: _, to_stage: _, held: _ }: &StashEntry| {
            [root("stashed root", stashed, Against::Commit(head.clone())), commit("stash's head", head)]
        };
        entries.iter().flat_map(named).collect()
    }
}

/// DatabaseVersion is a version of a database's database tree (§V.2): the tree, its credentials apart from it, the
/// version it replaced, and when it was made, in milliseconds since the Unix epoch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DatabaseVersion<N = Published> {
    pub tree: N,
    pub credentials: Option<N>,
    pub predecessor: Option<N>,
    pub millis: i64,
}

impl<N: Named> Encode for DatabaseVersion<N> {
    fn write(&self) -> RecordWriter {
        let mut w = RecordWriter::new();
        w.addresses(1, &one(&self.tree));
        if let Some(predecessor) = &self.predecessor {
            w.addresses(2, &one(predecessor));
        }
        w.int(3, self.millis);
        if let Some(credentials) = &self.credentials {
            w.addresses(4, &one(credentials));
        }
        w
    }
}

impl<S: Source> Decode<S> for DatabaseVersion<S::Name> {
    fn read(record: &Record, source: &S) -> Result<DatabaseVersion<S::Name>> {
        let (predecessor, credentials) = (optional(record, 2, source)?, optional(record, 4, source)?);
        Ok(DatabaseVersion { tree: named(record, 1, source)?, credentials, predecessor, millis: record.int(3)? })
    }
}

/// DatabaseTree is a database's database tree ref: its newest version.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DatabaseTree {
    pub version: Published,
}

impl Encode for DatabaseTree {
    fn write(&self) -> RecordWriter {
        let mut w = RecordWriter::new();
        w.addresses(1, &one(&self.version));
        w
    }
}

impl Codec for DatabaseTree {
    fn read(record: &Record, stored: &Stored) -> Result<DatabaseTree> {
        Ok(DatabaseTree { version: published(record, 1, stored)? })
    }

    fn names(&self) -> Vec<RecordName> {
        let DatabaseTree { version } = self;
        vec![RecordName { what: "database version", name: version.clone(), names: Names::DatabaseVersion }]
    }
}

/// write_chunk writes a record as a chunk of the kind and returns its name, waiting to be published.
pub fn write_chunk<S: Branded + ?Sized, T: Encode>(
    io: &mut Io,
    store: &mut S,
    kind: Kind,
    value: &T,
) -> Result<Fresh<S::Brand>> {
    let mut writer = value.write();
    let (hashed, locators) = writer.finish_chunk(kind);
    write_root(io, store, hashed, &locators, &Default::default())
}

/// read_chunk reads a record chunk of the kind by its name, whose kind of name the record's own names take.
pub fn read_chunk<S: Source + Named, T: Decode<S>>(
    io: &mut Io,
    store: &(impl NodeStore + ?Sized),
    kind: Kind,
    tree: &S,
) -> Result<T> {
    let (address, locator) = tree.parts();
    let stored = store.read_record(io, &address, locator)?;
    let record = Record::parse(&stored)?;
    if record.kind != kind {
        return Err(Error::corrupt(format!("chunk {address} is not of kind {kind}")));
    }
    T::read(&record, tree)
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;
    use chunks::{Address, Locator};
    use trees::MemoryStore;

    fn name(seed: &[u8]) -> Published {
        Published::decoded(RepoId::unique(), Address::of(seed), Locator { pack: 2, offset: seed.len() as u64, len: 9 })
    }

    fn chunk(seed: &[u8]) -> TreeRef {
        name(seed).as_ref()
    }

    #[test]
    fn records_round_trip() {
        let io = &mut Io::testing();
        let mut store = MemoryStore::new();
        let signature = Signature { name: "dolt".into(), email: "d@x".into(), millis: -5, zone: -480 };
        let commit = Commit {
            root: Checked(chunk(b"root")),
            parents: vec![chunk(b"p1"), chunk(b"p2")],
            height: 7,
            author: signature,
            committer: Signature::default(),
            message: "msg".into(),
            roles: chunk(b"roles"),
        };
        let written = write_chunk(io, &mut store, COMMIT, &commit).unwrap();
        let written = written.as_ref();
        assert_eq!(read_chunk::<_, Commit<_>>(io, &store, COMMIT, &written).unwrap(), commit);
        assert!(read_chunk::<_, Commit<_>>(io, &store, COMMIT + 1, &written).is_err());
        for aliases in [None, Some(chunk(b"a"))] {
            let root = RootValue { catalog: chunk(b"c"), tables: chunk(b"t"), sequences: chunk(b"s"), aliases };
            let written = write_chunk(io, &mut store, ROOT, &root).unwrap();
            assert_eq!(read_chunk::<_, RootValue<_>>(io, &store, ROOT, &written.as_ref()).unwrap(), root);
        }
        let merge = MergeState {
            commit: name(b"merged"),
            spec: "b1".into(),
            pre_merge_working: name(b"working"),
            schema_conflicts: vec![(7, "x".into()), (9, String::new())],
            merged_tables: vec![11, 13],
            sequence: None,
        };
        let head_before = name(b"head");
        let sequences = [
            Sequence {
                revert: false,
                pending: Vec::new(),
                head_before: head_before.clone(),
                mainline: 0,
                allow_empty: false,
                skip_verification: false,
            },
            Sequence {
                revert: true,
                pending: vec![name(b"next"), name(b"last")],
                head_before,
                mainline: 2,
                allow_empty: true,
                skip_verification: true,
            },
        ];
        let picking = sequences.map(|sequence| Some(MergeState { sequence: Some(sequence), ..merge.clone() }));
        for merge in [None, Some(merge)].into_iter().chain(picking) {
            let working = WorkingSet { staged: Checked(name(b"staged")), merge, rebase: None, held: Vec::new() };
            assert_eq!(
                WorkingSet::decode(&working.encode().0, &working.encode().1, &Stored::of(store.repo())).unwrap(),
                working
            );
        }
        let step = |order: i64, action: &str| PlanStep {
            order,
            action: action.into(),
            commit: match order {
                0 => StepCommit::Unresolved(format!("hash{order}")),
                _ => StepCommit::Commit(name(format!("commit{order}").as_bytes())),
            },
            message: "line\n\nline".into(),
        };
        let rebase = RebaseState {
            branch: "feature".into(),
            pre_rebase_working: name(b"before"),
            keep_becomes_empty: false,
            last_attempted: None,
            plan: Vec::new(),
            skip_verification: false,
        };
        let rebases = [
            rebase.clone(),
            RebaseState {
                keep_becomes_empty: true,
                last_attempted: Some(-1234),
                plan: vec![step(-1234, "pick"), step(0, "squash"), step(610, "fixup")],
                skip_verification: true,
                ..rebase
            },
        ];
        for rebase in rebases {
            let working =
                WorkingSet { staged: Checked(name(b"staged")), merge: None, rebase: Some(rebase), held: Vec::new() };
            assert_eq!(
                WorkingSet::decode(&working.encode().0, &working.encode().1, &Stored::of(store.repo())).unwrap(),
                working
            );
        }
        let working =
            WorkingSet { staged: Checked(name(b"staged")), merge: None, rebase: None, held: vec![3, 1 << 63, 7] };
        assert_eq!(
            WorkingSet::decode(&working.encode().0, &working.encode().1, &Stored::of(store.repo())).unwrap(),
            working
        );
        for (predecessor, credentials) in [(None, None), (Some(chunk(b"older")), Some(chunk(b"credentials")))] {
            let millis = 1_700_000_000_000;
            let version = DatabaseVersion { tree: chunk(b"roles"), credentials, predecessor, millis };
            let written = write_chunk(io, &mut store, DATABASE, &version).unwrap();
            assert_eq!(read_chunk::<_, DatabaseVersion<_>>(io, &store, DATABASE, &written.as_ref()).unwrap(), version);
        }
        let entry = StashEntry {
            root: name(b"stashed"),
            head: name(b"head"),
            branch: "main".into(),
            to_stage: Vec::new(),
            held: Vec::new(),
        };
        let stashes = StashList {
            entries: vec![StashEntry { to_stage: vec![3, u64::MAX], held: vec![5, 1 << 63], ..entry.clone() }, entry],
        };
        assert_eq!(
            StashList::decode(&stashes.encode().0, &stashes.encode().1, &Stored::of(store.repo())).unwrap(),
            stashes
        );
        let tag = Tag { commit: name(b"tagged"), tagger: Signature::default(), message: "v1".into() };
        assert_eq!(Tag::decode(&tag.encode().0, &tag.encode().1, &Stored::of(store.repo())).unwrap(), tag);
        let decoded = Tag::decode(&tag.encode().0, &tag.encode().1, &Stored::of(store.repo())).unwrap();
        assert_eq!(decoded.commit.repo(), store.repo());
        let head = DatabaseTree { version: name(b"version") };
        assert_eq!(DatabaseTree::decode(&head.encode().0, &head.encode().1, &Stored::of(store.repo())).unwrap(), head);
    }

    #[test]
    fn a_ref_record_names_every_tree_it_holds_with_what_its_roots_are_checked_against() {
        let sequence = Sequence {
            revert: false,
            pending: vec![name(b"pending")],
            head_before: name(b"before"),
            mainline: 0,
            allow_empty: false,
            skip_verification: false,
        };
        let merge = MergeState {
            commit: name(b"merged"),
            spec: "other".into(),
            pre_merge_working: name(b"pre-merge"),
            schema_conflicts: Vec::new(),
            merged_tables: Vec::new(),
            sequence: Some(sequence),
        };
        let step = |commit| PlanStep { order: 0, action: "pick".into(), commit, message: String::new() };
        let rebase = RebaseState {
            branch: "feature".into(),
            pre_rebase_working: name(b"pre-rebase"),
            keep_becomes_empty: false,
            last_attempted: None,
            plan: vec![step(StepCommit::Commit(name(b"picked"))), step(StepCommit::Unresolved("abc".into()))],
            skip_verification: false,
        };
        let working =
            WorkingSet { staged: Checked(name(b"staged")), merge: Some(merge), rebase: Some(rebase), held: Vec::new() };
        let listed = |record: &dyn Fn() -> Vec<RecordName>| {
            record().into_iter().map(|named| (named.what, named.name.address(), named.names)).collect::<Vec<_>>()
        };
        let head = Names::Root(Against::BranchHead);
        assert_eq!(
            listed(&|| working.names()),
            vec![
                ("staged root", name(b"staged").address(), head.clone()),
                ("merged commit", name(b"merged").address(), Names::Commit),
                ("working root from before its merge", name(b"pre-merge").address(), head.clone()),
                ("head from before its sequence", name(b"before").address(), Names::Commit),
                ("pending commit", name(b"pending").address(), Names::Commit),
                ("working root from before its rebase", name(b"pre-rebase").address(), head),
                ("commit its rebase plan picks", name(b"picked").address(), Names::Commit),
            ]
        );
        let entry = StashEntry {
            root: name(b"stashed"),
            head: name(b"stash head"),
            branch: "main".into(),
            to_stage: Vec::new(),
            held: Vec::new(),
        };
        let stashes = StashList { entries: vec![entry] };
        assert_eq!(
            listed(&|| stashes.names()),
            vec![
                ("stashed root", name(b"stashed").address(), Names::Root(Against::Commit(name(b"stash head")))),
                ("stash's head", name(b"stash head").address(), Names::Commit),
            ]
        );
    }
}
