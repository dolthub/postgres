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

//! Building a tree from ranges of its entries in key order with a thread for each of several stores, which writes the
//! nodes `Builder` writes with one.
//!
//! A leaf ends at the latest once its entries reach four times the target, and where leaves end after a leaf's end
//! depends only on the entries after it. So whatever leaf the range before leaves unfinished, it ends within the
//! range's first entries, and past some point the range's leaves end where a walk from the range's first entry ends
//! them. Each range holds its first entries, finds the point past which every leaf the range before could leave
//! unfinished meets that walk, and writes the leaves past it as it streams. Then, in order, the held entries of each
//! range are carried on from the leaf the range before left unfinished and written. A range whose held entries are too
//! few to find the point is streamed again from that leaf instead, so no node is written that the tree doesn't keep.
//! The levels above are built from the leaves in order.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use chunks::Result;

use crate::build::{Builder, Entries, Item, write_node};
use crate::chunker::Splitter;
use crate::parallel::HELD_NODES;
use crate::store::rooted;
use crate::{Branded, Fresh, NodeStore, Shape, Tree};
use chunks::thread::Io;

/// Streamed is what a range's first pass made: its entries up to the point past which its leaves are the tree's
/// whatever leaf the range before leaves unfinished, the leaves it wrote past that point, and the entries of the leaf
/// it leaves unfinished. A range without such a point is to be streamed again.
#[derive(Default)]
struct Streamed {
    held: Vec<Item>,
    leaves: Vec<Item>,
    tail: Vec<Item>,
    settled: bool,
}

/// Leaves are the leaves of a tree being built with the leaf it is filling.
struct Leaves {
    splitter: Splitter,
    filling: Vec<Item>,
    written: Vec<Item>,
}

impl Leaves {
    /// push adds an entry to the leaf being filled, writing the leaf where the splitter ends it.
    fn push<S: NodeStore + ?Sized>(&mut self, io: &mut Io, store: &mut S, item: Item, shape: &Shape) -> Result<()> {
        item.check()?;
        let ends = self.splitter.add(item.key(), item.size());
        self.filling.push(item);
        if ends {
            self.written.push(write_node(io, store, 0, &std::mem::take(&mut self.filling), shape)?);
        }
        Ok(())
    }
}

