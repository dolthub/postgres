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

//! Where tree nodes are read from and written to: an in-memory store, and the buffer pool of decoded nodes in front
//! of a repository's packs with a writer that fills a new pack.

use std::cell::Cell;
use std::collections::{HashMap, VecDeque};
use std::marker::PhantomData;
use std::path::Path;
use std::sync::atomic::{AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use chunks::hash::StdState;
use chunks::header::{BLOB_LEAF, Header, TREE_INTERNAL, TREE_LEAF};
use chunks::io::{
    IO_BULKREAD, IO_NORMAL, IO_RELATION, IO_TEMP_RELATION, IO_VACUUM, IoOp, count_io, in_io_context, io_context,
    start_io,
};
use chunks::trailer::store;
use chunks::{
    Address, AddressState, BLCKSZ, Chunk, DEFAULT_SPACE, Error, Locator, PACK_TARGET, PackWriter, Packs, Result,
    SharedDictionary, Stamps,
};
use scc::{AtomicShared, Guard, HashIndex, Tag};

use generativity::Id;

use crate::published::{Finished, RepoId};
use crate::usage::{count_hit, count_read, count_written};
use crate::{Held, Holding, Node};
use chunks::lock::IoMutex;
use chunks::thread::Io;

/// Tree names a tree by its root node's address and where the root was stored, a name read from stored bytes, which
/// code outside this crate builds only by decoding them (`Tree::decoded`), so that no name a writer just wrote becomes
/// one without being published (I4, I4a).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Tree {
    pub address: Address,
    pub locator: Locator,
    sealed: Sealed,
}

/// Sealed keeps code outside this crate from building a `Tree` by its fields.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
struct Sealed;

impl Tree {
    /// decoded returns the name stored bytes give, for the decoders of stored names alone, which clippy's
    /// `disallowed-methods` allows it in.
    pub fn decoded(address: Address, locator: Locator) -> Tree {
        Tree { address, locator, sealed: Sealed }
    }

    /// as_ref returns the name to build further chunks with, as a written root's `TreeRef` is, which never becomes a
    /// `Tree` again.
    pub fn as_ref(&self) -> TreeRef {
        TreeRef::of(*self)
    }

    /// at returns a name within this crate.
    pub(crate) fn at(address: Address, locator: Locator) -> Tree {
        Tree { address, locator, sealed: Sealed }
    }
}

impl std::fmt::Display for Tree {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.address.fmt(f)
    }
}

/// Named is a name a tree can be read by: a decoded `Tree`, or a `TreeRef` a writer just wrote.
pub trait Named {
    /// parts returns the root's address and where it was stored.
    fn parts(&self) -> (Address, Locator);
}

impl Named for Tree {
    fn parts(&self) -> (Address, Locator) {
        (self.address, self.locator)
    }
}

impl<T: Named + ?Sized> Named for &T {
    fn parts(&self) -> (Address, Locator) {
        (**self).parts()
    }
}

/// name returns the tree a name names, within this crate.
pub(crate) fn name(named: &(impl Named + ?Sized)) -> Tree {
    let (address, locator) = named.parts();
    Tree::at(address, locator)
}

/// TreeRef names a chunk a writer just wrote, which only builds further chunks and reads back, and never becomes a
/// `Tree`, so that it reaches storage only through a published root (I4a).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct TreeRef {
    pub address: Address,
    pub locator: Locator,
    sealed: Sealed,
}

impl TreeRef {
    /// written returns the name of a chunk a node store's `write` wrote, for those writes alone, which clippy's
    /// `disallowed-methods` allows it in.
    pub fn written(address: Address, locator: Locator) -> TreeRef {
        TreeRef { address, locator, sealed: Sealed }
    }

    /// of returns the name of a tree within this crate as one a writer wrote.
    pub(crate) fn of(tree: Tree) -> TreeRef {
        TreeRef { address: tree.address, locator: tree.locator, sealed: Sealed }
    }

    /// tree returns the name within this crate as a tree.
    pub(crate) fn tree(&self) -> Tree {
        Tree::at(self.address, self.locator)
    }
}

impl Named for TreeRef {
    fn parts(&self) -> (Address, Locator) {
        (self.address, self.locator)
    }
}

impl std::fmt::Display for TreeRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.address.fmt(f)
    }
}

/// Fresh is the root a store's top-level write returns, a chunk the store wrote itself, branded with what may publish
/// it: a branded writer's own brand, which only that writer's `hold` and `publish` take, or `Loose` (I4, I4a).
#[must_use]
#[derive(Debug, PartialEq, Eq)]
pub struct Fresh<B> {
    tree: TreeRef,
    brand: PhantomData<B>,
}

impl<B> Fresh<B> {
    /// of returns a top-level write's root within this crate.
    pub(crate) fn of(tree: Tree) -> Fresh<B> {
        Fresh { tree: TreeRef::of(tree), brand: PhantomData }
    }

    /// as_ref returns the root's name, to build further chunks with or read it back.
    pub fn as_ref(&self) -> TreeRef {
        self.tree
    }
}

impl<B> Named for Fresh<B> {
    fn parts(&self) -> (Address, Locator) {
        self.tree.parts()
    }
}

/// Loose brands the roots of a store no repository publishes from: a writer that only writes what others' roots
/// name, a temporary writer, a store in memory, or one that only hashes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Loose;

/// Scratch brands the roots of a temporary writer, whose pack no repository adds, so that they never publish.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Scratch;

/// Brand is what may publish a store's roots: `Loose`, `Scratch`, or a branded writer's own brand.
pub trait Brand: Send + Sync + sealed::Sealed {}

impl Brand for Loose {}

impl Brand for Scratch {}

impl Brand for Id<'_> {}

/// sealed keeps the brands to this crate's.
mod sealed {
    /// Sealed is implemented by this crate's brands alone.
    pub trait Sealed {}

    impl Sealed for super::Loose {}

    impl Sealed for super::Scratch {}

    impl Sealed for super::Id<'_> {}
}

/// Branded is a store whose top-level writes return roots it wrote itself, branded with what may publish them.
pub trait Branded: NodeStore {
    /// Brand is what may publish the store's roots.
    type Brand;

    /// wrote reports whether the store wrote the chunk at the locator itself, which a top-level write's root must be.
    fn wrote(&self, locator: Locator) -> bool;
}

/// rooted returns a top-level write's root as a root the store wrote itself: the tree when the store wrote it, or else
/// a copy of its root node the store writes, naming its children as any node it writes does, so that no root a store
/// returns names a chunk another store wrote or storage holds already.
pub(crate) fn rooted<S: Branded + ?Sized>(io: &mut Io, store: &mut S, tree: Tree) -> Result<Fresh<S::Brand>> {
    if store.wrote(tree.locator) {
        return Ok(Fresh::of(tree));
    }
    let stored = store.read_record(io, &tree.address, tree.locator)?;
    let split = stored.split(|hashed| Ok(Header::read(hashed)?.0.addresses.len()))?;
    let named = Header::read(split.hashed)?.0.addresses.len();
    let locators: Vec<Locator> = (0..named).map(|i| split.locator(i)).collect();
    let copy = store.write(io, split.hashed.to_vec(), &locators, &split.stamps()?)?;
    Ok(Fresh::of(copy.tree()))
}

