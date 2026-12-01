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

//! Changing a tree by a batch of edits, which gives the same tree as building the changed entries from scratch.
//!
//! Each level is changed by key edits. At the leaves the edits are the batch, and above, they are the nodes the level
//! below replaced, named by their last keys. For each run of edits, the level is re-chunked from the start of the node
//! holding the first edit, merging the old entries with the edits, until a new node ends exactly where an old one
//! did: from there on the old nodes are what re-chunking would make, so they are kept as they are.

use std::cmp::Ordering;
use std::collections::VecDeque;
use std::sync::Arc;

use chunks::{Error, Result, Stamps};

use crate::build::{Builder, Entry, Item, write_node};
use crate::chunker::Splitter;
use crate::cursor::Cursor;
use crate::store::rooted;
use crate::{Branded, Fresh, KeyOrder, NodeStore, Shape, Tree, cached_stamps, pin};
use chunks::thread::Io;

/// LevelEdits are key edits to one level in the tree's key order: a new item for each key, or nothing to delete the
/// key's item.
pub(crate) type LevelEdits = Vec<(Vec<u8>, Option<Item>)>;

/// Edit is a change to one leaf entry: a new entry for its key, or its deletion.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Edit {
    Put(Entry),
    Delete(Vec<u8>),
}

impl Edit {
    /// key returns the key the edit changes.
    pub fn key(&self) -> &[u8] {
        match self {
            Edit::Put(entry) => &entry.key,
            Edit::Delete(key) => key,
        }
    }
}

/// mutate applies edits, sorted in the tree's key order with each key once, to a tree of the shape, writing new nodes
/// with the target size.
pub fn mutate<S: Branded + ?Sized>(
    io: &mut Io,
    store: &mut S,
    tree: impl crate::Named,
    target: u32,
    edits: Vec<Edit>,
    shape: &Shape,
) -> Result<Fresh<S::Brand>> {
    let tree = mutate_tree(io, store, crate::store::name(&tree), target, edits, shape)?;
    rooted(io, store, tree)
}

/// mutate_tree is `mutate` for this crate's own trees.
pub(crate) fn mutate_tree(
    io: &mut Io,
    store: &mut (impl NodeStore + ?Sized),
    tree: Tree,
    target: u32,
    edits: Vec<Edit>,
    shape: &Shape,
) -> Result<Tree> {
    let mut merger = Merger::new(io, store, tree, target, shape)?;
    merger.feed(io, store, edits)?;
    merger.finish_tree(io, store)
}

/// Merger applies edits to a tree as they come, a part at a time in the tree's key order, re-chunking each level once
/// from the start to the end of the edits however many parts they come in, so that the tree it finishes is the one
/// `mutate` makes of all the edits at once.
pub struct Merger {
    tree: Tree,
    target: u32,
    shape: Shape,
    /// The tree's levels from the leaves up to its root's.
    levels: Vec<Level>,
    /// Whether an edit reached the root's level, without which the tree is unchanged.
    reached: bool,
}

/// Level is one level of a merger: a cursor over the tree's nodes at the level, the edits to the level not yet
/// applied, and the run of re-chunking under way.
struct Level {
    level: u8,
    cursor: Option<Cursor>,
    edits: VecDeque<(Vec<u8>, Option<Item>)>,
    run: Option<Run>,
    /// At the root's level, every node the level now has.
    made: Vec<Item>,
}

/// Run is a run of re-chunking at a level, from the start of the node that holds its first edit until a new node ends
/// exactly where an old one did: the stamps of the old node at the cursor, the splitter of the new nodes, the items of
/// the node it is filling, the old nodes it passed by their last keys, and the new nodes it wrote.
struct Run {
    stamps: Arc<Stamps>,
    splitter: Splitter,
    pending: Vec<Item>,
    consumed: Vec<(Vec<u8>, Tree)>,
    produced: Vec<Item>,
    /// How many leaf entries the old nodes the run passed hold, moved by its edits, which the nodes it writes must hold.
    expected: i64,
}

