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

//! Cursors: a position in a tree at one level, held as the path from the root down to it. Only the cursor's own node is
//! held between moves. The nodes above are named by their addresses and read again through a pin scope when a move
//! climbs into them.

use std::sync::Arc;

use chunks::{Locator, Result, Stamp, Stamps};

use crate::{KeyOrder, Node, Pin, Tree};
use chunks::thread::Io;

/// DEFAULT_READ_AHEAD is how many leaves past the one a forward move enters are requested ahead of being read unless a
/// cursor is told otherwise, Postgres' default `effective_io_concurrency`.
pub const DEFAULT_READ_AHEAD: usize = 16;

/// Frame is one node on a cursor's path: where it was stored, the position in it, its entry count, and its level.
#[derive(Clone, Copy, Debug)]
struct Frame {
    tree: Tree,
    idx: usize,
    len: usize,
    level: u8,
}

impl Frame {
    /// of returns the frame of a node at a position.
    fn of(node: &Node, tree: Tree, idx: usize) -> Frame {
        Frame { tree, idx, len: node.len(), level: node.level() }
    }
}

/// Cursor is a position at one level of a tree. It is valid while it is at an entry, and invalid once it has moved
/// past either end.
#[derive(Clone, Debug)]
pub struct Cursor {
    /// The path from the root down, the cursor's own node last.
    path: Vec<Frame>,
    /// The cursor's own node, once a seek has reached it.
    node: Option<Arc<Node>>,
    valid: bool,
    /// How many leaves past the one a forward move enters are requested ahead of being read.
    read_ahead: usize,
}

impl Cursor {
    /// start returns a cursor at the root of a tree, before it descends.
    fn start(io: &mut Io, pin: &Pin, tree: Tree) -> Result<Cursor> {
        let path = vec![Frame::of(pin.node(io, tree)?, tree, 0)];
        Ok(Cursor { path, node: None, valid: false, read_ahead: DEFAULT_READ_AHEAD })
    }

    /// descend extends the path from its last node down to the level, choosing each child with the function of the
    /// node, and then positions in the level's node with the other function. When `chosen` is set, the last node's
    /// position is kept as it is.
    fn descend(
        &mut self,
        io: &mut Io,
        pin: &Pin,
        level: u8,
        choose: &dyn Fn(&mut Io, &Node) -> Result<usize>,
        place: &dyn Fn(&mut Io, &Node) -> Result<usize>,
        mut chosen: bool,
    ) -> Result<()> {
        loop {
            let last = self.path.len() - 1;
            let frame = self.path[last];
            let node = pin.node(io, frame.tree)?;
            if frame.level == level {
                if !chosen {
                    self.path[last].idx = place(io, node)?;
                }
                self.valid = self.path[last].idx < frame.len;
                if self.node.as_ref().is_none_or(|n| n.address() != frame.tree.address) {
                    self.node = Some(pin.shared(io, frame.tree)?);
                }
                return Ok(());
            }
            if !chosen {
                self.path[last].idx = choose(io, node)?;
            }
            chosen = false;
            let idx = self.path[last].idx;
            let child = node.child_tree(idx);
            self.path.push(Frame::of(pin.node(io, child)?, child, 0));
        }
    }

    /// seek returns a leaf cursor at the first entry whose key is not below the key.
    pub fn seek(io: &mut Io, pin: &Pin, tree: impl crate::Named, key: &[u8], order: &KeyOrder) -> Result<Cursor> {
        let tree = crate::store::name(&tree);
        Cursor::seek_to(io, pin, tree, key, false, order)
    }

    /// seek_past returns a leaf cursor at the first entry whose key is above the key, reading no leaf that ends at the
    /// key.
    pub fn seek_past(io: &mut Io, pin: &Pin, tree: impl crate::Named, key: &[u8], order: &KeyOrder) -> Result<Cursor> {
        let tree = crate::store::name(&tree);
        Cursor::seek_to(io, pin, tree, key, true, order)
    }

    /// seek_to returns a leaf cursor at the first entry whose key is not below the key, or above it when `past`.
    fn seek_to(io: &mut Io, pin: &Pin, tree: Tree, key: &[u8], past: bool, order: &KeyOrder) -> Result<Cursor> {
        let mut cursor = Cursor::start(io, pin, tree)?;
        let search =
            |io: &mut Io, n: &Node| if past { n.search_past(io, key, order) } else { n.search(io, key, order) };
        let choose = |io: &mut Io, n: &Node| Ok(search(io, n)?.min(n.len().saturating_sub(1)));
        cursor.descend(io, pin, 0, &choose, &search, false)?;
        Ok(cursor)
    }