/// build_parallel builds the tree of the entries that `open` gives for each of a number of ranges, the ranges in key
/// order and each range's entries in key order, as `Builder` does, with a thread for each store writing the leaves of
/// the ranges it takes, the main store and its helpers, and the main store writing the rest. It returns the tree, the
/// main store's root, and how many ranges were streamed again, for which `open` is called again and must give the
/// same entries. Each range's first `HELD_NODES` × 4 × target bytes of entries stay in memory until the end.
pub fn build_parallel<'h, M, O, I>(
    io: &mut Io,
    main: &mut M,
    helpers: &mut [&mut (dyn NodeStore + Send + 'h)],
    target: u32,
    shape: &Shape,
    ranges: usize,
    open: O,
) -> Result<(Fresh<M::Brand>, usize)>
where
    M: Branded + Send + 'h,
    O: Fn(&mut Io, usize) -> Result<I> + Sync,
    I: Entries,
{
    let (tree, streamed) = {
        let main: &mut (dyn NodeStore + Send + 'h) = &mut *main;
        let mut stores: Vec<&mut (dyn NodeStore + Send + 'h)> =
            std::iter::once(main).chain(helpers.iter_mut().map(|helper| &mut **helper)).collect();
        build(io, &mut stores, target, shape, ranges, &open, HELD_NODES * 4 * target as u64)?
    };
    Ok((rooted(io, main, tree)?, streamed))
}

/// build is `build_parallel` with how many bytes of entries each range holds.
fn build<S, O, I>(
    io: &mut Io,
    stores: &mut [&mut S],
    target: u32,
    shape: &Shape,
    ranges: usize,
    open: &O,
    held: u64,
) -> Result<(Tree, usize)>
where
    S: NodeStore + Send + ?Sized,
    O: Fn(&mut Io, usize) -> Result<I> + Sync,
    I: Entries,
{
    if stores.len() < 2 || ranges < 2 {
        let mut builder = Builder::shaped(&mut *stores[0], target, shape);
        for range in 0..ranges {
            let mut entries = open(io, range)?;
            while let Some(entry) = entries.next_entry(io) {
                builder.add(io, entry?)?;
            }
        }
        return Ok((builder.finish_tree(io)?, 0));
    }
    let streamed = each_range(io, stores, ranges, |io, store, range| {
        let entries = open(io, range)?;
        stream(io, store, entries, target, shape, held)
    })?;
    let store = &mut *stores[0];
    let mut leaves = Leaves { splitter: Splitter::new(0, target), filling: Vec::new(), written: Vec::new() };
    let mut again = 0;
    for (range, streamed) in streamed.into_iter().enumerate() {
        if !streamed.settled {
            again += 1;
            let mut entries = open(io, range)?;
            while let Some(entry) = entries.next_entry(io) {
                leaves.push(io, store, Item::Leaf(entry?), shape)?;
            }
            continue;
        }
        for item in streamed.held {
            leaves.push(io, store, item, shape)?;
        }
        if !streamed.leaves.is_empty() || !streamed.tail.is_empty() {
            chunks::contract!(leaves.splitter.is_empty(), "a range's own leaves begin where the carried leaf ends");
            leaves.written.extend(streamed.leaves);
        }
        for item in streamed.tail {
            leaves.push(io, store, item, shape)?;
        }
    }
    if !leaves.filling.is_empty() || leaves.written.is_empty() {
        leaves.written.push(write_node(io, store, 0, &leaves.filling, shape)?);
    }
    if let [Item::Child { tree, .. }] = leaves.written[..] {
        return Ok((tree, again));
    }
    let mut builder = Builder::at_level(store, target, 1, shape);
    for leaf in leaves.written {
        builder.push(io, 1, leaf)?;
    }
    Ok((builder.finish_tree(io)?, again))
}

/// each_range runs a function on each range with a thread for each store, each thread taking the next range not yet
/// taken, and returns the results in range order, or the error of the first range that failed. Once one fails, no range
/// is taken, and every range before it was taken already.
fn each_range<S: NodeStore + Send + ?Sized, O: Send>(
    io: &mut Io,
    stores: &mut [&mut S],
    ranges: usize,
    f: impl Fn(&mut Io, &mut S, usize) -> Result<O> + Sync,
) -> Result<Vec<O>> {
    let (f, next, failed) = (&f, &AtomicUsize::new(0), &AtomicBool::new(false));
    let mut taken = chunks::thread::scope(io, |scope, io| {
        let threads: Vec<_> = stores
            .iter_mut()
            .map(|store| {
                scope.spawn(move |io| {
                    let mut taken = Vec::new();
                    while !failed.load(Ordering::Relaxed) {
                        let range = next.fetch_add(1, Ordering::Relaxed);
                        if range >= ranges {
                            break;
                        }
                        let out = f(io, store, range).inspect_err(|_| failed.store(true, Ordering::Relaxed));
                        taken.push((range, out));
                    }
                    taken
                })
            })
            .collect();
        let joined = threads.into_iter().map(|thread| thread.join(io).unwrap_or_else(|p| std::panic::resume_unwind(p)));
        joined.flatten().collect::<Vec<_>>()
    });
    taken.sort_by_key(|(range, _)| *range);
    taken.into_iter().map(|(_, out)| out).collect()
}

/// stream holds a range's first entries, up to `held` bytes of them, and writes the leaves past the point
/// `settle_point` finds in them as it streams the rest. A range that ends within the held bytes is held whole, and one
/// without such a point reads its entries to their end, writing nothing, so that its errors come before later ranges'.
fn stream<S: NodeStore + ?Sized>(
    io: &mut Io,
    store: &mut S,
    mut entries: impl Entries,
    target: u32,
    shape: &Shape,
    held: u64,
) -> Result<Streamed> {
    let (mut items, mut bytes) = (Vec::new(), 0);
    while bytes < held {
        let Some(entry) = entries.next_entry(io) else {
            return Ok(Streamed { held: items, settled: true, ..Streamed::default() });
        };
        let item = Item::Leaf(entry?);
        item.check()?;
        bytes += item.size();
        items.push(item);
    }
    let Some(point) = settle_point(&items, target) else {
        while let Some(entry) = entries.next_entry(io) {
            entry?;
        }
        return Ok(Streamed::default());
    };
    let rest = items.split_off(point + 1);
    let mut leaves = Leaves { splitter: Splitter::new(0, target), filling: Vec::new(), written: Vec::new() };
    for item in rest {
        leaves.push(io, store, item, shape)?;
    }
    while let Some(entry) = entries.next_entry(io) {
        leaves.push(io, store, Item::Leaf(entry?), shape)?;
    }
    Ok(Streamed { held: items, leaves: leaves.written, tail: leaves.filling, settled: true })
}

/// settle_point returns the index of the held entry past which the leaves end where a walk from the first entry ends
/// them, whatever leaf the range before leaves unfinished, or None when some such leaf meets that walk only past the
/// held entries. The leaf the range before leaves ends within the entries that reach four times the target, so the
/// walks to meet start at each entry up to just past those.
fn settle_point(items: &[Item], target: u32) -> Option<usize> {
    let mut first = Splitter::new(0, target);
    let ends: Vec<bool> = items.iter().map(|item| first.add(item.key(), item.size())).collect();
    let mut whole = 0;
    let reach = items.iter().position(|item| {
        whole += item.size();
        whole >= target as u64 * 4
    })?;
    let mut point = None::<usize>;
    for start in 1..=reach + 1 {
        let met = match ends[start - 1] {
            true => start - 1,
            false => {
                let mut walk = Splitter::new(0, target);
                (start..items.len()).find(|&i| walk.add(items[i].key(), items[i].size()) && ends[i])?
            }
        };
        point = point.max(Some(met));
    }
    point
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MemoryStore;
    use crate::build::Entry;

    #[test]
    fn a_range_whose_held_entries_cannot_settle_it_is_streamed_again_and_builds_as_a_builder_does() {
        let io = &mut Io::testing();
        let entries: Vec<Entry> =
            (0..4000u64).map(|n| Entry::new(n.to_be_bytes().to_vec(), vec![n as u8; (n % 13) as usize])).collect();
        let mut serial = MemoryStore::new();
        let mut builder = Builder::new(&mut serial, 128);
        for entry in &entries {
            builder.add(io, entry.clone()).unwrap();
        }
        let expected = builder.finish_tree(io).unwrap();
        let mut stores: Vec<MemoryStore> = (0..4).map(|_| MemoryStore::new()).collect();
        let mut stores: Vec<&mut MemoryStore> = stores.iter_mut().collect();
        let open = |_: &mut Io, range: usize| Ok(entries[range * 500..(range + 1) * 500].iter().cloned().map(Ok));
        let (tree, again) = build(io, &mut stores, 128, &Shape::default(), 8, &open, 600).unwrap();
        assert_eq!(tree, expected);
        assert!(again > 0, "no range was streamed again");
        let written: usize = stores.iter().map(|store| store.written()).sum();
        assert_eq!(written, serial.written());
    }

    #[test]
    fn a_failed_build_reports_the_first_range_that_failed() {
        let io = &mut Io::testing();
        let entries: Vec<Entry> = (0..4000u64).map(|n| Entry::new(n.to_be_bytes().to_vec(), vec![1; 9])).collect();
        let mut stores: Vec<MemoryStore> = (0..4).map(|_| MemoryStore::new()).collect();
        let mut stores: Vec<&mut MemoryStore> = stores.iter_mut().collect();
        let open = |_: &mut Io, range: usize| {
            Ok(entries[range * 500..(range + 1) * 500].iter().enumerate().map(move |(i, entry)| match (range, i) {
                (2 | 5, 499) => Err(chunks::Error::corrupt(format!("range {range} failed"))),
                _ => Ok(entry.clone()),
            }))
        };
        let err = build(io, &mut stores, 128, &Shape::default(), 8, &open, 0).unwrap_err();
        assert!(err.to_string().contains("range 2 failed"), "{err}");
    }
}