impl Merger {
    /// new returns a merger of edits into a tree of the shape, writing new nodes with the target size.
    pub fn new(
        io: &mut Io,
        store: &(impl NodeStore + ?Sized),
        tree: impl crate::Named,
        target: u32,
        shape: &Shape,
    ) -> Result<Merger> {
        let tree = crate::store::name(&tree);
        let top = store.read(io, &tree.address, tree.locator)?.level();
        let level = |level| Level { level, cursor: None, edits: VecDeque::new(), run: None, made: Vec::new() };
        Ok(Merger { tree, target, shape: shape.clone(), levels: (0..=top).map(level).collect(), reached: false })
    }

    /// feed applies edits sorted in the tree's key order with each key once, all after the keys fed before, as far as
    /// the edits fed so far decide the tree.
    pub fn feed(&mut self, io: &mut Io, store: &mut (impl NodeStore + ?Sized), edits: Vec<Edit>) -> Result<()> {
        chunks::invariant!(
            edits.windows(2).all(|w| self.shape.order.compare(io, w[0].key(), w[1].key()).is_ok_and(Ordering::is_lt)),
            "edits must be sorted with each key once"
        );
        self.levels[0].edits.extend(edits.into_iter().map(|edit| match edit {
            Edit::Put(entry) => (entry.key.clone(), Some(Item::Leaf(entry))),
            Edit::Delete(key) => (key, None),
        }));
        self.apply(io, store, false)
    }

    /// feed_leaf_nodes takes the changes to the tree's leaves, written elsewhere, as edits to the level above them,
    /// which `finish` applies.
    pub(crate) fn feed_leaf_nodes(&mut self, edits: LevelEdits) {
        self.levels[1].edits.extend(edits);
    }

    /// finish applies what is left of the edits and returns the changed tree, waiting to be published.
    pub fn finish<S: Branded + ?Sized>(self, io: &mut Io, store: &mut S) -> Result<Fresh<S::Brand>> {
        let tree = self.finish_tree(io, store)?;
        rooted(io, store, tree)
    }

    /// finish_tree is `finish` for this crate's own trees.
    pub(crate) fn finish_tree(mut self, io: &mut Io, store: &mut (impl NodeStore + ?Sized)) -> Result<Tree> {
        self.apply(io, store, true)?;
        let Some(top) = self.levels.pop().filter(|_| self.reached) else { return Ok(self.tree) };
        new_root(io, store, self.target, top.level, top.made, &self.shape)
    }

    /// apply applies each level's edits, the leaves' first, passing the edits each makes to the level above, as far as
    /// the edits decide them, or all of them once the edits are all in.
    fn apply(&mut self, io: &mut Io, store: &mut (impl NodeStore + ?Sized), last: bool) -> Result<()> {
        let top = self.levels.len() - 1;
        for at in 0..=top {
            if at == top && !self.levels[at].edits.is_empty() {
                self.reached = true;
            }
            let above = self.levels[at].apply(io, store, self.tree, self.target, &self.shape, last, at == top)?;
            if let Some(next) = self.levels.get_mut(at + 1) {
                next.edits.extend(above);
            }
        }
        Ok(())
    }
}

