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

//! Diffs between two trees, which skip every subtree the two share, so their cost follows the size of the change, and
//! the three-way walk of the keys two trees changed from their base.

use std::cmp::Ordering;

use chunks::{Locator, Result};

use crate::cursor::Cursor;
use crate::{KeyOrder, NodeStore, Pin, pin};
use chunks::thread::Io;

/// Change is one difference between two trees' leaf entries, with the addresses of the new value's out-of-line chunks
/// when there is a new value, and of the old value's in `from_addresses` when there is an old one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change<'a> {
    Added {
        key: &'a [u8],
        to: &'a [u8],
        addresses: Vec<(u32, Locator)>,
    },
    Removed {
        key: &'a [u8],
        from: &'a [u8],
        from_addresses: Vec<(u32, Locator)>,
    },
    Modified {
        key: &'a [u8],
        from: &'a [u8],
        from_addresses: Vec<(u32, Locator)>,
        to: &'a [u8],
        addresses: Vec<(u32, Locator)>,
    },
}

impl<'a> Change<'a> {
    /// key returns the key the change is to.
    pub fn key(&self) -> &'a [u8] {
        match self {
            Change::Added { key, .. } | Change::Removed { key, .. } | Change::Modified { key, .. } => key,
        }
    }

    /// from returns the value before the change, none for an addition.
    pub fn from(&self) -> Option<&'a [u8]> {
        match self {
            Change::Added { .. } => None,
            Change::Removed { from, .. } | Change::Modified { from, .. } => Some(from),
        }
    }

    /// to returns the value after the change, none for a removal.
    pub fn to(&self) -> Option<&'a [u8]> {
        match self {
            Change::Removed { .. } => None,
            Change::Added { to, .. } | Change::Modified { to, .. } => Some(to),
        }
    }
}

/// diff calls the function with each change from one tree to the other, in the trees' key order, until it returns
/// false.
pub fn diff(
    io: &mut Io,
    store: &(impl NodeStore + ?Sized),
    from: impl crate::Named,
    to: impl crate::Named,
    order: &KeyOrder,
    mut f: impl FnMut(&mut Io, Change) -> Result<bool>,
) -> Result<()> {
    let from = crate::store::name(&from);
    let to = crate::store::name(&to);
    let mut cursor = DiffCursor::new(io, store, from, to, order)?;
    while let Some(change) = cursor.change() {
        if !f(io, change)? {
            return Ok(());
        }
        cursor.advance(io)?;
    }
    Ok(())
}

/// DiffCursor walks the changes from one tree to another in the trees' key order, one at a time, skipping every
/// subtree the two share.
pub struct DiffCursor<'s> {
    store: &'s (dyn NodeStore + 's),
    order: &'s KeyOrder,
    from: Cursor,
    to: Cursor,
    /// How the keys of the current change compare: `Less` for a removal, `Greater` for an addition, and `Equal` for a
    /// modification.
    at: Ordering,
}

impl<'s> DiffCursor<'s> {
    /// new returns a cursor at the first change from one tree to the other.
    pub fn new(
        io: &mut Io,
        store: &'s (impl NodeStore + ?Sized),
        from: impl crate::Named,
        to: impl crate::Named,
        order: &'s KeyOrder,
    ) -> Result<DiffCursor<'s>> {
        let from = crate::store::name(&from);
        let to = crate::store::name(&to);
        let store = store.as_dyn();
        let (from, to) =
            pin(store, |pin| Ok::<_, chunks::Error>((Cursor::first(io, pin, from)?, Cursor::first(io, pin, to)?)))?;
        let mut cursor = DiffCursor { store, order, from, to, at: Ordering::Equal };
        cursor.seek(io)?;
        Ok(cursor)
    }

    /// change returns the current change, none past the last.
    pub fn change(&self) -> Option<Change<'_>> {
        let (a, b) = (&self.from, &self.to);
        if !a.is_valid() && !b.is_valid() {
            return None;
        }
        Some(match self.at {
            Ordering::Less => {
                Change::Removed { key: a.key(), from: a.value(), from_addresses: a.node().value_addresses(a.index()) }
            }
            Ordering::Greater => {
                Change::Added { key: b.key(), to: b.value(), addresses: b.node().value_addresses(b.index()) }
            }
            Ordering::Equal => Change::Modified {
                key: a.key(),
                from: a.value(),
                from_addresses: a.node().value_addresses(a.index()),
                to: b.value(),
                addresses: b.node().value_addresses(b.index()),
            },
        })
    }

    /// advance moves to the next change.
    pub fn advance(&mut self, io: &mut Io) -> Result<()> {
        self.step(io)?;
        self.seek(io)
    }

    /// step moves the cursors past the entries of the current change.
    fn step(&mut self, io: &mut Io) -> Result<()> {
        if self.at.is_le() && self.from.is_valid() {
            pin(self.store, |pin| self.from.next(io, pin))?;
        }
        if self.at.is_ge() && self.to.is_valid() {
            pin(self.store, |pin| self.to.next(io, pin))?;
        }
        Ok(())
    }

    /// seek moves the cursors to the next entries that differ, past the subtrees the trees share and the entries they
    /// hold alike.
    fn seek(&mut self, io: &mut Io) -> Result<()> {
        while self.from.is_valid() || self.to.is_valid() {
            if self.from.is_valid()
                && self.to.is_valid()
                && pin(self.store, |pin| skip_shared(io, pin, &mut self.from, &mut self.to))?
            {
                continue;
            }
            self.at = match (self.from.is_valid(), self.to.is_valid()) {
                (true, true) => self.order.compare(io, self.from.key(), self.to.key())?,
                (true, false) => Ordering::Less,
                _ => Ordering::Greater,
            };
            if self.at.is_ne() || self.from.value() != self.to.value() {
                return Ok(());
            }
            self.step(io)?;
        }
        Ok(())
    }
}