    /// seek_node returns a cursor at the first entry of the node at the level that holds the key, or would hold it.
    pub fn seek_node(
        io: &mut Io,
        pin: &Pin,
        tree: impl crate::Named,
        key: &[u8],
        level: u8,
        order: &KeyOrder,
    ) -> Result<Cursor> {
        let tree = crate::store::name(&tree);
        let mut cursor = Cursor::start(io, pin, tree)?;
        let choose = |io: &mut Io, n: &Node| Ok(n.search(io, key, order)?.min(n.len().saturating_sub(1)));
        let level = level.min(cursor.path[0].level);
        cursor.descend(io, pin, level, &choose, &|_, _| Ok(0), false)?;
        Ok(cursor)
    }

    /// first returns a leaf cursor at the tree's first entry.
    pub fn first(io: &mut Io, pin: &Pin, tree: impl crate::Named) -> Result<Cursor> {
        let tree = crate::store::name(&tree);
        Cursor::first_with_read_ahead(io, pin, tree, DEFAULT_READ_AHEAD)
    }

    /// first_with_read_ahead is `first` with the number of leaves its forward moves request ahead.
    pub fn first_with_read_ahead(io: &mut Io, pin: &Pin, tree: impl crate::Named, leaves: usize) -> Result<Cursor> {
        let tree = crate::store::name(&tree);
        let mut cursor = Cursor::start(io, pin, tree)?;
        cursor.read_ahead = leaves;
        cursor.descend(io, pin, 0, &|_, _| Ok(0), &|_, _| Ok(0), false)?;
        cursor.read_ahead(io, pin, 1..=leaves)?;
        Ok(cursor)
    }

    /// set_read_ahead sets how many leaves past the one a forward move enters are requested ahead of being read, as
    /// `effective_io_concurrency` and `maintenance_io_concurrency` do, none for 0.
    pub fn set_read_ahead(&mut self, leaves: usize) {
        self.read_ahead = leaves;
    }

    /// read_ahead requests the leaves at the offsets past the one the cursor is in, within its parent.
    fn read_ahead(&self, io: &mut Io, pin: &Pin, offsets: std::ops::RangeInclusive<usize>) -> Result<()> {
        let Some(parent) = self.path.len().checked_sub(2).map(|d| self.path[d]) else { return Ok(()) };
        if parent.level != 1 {
            return Ok(());
        }
        let node = pin.node(io, parent.tree)?;
        for i in offsets.map(|o| parent.idx + o).take_while(|&i| i < parent.len) {
            pin.prefetch(io, node.child_tree(i));
        }
        Ok(())
    }

    /// last returns a leaf cursor at the tree's last entry.
    pub fn last(io: &mut Io, pin: &Pin, tree: impl crate::Named) -> Result<Cursor> {
        let tree = crate::store::name(&tree);
        let mut cursor = Cursor::start(io, pin, tree)?;
        let end = |_: &mut Io, n: &Node| Ok(n.len().saturating_sub(1));
        cursor.descend(io, pin, 0, &end, &end, false)?;
        Ok(cursor)
    }

    /// at_ordinal returns a leaf cursor at the entry with the position in key order, counting from zero.
    pub fn at_ordinal(io: &mut Io, pin: &Pin, tree: impl crate::Named, ordinal: u64) -> Result<Cursor> {
        let tree = crate::store::name(&tree);
        let mut cursor = Cursor::start(io, pin, tree)?;
        let mut rest = ordinal;
        loop {
            let last = cursor.path.len() - 1;
            let frame = cursor.path[last];
            let node = pin.node(io, frame.tree)?;
            if node.is_leaf() {
                cursor.path[last].idx = rest.min(node.len() as u64) as usize;
                cursor.valid = cursor.path[last].idx < node.len();
                cursor.node = Some(pin.shared(io, frame.tree)?);
                return Ok(cursor);
            }
            let idx = (0..node.len()).find(|&i| node.before(i + 1) > rest).unwrap_or(node.len().saturating_sub(1));
            rest -= node.before(idx).min(rest);
            cursor.path[last].idx = idx;
            let child = node.child_tree(idx);
            cursor.path.push(Frame::of(pin.node(io, child)?, child, 0));
        }
    }

    /// is_valid reports whether the cursor is at an entry.
    pub fn is_valid(&self) -> bool {
        self.valid
    }

    /// bottom returns the cursor's own frame.
    fn bottom(&self) -> &Frame {
        self.path.last().unwrap()
    }

    /// node returns the node the cursor is in.
    pub fn node(&self) -> &Arc<Node> {
        self.node.as_ref().expect("a cursor reaches its node when it is made")
    }