impl Level {
    /// apply applies the level's edits and returns the edits they make to the level above. A run stops where the next
    /// step needs an edit not yet given, unless the edits are all in, and at the root's level the new nodes are kept.
    fn apply(
        &mut self,
        io: &mut Io,
        store: &mut (impl NodeStore + ?Sized),
        tree: Tree,
        target: u32,
        shape: &Shape,
        last: bool,
        root: bool,
    ) -> Result<LevelEdits> {
        let order = &shape.order;
        let mut above = LevelEdits::new();
        let Level { level, cursor: at, edits, run: open, made } = self;
        let level = *level;
        loop {
            let (cursor, run) = match (at.as_mut(), open.as_mut()) {
                (Some(cursor), Some(run)) => (cursor, run),
                _ => {
                    let Some((key, _)) = edits.front() else { return Ok(above) };
                    let moved = match at.take() {
                        Some(mut moved) => {
                            pin(store.as_dyn(), |pin| moved.advance_to_node(io, pin, key, order))?;
                            moved
                        }
                        None => pin(store.as_dyn(), |pin| Cursor::seek_node(io, pin, tree, key, level, order))?,
                    };
                    let stamps = node_stamps(io, store, &moved)?;
                    let splitter = Splitter::new(level, target);
                    let (pending, consumed, produced) = (Vec::new(), Vec::new(), Vec::new());
                    *open = Some(Run { stamps, splitter, pending, consumed, produced, expected: 0 });
                    *at = Some(moved);
                    continue;
                }
            };
            loop {
                let valid = cursor.is_valid();
                let edit_order = match (edits.front(), valid) {
                    (None, _) if !last => return Ok(above),
                    (None, _) => None,
                    (Some(_), false) => Some(Ordering::Less),
                    (Some((key, _)), true) => Some(order.compare(io, key, cursor.key())?),
                };
                let from_edit = edit_order.is_some_and(Ordering::is_le);
                if !from_edit && !valid {
                    break;
                }
                let replaces_old = valid && (!from_edit || edit_order == Some(Ordering::Equal));
                let mut item = None;
                if from_edit {
                    item = edits.pop_front().and_then(|(_, item)| item);
                }
                if from_edit {
                    run.expected += item.as_ref().map_or(0, |item| item.weight() as i64);
                }
                let mut old_end = false;
                if replaces_old {
                    match from_edit {
                        true => run.expected -= old_weight(cursor, level) as i64,
                        false if !skip_old() => item = Some(old_item(cursor, level, &run.stamps)?),
                        false => {}
                    }
                    old_end = cursor.at_node_end();
                    if old_end {
                        run.expected += cursor.node().total() as i64;
                        run.consumed.push((cursor.key().to_vec(), cursor.node_tree()));
                    }
                    pin(store.as_dyn(), |pin| cursor.next(io, pin))?;
                    if old_end && cursor.is_valid() {
                        run.stamps = node_stamps(io, store, cursor)?;
                    }
                }
                if let Some(item) = item {
                    item.check()?;
                    let ends = run.splitter.add(item.key(), item.size());
                    run.pending.push(item);
                    if ends {
                        run.produced.push(write_node(io, store, level, &std::mem::take(&mut run.pending), shape)?);
                    }
                }
                if old_end && run.pending.is_empty() && run.splitter.is_empty() && cursor.is_valid() {
                    break;
                }
            }
            let Some(mut run) = open.take() else { continue };
            if !run.pending.is_empty() {
                run.produced.push(write_node(io, store, level, &std::mem::take(&mut run.pending), shape)?);
            }
            check_run(io, tree, level, &run.produced, run.expected, order)?;
            let Run { consumed, produced, .. } = run;
            run_edits(io, &consumed, &produced, order, &mut above)?;
            if root {
                made.extend(produced);
            }
        }
    }
}

/// check_run fails for a run at a level of a tree whose new nodes' keys don't follow one another in the tree's order,
/// or which don't hold the entries its edits leave, which only a defect of the merge gives.
pub(crate) fn check_run(
    io: &mut Io,
    tree: Tree,
    level: u8,
    produced: &[Item],
    expected: i64,
    order: &KeyOrder,
) -> Result<()> {
    for pair in produced.windows(2) {
        if !order.compare(io, pair[0].key(), pair[1].key())?.is_lt() {
            return Err(Error::corrupt("a merge wrote a tree node whose keys don't follow the node before it"));
        }
    }
    let written: u64 = produced.iter().map(Item::weight).sum();
    if written as i64 != expected {
        let address = tree.address;
        return Err(Error::corrupt(format!(
            "a merge into tree {address} wrote {written} entries at level {level} where its edits leave {expected}"
        )));
    }
    Ok(())
}

/// run_edits adds the edits to the level above that a run makes, which passed old nodes, named by their last keys, and
/// wrote new ones: none when it wrote the old nodes again, and otherwise a deletion of each old node's key and the new
/// node for each new node's key.
pub(crate) fn run_edits(
    io: &mut Io,
    consumed: &[(Vec<u8>, Tree)],
    produced: &[Item],
    order: &KeyOrder,
    above: &mut LevelEdits,
) -> Result<()> {
    let unchanged = consumed.len() == produced.len()
        && consumed.iter().zip(produced).all(|((_, a), p)| matches!(p, Item::Child { tree, .. } if tree == a));
    if unchanged {
        return Ok(());
    }
    let (mut gone, mut new) = (consumed.iter().peekable(), produced.iter().peekable());
    loop {
        let next = match (gone.peek(), new.peek()) {
            (None, None) => return Ok(()),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (Some((key, _)), Some(item)) => order.compare(io, key, item.key())?,
        };
        if next.is_le() {
            let (key, _) = gone.next().unwrap();
            if next.is_lt() {
                above.push((key.clone(), None));
            }
        }
        if next.is_ge() {
            let item = new.next().unwrap();
            above.push((item.key().to_vec(), Some(item.clone())));
        }
    }
}

