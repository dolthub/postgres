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

//! Tree names a stored value may hold (I4, I4a): a root a branded writer wrote and published, still a root until a
//! durable name names it, or a name read back from storage.

use std::marker::PhantomData;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use chunks::{Address, Locator};

use crate::{Fresh, Id, Named, Tree, TreeRef};

/// RepoId names the repository whose packs a name's chunks are in: the id of its open packs, which a reopen of the
/// repository changes, or one `unique` made.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RepoId {
    memory: bool,
    id: u64,
}

impl RepoId {
    /// of returns the id of the repository whose packs these are.
    pub fn of(packs: &chunks::Packs) -> RepoId {
        RepoId { memory: false, id: packs.id() }
    }

    /// unique returns an id no repository's packs have, for a store whose names never reach a repository's doors: a
    /// memory store, or a check of a repository's files that opens none of it.
    pub fn unique() -> RepoId {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        RepoId { memory: true, id: NEXT.fetch_add(1, Ordering::Relaxed) }
    }

    /// accept refuses, at a door of this repository, a name bound to another one, the one comparison every door that
    /// installs a name makes.
    pub fn accept(&self, name: &Published, door: &str) -> chunks::Result<()> {
        chunks::invariant!(name.repo == *self, "a name of another repository reached {door}");
        Ok(())
    }
}

/// Held is a root a branded writer wrote, registered with its packs as unpublished while the writer still writes it,
/// which only that writer's `publish` publishes (I4, I4a).
pub struct Held<'id> {
    pub(crate) root: Fresh<Id<'id>>,
    pub(crate) pin: chunks::Pin,
    pub(crate) repo: RepoId,
}

impl Held<'_> {
    /// as_ref returns the root's name, to build further chunks with or read it back.
    pub fn as_ref(&self) -> TreeRef {
        self.root.as_ref()
    }
}

/// Finished proves a branded writer finished, the packs that hold the roots it held added, which only its `publish`
/// makes, for the roots it held alone.
pub struct Finished<'id> {
    brand: PhantomData<Id<'id>>,
}

impl Finished<'_> {
    /// new returns the proof within this crate, once the writer finished.
    pub(crate) fn new() -> Self {
        Finished { brand: PhantomData }
    }
}

/// Holding is what holds a branded writer's roots, which the writer's `publish` publishes once it finished.
pub trait Holding<'id> {
    /// Published is what it holds once published.
    type Published;

    /// published returns the roots it holds as published, given the proof that their writer finished.
    fn published(self, finished: &Finished<'id>) -> Self::Published;
}

impl<'id> Holding<'id> for Held<'id> {
    type Published = Published;

    fn published(self, _: &Finished<'id>) -> Published {
        let (address, locator) = self.root.parts();
        Published { address, locator, pin: Some(Arc::new(self.pin)), repo: self.repo }
    }
}

impl<'id, H: Holding<'id>> Holding<'id> for Option<H> {
    type Published = Option<H::Published>;

    fn published(self, finished: &Finished<'id>) -> Option<H::Published> {
        self.map(|held| held.published(finished))
    }
}

impl<'id, H: Holding<'id>> Holding<'id> for Vec<H> {
    type Published = Vec<H::Published>;

    fn published(self, finished: &Finished<'id>) -> Vec<H::Published> {
        self.into_iter().map(|held| held.published(finished)).collect()
    }
}

impl<'id, H: Holding<'id>, const N: usize> Holding<'id> for [H; N] {
    type Published = [H::Published; N];

    fn published(self, finished: &Finished<'id>) -> [H::Published; N] {
        self.map(|held| held.published(finished))
    }
}

impl<'id, A: Holding<'id>, B: Holding<'id>> Holding<'id> for (A, B) {
    type Published = (A::Published, B::Published);

    fn published(self, finished: &Finished<'id>) -> Self::Published {
        (self.0.published(finished), self.1.published(finished))
    }
}

/// Published is a tree name a ref record, a row value, a tree's root, or the index registry may store: one a branded
/// writer wrote and published, carrying the registration that keeps it a root until something durable names it, a name
/// decoded from such a root, carrying the same registration, or one read back from storage, which carries none. It
/// never becomes a `Tree`, so no name a writer just wrote leaves it without its registration.
#[derive(Clone)]
pub struct Published {
    address: Address,
    locator: Locator,
    pin: Option<Arc<chunks::Pin>>,
    /// The repository the name entered from, whose doors alone take it.
    repo: RepoId,
}

impl Published {
    /// address returns the address of the tree's root node.
    pub fn address(&self) -> Address {
        self.address
    }

    /// decoded returns a name stored bytes give where no published name leads to them, for the entry points of
    /// stored records alone (a ref, a graph or alias lookup, the WAL, the manifest), which clippy's
    /// `disallowed-methods` allows it in.
    pub fn decoded(repo: RepoId, address: Address, locator: Locator) -> Published {
        Published { address, locator, pin: None, repo }
    }

    /// repo returns the repository the name entered from.
    pub fn repo(&self) -> RepoId {
        self.repo
    }

    /// child returns the name of a tree a record read through this one names, carrying its registration, so that a
    /// tree a just-published root names stays a root while any name decoded from it lives (I4), for the decoders of
    /// records alone, which clippy's `disallowed-methods` allows it in.
    pub fn child(&self, address: Address, locator: Locator) -> Published {
        Published { address, locator, pin: self.pin.clone(), repo: self.repo }
    }

    /// base returns the name as a tree's base, for the doors that install a published root as one or read the
    /// manifest's bases, which a collection captures as every branch's bases (I1c), and which clippy's
    /// `disallowed-methods` allows it in.
    pub fn base(&self) -> Tree {
        Tree::at(self.address, self.locator)
    }

    /// as_ref returns the name to build further chunks with.
    pub fn as_ref(&self) -> TreeRef {
        TreeRef::of(Tree::at(self.address, self.locator))
    }
}

impl std::fmt::Debug for Published {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.address)
    }
}

impl std::fmt::Display for Published {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.address.fmt(f)
    }
}

impl Named for Published {
    fn parts(&self) -> (Address, Locator) {
        (self.address, self.locator)
    }
}

impl PartialEq for Published {
    fn eq(&self, other: &Published) -> bool {
        self.parts() == other.parts()
    }
}

impl Eq for Published {}

impl std::hash::Hash for Published {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.parts().hash(state);
    }
}
