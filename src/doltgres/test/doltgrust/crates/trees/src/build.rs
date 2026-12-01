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

//! Building trees bottom-up from entries in key order, which gives the one tree that those entries make.

use std::sync::Arc;

use chunks::{Error, Locator, Result, Stamp, Stamps};

use crate::chunker::{MAX_ENTRY, Splitter, internal_entry_size, leaf_entry_size};
use crate::node::{Node, encode_internal_with_summaries, encode_leaf};
use crate::store::rooted;
use crate::{Branded, Fresh, NodeStore, Shape, Tree};
use chunks::thread::Io;

/// Entry is a leaf entry: its key, its value, the addresses its value holds (their offsets in the value with their
/// locators), and its row stamps in a tree that keeps them, one for each copy of a row an entry counts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub key: Vec<u8>,
    pub value: Vec<u8>,
    pub addresses: Vec<(u32, Locator)>,
    pub stamps: Vec<Stamp>,
}
/// Entries yields entries in key order, reading what it needs with its caller's `Io`.
pub trait Entries {
    /// next_entry returns the next entry, or None after the last.
    fn next_entry(&mut self, io: &mut Io) -> Option<Result<Entry>>;
}

/// An iterator of entries reads nothing, since no file door takes it an `Io`.
impl<I: Iterator<Item = Result<Entry>>> Entries for I {
    fn next_entry(&mut self, _: &mut Io) -> Option<Result<Entry>> {
        self.next()
    }
}

/// FromFn is the entries a function gives, called with its caller's `Io` for each, as `std::iter::from_fn` gives items.
pub struct FromFn<F>(F);

/// from_fn returns the entries a function gives, one for each call, until it returns None.
pub fn from_fn<F: FnMut(&mut Io) -> Option<Result<Entry>>>(f: F) -> FromFn<F> {
    FromFn(f)
}

impl<F: FnMut(&mut Io) -> Option<Result<Entry>>> Entries for FromFn<F> {
    fn next_entry(&mut self, io: &mut Io) -> Option<Result<Entry>> {
        (self.0)(io)
    }
}

impl Entry {
    /// new returns an entry of a key and a value with no addresses or stamps.
    pub fn new(key: impl Into<Vec<u8>>, value: impl Into<Vec<u8>>) -> Entry {
        Entry { key: key.into(), value: value.into(), addresses: Vec::new(), stamps: Vec::new() }
    }
}

/// Item is an entry of a node at any level: a leaf entry, an entry of an old leaf read from its bytes, or an internal
/// entry naming a child with its last key, its subtree's entry count, its subtree's highest tuple id, and its subtree's
/// summary in a tree that keeps them.
#[derive(Clone, Debug)]
pub(crate) enum Item {
    Leaf(Entry),
    Old { node: Arc<Node>, index: usize, stamps: Arc<Stamps> },
    Child { key: Vec<u8>, tree: Tree, count: u64, max_tuple: u64, summary: Option<Vec<u8>> },
}

impl Item {
    /// key returns the item's key.
    pub(crate) fn key(&self) -> &[u8] {
        match self {
            Item::Leaf(entry) => &entry.key,
            Item::Old { node, index, .. } => node.key(*index),
            Item::Child { key, .. } => key,
        }
    }

    /// size returns the size the item counts for in its node.
    pub(crate) fn size(&self) -> u64 {
        match self {
            Item::Leaf(entry) => leaf_entry_size(&entry.key, &entry.value),
            Item::Old { node, index, .. } => leaf_entry_size(node.key(*index), node.value(*index)),
            Item::Child { key, .. } => internal_entry_size(key),
        }
    }

    /// weight returns how many leaf entries the item stands for: one for an entry, and a child's subtree's count.
    pub(crate) fn weight(&self) -> u64 {
        match self {
            Item::Leaf(_) | Item::Old { .. } => 1,
            Item::Child { count, .. } => *count,
        }
    }