/// write_root writes a chunk, a tree node or a record, as a top-level write's root, with the locators of its addresses
/// and its rows' stamps.
pub fn write_root<S: Branded + ?Sized>(
    io: &mut Io,
    store: &mut S,
    hashed: Vec<u8>,
    locators: &[Locator],
    stamps: &Stamps,
) -> Result<Fresh<S::Brand>> {
    let written = store.write(io, hashed, locators, stamps)?;
    Ok(Fresh::of(written.tree()))
}

/// NodeStore reads and writes tree nodes.
pub trait NodeStore {
    /// read returns the node with the address, stored at the locator when it is known.
    fn read(&self, io: &mut Io, address: &Address, locator: Locator) -> Result<Arc<Node>>;

    /// stamps returns the row stamps of the leaf with the address, which are empty when it has none, or an internal
    /// node's subtrees' highest tuple ids.
    fn stamps(&self, io: &mut Io, address: &Address, locator: Locator) -> Result<Stamps>;

    /// read_record returns the stored bytes of the record chunk with the address.
    fn read_record(&self, io: &mut Io, address: &Address, locator: Locator) -> Result<Chunk>;

    /// write stores a chunk's hashed bytes, a tree node or a record, with the locators of its addresses and its
    /// rows' stamps, and returns the chunk's name.
    fn write(&mut self, io: &mut Io, hashed: Vec<u8>, locators: &[Locator], stamps: &Stamps) -> Result<TreeRef>;

    /// as_dyn returns the store as a trait object, which pin scopes read through.
    fn as_dyn(&self) -> &dyn NodeStore;

    /// prefetch tells the store that the node will be read soon, which a store that reads from disk passes on.
    fn prefetch(&self, _: &mut Io, _: Tree) {}

    /// locate returns where the chunk with the address is kept for good, or nothing when the store does not keep it
    /// so.
    fn locate(&self, _: &mut Io, _: &Address) -> Result<Option<Locator>> {
        Ok(None)
    }

    /// pool returns the buffer pool the store reads through, if it has one, whose nodes a pin scope borrows, with the
    /// id of the packs whose copies of nodes the store reads.
    fn pool(&self) -> Option<(&BufferPool, u64)> {
        None
    }
}

/// is_node reports whether a chunk's hashed bytes are a tree node rather than a record.
fn is_node(hashed: &[u8]) -> bool {
    matches!(hashed.first(), Some(&(TREE_LEAF | TREE_INTERNAL | BLOB_LEAF)))
}

/// stamps_of returns the row stamps in a stored chunk.
pub fn stamps_of(chunk: &Chunk) -> Result<Stamps> {
    chunk.split(|hashed| Ok(Header::read(hashed)?.0.addresses.len()))?.stamps()
}

/// cached_stamps returns the stamps of the node a tree name names, through the store's buffer pool when it has one,
/// which keeps them with the node while it has it.
pub fn cached_stamps(io: &mut Io, store: &(impl NodeStore + ?Sized), tree: impl Named) -> Result<Arc<Stamps>> {
    let tree = crate::store::name(&tree);
    let read = |io: &mut Io| store.stamps(io, &tree.address, tree.locator);
    match store.pool() {
        Some((pool, packs)) => pool.stamps(io, packs, &tree, read),
        None => read(io).map(Arc::new),
    }
}

/// MemoryStore keeps nodes in memory, for tests and data that never reaches disk.
pub struct MemoryStore {
    nodes: HashMap<Address, (Arc<Node>, Stamps), AddressState>,
    records: HashMap<Address, Chunk, AddressState>,
    written: usize,
    repo: RepoId,
}

impl Default for MemoryStore {
    fn default() -> MemoryStore {
        MemoryStore { nodes: HashMap::default(), records: HashMap::default(), written: 0, repo: RepoId::unique() }
    }
}

impl MemoryStore {
    /// new returns an empty store.
    pub fn new() -> MemoryStore {
        MemoryStore::default()
    }

    /// repo returns the store's own repository id, which the names decoded from its records are bound to.
    pub fn repo(&self) -> RepoId {
        self.repo
    }

    /// written returns the number of nodes written, including ones already stored.
    pub fn written(&self) -> usize {
        self.written
    }

    /// len returns the number of distinct nodes stored.
    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    /// is_empty reports whether no node is stored.
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }
}

impl Branded for MemoryStore {
    type Brand = Loose;

    fn wrote(&self, _: Locator) -> bool {
        true
    }
}

impl NodeStore for MemoryStore {
    fn as_dyn(&self) -> &dyn NodeStore {
        self
    }

    fn read(&self, _: &mut Io, address: &Address, _: Locator) -> Result<Arc<Node>> {
        self.nodes.get(address).map(|n| n.0.clone()).ok_or(Error::Missing(*address, None))
    }

    fn stamps(&self, _: &mut Io, address: &Address, _: Locator) -> Result<Stamps> {
        self.nodes.get(address).map(|n| n.1.clone()).ok_or(Error::Missing(*address, None))
    }

    fn read_record(&self, _: &mut Io, address: &Address, _: Locator) -> Result<Chunk> {
        self.records.get(address).cloned().ok_or(Error::Missing(*address, None))
    }

    fn locate(&self, _: &mut Io, address: &Address) -> Result<Option<Locator>> {
        Ok(self.nodes.contains_key(address).then(Locator::default))
    }

    fn write(&mut self, _: &mut Io, hashed: Vec<u8>, locators: &[Locator], stamps: &Stamps) -> Result<TreeRef> {
        self.write_tree(hashed, locators, stamps).map(TreeRef::of)
    }
}

impl MemoryStore {
    /// write_tree is `write`, returning the chunk's name as a tree.
    #[expect(clippy::disallowed_methods, reason = "hashes the chunk it keeps in memory")]
    fn write_tree(&mut self, hashed: Vec<u8>, locators: &[Locator], stamps: &Stamps) -> Result<Tree> {
        self.written += 1;
        if !is_node(&hashed) {
            let record = Chunk::stored(&hashed, locators, stamps);
            let address = record.address();
            self.records.insert(address, record);
            return Ok(Tree::at(address, Locator::default()));
        }
        let chunk = Chunk::stored(&hashed, locators, &Stamps::default());
        let address = chunk.address();
        let node = Arc::new(Node::decode(&chunk)?);
        self.nodes.insert(address, (node, stamps.clone()));
        Ok(Tree::at(address, Locator::default()))
    }
}

/// Key is a node's key in a buffer pool: the id of the packs that hold the copy it was read from, and its tree name.
type Key = (u64, Tree);

/// MAX_FREQUENCY is the most uses the pool counts for a node, after which a hit on it writes nothing.
const MAX_FREQUENCY: u8 = 3;

