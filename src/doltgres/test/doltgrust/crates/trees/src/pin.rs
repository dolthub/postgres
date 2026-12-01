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

//! Pin scopes, through which tree code reads nodes. A scope lends references to nodes that cannot outlive it, so a
//! lookup takes no counted reference per level: nodes are borrowed from the buffer pool under the scope's epoch guard,
//! or held by the scope when read from elsewhere, until it ends. Only this module decides how nodes are kept alive.

use std::sync::Arc;

use chunks::io::IO_RELATION;
use chunks::{AddressState, Result, Stamps};
use elsa::{FrozenMap, FrozenVec};
use scc::Guard;

use crate::usage::count_hit;
use crate::{Cursor, Node, NodeStore, Tree, cached_stamps};
use chunks::thread::Io;

/// Pin is a scope in which tree code reads nodes from a store.
pub struct Pin<'s> {
    store: &'s (dyn NodeStore + 's),
    /// The internal nodes the scope read from elsewhere than the buffer pool, by the tree name that named each.
    nodes: FrozenMap<Tree, Arc<Node>, AddressState>,
    held: FrozenVec<Arc<Node>>,
    /// Keeps the nodes borrowed from the store's buffer pool from being freed until the scope ends.
    guard: Guard,
}

/// pin runs a function in a scope that reads nodes from the store.
pub fn pin<R>(store: &(dyn NodeStore + '_), f: impl FnOnce(&Pin<'_>) -> R) -> R {
    f(&Pin { store, nodes: FrozenMap::default(), held: FrozenVec::new(), guard: Guard::new() })
}

/// WALK_BATCH is how many entries `walk` reads in one scope.
const WALK_BATCH: usize = 4096;

/// walk runs a function on each entry from a cursor's on, moving the cursor past it, until the function returns true,
/// and returns whether it did. It reads a batch of entries a scope at a time, so that no scope holds the leaves it read
/// from outside the buffer pool, or keeps every thread's freed nodes from being reclaimed, for a whole tree.
pub fn walk(
    io: &mut Io,
    store: &(dyn NodeStore + '_),
    cursor: &mut Cursor,
    mut f: impl FnMut(&mut Io, &Pin<'_>, &Cursor) -> Result<bool>,
) -> Result<bool> {
    loop {
        let stopped = pin(store, |pin| {
            for _ in 0..WALK_BATCH {
                if !cursor.is_valid() {
                    return Ok(Some(false));
                }
                if f(io, pin, cursor)? {
                    return Ok(Some(true));
                }
                cursor.next(io, pin)?;
            }
            Ok(None)
        })?;
        if let Some(stopped) = stopped {
            return Ok(stopped);
        }
    }
}

impl Pin<'_> {
    /// node returns the node a tree name names.
    pub fn node(&self, io: &mut Io, tree: impl crate::Named) -> Result<&Node> {
        let tree = crate::store::name(&tree);
        let object = self.store.pool().map_or(IO_RELATION, |(pool, _)| pool.object());
        if let Some(node) = self.store.pool().and_then(|(pool, packs)| pool.peek(packs, &tree, &self.guard)) {
            count_hit(object);
            return Ok(node);
        }
        if let Some(node) = self.nodes.get(&tree) {
            count_hit(object);
            return Ok(node);
        }
        let node = self.store.read(io, &tree.address, tree.locator)?;
        if node.is_leaf() {
            return Ok(self.held.push_get(node));
        }
        Ok(self.nodes.insert(tree, node))
    }

    /// shared returns a counted reference to the node a tree name names, for a holder that outlives the scope.
    pub fn shared(&self, io: &mut Io, tree: impl crate::Named) -> Result<Arc<Node>> {
        let tree = crate::store::name(&tree);
        match self.nodes.map_get(&tree, Arc::clone) {
            Some(node) => Ok(node),
            None => self.store.read(io, &tree.address, tree.locator),
        }
    }

    /// prefetch tells the store that the node a tree name names will be read soon.
    pub fn prefetch(&self, io: &mut Io, tree: impl crate::Named) {
        let tree = crate::store::name(&tree);
        if self.nodes.get(&tree).is_none() {
            self.store.prefetch(io, tree);
        }
    }

    /// stamps returns the row stamps of the leaf a tree name names, which the pool keeps with the node while it has
    /// it.
    pub fn stamps(&self, io: &mut Io, tree: impl crate::Named) -> Result<Arc<Stamps>> {
        let tree = crate::store::name(&tree);
        cached_stamps(io, self.store, tree)
    }
}