    /// check returns an error for an item too large for a node.
    pub(crate) fn check(&self) -> Result<()> {
        if self.size() as usize > MAX_ENTRY {
            return Err(Error::corrupt(format!("tree entry of {} bytes is larger than {MAX_ENTRY}", self.size())));
        }
        Ok(())
    }
}

/// write_node writes a node of the items at the level and returns the internal item naming it, with the summary of
/// its subtree the shape's summarizer makes from the node's leaf values or its children's summaries. An internal
/// node's trailer gives each child's subtree's highest tuple id, so that a tree's highest is read from its root.
pub(crate) fn write_node(
    io: &mut Io,
    store: &mut (impl NodeStore + ?Sized),
    level: u8,
    items: &[Item],
    shape: &Shape,
) -> Result<Item> {
    let (summarizer, comparator) = (shape.summarizer.as_ref(), !shape.order.is_bytes());
    let keys: Vec<&[u8]> = items.iter().map(Item::key).collect();
    let mut locators = Vec::new();
    let (hashed, stamps, count, summary) = if level == 0 {
        let mut values = Vec::with_capacity(items.len());
        let mut addresses = Vec::with_capacity(items.len());
        let mut stamps = Stamps::default();
        for item in items {
            let (value, inner) = match item {
                Item::Leaf(entry) => {
                    if !entry.stamps.is_empty() {
                        stamps.push(&entry.stamps);
                    }
                    (entry.value.as_slice(), entry.addresses.clone())
                }
                Item::Old { node, index, stamps: old } => {
                    if old.entry_len(*index) > 0 {
                        stamps.push_entry_of(old, *index);
                    }
                    (node.value(*index), node.value_addresses(*index))
                }
                Item::Child { .. } => unreachable!("a leaf holds only leaf entries"),
            };
            values.push(value);
            addresses.push(inner.iter().map(|a| a.0).collect::<Vec<u32>>());
            locators.extend(inner.iter().map(|a| a.1));
        }
        if stamps.entries() != 0 && stamps.entries() != items.len() {
            return Err(Error::corrupt("a leaf's entries must all have stamps or none"));
        }
        let summary = summarizer.map(|summarizer| summarizer.summarize(io, level, &values)).transpose()?;
        (encode_leaf(&keys, &values, &addresses, comparator), stamps, items.len() as u64, summary)
    } else {
        let mut children = Vec::with_capacity(items.len());
        let mut counts = Vec::with_capacity(items.len());
        let mut summaries = Vec::with_capacity(items.len());
        let mut max_tuples = Vec::with_capacity(items.len());
        for item in items {
            let Item::Child { tree, count, max_tuple, summary, .. } = item else {
                unreachable!("an internal node holds only internal entries")
            };
            children.push(tree.address);
            locators.push(tree.locator);
            counts.push(*count);
            max_tuples.push(*max_tuple);
            if summarizer.is_some() {
                summaries.push(
                    summary.as_deref().ok_or_else(|| Error::corrupt("a summarized tree's child has no summary"))?,
                );
            }
        }
        let total = counts.iter().sum();
        let summary = summarizer.map(|summarizer| summarizer.summarize(io, level, &summaries)).transpose()?;
        let summaries = summarizer.is_some().then_some(summaries.as_slice());
        let hashed = encode_internal_with_summaries(level, &keys, &children, &counts, summaries, comparator);
        (hashed, Stamps::subtrees(max_tuples), total, summary)
    };
    let max_tuple = stamps.max_tuple();
    let tree = store.write(io, hashed, &locators, &stamps)?.tree();
    Ok(Item::Child { key: keys.last().map_or_else(Vec::new, |k| k.to_vec()), tree, count, max_tuple, summary })
}

/// Level is the node a level is building and how many nodes the level has finished.
struct Level {
    splitter: Splitter,
    items: Vec<Item>,
    finished: u64,
}

/// Builder builds a tree from items in key order.
pub struct Builder<'s, S: NodeStore + ?Sized> {
    store: &'s mut S,
    target: u32,
    shape: Shape,
    levels: Vec<Level>,
    /// The level of the first items.
    base: usize,
}