/// Cached is a node in the buffer pool and how many times it was used since it was added or eviction last passed it,
/// up to `MAX_FREQUENCY`.
struct Cached {
    /// The node, taken out when the pool evicts it, since the index keeps a removed entry until its slot is reused.
    node: AtomicShared<Arc<Node>>,
    frequency: AtomicU8,
    internal: bool,
    /// The node's stamps, read from its pack with the node or the first time one asks for them.
    stamps: OnceLock<Arc<Stamps>>,
}

impl Cached {
    /// touch counts a use, writing only while the count is below its cap, so that a hot node's hits write nothing.
    fn touch(&self) {
        let frequency = self.frequency.load(Ordering::Relaxed);
        if frequency < MAX_FREQUENCY {
            self.frequency.store(frequency + 1, Ordering::Relaxed);
        }
    }
}

/// Queues are the pool's S3-FIFO queues: the small queue that new nodes enter, the main queue of nodes used again, and
/// the ghost queue of nodes recently evicted from the small queue, each with its size and the sequence number of its
/// entry, which remembers as many bytes of nodes as the main queue holds.
#[derive(Default)]
struct Queues {
    small: VecDeque<(Key, usize)>,
    small_bytes: usize,
    main: VecDeque<(Key, usize)>,
    ghost: VecDeque<(Key, usize, u64)>,
    ghost_bytes: usize,
    ghosted: HashMap<Key, u64, AddressState>,
    sequence: u64,
}

/// BufferPool holds decoded nodes up to a size in bytes, evicting with S3-FIFO (Yang et al., SOSP 2023), which a scan
/// cannot flush: a node enters a small queue that holds a tenth of the pool and moves to the main queue if it is used
/// again before it reaches the queue's end, or else leaves, remembered so that a node read again soon goes straight to
/// the main queue. Readers find nodes without taking a lock, which only adding a node takes. A node is kept by the
/// packs that hold it and the tree name a parent gives it, its locator included, since two copies of one address, in
/// one repository or two, hold different locators and stamps in their trailers.
/// Internal nodes, which every lookup
/// passes through, are evicted only while they take more than half the pool, so leaves never push them out.
pub struct BufferPool {
    nodes: HashIndex<Key, Arc<Cached>, AddressState>,
    queues: IoMutex<Queues>,
    budget: AtomicUsize,
    bytes: AtomicUsize,
    internal: AtomicUsize,
    /// How many purges ran, which a read notes before it reads a node so that a purge between them turns the node away.
    purges: AtomicU64,
    /// Whether the pool is a session's own, of its temporary space's nodes.
    local: bool,
}

/// ENTRY is the memory the pool takes for a node beside the node's own: the node's and its entry's reference counts,
/// the entry, its shared handle to the node, and the node's places in the index and a queue.
const ENTRY: usize = 4 * size_of::<usize>()
    + size_of::<Cached>()
    + 3 * size_of::<usize>()
    + size_of::<(Key, Arc<Cached>)>()
    + size_of::<(Key, usize)>();

/// size returns how many bytes of memory a node takes in the pool, what the pool keeps of it included, which its
/// budget bounds.
fn size(node: &Node) -> usize {
    size_of::<Node>() + node.heap_bytes() + ENTRY
}

/// stamps_size returns how many bytes of memory a node's stamps take in the pool, their reference counts included.
fn stamps_size(stamps: &Stamps) -> usize {
    2 * size_of::<usize>() + size_of::<Stamps>() + stamps.heap_bytes()
}

impl BufferPool {
    /// new returns an empty pool that holds about `budget` bytes of nodes.
    pub fn new(budget: usize) -> BufferPool {
        let queues = IoMutex::default();
        BufferPool {
            nodes: HashIndex::default(),
            queues,
            budget: AtomicUsize::new(budget),
            bytes: AtomicUsize::new(0),
            internal: AtomicUsize::new(0),
            purges: AtomicU64::new(0),
            local: false,
        }
    }

    /// object returns the object `pg_stat_io` counts the pool's I/O of: temporary relations for a session's own pool,
    /// and relations otherwise.
    pub fn object(&self) -> usize {
        match self.local {
            true => IO_TEMP_RELATION,
            false => IO_RELATION,
        }
    }

    /// get returns a counted reference to the node a tree name names in the packs with an id, if the pool has it.
    pub fn get(&self, packs: u64, tree: &impl Named) -> Option<Arc<Node>> {
        let tree = &name(tree);
        let guard = Guard::new();
        self.peek_cached(packs, tree, &guard).cloned()
    }

    /// peek returns the node a tree name names in the packs with an id, if the pool has it, for as long as the guard
    /// lives, without writing to anything other readers share.
    pub fn peek<'g>(&'g self, packs: u64, tree: &Tree, guard: &'g Guard) -> Option<&'g Node> {
        self.peek_cached(packs, tree, guard).map(|node| &**node)
    }

    /// peek_cached returns the pool's handle to the node a tree name names in the packs with an id, if the pool has
    /// it, for as long as the guard lives.
    fn peek_cached<'g>(&'g self, packs: u64, tree: &Tree, guard: &'g Guard) -> Option<&'g Arc<Node>> {
        let cached = self.nodes.peek(&(packs, *tree), guard)?;
        let node = cached.node.load(Ordering::Acquire, guard).as_ref()?;
        cached.touch();
        Some(node)
    }

    /// contains reports whether the pool has the node a tree name names in the packs with an id.
    pub fn contains(&self, packs: u64, tree: &impl Named) -> bool {
        let tree = &name(tree);
        self.nodes.contains(&(packs, *tree))
    }

    /// insert adds the node a tree name names in the packs with an id, with its stamps when given, to the main queue
    /// when it was evicted from the small queue lately and to the small queue otherwise, evicting others when the pool
    /// is over its budget. It adds nothing when a purge ran since `purges` was read, as the node can be one it took out.
    pub fn insert(
        &self,
        held: &mut chunks::thread::Held,
        packs: u64,
        tree: impl Named,
        node: Arc<Node>,
        stamps: Option<Arc<Stamps>>,
        purges: u64,
    ) {
        let tree = name(&tree);
        let key = (packs, tree);
        let (bytes, internal) = (size(&node), !node.is_leaf());
        let stamps_bytes = stamps.as_deref().map_or(0, stamps_size);
        let mut queues = self.queues.lock(held);
        if self.purges.load(Ordering::Relaxed) != purges {
            return;
        }
        let node = AtomicShared::new(node);
        let cached = Arc::new(Cached {
            node,
            frequency: AtomicU8::new(0),
            internal,
            stamps: stamps.map_or_else(OnceLock::new, OnceLock::from),
        });
        if self.nodes.insert_sync(key, cached).is_err() {
            return;
        }
        match queues.ghosted.remove(&key) {
            Some(_) => queues.main.push_back((key, bytes)),
            None => {
                queues.small.push_back((key, bytes));
                queues.small_bytes += bytes;
            }
        }
        if internal {
            self.internal.fetch_add(bytes, Ordering::Relaxed);
        }
        let added = bytes + stamps_bytes;
        if self.bytes.fetch_add(added, Ordering::Relaxed) + added > self.budget() {
            self.evict(&mut queues, added);
        }
    }