    /// node_tree returns the name of the node the cursor is in.
    pub fn node_tree(&self) -> Tree {
        self.bottom().tree
    }

    /// index returns the cursor's position in its node.
    pub fn index(&self) -> usize {
        self.bottom().idx
    }

    /// key returns the key of the entry the cursor is at.
    pub fn key(&self) -> &[u8] {
        self.node().key(self.index())
    }

    /// value returns the value of the leaf entry the cursor is at.
    pub fn value(&self) -> &[u8] {
        self.node().value(self.index())
    }

    /// child_tree returns the name of the child of the internal entry the cursor is at.
    pub fn child_tree(&self) -> Tree {
        let (node, i) = (self.node(), self.index());
        node.child_tree(i)
    }

    /// stamps returns the row stamps of the leaf entry the cursor is at, one for each copy of a row it counts, which
    /// reads the leaf's stamps.
    pub fn stamps(&self, io: &mut Io, pin: &Pin) -> Result<Vec<Stamp>> {
        Ok(pin.stamps(io, self.node_tree())?.entry(self.index()))
    }

    /// at_node_end reports whether the cursor is at its node's last entry.
    pub fn at_node_end(&self) -> bool {
        self.index() + 1 == self.bottom().len
    }

    /// depth_of returns the position on the path of the node at the level, if the path reaches that level.
    fn depth_of(&self, level: u8) -> Option<usize> {
        let (top, bottom) = (self.path[0].level, self.bottom().level);
        (level >= bottom && level <= top).then(|| (top - level) as usize)
    }

    /// tree_at returns the name of the node on the cursor's path at the level.
    pub fn tree_at(&self, level: u8) -> Option<Tree> {
        self.depth_of(level).map(|d| self.path[d].tree)
    }

    /// starts_node reports whether the cursor is at the first entry under the node on its path at the level.
    pub fn starts_node(&self, level: u8) -> bool {
        self.depth_of(level).is_some_and(|d| self.path[d..].iter().all(|f| f.idx == 0))
    }

    /// ordinal returns the position of the leaf entry the cursor is at, in key order.
    pub fn ordinal(&self, io: &mut Io, pin: &Pin) -> Result<u64> {
        let mut ordinal = 0;
        for frame in &self.path {
            ordinal += match frame.level {
                0 => frame.idx as u64,
                _ => pin.node(io, frame.tree)?.before(frame.idx),
            };
        }
        Ok(ordinal)
    }

    /// next_in_node moves to the next entry within the cursor's node and reports whether it did, false at the node's
    /// end or on an invalid cursor.
    pub fn next_in_node(&mut self) -> bool {
        let valid = self.valid;
        let frame = self.path.last_mut().expect("a cursor's path holds its node");
        if valid && frame.idx + 1 < frame.len {
            frame.idx += 1;
            return true;
        }
        false
    }

    /// prev_in_node moves to the previous entry within the cursor's node and reports whether it did, false at the
    /// node's start or on an invalid cursor.
    pub fn prev_in_node(&mut self) -> bool {
        let valid = self.valid;
        let frame = self.path.last_mut().expect("a cursor's path holds its node");
        if valid && frame.idx > 0 {
            frame.idx -= 1;
            return true;
        }
        false
    }

    /// next moves to the next entry at the cursor's level.
    pub fn next(&mut self, io: &mut Io, pin: &Pin) -> Result<()> {
        if !self.valid || self.next_in_node() {
            return Ok(());
        }
        let last = self.path.len() - 1;
        self.advance_at(io, pin, last)?;
        if self.valid && self.read_ahead > 0 {
            self.read_ahead(io, pin, self.read_ahead..=self.read_ahead)?;
        }
        Ok(())
    }

    /// advance_to moves the cursor forward to the first entry at its level whose key is not below the key, climbing
    /// only as far as the nodes on its path end before the key and descending from there as `seek` does. A key at or
    /// before the cursor's leaves it where it is.
    pub fn advance_to(&mut self, io: &mut Io, pin: &Pin, key: &[u8], order: &KeyOrder) -> Result<()> {
        if !self.valid || order.compare(io, self.key(), key)?.is_ge() {
            return Ok(());
        }
        let bottom = self.path.len() - 1;
        let frame = self.path[bottom];
        if let Some(node) = &self.node
            && order.compare(io, node.key(frame.len - 1), key)?.is_ge()
        {
            self.path[bottom].idx = node.search_from(io, key, order, frame.idx + 1)?;
            return Ok(());
        }
        let level = self.bottom().level;
        let mut depth = bottom;
        loop {
            let frame = self.path[depth];
            let node = pin.node(io, frame.tree)?;
            if order.compare(io, node.key(frame.len - 1), key)?.is_ge() {
                self.path[depth].idx = node.search(io, key, order)?;
                break;
            }
            if depth == 0 {
                self.valid = false;
                return Ok(());
            }
            depth -= 1;
        }
        self.path.truncate(depth + 1);
        let choose = |io: &mut Io, n: &Node| Ok(n.search(io, key, order)?.min(n.len().saturating_sub(1)));
        self.descend(io, pin, level, &choose, &|io, n| n.search(io, key, order), true)
    }