impl<'s, S: NodeStore + ?Sized> Builder<'s, S> {
    /// new returns a builder of a tree with the target node size.
    pub fn new(store: &'s mut S, target: u32) -> Builder<'s, S> {
        Builder::shaped(store, target, &Shape::default())
    }

    /// shaped returns a builder of a tree of the shape with the target node size.
    pub fn shaped(store: &'s mut S, target: u32, shape: &Shape) -> Builder<'s, S> {
        Builder::at_level(store, target, 0, shape)
    }

    /// at_level returns a builder whose first items are at the level.
    pub(crate) fn at_level(store: &'s mut S, target: u32, level: u8, shape: &Shape) -> Builder<'s, S> {
        let levels = (0..=level).map(|l| Level { splitter: Splitter::new(l, target), items: Vec::new(), finished: 0 });
        Builder { store, target, shape: shape.clone(), levels: levels.collect(), base: level as usize }
    }

    /// add adds a leaf entry, which must sort after every entry added before it.
    pub fn add(&mut self, io: &mut Io, entry: Entry) -> Result<()> {
        chunks::invariant!(
            self.levels[0].items.last().is_none_or(|last| {
                self.shape.order.compare(io, last.key(), &entry.key).is_ok_and(std::cmp::Ordering::is_lt)
            }),
            "a tree build is fed a key that sorts before the last"
        );
        self.push(io, 0, Item::Leaf(entry))
    }

    /// push adds an item to the level, finishing the level's node where the splitter says.
    pub(crate) fn push(&mut self, io: &mut Io, level: usize, item: Item) -> Result<()> {
        item.check()?;
        let l = &mut self.levels[level];
        let ends = l.splitter.add(item.key(), item.size());
        l.items.push(item);
        if ends {
            self.finish_node(io, level)?;
        }
        Ok(())
    }

    /// finish_node writes the level's node and adds it to the level above.
    fn finish_node(&mut self, io: &mut Io, level: usize) -> Result<()> {
        let items = std::mem::take(&mut self.levels[level].items);
        let child = write_node(io, self.store, level as u8, &items, &self.shape)?;
        self.levels[level].finished += 1;
        if self.levels.len() == level + 1 {
            let next = level as u8 + 1;
            if next > crate::chunker::MAX_LEVEL {
                return Err(Error::corrupt("tree is too deep"));
            }
            self.levels.push(Level { splitter: Splitter::new(next, self.target), items: Vec::new(), finished: 0 });
        }
        self.push(io, level + 1, child)
    }

    /// finish writes the nodes still being built and returns the tree, waiting to be published.
    pub fn finish(self, io: &mut Io) -> Result<Fresh<S::Brand>>
    where
        S: Branded,
    {
        let (tree, store) = self.finish_into(io)?;
        rooted(io, store, tree)
    }

    /// finish_tree is `finish` for this crate's own trees.
    pub(crate) fn finish_tree(self, io: &mut Io) -> Result<Tree> {
        self.finish_into(io).map(|(tree, _)| tree)
    }

    /// finish_into is `finish_tree` that gives the store back.
    fn finish_into(mut self, io: &mut Io) -> Result<(Tree, &'s mut S)> {
        let mut level = self.base;
        loop {
            let l = &self.levels[level];
            let nodes = l.finished + !l.items.is_empty() as u64;
            if nodes <= 1 && (l.finished == 0 || level + 1 == self.levels.len()) {
                let items = std::mem::take(&mut self.levels[level].items);
                return match write_node(io, self.store, level as u8, &items, &self.shape)? {
                    Item::Child { tree, .. } => Ok((tree, self.store)),
                    Item::Leaf(_) | Item::Old { .. } => unreachable!("write_node returns an internal item"),
                };
            }
            if nodes == 1 {
                return match &self.levels[level + 1].items[..] {
                    [Item::Child { tree, .. }] => Ok((*tree, self.store)),
                    _ => unreachable!("a level with one finished node has one item above it"),
                };
            }
            if !self.levels[level].items.is_empty() {
                self.finish_node(io, level)?;
            }
            level += 1;
        }
    }
}