    /// purges returns how many purges ran, which a read notes before it reads a node it adds.
    pub fn purges(&self) -> u64 {
        self.purges.load(Ordering::Acquire)
    }

    /// purge takes out the nodes read from the packs with an id through locators into packs `kept` rejects, those no
    /// longer listed, which hold a copy's decode whose children a later collection can move and stop forwarding.
    pub fn purge(
        &self,
        held: &mut chunks::thread::Held,
        packs: u64,
        kept: impl Fn(&mut chunks::thread::Held, u32) -> bool,
    ) {
        let mut queues = self.queues.lock(held);
        self.purges.fetch_add(1, Ordering::Release);
        let gone = |held: &mut chunks::thread::Held, key: &Key| {
            key.0 == packs && key.1.locator.is_known() && !kept(held, key.1.locator.pack)
        };
        let mut freed = 0;
        let (queues, held) = queues.split();
        let Queues { small, small_bytes, main, .. } = queues;
        for (queue, counted) in [(small, Some(small_bytes)), (main, None)] {
            let mut taken = 0;
            queue.retain(|(key, bytes)| {
                if !gone(held, key) {
                    return true;
                }
                if let Some(cached) = self.nodes.peek_with(key, |_, cached| cached.clone()) {
                    self.remove(key, &cached, *bytes);
                    freed += bytes + cached.stamps.get().map_or(0, |stamps| stamps_size(stamps));
                }
                taken += bytes;
                false
            });
            if let Some(counted) = counted {
                *counted -= taken;
            }
        }
        self.bytes.fetch_sub(freed, Ordering::Relaxed);
        reclaim_soon(freed);
    }

    /// stamps returns the stamps of the node a tree name names in the packs with an id, reading them with `read` the
    /// first time and keeping them with the node while the pool has it.
    pub fn stamps(
        &self,
        io: &mut Io,
        packs: u64,
        tree: &impl Named,
        read: impl FnOnce(&mut Io) -> Result<Stamps>,
    ) -> Result<Arc<Stamps>> {
        let tree = &name(tree);
        let found = self.nodes.peek_with(&(packs, *tree), |_, cached| cached.clone());
        let Some(cached) = found else { return read(io).map(Arc::new) };
        if let Some(stamps) = cached.stamps.get() {
            return Ok(stamps.clone());
        }
        let stamps = Arc::new(read(io)?);
        let mut queues = self.queues.lock(io);
        if cached.node.is_null(Ordering::Acquire) {
            return Ok(stamps);
        }
        let kept = cached.stamps.get_or_init(|| stamps.clone());
        if !Arc::ptr_eq(kept, &stamps) {
            return Ok(kept.clone());
        }
        let bytes = stamps_size(&stamps);
        if self.bytes.fetch_add(bytes, Ordering::Relaxed) + bytes > self.budget() {
            self.evict(&mut queues, bytes);
        }
        Ok(stamps)
    }

    /// kept reports whether eviction passes a node by: one used since eviction last passed it, or an internal node
    /// while internal nodes take no more than half the pool.
    fn kept(&self, cached: &Cached) -> bool {
        cached.frequency.load(Ordering::Relaxed) > 0
            || (cached.internal && self.internal.load(Ordering::Relaxed) <= self.budget() / 2)
    }

    /// remove takes a node of the size out of the pool, freeing it once no reader can see it.
    fn remove(&self, key: &Key, cached: &Cached, bytes: usize) {
        self.nodes.remove_sync(key);
        drop(cached.node.swap((None, Tag::None), Ordering::AcqRel));
        if cached.internal {
            self.internal.fetch_sub(bytes, Ordering::Relaxed);
        }
    }

    /// evict removes nodes until about `want` bytes are freed or the queues have gone round twice: from the small
    /// queue while it holds a tenth of the pool, moving the nodes used again to the main queue, and otherwise from the
    /// main queue, where a used node goes round again with one use fewer.
    fn evict(&self, queues: &mut Queues, want: usize) {
        let budget = self.budget();
        let small_share = budget / 10;
        let (mut freed, mut steps) = (0, 2 * (queues.small.len() + queues.main.len()));
        while freed < want && steps > 0 {
            steps -= 1;
            let from_small = queues.small_bytes >= small_share || queues.main.is_empty();
            let Some((key, bytes)) = (if from_small { queues.small.pop_front() } else { queues.main.pop_front() })
            else {
                break;
            };
            if from_small {
                queues.small_bytes -= bytes;
            }
            let Some(cached) = self.nodes.peek_with(&key, |_, cached| cached.clone()) else { continue };
            if self.kept(&cached) {
                let frequency = cached.frequency.load(Ordering::Relaxed);
                let next = if from_small { 0 } else { frequency.saturating_sub(1) };
                cached.frequency.store(next, Ordering::Relaxed);
                queues.main.push_back((key, bytes));
                continue;
            }
            self.remove(&key, &cached, bytes);
            freed += bytes + cached.stamps.get().map_or(0, |stamps| stamps_size(stamps));
            count_io(self.object(), io_context(), IoOp::Evict, None, 1, 0);
            if from_small {
                queues.sequence += 1;
                let sequence = queues.sequence;
                queues.ghost.push_back((key, bytes, sequence));
                queues.ghost_bytes += bytes;
                queues.ghosted.insert(key, sequence);
            }
        }
        while queues.ghost_bytes > budget - small_share {
            let Some((key, bytes, sequence)) = queues.ghost.pop_front() else { break };
            queues.ghost_bytes -= bytes;
            if queues.ghosted.get(&key) == Some(&sequence) {
                queues.ghosted.remove(&key);
            }
        }
        self.bytes.fetch_sub(freed, Ordering::Relaxed);
        reclaim_soon(freed);
    }

    /// budget returns the size of nodes the pool holds at most.
    pub fn budget(&self) -> usize {
        self.budget.load(Ordering::Relaxed)
    }

    /// set_budget changes the size of nodes the pool holds at most, which later additions evict down to.
    pub fn set_budget(&self, budget: usize) {
        self.budget.store(budget, Ordering::Relaxed);
    }

    /// bytes returns the size of the nodes the pool holds.
    pub fn bytes(&self) -> usize {
        self.bytes.load(Ordering::Relaxed)
    }
}

/// LocalBuffers is a session's own pool of its temporary nodes, which `temp_buffers` sizes until the session's first
/// write of a temporary table fixes its size, Postgres' local buffers.
pub struct LocalBuffers {
    pool: Arc<BufferPool>,
    /// The blocks the pool's size was fixed at, Postgres' `NLocBuffer`.
    made: OnceLock<usize>,
}

impl LocalBuffers {
    /// new returns the pool of a session whose `temp_buffers` names a number of blocks.
    pub fn new(blocks: usize) -> LocalBuffers {
        LocalBuffers {
            pool: Arc::new(BufferPool { local: true, ..BufferPool::new(blocks * BLCKSZ) }),
            made: OnceLock::new(),
        }
    }

    /// set_blocks sizes the pool to a number of blocks unless its size was fixed, as `temp_buffers` changes.
    pub fn set_blocks(&self, blocks: usize) {
        if self.made.get().is_none() {
            self.pool.set_budget(blocks * BLCKSZ);
        }
    }