/// ThreeWay is a key that one side or both changed from the base: each side's change from the base, none for a side
/// that keeps the base's entry.
pub struct ThreeWay<'a> {
    pub ours: Option<Change<'a>>,
    pub theirs: Option<Change<'a>>,
}

impl<'a> ThreeWay<'a> {
    /// key returns the key the sides changed.
    pub fn key(&self) -> &'a [u8] {
        self.ours.as_ref().or(self.theirs.as_ref()).map_or(&[], Change::key)
    }

    /// base returns the base's value, none when the base has no entry for the key.
    pub fn base(&self) -> Option<&'a [u8]> {
        self.ours.as_ref().or(self.theirs.as_ref()).and_then(Change::from)
    }

    /// ours returns our value, none when we have no entry for the key.
    pub fn ours(&self) -> Option<&'a [u8]> {
        self.ours.as_ref().map_or(self.base(), Change::to)
    }

    /// theirs returns their value, none when they have no entry for the key.
    pub fn theirs(&self) -> Option<&'a [u8]> {
        self.theirs.as_ref().map_or(self.base(), Change::to)
    }
}

/// ThreeWayCursor walks the keys that two trees changed from their base in the trees' key order, one at a time, from
/// the two diffs from the base, so its cost follows the size of the changes.
pub struct ThreeWayCursor<'s> {
    order: &'s KeyOrder,
    ours: DiffCursor<'s>,
    theirs: DiffCursor<'s>,
    /// How the keys of the two diffs' current changes compare, `Less` when only ours has one left and `Greater` when
    /// only theirs has.
    at: Ordering,
}

impl<'s> ThreeWayCursor<'s> {
    /// new returns a cursor at the first key that ours or theirs changed from the base.
    pub fn new(
        io: &mut Io,
        store: &'s (impl NodeStore + ?Sized),
        base: impl crate::Named,
        ours: impl crate::Named,
        theirs: impl crate::Named,
        order: &'s KeyOrder,
    ) -> Result<ThreeWayCursor<'s>> {
        let base = crate::store::name(&base);
        let ours = crate::store::name(&ours);
        let theirs = crate::store::name(&theirs);
        let ours = DiffCursor::new(io, store, base, ours, order)?;
        let theirs = DiffCursor::new(io, store, base, theirs, order)?;
        let mut cursor = ThreeWayCursor { order, ours, theirs, at: Ordering::Equal };
        cursor.compare(io)?;
        Ok(cursor)
    }

    /// change returns the current key's changes, none past the last.
    pub fn change(&self) -> Option<ThreeWay<'_>> {
        let (ours, theirs) = (self.ours.change(), self.theirs.change());
        match self.at {
            _ if ours.is_none() && theirs.is_none() => None,
            Ordering::Less => Some(ThreeWay { ours, theirs: None }),
            Ordering::Greater => Some(ThreeWay { ours: None, theirs }),
            Ordering::Equal => Some(ThreeWay { ours, theirs }),
        }
    }

    /// advance moves to the next key either side changed.
    pub fn advance(&mut self, io: &mut Io) -> Result<()> {
        if self.at.is_le() && self.ours.change().is_some() {
            self.ours.advance(io)?;
        }
        if self.at.is_ge() && self.theirs.change().is_some() {
            self.theirs.advance(io)?;
        }
        self.compare(io)
    }

    /// compare sets how the keys of the two diffs' current changes compare.
    fn compare(&mut self, io: &mut Io) -> Result<()> {
        self.at = match (self.ours.change(), self.theirs.change()) {
            (Some(ours), Some(theirs)) => self.order.compare(io, ours.key(), theirs.key())?,
            (Some(_), None) => Ordering::Less,
            _ => Ordering::Greater,
        };
        Ok(())
    }
}

/// skip_shared moves both cursors past the highest node they both start and that the two trees share, and reports
/// whether it moved them.
fn skip_shared(io: &mut Io, pin: &Pin, a: &mut Cursor, b: &mut Cursor) -> Result<bool> {
    if a.index() != 0 || b.index() != 0 {
        return Ok(false);
    }
    let mut level = 0u8;
    let mut shared = None;
    while a.starts_node(level) && b.starts_node(level) {
        let (x, y) = (a.tree_at(level).unwrap(), b.tree_at(level).unwrap());
        if x.address == y.address {
            shared = Some(level);
        }
        level += 1;
    }
    match shared {
        Some(level) => {
            a.skip_node(io, pin, level)?;
            b.skip_node(io, pin, level)?;
            Ok(true)
        }
        None => Ok(false),
    }
}
