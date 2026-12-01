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

//! Prolly trees: search trees of chunks whose node boundaries depend only on the keys they hold, so the same entries
//! always make the same tree with the same address, however they were written. Internal nodes carry each child's
//! last key, address, locator, and entry count. Blob trees hold large values as content-defined chunks of bytes.

mod blob;
mod build;
mod chunker;
mod cursor;
mod diff;
mod mutate;
mod node;
mod parallel;
mod pin;
mod published;
mod ranges;
mod store;
pub mod usage;

pub use blob::{read_blob, write_blob};
pub use build::{Builder, Entries, Entry, FromFn, from_fn};
pub use chunker::{DEFAULT_TARGET, MAX_ENTRY, Splitter, internal_entry_size, leaf_entry_size, mean_node_size};
pub use cursor::{Cursor, DEFAULT_READ_AHEAD, LeafStamps};
pub use diff::{Change, DiffCursor, ThreeWay, ThreeWayCursor, diff};
pub use generativity::{Guard, Id, make_guard};
pub use mutate::{Edit, Merger, mutate};
pub use node::Node;
pub use parallel::fold_parallel;
pub use pin::{Pin, pin, walk};
pub use published::{Finished, Held, Holding, Published, RepoId};
pub use ranges::build_parallel;
pub use store::{
    Brand, Branded, BufferPool, BulkReader, Fresh, LocalBuffers, Loose, MemoryStore, Named, NodeStore, Reader, Ring,
    Scratch, Tree, TreeRef, Writer, cached_stamps, in_ring_context, release, stamps_of, write_root,
};

use std::cmp::Ordering;
use std::sync::Arc;

use chunks::thread::Io;
use chunks::{Error, Result, Stamps};

/// Summarizer makes the summary of a node's subtree from its leaf values at level 0 or its children's summaries
/// above, which the node's parent keeps beside the child, as a GiST index keeps the union of a subtree's keys: a
/// summary kind's function, or one the engine gives a tree, which runs under the locks the thread holds or only with
/// its `Io`. It must be a function of its inputs alone, so the same entries always give the same tree.
#[derive(Clone)]
pub enum Summarizer {
    Fn(SummaryFn),
    Dyn(Arc<dyn TreeSummarizer>),
    DynIo(Arc<dyn IoSummarizer>),
}

/// SummaryFn makes a summary kind's summary of leaf values at level 0 or of children's summaries above.
pub type SummaryFn = fn(u8, &[&[u8]]) -> Result<Vec<u8>>;

/// TreeSummarizer makes a tree's summaries by the engine's functions, as a GiST index whose operator class compares
/// its keys through the catalog makes its unions, under the locks the thread holds.
pub trait TreeSummarizer: Send + Sync + std::any::Any {
    /// summarize returns the summary of a node's leaf values at level 0 or its children's summaries above.
    fn summarize(&self, held: &mut chunks::thread::Held, level: u8, items: &[&[u8]]) -> Result<Vec<u8>>;

    /// same_definition reports whether another summarizer makes the summaries this one makes, as one made from the
    /// same function definitions does.
    fn same_definition(&self, other: &dyn TreeSummarizer) -> bool;
}

/// IoSummarizer makes a tree's summaries by functions that only run with the thread's `Io`, as a GiST index whose
/// operator class calls a SQL function makes its unions, which no code under a lock calls.
pub trait IoSummarizer: Send + Sync + std::any::Any {
    /// summarize returns the summary of a node's leaf values at level 0 or its children's summaries above.
    fn summarize(&self, io: &mut Io, level: u8, items: &[&[u8]]) -> Result<Vec<u8>>;

    /// same_definition reports whether another summarizer makes the summaries this one makes, as one made from the
    /// same function definitions does.
    fn same_definition(&self, other: &dyn IoSummarizer) -> bool;
}

impl Summarizer {
    /// same_definition reports whether another summarizer is an engine's of the same definition as this one, which a
    /// summary kind's function never is, since its kind tells it apart.
    pub fn same_definition(&self, other: &Summarizer) -> bool {
        match (self, other) {
            (Summarizer::Dyn(made), Summarizer::Dyn(other)) => made.same_definition(&**other),
            (Summarizer::DynIo(made), Summarizer::DynIo(other)) => made.same_definition(&**other),
            _ => false,
        }
    }

    /// summarize returns the summary of a node's leaf values at level 0 or its children's summaries above.
    pub fn summarize(&self, io: &mut Io, level: u8, items: &[&[u8]]) -> Result<Vec<u8>> {
        match self {
            Summarizer::Fn(summarize) => summarize(level, items),
            Summarizer::Dyn(summarizer) => summarizer.summarize(io, level, items),
            Summarizer::DynIo(summarizer) => summarizer.summarize(io, level, items),
        }
    }