    /// make fixes the pool's size, as the session's first write of a temporary table does, Postgres'
    /// `InitLocalBuffers`.
    pub fn make(&self) {
        self.made.get_or_init(|| self.pool.budget() / BLCKSZ);
    }

    /// made returns the blocks the pool's size was fixed at, or None before.
    pub fn made(&self) -> Option<usize> {
        self.made.get().copied()
    }

    /// pool returns the pool.
    pub fn pool(&self) -> &Arc<BufferPool> {
        &self.pool
    }
}

impl Default for LocalBuffers {
    fn default() -> LocalBuffers {
        LocalBuffers::new(0)
    }
}

impl std::fmt::Debug for LocalBuffers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalBuffers").field("budget", &self.pool.budget()).field("made", &self.made()).finish()
    }
}

/// RECLAIM_BYTES is how many bytes of nodes a thread evicts before it asks for their reclamation.
const RECLAIM_BYTES: usize = 1 << 20;

thread_local! {
    /// EVICTED is how many bytes of nodes the current thread evicted since it last asked for their reclamation.
    static EVICTED: Cell<usize> = const { Cell::new(0) };
}

/// reclaim_soon counts bytes of nodes the thread evicted, and once they pass `RECLAIM_BYTES` has the end of the
/// thread's outermost guard try to advance the epoch, so that evicted nodes wait for a bounded amount of eviction
/// before they are freed rather than for the thread's next hundred or so guards.
fn reclaim_soon(freed: usize) {
    let evicted = EVICTED.get() + freed;
    match evicted >= RECLAIM_BYTES {
        true => {
            EVICTED.set(0);
            Guard::new().accelerate();
        }
        false => EVICTED.set(evicted),
    }
}

/// release frees the nodes the thread evicted from buffer pools that no reader can see any more, which wait for the
/// thread's next reads otherwise, for a thread about to wait for work.
pub fn release() {
    for _ in 0..4 {
        Guard::new().accelerate();
    }
}

/// Reader reads nodes from a repository's packs through its buffer pool.
#[derive(Clone, Copy)]
pub struct Reader<'a> {
    pub packs: &'a Packs,
    pub pool: &'a BufferPool,
}

impl Reader<'_> {
    /// read returns the node with the address, from the pool or else from its pack, through the ring of the thread's
    /// context while it vacuums relations, as Postgres' VACUUM reads through its buffer access strategy.
    pub fn read(&self, io: &mut Io, address: &Address, locator: Locator) -> Result<Arc<Node>> {
        match (io_context(), self.pool.object()) {
            (IO_VACUUM, IO_RELATION) => match CONTEXT_RING.take() {
                Some(ring) => {
                    let node = self.read_through(io, address, locator, Some(&ring));
                    CONTEXT_RING.set(Some(ring));
                    node
                }
                None => self.read_through(io, address, locator, None),
            },
            _ => self.read_through(io, address, locator, None),
        }
    }

    /// read_through returns the node with the address, from the pool, else from a ring that keeps it, or else from
    /// its pack, keeping a leaf read from its pack in the ring instead of the pool for a reader with one, counting that
    /// read in the bulk read context and its taking the place of an earlier leaf as a reuse. It fails with
    /// `Error::Stopped` once the thread's stop is requested, a pool hit included, so that a walk stops within a node.
    pub fn read_through(
        &self,
        io: &mut Io,
        address: &Address,
        locator: Locator,
        ring: Option<&Ring>,
    ) -> Result<Arc<Node>> {
        io.check()?;
        let object = self.pool.object();
        let tree = Tree::at(*address, locator);
        let key = (self.packs.id(), tree);
        if let Some(node) = self.pool.get(key.0, &tree).or_else(|| ring.and_then(|ring| ring.get(&key))) {
            count_hit(object);
            return Ok(node);
        }
        let context = match (ring, io_context()) {
            (Some(_), IO_NORMAL) => IO_BULKREAD,
            (_, context) => context,
        };
        let start = start_io(object);
        let purges = self.pool.purges();
        let stored = self.packs.read(io, address, locator)?;
        count_read(object, context, start, stored.bytes().len());
        let node = Arc::new(Node::decode(&stored)?);
        match ring {
            Some(ring) if node.is_leaf() => {
                if ring.keep(key, node.clone()) {
                    count_io(object, context, IoOp::Reuse, None, 1, 0);
                }
            }
            _ => {
                let stamps = Some(stamps_of(&stored)?).filter(|stamps| *stamps != Stamps::default());
                self.pool.insert(io, key.0, tree, node.clone(), stamps.map(Arc::new), purges);
            }
        }
        Ok(node)
    }

    /// stamps returns the row stamps of the leaf with the address, or an internal node's subtrees' highest tuple ids.
    pub fn stamps(&self, io: &mut Io, address: &Address, locator: Locator) -> Result<Stamps> {
        stamps_of(&self.packs.read(io, address, locator)?)
    }

    /// read_record returns the stored bytes of the record chunk with the address.
    pub fn read_record(&self, io: &mut Io, address: &Address, locator: Locator) -> Result<Chunk> {
        self.packs.read(io, address, locator)
    }
}

impl NodeStore for Reader<'_> {
    fn as_dyn(&self) -> &dyn NodeStore {
        self
    }

    fn pool(&self) -> Option<(&BufferPool, u64)> {
        Some((self.pool, self.packs.id()))
    }

    fn read(&self, io: &mut Io, address: &Address, locator: Locator) -> Result<Arc<Node>> {
        Reader::read(self, io, address, locator)
    }

    fn prefetch(&self, io: &mut Io, tree: Tree) {
        if !self.pool.contains(self.packs.id(), &tree) {
            self.packs.advise(io, tree.locator);
        }
    }

    fn stamps(&self, io: &mut Io, address: &Address, locator: Locator) -> Result<Stamps> {
        Reader::stamps(self, io, address, locator)
    }

    fn read_record(&self, io: &mut Io, address: &Address, locator: Locator) -> Result<Chunk> {
        Reader::read_record(self, io, address, locator)
    }

    fn write(&mut self, _: &mut Io, _: Vec<u8>, _: &[Locator], _: &Stamps) -> Result<TreeRef> {
        Err(Error::corrupt("a reader cannot write tree nodes"))
    }
}

/// BulkReader reads the nodes of a large sequential scan: leaves the pool lacks are read without being added to it,
/// so a scan of a table larger than the pool can hold doesn't push out what other queries use, as Postgres keeps such
/// scans to a small ring of buffers. The scan keeps such leaves in a ring of its own.
#[derive(Clone, Copy)]
pub struct BulkReader<'a>(pub Reader<'a>, pub &'a Ring);

/// Ring is the ring of a buffer access strategy, Postgres' `BufferAccessStrategy`: the leaves read through it, kept
/// decoded and out of the buffer pool, as many as its buffers, each new one taking the place of the oldest once full.
pub struct Ring {
    leaves: Cell<RingLeaves>,
    buffers: usize,
}