    /// advance_to_node moves the cursor forward to the first entry of the node at its level that holds the key, or would
    /// hold it, as `seek_node` finds it, climbing only as far as the nodes on its path end before the key. A key its own
    /// node holds leaves the cursor where it is.
    pub fn advance_to_node(&mut self, io: &mut Io, pin: &Pin, key: &[u8], order: &KeyOrder) -> Result<()> {
        let bottom = self.path.len() - 1;
        let mut depth = bottom;
        loop {
            let frame = self.path[depth];
            let node = pin.node(io, frame.tree)?;
            if depth == 0 || order.compare(io, node.key(frame.len - 1), key)?.is_ge() {
                if depth == bottom {
                    return Ok(());
                }
                self.path[depth].idx = node.search(io, key, order)?.min(frame.len - 1);
                break;
            }
            depth -= 1;
        }
        let level = self.bottom().level;
        self.path.truncate(depth + 1);
        let choose = |io: &mut Io, n: &Node| Ok(n.search(io, key, order)?.min(n.len().saturating_sub(1)));
        self.descend(io, pin, level, &choose, &|_, _| Ok(0), true)
    }

    /// skip_node moves to the first entry after the node on the cursor's path at the level.
    pub fn skip_node(&mut self, io: &mut Io, pin: &Pin, level: u8) -> Result<()> {
        match self.depth_of(level) {
            Some(0) => self.valid = false,
            Some(depth) if self.valid => self.advance_at(io, pin, depth - 1)?,
            _ => {}
        }
        Ok(())
    }

    /// advance_at moves the frame at the depth to its next entry, climbing past the ends of nodes, and then back down
    /// to the first entry under it at the cursor's level.
    fn advance_at(&mut self, io: &mut Io, pin: &Pin, depth: usize) -> Result<()> {
        let level = self.bottom().level;
        let mut depth = depth;
        loop {
            let frame = &mut self.path[depth];
            frame.idx += 1;
            if frame.idx < frame.len {
                break;
            }
            if depth == 0 {
                self.valid = false;
                return Ok(());
            }
            depth -= 1;
        }
        self.path.truncate(depth + 1);
        self.descend(io, pin, level, &|_, _| Ok(0), &|_, _| Ok(0), true)
    }

    /// prev moves to the previous entry at the cursor's level.
    pub fn prev(&mut self, io: &mut Io, pin: &Pin) -> Result<()> {
        if !self.valid || self.prev_in_node() {
            return Ok(());
        }
        let level = self.bottom().level;
        let mut depth = self.path.len() - 1;
        loop {
            let frame = &mut self.path[depth];
            if frame.idx > 0 {
                frame.idx -= 1;
                break;
            }
            if depth == 0 {
                self.valid = false;
                return Ok(());
            }
            depth -= 1;
        }
        if depth == self.path.len() - 1 {
            return Ok(());
        }
        self.path.truncate(depth + 1);
        let end = |_: &mut Io, n: &Node| Ok(n.len().saturating_sub(1));
        self.descend(io, pin, level, &end, &end, true)
    }

    /// locator returns where the node the cursor is in was stored.
    pub fn locator(&self) -> Locator {
        self.bottom().tree.locator
    }
}

/// LeafStamps keeps the row stamps of the leaf a walk last read them in, so that a walk over a tree's entries reads each
/// leaf's stamps once rather than once for each of its entries.
#[derive(Default)]
pub struct LeafStamps(Option<(Tree, Arc<Stamps>)>);

impl LeafStamps {
    /// of returns the row stamps of the leaf entry a cursor is at, as `Cursor::stamps` does.
    pub fn of(&mut self, io: &mut Io, pin: &Pin, cursor: &Cursor) -> Result<Vec<Stamp>> {
        let node = cursor.node_tree();
        let (_, stamps) = match self.0.take() {
            Some((at, stamps)) if at == node => self.0.insert((at, stamps)),
            _ => self.0.insert((node, pin.stamps(io, node)?)),
        };
        Ok(stamps.entry(cursor.index()))
    }
}