    /// functions returns the engine's summarizer, None for a summary kind's function.
    pub fn functions(&self) -> Option<&dyn std::any::Any> {
        match self {
            Summarizer::Fn(_) => None,
            Summarizer::Dyn(summarizer) => Some(&**summarizer),
            Summarizer::DynIo(summarizer) => Some(&**summarizer),
        }
    }

    /// held returns the summarizer as code under a lock calls it, None for one that runs only with the `Io`.
    pub fn held(&self) -> Option<HeldSummarizer<'_>> {
        match self {
            Summarizer::Fn(summarize) => Some(HeldSummarizer::Fn(*summarize)),
            Summarizer::Dyn(summarizer) => Some(HeldSummarizer::Dyn(&**summarizer)),
            Summarizer::DynIo(_) => None,
        }
    }
}

/// HeldSummarizer is a summarizer that runs under the locks the thread holds, as `Summarizer::held` gives it.
#[derive(Clone, Copy)]
pub enum HeldSummarizer<'s> {
    Fn(SummaryFn),
    Dyn(&'s dyn TreeSummarizer),
}

impl HeldSummarizer<'_> {
    /// summarize returns the summary of a node's leaf values at level 0 or its children's summaries above.
    pub fn summarize(&self, held: &mut chunks::thread::Held, level: u8, items: &[&[u8]]) -> Result<Vec<u8>> {
        match self {
            HeldSummarizer::Fn(summarize) => summarize(level, items),
            HeldSummarizer::Dyn(summarizer) => summarizer.summarize(held, level, items),
        }
    }
}

impl std::fmt::Debug for Summarizer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Summarizer::Fn(_) => "Fn",
            Summarizer::Dyn(_) => "Dyn",
            Summarizer::DynIo(_) => "DynIo",
        })
    }
}

/// KeyComparator orders a tree's keys other than by their bytes, as an index whose operator class has no byte encoding
/// orders its keys by the class's comparison function. It must be a total order that depends on the keys alone, so
/// the same entries always make the same tree, and call two keys equal only when their bytes are. It runs under the
/// locks the thread holds.
pub trait KeyComparator: Send + Sync + std::any::Any {
    /// compare returns how two keys order.
    fn compare(&self, held: &mut chunks::thread::Held, a: &[u8], b: &[u8]) -> Result<Ordering>;
}

/// IoComparator orders a tree's keys as `KeyComparator` does, by functions that only run with the thread's `Io`, as an
/// index whose operator class's comparison function is a SQL function orders its keys, which no code under a lock
/// calls.
pub trait IoComparator: Send + Sync + std::any::Any {
    /// compare returns how two keys order.
    fn compare(&self, io: &mut Io, a: &[u8], b: &[u8]) -> Result<Ordering>;
}

/// KeyOrder is how a tree orders its keys: by their bytes, or by a comparator that runs under the locks the thread
/// holds or only with its `Io`, whose nodes say so in their headers.
#[derive(Clone, Default)]
pub enum KeyOrder {
    #[default]
    Bytes,
    Compare(Arc<dyn KeyComparator>),
    CompareIo(Arc<dyn IoComparator>),
}

impl KeyOrder {
    /// compare returns how two keys order.
    pub fn compare(&self, io: &mut Io, a: &[u8], b: &[u8]) -> Result<Ordering> {
        match self {
            KeyOrder::Bytes => Ok(a.cmp(b)),
            KeyOrder::Compare(comparator) => comparator.compare(io, a, b),
            KeyOrder::CompareIo(comparator) => comparator.compare(io, a, b),
        }
    }

    /// held returns the order as code under a lock compares by it, None for one that runs only with the `Io`.
    pub fn held(&self) -> Option<HeldKeyOrder<'_>> {
        match self {
            KeyOrder::Bytes => Some(HeldKeyOrder(None)),
            KeyOrder::Compare(comparator) => Some(HeldKeyOrder(Some(&**comparator))),
            KeyOrder::CompareIo(_) => None,
        }
    }

    /// functions returns the comparator the order compares by, None for the keys' byte order.
    pub fn functions(&self) -> Option<&dyn std::any::Any> {
        match self {
            KeyOrder::Bytes => None,
            KeyOrder::Compare(comparator) => Some(&**comparator),
            KeyOrder::CompareIo(comparator) => Some(&**comparator),
        }
    }

    /// is_bytes reports whether the order is the keys' byte order.
    pub fn is_bytes(&self) -> bool {
        matches!(self, KeyOrder::Bytes)
    }
}