/// RingLeaves are the leaves a ring keeps, by their packs and name, with their keys oldest first.
#[derive(Default)]
struct RingLeaves {
    nodes: HashMap<Key, Arc<Node>, StdState>,
    order: VecDeque<Key>,
}

impl Ring {
    /// new returns an empty ring of a number of buffers.
    pub fn new(buffers: usize) -> Ring {
        Ring { leaves: Cell::default(), buffers }
    }

    /// get returns a leaf the ring keeps.
    fn get(&self, key: &Key) -> Option<Arc<Node>> {
        let leaves = self.leaves.take();
        let node = leaves.nodes.get(key).cloned();
        self.leaves.set(leaves);
        node
    }

    /// keep keeps a leaf read through the ring and reports whether it took the place of an earlier one.
    fn keep(&self, key: Key, node: Arc<Node>) -> bool {
        let mut leaves = self.leaves.take();
        let oldest = (leaves.order.len() >= self.buffers).then(|| leaves.order.pop_front()).flatten();
        if let Some(oldest) = oldest {
            leaves.nodes.remove(&oldest);
        }
        leaves.nodes.insert(key, node);
        leaves.order.push_back(key);
        self.leaves.set(leaves);
        oldest.is_some()
    }
}

thread_local! {
    /// CONTEXT_RING is the ring of the current thread's context of relation I/O, none outside a context with one.
    static CONTEXT_RING: Cell<Option<Ring>> = const { Cell::new(None) };
}

/// in_ring_context runs work with the current thread's relation I/O counted in a context, read through a ring of its
/// own of as many buffers as a size in kilobytes holds pages, up to an eighth of the pool's, that goes when the work
/// ends, as Postgres' `GetAccessStrategyWithSize` sizes a buffer access strategy.
pub fn in_ring_context<R>(context: usize, kilobytes: usize, pool: &BufferPool, work: impl FnOnce() -> R) -> R {
    let buffers = (kilobytes * 1024 / BLCKSZ).min(pool.budget() / BLCKSZ / 8);
    let outer = CONTEXT_RING.replace(Some(Ring::new(buffers)));
    let result = in_io_context(context, work);
    CONTEXT_RING.set(outer);
    result
}

impl NodeStore for BulkReader<'_> {
    fn as_dyn(&self) -> &dyn NodeStore {
        self
    }

    fn pool(&self) -> Option<(&BufferPool, u64)> {
        Some((self.0.pool, self.0.packs.id()))
    }

    fn read(&self, io: &mut Io, address: &Address, locator: Locator) -> Result<Arc<Node>> {
        self.0.read_through(io, address, locator, Some(self.1))
    }

    fn stamps(&self, io: &mut Io, address: &Address, locator: Locator) -> Result<Stamps> {
        self.0.stamps(io, address, locator)
    }

    fn read_record(&self, io: &mut Io, address: &Address, locator: Locator) -> Result<Chunk> {
        self.0.read_record(io, address, locator)
    }

    fn write(&mut self, _: &mut Io, _: Vec<u8>, _: &[Locator], _: &Stamps) -> Result<TreeRef> {
        Err(Error::corrupt("a reader cannot write tree nodes"))
    }

    fn prefetch(&self, io: &mut Io, tree: Tree) {
        self.0.prefetch(io, tree);
    }
}

/// Writer writes nodes into new packs, reading existing nodes through a reader, and nodes it wrote back from the pack
/// it writes until that pack is finished. It closes a pack that reaches the target size and starts another. A branded
/// writer's roots are its own, which it alone holds and publishes; a `Loose` writer's never publish.
pub struct Writer<'a, B = Loose> {
    reader: Reader<'a>,
    /// The tablespace whose directory the packs go in.
    space: u32,
    /// The pack being written, taken when it is finished.
    pack: Option<PackWriter>,
    /// Whether the pack is the writer's own, removed when the writer is done, rather than one for the repository.
    temporary: bool,
    /// Where the last copy of each chunk written to the pack being written is in it, which a read of the chunk by its
    /// address alone finds while every copy holds the same stamps.
    located: HashMap<Address, Located, AddressState>,
    /// The nodes of the pack being written decoded so far, by where each copy is, which the writer reads back without
    /// decoding them again.
    decoded: IoMutex<HashMap<Locator, Arc<Node>, StdState>>,
    /// Whether every pack the writer writes trains a dictionary of its own.
    trains: bool,
    /// The dictionary every pack the writer writes shares, for a fold of a tree on several threads.
    shared: Option<SharedDictionary>,
    /// The packs it closed at the target size, which stay among the packs being written until it is done.
    closed: Vec<u32>,
    brand: PhantomData<B>,
}

/// Located is where the last copy of a chunk a writer wrote lies in the pack being written, with the xxh3 of its stamps,
/// and whether a copy before it held other stamps, so that the chunk's address alone names no one copy. Copies that
/// differ only in their children's locators are interchangeable, since each locator resolves.
struct Located {
    last: Locator,
    sum: u64,
    several: bool,
}