#[cfg(test)]
thread_local! {
    /// SKIP_OLD makes a merger pass the next old item without taking it, the bug a run's counts catch.
    static SKIP_OLD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// skip_old reports whether a merger is to pass the next old item without taking it, which only tests ask for.
#[cfg(test)]
fn skip_old() -> bool {
    SKIP_OLD.with(|skip| skip.replace(false))
}

/// skip_old reports whether a merger is to pass the next old item without taking it, which only tests ask for.
#[cfg(not(test))]
fn skip_old() -> bool {
    false
}

/// old_weight returns how many leaf entries the item a cursor at the level is at stands for.
fn old_weight(cursor: &Cursor, level: u8) -> u64 {
    match level {
        0 => 1,
        _ => cursor.node().subtree(cursor.index()),
    }
}

/// old_item returns the entry a cursor at the level is at, with its node's stamps.
fn old_item(cursor: &Cursor, level: u8, stamps: &Arc<Stamps>) -> Result<Item> {
    if level == 0 {
        return Ok(Item::Old { node: cursor.node().clone(), index: cursor.index(), stamps: stamps.clone() });
    }
    let node = cursor.node();
    let i = cursor.index();
    let summary = node.summary(i).map(<[u8]>::to_vec);
    let max_tuple = crate::subtree_max(stamps, i)?;
    Ok(Item::Child { key: node.key(i).to_vec(), tree: cursor.child_tree(), count: node.subtree(i), max_tuple, summary })
}

/// node_stamps returns the stamps of a cursor's node: a leaf's row stamps, or an internal node's subtrees' highest
/// tuple ids.
fn node_stamps(io: &mut Io, store: &(impl NodeStore + ?Sized), cursor: &Cursor) -> Result<Arc<Stamps>> {
    if !cursor.is_valid() {
        return Ok(Arc::default());
    }
    cached_stamps(io, store, cursor.node_tree())
}

/// new_root returns the tree whose root level, at the level, now has the nodes. It reads no leaf, since the leaves of
/// a parallel fold are in stores the first can't read until they finish.
fn new_root(
    io: &mut Io,
    store: &mut (impl NodeStore + ?Sized),
    target: u32,
    level: u8,
    nodes: Vec<Item>,
    shape: &Shape,
) -> Result<Tree> {
    let mut tree = match nodes.len() {
        0 => return Builder::shaped(store, target, shape).finish_tree(io),
        1 => match &nodes[0] {
            Item::Child { tree, .. } => *tree,
            Item::Leaf(_) | Item::Old { .. } => unreachable!("a level above the leaves makes internal items"),
        },
        _ => {
            let mut builder = Builder::at_level(store, target, level + 1, shape);
            for node in nodes {
                builder.push(io, level as usize + 1, node)?;
            }
            return builder.finish_tree(io);
        }
    };
    loop {
        let node = store.read(io, &tree.address, tree.locator)?;
        if node.is_leaf() || node.len() != 1 {
            return Ok(tree);
        }
        tree = node.child_tree(0);
        if node.level() == 1 {
            return Ok(tree);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MemoryStore;

    #[test]
    fn a_merge_that_drops_an_old_entry_fails_instead_of_writing_the_tree() {
        let io = &mut Io::testing();
        let mut store = MemoryStore::new();
        let key = |n: u32| format!("key{n:06}").into_bytes();
        let mut builder = Builder::new(&mut store, 128);
        for n in 0..2000 {
            builder.add(io, Entry::new(key(n), b"value".to_vec())).unwrap();
        }
        let tree = builder.finish(io).unwrap().as_ref();
        let edits = vec![Edit::Put(Entry::new(key(1000), b"changed".to_vec()))];
        let _ = mutate(io, &mut store, tree, 128, edits.clone(), &Shape::default()).unwrap();
        SKIP_OLD.with(|skip| skip.set(true));
        let err = mutate(io, &mut store, tree, 128, edits, &Shape::default()).unwrap_err();
        assert!(err.to_string().contains("where its edits leave"), "{err}");
    }
}