impl std::fmt::Debug for KeyOrder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            KeyOrder::Bytes => "Bytes",
            KeyOrder::Compare(_) => "Compare",
            KeyOrder::CompareIo(_) => "CompareIo",
        })
    }
}

/// HeldKeyOrder is a key order that runs under the locks the thread holds, by bytes or by a comparator, as
/// `KeyOrder::held` gives it.
#[derive(Clone, Copy)]
pub struct HeldKeyOrder<'o>(Option<&'o dyn KeyComparator>);

impl HeldKeyOrder<'_> {
    /// compare returns how two keys order.
    pub fn compare(&self, held: &mut chunks::thread::Held, a: &[u8], b: &[u8]) -> Result<Ordering> {
        match self.0 {
            None => Ok(a.cmp(b)),
            Some(comparator) => comparator.compare(held, a, b),
        }
    }
}

/// sorted_positions returns the positions of keys in the order's order, stopping at a comparison that fails, as a
/// merge sort does with a comparator that can fail.
pub fn sorted_positions(io: &mut Io, keys: &[&[u8]], order: &KeyOrder) -> Result<Vec<usize>> {
    let mut positions: Vec<usize> = (0..keys.len()).collect();
    if order.is_bytes() {
        positions.sort_by(|&a, &b| keys[a].cmp(keys[b]));
        return Ok(positions);
    }
    let mut merged = Vec::with_capacity(keys.len());
    let mut width = 1;
    while width < keys.len() {
        merged.clear();
        for start in (0..keys.len()).step_by(2 * width) {
            let (mid, end) = ((start + width).min(keys.len()), (start + 2 * width).min(keys.len()));
            let (mut i, mut j) = (start, mid);
            while i < mid && j < end {
                if order.compare(io, keys[positions[j]], keys[positions[i]])?.is_lt() {
                    merged.push(positions[j]);
                    j += 1;
                } else {
                    merged.push(positions[i]);
                    i += 1;
                }
            }
            merged.extend_from_slice(&positions[i..mid]);
            merged.extend_from_slice(&positions[j..end]);
        }
        std::mem::swap(&mut positions, &mut merged);
        width *= 2;
    }
    Ok(positions)
}

/// Shape is how a tree is kept beyond its entries: the summarizer of each child's subtree that its internal nodes
/// carry, if any, and the order of its keys.
#[derive(Clone, Debug, Default)]
pub struct Shape {
    pub summarizer: Option<Summarizer>,
    pub order: KeyOrder,
}

/// get returns the value of the key in the tree.
pub fn get(io: &mut Io, store: &(impl NodeStore + ?Sized), tree: impl Named, key: &[u8]) -> Result<Option<Vec<u8>>> {
    let tree = crate::store::name(&tree);
    pin(store.as_dyn(), |pin| {
        let cursor = Cursor::seek(io, pin, tree, key, &KeyOrder::Bytes)?;
        Ok((cursor.is_valid() && cursor.key() == key).then(|| cursor.value().to_vec()))
    })
}

/// count returns the number of entries in the tree.
pub fn count(io: &mut Io, store: &(impl NodeStore + ?Sized), tree: impl Named) -> Result<u64> {
    let tree = crate::store::name(&tree);
    pin(store.as_dyn(), |pin| Ok(pin.node(io, tree)?.total()))
}

/// max_tuple returns the highest tuple id a tree's row stamps hold, or 0 for none, which its root's stamps give.
pub fn max_tuple(io: &mut Io, store: &(impl NodeStore + ?Sized), tree: impl Named) -> Result<u64> {
    let tree = crate::store::name(&tree);
    let stamps = cached_stamps(io, store, tree)?;
    let node = store.read(io, &tree.address, tree.locator)?;
    if !node.is_leaf() {
        subtree_max(&stamps, node.len() - 1)?;
    }
    Ok(stamps.max_tuple())
}

/// subtree_max returns the highest tuple id of an internal node's child's subtree, failing for a node whose stamps give
/// none, since every internal node's trailer gives its subtrees' and a missing one would hand out tuple ids in use.
pub(crate) fn subtree_max(stamps: &Stamps, i: usize) -> Result<u64> {
    let max = stamps.subtree_max(i);
    max.ok_or_else(|| Error::corrupt("internal tree node has no subtree tuple ids"))
}

/// leaves returns the number of leaf nodes in the tree.
pub fn leaves(io: &mut Io, store: &(impl NodeStore + ?Sized), tree: impl Named) -> Result<u64> {
    let tree = crate::store::name(&tree);
    Ok(node_counts(io, store, tree)?.1)
}