impl<'a> Writer<'a> {
    /// new returns a writer of new packs in a tablespace of the reader's repository, whose roots others' roots name.
    pub fn new(io: &mut Io, reader: Reader<'a>, space: u32) -> Result<Writer<'a>> {
        Writer::open(io, reader, space)
    }

    /// temporary returns a writer that keeps the nodes it writes in a pack of its own in a directory, removed when the
    /// writer is dropped, for trees whose addresses are wanted and whose nodes are not. The trees it returns have
    /// locators into that pack, numbered 0 as no repository numbers a pack, which no pack store holds, so they can be
    /// read back only through the writer, and a writer that isn't temporary never stores a node naming one.
    pub fn temporary(io: &mut Io, reader: Reader<'a>, dir: &Path) -> Result<Writer<'a, Scratch>> {
        let pack = Some(PackWriter::create(io, dir, 0)?);
        Ok(Writer::with_pack(reader, pack, DEFAULT_SPACE, true))
    }

    /// brand returns the writer as one whose roots from here on it publishes, branded by the guard, which no other
    /// writer's brand matches, writing the same packs.
    pub fn brand<'id>(mut self, guard: generativity::Guard<'id>) -> Writer<'a, Id<'id>> {
        let _ = Id::from(guard);
        Writer {
            pack: self.pack.take(),
            reader: self.reader,
            space: self.space,
            temporary: self.temporary,
            located: std::mem::take(&mut self.located),
            decoded: IoMutex::new(std::mem::take(self.decoded.get_mut())),
            trains: self.trains,
            shared: self.shared.take(),
            closed: std::mem::take(&mut self.closed),
            brand: PhantomData,
        }
    }
}

impl<'a, 'id> Writer<'a, Id<'id>> {
    /// hold registers a root the writer wrote with the packs it adds to as unpublished while the writer still writes,
    /// before it adds the pack that holds the root, so that no collection judges the root dead before something
    /// durable names it (I4).
    pub fn hold(&self, held: &mut chunks::thread::Held, root: Fresh<Id<'id>>) -> Held<'id> {
        let (address, locator) = root.parts();
        Held { pin: self.reader.packs.pin(held, address, locator), root, repo: RepoId::of(self.reader.packs) }
    }

    /// publish finishes the writer and publishes the roots it held, once it added the packs that hold them (I4a).
    pub fn publish<H: Holding<'id>>(self, io: &mut Io, held: H) -> Result<H::Published> {
        self.finish(io)?;
        Ok(held.published(&Finished::new()))
    }
}

impl<'a, B> Writer<'a, B> {
    /// open returns a writer of new packs in a tablespace of the reader's repository.
    fn open(io: &mut Io, reader: Reader<'a>, space: u32) -> Result<Writer<'a, B>> {
        let pack = Some(reader.packs.writer(io, space)?);
        Ok(Writer::with_pack(reader, pack, space, false))
    }

    /// with_pack returns a writer of a pack in a tablespace, the writer's own when temporary.
    fn with_pack(reader: Reader<'a>, pack: Option<PackWriter>, space: u32, temporary: bool) -> Writer<'a, B> {
        Writer {
            pack,
            reader,
            space,
            temporary,
            located: HashMap::default(),
            decoded: IoMutex::default(),
            trains: false,
            shared: None,
            closed: Vec::new(),
            brand: PhantomData,
        }
    }

    /// train_dictionaries makes every pack the writer writes train a dictionary of its own, as `PackWriter::train` does.
    pub fn train_dictionaries(&mut self) {
        if let Some(pack) = &mut self.pack {
            pack.train();
        }
        self.trains = true;
    }

    /// next_pack starts the writer's next pack, which shares the writer's dictionary or trains one of its own as the
    /// writer's packs do.
    fn next_pack(&self, io: &mut Io) -> Result<PackWriter> {
        let mut next = self.reader.packs.writer(io, self.space)?;
        if let Some(shared) = &self.shared {
            next.share(shared.clone());
        } else if self.trains {
            next.train();
        }
        Ok(next)
    }

    /// share_dictionary makes every pack the writer writes share a dictionary, trained once for all that share it.
    pub fn share_dictionary(&mut self, shared: SharedDictionary) {
        if let Some(pack) = &mut self.pack {
            pack.share(shared.clone());
        }
        self.shared = Some(shared);
    }

    /// reader returns the reader the writer reads existing nodes through.
    pub fn reader(&self) -> Reader<'a> {
        self.reader
    }

    /// space returns the tablespace whose directory the writer's packs go in.
    pub fn space(&self) -> u32 {
        self.space
    }

    /// holds reports whether the writer wrote a chunk to the pack it is writing, where a read of it by its address alone
    /// finds the last copy.
    pub fn holds(&self, address: &Address) -> bool {
        self.located.contains_key(address)
    }

    /// own returns where the pack being written holds the copy of a chunk a locator names: the locator itself when it
    /// names that pack, None when it names a pack the repository holds, whose reader reads that copy, and the last copy
    /// written for an unknown locator or one into a pack no repository holds, such as another temporary writer's.
    /// Copies of one address can differ in their stamps and their children's locators, so a locator that can be read
    /// always picks its own, and an unknown locator of a chunk whose copies' stamps differ is refused.
    fn own(&self, io: &mut Io, address: &Address, locator: Locator) -> Result<Option<Locator>> {
        let Some(located) = self.located.get(address) else { return Ok(None) };
        let last = located.last;
        if !locator.is_known() {
            if located.several {
                return Err(Error::corrupt(format!(
                    "chunk {address} was written with other stamps, so its address alone names no one copy"
                )));
            }
            return Ok(Some(last));
        }
        if locator.pack == last.pack {
            return Ok(Some(locator));
        }
        let packs = self.reader.packs;
        let held = packs.pack_reader(io, locator.pack).is_some() || packs.forwarded(io, locator).is_some();
        Ok((!held).then_some(last))
    }

    /// stored returns where the pack being written holds the copy of a chunk a locator names, and its stored bytes, if
    /// it is there, or the last copy written when the locator names a place in a pack of the same number that holds
    /// no copy of the chunk, as another temporary writer's does.
    fn stored(&self, io: &mut Io, address: &Address, locator: Locator) -> Option<Result<(Locator, Chunk)>> {
        let at = match self.own(io, address, locator) {
            Ok(at) => at?,
            Err(err) => return Some(Err(err)),
        };
        let pack = self.pack.as_ref()?;
        let last = self.located.get(address).map_or(at, |located| located.last);
        Some(match pack.read(io, at, address) {
            Err(_) if at != last => pack.read(io, last, address).map(|stored| (last, stored)),
            read => read.map(|stored| (at, stored)),
        })
    }

    /// finish finishes the pack and adds it to the repository, or removes it when nothing was written or it is the
    /// writer's own.
    pub fn finish(mut self, io: &mut Io) -> Result<()> {
        match self.pack.take() {
            None => Ok(()),
            Some(pack) if self.temporary => pack.abandon(io),
            Some(pack) if pack.is_empty() => self.reader.packs.abandon(io, pack),
            Some(pack) => {
                let finished = pack.finish(io)?;
                self.reader.packs.add_deferred(io, finished)
            }
        }
    }
}

impl<B> Branded for Writer<'_, B> {
    type Brand = B;

    fn wrote(&self, locator: Locator) -> bool {
        self.pack.as_ref().is_some_and(|pack| pack.number() == locator.pack) || self.closed.contains(&locator.pack)
    }
}

impl<B> Drop for Writer<'_, B> {
    #[expect(
        clippy::disallowed_methods,
        reason = "a writer dropped unfinished gives its packs up however it ends, with no Io to lend"
    )]
    fn drop(&mut self) {
        self.reader.packs.dropped_writer(&mut chunks::thread::Held::in_drop(), self.pack.take(), &self.closed);
    }
}

impl<B> NodeStore for Writer<'_, B> {
    fn as_dyn(&self) -> &dyn NodeStore {
        self
    }

    /// pool is the reader's pool, which holds the internal nodes the writer wrote, decoded from the bytes it wrote, whose
    /// stamps come from the writer's own read of them.
    fn pool(&self) -> Option<(&BufferPool, u64)> {
        Some((self.reader.pool, self.reader.packs.id()))
    }

    fn read(&self, io: &mut Io, address: &Address, locator: Locator) -> Result<Arc<Node>> {
        io.check()?;
        let Some(at) = self.own(io, address, locator)? else { return self.reader.read(io, address, locator) };
        if let Some(node) = self.decoded.lock(io).get(&at).filter(|node| node.address() == *address) {
            return Ok(node.clone());
        }
        let Some(stored) = self.stored(io, address, locator) else { return self.reader.read(io, address, locator) };
        let (at, stored) = stored?;
        let node = Arc::new(Node::decode(&stored)?);
        self.decoded.lock(io).insert(at, node.clone());
        Ok(node)
    }

    fn stamps(&self, io: &mut Io, address: &Address, locator: Locator) -> Result<Stamps> {
        match self.stored(io, address, locator) {
            Some(stored) => stamps_of(&stored?.1),
            None => self.reader.stamps(io, address, locator),
        }
    }

    fn read_record(&self, io: &mut Io, address: &Address, locator: Locator) -> Result<Chunk> {
        match self.stored(io, address, locator) {
            Some(stored) => stored.map(|(_, stored)| stored),
            None => self.reader.read_record(io, address, locator),
        }
    }

    fn write(&mut self, io: &mut Io, hashed: Vec<u8>, locators: &[Locator], stamps: &Stamps) -> Result<TreeRef> {
        self.write_tree(io, hashed, locators, stamps).map(TreeRef::of)
    }
}