/// NODE_BATCH is how many internal nodes `node_counts` reads in one pin scope.
const NODE_BATCH: usize = 256;

/// node_counts returns the number of nodes of the tree above its leaves and the number of its leaves.
pub fn node_counts(io: &mut Io, store: &(impl NodeStore + ?Sized), tree: impl Named) -> Result<(u64, u64)> {
    let tree = crate::store::name(&tree);
    if pin(store.as_dyn(), |pin| Ok::<_, chunks::Error>(pin.node(io, tree)?.is_leaf()))? {
        return Ok((0, 1));
    }
    let (mut internal, mut leaves) = (0, 0);
    let mut pending = vec![tree];
    while !pending.is_empty() {
        pin(store.as_dyn(), |pin| {
            for tree in pending.split_off(pending.len().saturating_sub(NODE_BATCH)) {
                let node = pin.node(io, tree)?;
                internal += 1;
                if node.level() == 1 {
                    leaves += node.len() as u64;
                    continue;
                }
                pending.extend((0..node.len()).map(|i| node.child_tree(i)));
            }
            Ok::<_, chunks::Error>(())
        })?;
    }
    Ok((internal, leaves))
}

/// SpreadKeys are keys of a tree spread evenly over it, in key order: the last key of each leaf under some nodes of the
/// level above the leaves, and every key of some of those leaves.
#[derive(Default)]
pub struct SpreadKeys {
    /// Each sampled leaf's last key, and whether its leaf follows the leaf of the key before it.
    pub lasts: Vec<(Vec<u8>, bool)>,
    /// The entries the sampled leaves hold.
    pub lasts_entries: u64,
    /// Every key of each fully read leaf.
    pub leaves: Vec<Vec<Vec<u8>>>,
    /// Where in `lasts` each fully read leaf's last key is, empty when the tree is one leaf.
    pub leaf_lasts: Vec<usize>,
    /// The entries the tree holds.
    pub entries: u64,
}

/// spread_keys returns the keys of a tree spread evenly over it: the last key of each leaf under at most `nodes`
/// nodes of the level above the leaves, picked evenly at every level, and every key of at most `leaves` of those leaves
/// picked evenly, or of the tree's one leaf.
pub fn spread_keys(
    io: &mut Io,
    store: &(impl NodeStore + ?Sized),
    tree: impl Named,
    nodes: usize,
    leaves: usize,
) -> Result<SpreadKeys> {
    let tree = crate::store::name(&tree);
    let evenly = |all: usize, limit: usize| match all <= limit {
        true => (0..all).collect::<Vec<_>>(),
        false => (0..limit).map(|i| i * all / limit).collect(),
    };
    let mut spread = SpreadKeys::default();
    let mut level = vec![tree];
    let mut leaf_trees = Vec::new();
    while !level.is_empty() {
        let mut children = Vec::new();
        for batch in level.chunks(NODE_BATCH) {
            pin(store.as_dyn(), |pin| {
                for &at in batch {
                    let node = pin.node(io, at)?;
                    if at == tree {
                        spread.entries = node.total();
                    }
                    match node.level() {
                        0 => spread.leaves.push((0..node.len()).map(|i| node.key(i).to_vec()).collect()),
                        1 => {
                            for i in 0..node.len() {
                                spread.lasts.push((node.key(i).to_vec(), i > 0));
                                spread.lasts_entries += node.subtree(i);
                                leaf_trees.push(node.child_tree(i));
                            }
                        }
                        _ => children.extend((0..node.len()).map(|i| node.child_tree(i))),
                    }
                }
                Ok::<_, chunks::Error>(())
            })?;
        }
        level = match children.is_empty() {
            true => {
                let all = std::mem::take(&mut leaf_trees);
                let picked = evenly(all.len(), leaves);
                let level = picked.iter().map(|&i| all[i]).collect();
                spread.leaf_lasts.extend(picked);
                level
            }
            false => evenly(children.len(), nodes).into_iter().map(|i| children[i]).collect(),
        };
    }
    Ok(spread)
}

/// height returns the number of levels of the tree above its leaves.
pub fn height(io: &mut Io, store: &(impl NodeStore + ?Sized), tree: impl Named) -> Result<u8> {
    let tree = crate::store::name(&tree);
    pin(store.as_dyn(), |pin| Ok(pin.node(io, tree)?.level()))
}

/// empty returns the empty tree.
pub fn empty<S: Branded + ?Sized>(io: &mut Io, store: &mut S) -> Result<Fresh<S::Brand>> {
    Builder::new(store, DEFAULT_TARGET).finish(io)
}