impl<B> Writer<'_, B> {
    /// write_tree is `write`, returning the chunk's name as a tree.
    #[expect(clippy::disallowed_methods, reason = "hashes the chunk it writes")]
    fn write_tree(&mut self, io: &mut Io, hashed: Vec<u8>, locators: &[Locator], stamps: &Stamps) -> Result<Tree> {
        chunks::invariant!(
            self.temporary || locators.iter().all(|named| !named.is_known() || named.pack != 0),
            "I1b: node {} names a temporary writer's chunk",
            Address::of(&hashed)
        );
        let current = match self.temporary {
            true => None,
            false => self.reader.packs.current(io, locators)?,
        };
        let stored = Chunk::stored(&hashed, current.as_deref().unwrap_or(locators), stamps);
        let address = stored.address();
        let pack = self.pack.as_mut().ok_or_else(|| Error::corrupt("a finished writer cannot write"))?;
        let object = self.reader.pool.object();
        let start = start_io(object);
        let locator = pack.write(io, address, stored.bytes(), hashed[0] == TREE_LEAF)?;
        let sum = xxhash_rust::xxh3::xxh3_64(&store(&[], &[], stamps));
        let located = self.located.entry(address).or_insert(Located { last: locator, sum, several: false });
        located.several |= located.sum != sum;
        (located.last, located.sum) = (locator, sum);
        if self.temporary {
            return Ok(Tree::at(address, locator));
        }
        if is_node(&hashed) {
            count_written(object, start, stored.bytes().len());
        }
        if hashed[0] == TREE_INTERNAL {
            let node = Arc::new(Node::decode(&stored)?);
            let (pool, packs) = (self.reader.pool, self.reader.packs.id());
            pool.insert(io, packs, Tree::at(address, locator), node.clone(), None, pool.purges());
            self.decoded.get_mut().insert(locator, node);
        }
        if pack.size() >= PACK_TARGET {
            let next = self.next_pack(io)?;
            if let Some(full) = self.pack.replace(next) {
                let full = full.finish(io)?;
                self.closed.push(full.number);
                self.reader.packs.add_still_writing(io, full)?;
            }
            self.located.clear();
            self.decoded.get_mut().clear();
        }
        Ok(Tree::at(address, locator))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chunks::header::Addresses;

    /// leaf returns the address and stored bytes of a leaf with the body.
    fn leaf(body: &[u8]) -> (Address, Vec<u8>) {
        let hashed = Header { kind: TREE_LEAF, flags: 0, addresses: Addresses::Offsets(vec![]) }.write(body);
        (Address::of(&hashed), store(&hashed, &[], &Stamps::default()))
    }

    /// trained_dictionary writes 64 leaves to a pack, pads it with 32 MB of incompressible chunks that are not leaves,
    /// past the size at which a pack that trains trains, writes one more leaf, and returns the dictionary the finished
    /// pack holds, if any.
    fn trained_dictionary(io: &mut Io, mut pack: PackWriter) -> Option<Vec<u8>> {
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        for i in 0..65u32 {
            let (address, stored) =
                leaf(&(0..1100 + i % 300).map(|j| (j * 7 + i) as u8 % 13 + b'a').collect::<Vec<_>>());
            pack.write(io, address, &stored, true).unwrap();
            while i == 63 && pack.size() < 32 << 20 {
                let body: Vec<u8> = (0..1 << 20)
                    .map(|_| {
                        state ^= state << 13;
                        state ^= state >> 7;
                        state ^= state << 17;
                        state as u8
                    })
                    .collect();
                let (address, stored) = leaf(&body);
                pack.write(io, address, &stored, false).unwrap();
            }
        }
        let finished = pack.finish(io).unwrap();
        chunks::PackReader::open(io, &finished.path).unwrap().dictionary(io, 0).ok()
    }

    #[test]
    fn a_writers_next_pack_trains_or_shares_a_dictionary_as_its_packs_do() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        let pool = BufferPool::new(1 << 20);
        let reader = Reader { packs: &packs, pool: &pool };
        let plain = Writer::new(io, reader, DEFAULT_SPACE).unwrap();
        assert_eq!(
            {
                let next = plain.next_pack(io).unwrap();
                trained_dictionary(io, next)
            },
            None
        );
        let mut training = Writer::new(io, reader, DEFAULT_SPACE).unwrap();
        training.train_dictionaries();
        assert!(
            {
                let next = training.next_pack(io).unwrap();
                trained_dictionary(io, next)
            }
            .is_some()
        );
        let shared = SharedDictionary::default();
        let mut sharing = Writer::new(io, reader, DEFAULT_SPACE).unwrap();
        sharing.share_dictionary(shared.clone());
        let dictionary = {
            let next = sharing.next_pack(io).unwrap();
            trained_dictionary(io, next)
        };
        assert!(dictionary.is_some());
        assert_eq!(shared.get().cloned().flatten(), dictionary);
    }
    #[test]
    fn a_writers_read_by_address_alone_of_a_chunk_it_wrote_with_other_stamps_is_refused_and_of_equal_copies_answers() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let packs = Packs::open(io, dir.path(), &[]).unwrap();
        let pool = BufferPool::new(1 << 20);
        let reader = Reader { packs: &packs, pool: &pool };
        let mut writer = Writer::new(io, reader, DEFAULT_SPACE).unwrap();
        let stamps = |txn: u64| {
            let mut stamp = vec![0; chunks::trailer::STAMP_LEN];
            stamp[..8].copy_from_slice(&txn.to_le_bytes());
            Stamps::from(vec![chunks::trailer::Stamp::read(&stamp)])
        };
        let hashed = Header { kind: TREE_LEAF, flags: 0, addresses: Addresses::Offsets(vec![]) }.write(b"one leaf");
        let first = writer.write(io, hashed.clone(), &[], &stamps(0)).unwrap();
        writer.write(io, hashed.clone(), &[], &stamps(0)).unwrap();
        assert_eq!(
            writer.read_record(io, &first.address, Locator::default()).unwrap().into_bytes(),
            store(&hashed, &[], &stamps(0))
        );
        let folded = writer.write(io, hashed.clone(), &[], &stamps(200)).unwrap();
        assert_eq!(
            writer.read_record(io, &first.address, folded.locator).unwrap().into_bytes(),
            store(&hashed, &[], &stamps(200))
        );
        assert_eq!(
            writer.read_record(io, &first.address, first.locator).unwrap().into_bytes(),
            store(&hashed, &[], &stamps(0))
        );
        assert!(writer.read_record(io, &first.address, Locator::default()).is_err());
        assert!(writer.stamps(io, &first.address, Locator::default()).is_err());
    }
}
