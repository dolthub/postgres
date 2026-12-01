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

//! Folding a batch of edits into a tree with a thread for each of several stores, which writes the nodes `mutate`
//! writes with one.
//!
//! `mutate` re-chunks the leaves in runs: a run starts a new node at the start of the leaf an edit lands in, and ends
//! where a new node ends with an old leaf, past which the old leaves are kept. The leaves are split into ranges, and
//! the runs within a range depend only on the run that reaches it from the range before, if any, and how far that run
//! has filled its node. So each range is first walked as if no run reaches it, writing nothing. Then, in order, each
//! range's start is settled by carrying the run that reaches it on through the range's first entries until it meets
//! the range's own walk at a point from which both go the same way, or through the whole range when they never meet.
//! Last, each range writes the nodes of its runs from its settled start, and the node a run carries from one range
//! into the next is written after. The levels above take the leaves' changes through `Merger`, as `mutate`'s do.

use chunks::Result;

use crate::build::{Entry, Item, write_node};
use crate::chunker::{Splitter, leaf_entry_size};
use crate::mutate::{Edit, LevelEdits, Merger, check_run, mutate_tree, run_edits};
use crate::node::Node;
use crate::store::rooted;
use crate::{Branded, Fresh, KeyOrder, NodeStore, Shape, Tree, cached_stamps};
use chunks::thread::Io;

/// HELD_NODES is how many nodes of the largest size a range's first walk keeps the entries of, for settling its start.
pub(crate) const HELD_NODES: u64 = 8;

/// Leaf is a leaf of the tree being changed: its last key, where it is, and how many entries it holds.
struct Leaf {
    key: Vec<u8>,
    tree: Tree,
    entries: u64,
}

/// Range is a range of a tree's leaves with the edits that land in them, and whether it holds the tree's last leaf.
struct Range<'r> {
    leaves: &'r [Leaf],
    edits: &'r [Edit],
    last: bool,
}

/// State is where a walk is: outside every run, or in a run with the splitter of the node it is filling.
type State = Option<Splitter>;

/// Mark is what a walk's state is after a step: outside every run or at the start of a run's node, from either of
/// which what follows depends only on the steps that follow, or partway through a node.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mark {
    Out,
    Fresh,
    Partway,
}

/// Step is a step of a walk: the start of a leaf, with whether an edit lands in it, one of the entries the leaf and
/// its edits make, with its key and size, or the leaf's end, with whether it is the tree's last leaf.
enum Step {
    Start(bool),
    Entry(Vec<u8>, u64),
    End(bool),
}

/// Merged is an entry of a leaf merged with the edits that land in it: one of the leaf's own at its position, or one
/// an edit puts.
enum Merged<'e> {
    Old(usize),
    Put(&'e Entry),
}

/// Scan is what a range's walk found: the steps of its first entries with the marks they leave, whether those are all
/// of its steps, and the state it ends in.
struct Scan {
    held: Vec<(Step, Mark)>,
    whole: bool,
    end: State,
}

/// Piece is the part of a run within a range: the old leaves it passed by their last keys, the nodes it wrote, how
/// many entries its edits leave in those leaves, whether it began in the range, and whether it ended there.
#[derive(Default)]
struct Piece {
    consumed: Vec<(Vec<u8>, Tree)>,
    produced: Vec<Item>,
    expected: i64,
    began: bool,
    ended: bool,
}

/// Written is what a range wrote: the entries of the first node of a run that reached it up to where that node ends,
/// if it ends in the range, the parts of runs within it, and the entries of the node it leaves unfinished.
struct Written {
    head: Option<Vec<Item>>,
    pieces: Vec<Piece>,
    tail: Vec<Item>,
}

/// fold_parallel applies edits, sorted in the tree's key order with each key once, to a tree of the shape as `mutate`
/// does, writing the same nodes, with a thread for each store, the main store and its helpers, writing the leaves of
/// its range and the main store writing the rest. Every store reads the tree. It returns the changed tree, the main
/// store's root, and how many ranges were walked again whole to settle the start of the range after them.
pub fn fold_parallel<'h, M: Branded + Send + 'h>(
    io: &mut Io,
    main: &mut M,
    helpers: &mut [&mut (dyn NodeStore + Send + 'h)],
    tree: impl crate::Named,
    target: u32,
    edits: &[Edit],
    shape: &Shape,
) -> Result<(Fresh<M::Brand>, usize)> {
    let tree = crate::store::name(&tree);
    let (tree, walked) = {
        let main: &mut (dyn NodeStore + Send + 'h) = &mut *main;
        let mut stores: Vec<&mut (dyn NodeStore + Send + 'h)> =
            std::iter::once(main).chain(helpers.iter_mut().map(|helper| &mut **helper)).collect();
        fold(io, &mut stores, tree, target, edits, shape, HELD_NODES * 4 * target as u64)?
    };
    Ok((rooted(io, main, tree)?, walked))
}

/// fold is `fold_parallel` with how many bytes of entries each range's first walk keeps.
fn fold<S: NodeStore + Send + ?Sized>(
    io: &mut Io,
    stores: &mut [&mut S],
    tree: Tree,
    target: u32,
    edits: &[Edit],
    shape: &Shape,
    held: u64,
) -> Result<(Tree, usize)> {
    chunks::invariant!(
        edits.windows(2).all(|w| shape.order.compare(io, w[0].key(), w[1].key()).is_ok_and(std::cmp::Ordering::is_lt)),
        "edits must be sorted with each key once"
    );
    let leaves = leaves_of(io, &*stores[0], tree)?;
    if stores.len() < 2 || leaves.len() < 2 || edits.is_empty() {
        return Ok((mutate_tree(io, &mut *stores[0], tree, target, edits.to_vec(), shape)?, 0));
    }
    let order = &shape.order;
    let ranges = split(io, &leaves, edits, stores.len(), order)?;
    let scans = each(io, stores, ranges.iter().collect(), |io, store, range| {
        walk(io, store, range, None, target, held, order)
    })?;
    let (mut starts, mut overflows) = (vec![None], 0);
    for (range, scan) in ranges.iter().zip(&scans).take(ranges.len() - 1) {
        let start = starts.last().cloned().flatten();
        let end = match settle(start.clone(), scan, target) {
            Some(end) => end,
            None => {
                overflows += 1;
                walk(io, &*stores[0], range, start, target, 0, order)?.end
            }
        };
        starts.push(end);
    }
    let inputs = ranges.iter().zip(starts).collect();
    let written =
        each(io, stores, inputs, |io, store, (range, start)| write_range(io, store, range, start, target, shape))?;
    let above = seams(io, &mut *stores[0], written, tree, shape)?;
    let mut merger = Merger::new(io, &*stores[0], tree, target, shape)?;
    merger.feed_leaf_nodes(above);
    Ok((merger.finish_tree(io, &mut *stores[0])?, overflows))
}

/// leaves_of returns a tree's leaves in key order, or none for a tree that is one leaf.
fn leaves_of(io: &mut Io, store: &(impl NodeStore + ?Sized), tree: Tree) -> Result<Vec<Leaf>> {
    let mut leaves = Vec::new();
    let node = store.read(io, &tree.address, tree.locator)?;
    if !node.is_leaf() {
        gather(io, store, &node, &mut leaves)?;
    }
    Ok(leaves)
}

/// gather adds the leaves under an internal node to the list, in key order.
fn gather(io: &mut Io, store: &(impl NodeStore + ?Sized), node: &Node, leaves: &mut Vec<Leaf>) -> Result<()> {
    for i in 0..node.len() {
        let tree = node.child_tree(i);
        match node.level() {
            1 => leaves.push(Leaf { key: node.key(i).to_vec(), tree, entries: node.subtree(i) }),
            _ => {
                let child = store.read(io, &tree.address, tree.locator)?;
                gather(io, store, &child, leaves)?
            }
        }
    }
    Ok(())
}

/// split splits leaves into at most `parts` ranges holding about as many entries each, with the edits that land in
/// each range's leaves.
fn split<'r>(
    io: &mut Io,
    leaves: &'r [Leaf],
    edits: &'r [Edit],
    parts: usize,
    order: &KeyOrder,
) -> Result<Vec<Range<'r>>> {
    let total: u64 = leaves.iter().map(|leaf| leaf.entries).sum();
    let (mut ranges, mut first, mut from, mut entries) = (Vec::new(), 0, 0, 0);
    for (i, leaf) in leaves.iter().enumerate() {
        entries += leaf.entries;
        let last = i + 1 == leaves.len();
        if !last && entries * (parts as u64) < total * (ranges.len() as u64 + 1) {
            continue;
        }
        let to = match last {
            true => edits.len(),
            false => from + landing(io, &edits[from..], &leaf.key, order)?,
        };
        ranges.push(Range { leaves: &leaves[first..=i], edits: &edits[from..to], last });
        (first, from) = (i + 1, to);
    }
    Ok(ranges)
}

/// landing returns how many of the edits land in a leaf with the last key, those whose keys are not past it.
fn landing(io: &mut Io, edits: &[Edit], key: &[u8], order: &KeyOrder) -> Result<usize> {
    let (mut lo, mut hi) = (0, edits.len());
    while lo < hi {
        let mid = (lo + hi) / 2;
        if order.compare(io, edits[mid].key(), key)?.is_le() { lo = mid + 1 } else { hi = mid }
    }
    Ok(lo)
}

/// each runs a function on each input with a store of its own, each on a thread of its own, and returns their results
/// in order.
fn each<S: NodeStore + Send + ?Sized, I: Send, O: Send>(
    io: &mut Io,
    stores: &mut [&mut S],
    inputs: Vec<I>,
    f: impl Fn(&mut Io, &mut S, I) -> Result<O> + Sync,
) -> Result<Vec<O>> {
    let f = &f;
    chunks::thread::scope(io, |scope, io| {
        let threads: Vec<_> =
            stores.iter_mut().zip(inputs).map(|(store, input)| scope.spawn(move |io| f(io, store, input))).collect();
        let joined = threads.into_iter().map(|thread| thread.join(io).unwrap_or_else(|p| std::panic::resume_unwind(p)));
        joined.collect()
    })
}

/// apply takes a walk's state through a step and reports whether the step's entry ends a node.
fn apply(state: &mut State, step: &Step, target: u32) -> bool {
    match (step, state.as_mut()) {
        (Step::Start(true), None) => *state = Some(Splitter::new(0, target)),
        (Step::Entry(key, size), Some(splitter)) => return splitter.add(key, *size),
        (Step::End(false), Some(splitter)) if splitter.is_empty() => *state = None,
        _ => {}
    }
    false
}

/// mark returns how a walk's state decides what follows.
fn mark(state: &State) -> Mark {
    match state {
        None => Mark::Out,
        Some(splitter) if splitter.is_empty() => Mark::Fresh,
        Some(_) => Mark::Partway,
    }
}

/// merged returns a leaf's entries merged with the edits that land in it, in key order: an edit for a key the
/// leaf holds takes the leaf's entry's place, and a deletion leaves it out. It also returns how many entries the
/// edits replace or delete.
fn merged<'e>(io: &mut Io, node: &Node, edits: &'e [Edit], order: &KeyOrder) -> Result<(Vec<Merged<'e>>, usize)> {
    let mut merged = Vec::with_capacity(node.len() + edits.len());
    let (mut i, mut edits, mut replaced) = (0, edits.iter().peekable(), 0);
    while i < node.len() || edits.peek().is_some() {
        let next = match edits.peek() {
            Some(edit) if i < node.len() => order.compare(io, edit.key(), node.key(i))?,
            Some(_) => std::cmp::Ordering::Less,
            None => std::cmp::Ordering::Greater,
        };
        if next.is_ge() {
            match next.is_gt() {
                true if !skips(io, node.key(i)) => merged.push(Merged::Old(i)),
                true => {}
                false => replaced += 1,
            }
            i += 1;
        }
        if next.is_le()
            && let Some(Edit::Put(entry)) = edits.next()
        {
            merged.push(Merged::Put(entry));
        }
    }
    Ok((merged, replaced))
}

#[cfg(test)]
/// SKIP_KEY makes a parallel fold pass the old entry with the key without taking it, the defect a run's counts catch.
static SKIP_KEY: chunks::lock::IoMutex<Option<Vec<u8>>> = chunks::lock::IoMutex::new(None);

/// skips reports whether a parallel fold is to pass an old entry without taking it, which only tests ask for.
#[cfg(test)]
fn skips(held: &mut chunks::thread::Held, key: &[u8]) -> bool {
    SKIP_KEY.lock(held).as_deref() == Some(key)
}

/// skips reports whether a parallel fold is to pass an old entry without taking it, which only tests ask for.
#[cfg(not(test))]
fn skips(_: &mut chunks::thread::Held, _: &[u8]) -> bool {
    false
}

/// walk walks a range from a state as `mutate` would, writing nothing, keeping the steps of its first entries up to
/// the bytes held with the marks they leave, and returns what it found. It reads only the leaves it keeps steps of and
/// those a run passes.
fn walk<S: NodeStore + ?Sized>(
    io: &mut Io,
    store: &S,
    range: &Range<'_>,
    start: State,
    target: u32,
    held: u64,
    order: &KeyOrder,
) -> Result<Scan> {
    let (mut state, mut steps, mut bytes, mut from, mut whole) = (start, Vec::new(), 0, 0, true);
    let mut step = |state: &mut State, step: Step, bytes: &mut u64, keep: bool| {
        apply(state, &step, target);
        if let (Step::Entry(_, size), true) = (&step, keep) {
            *bytes += size;
        }
        if keep {
            steps.push((step, mark(state)));
        }
    };
    for (i, leaf) in range.leaves.iter().enumerate() {
        let last = range.last && i + 1 == range.leaves.len();
        let to = match last {
            true => range.edits.len(),
            false => from + landing(io, &range.edits[from..], &leaf.key, order)?,
        };
        let (edits, keep) = (&range.edits[from..to], bytes < held);
        from = to;
        whole &= keep;
        if state.is_none() && edits.is_empty() && !keep {
            continue;
        }
        step(&mut state, Step::Start(!edits.is_empty()), &mut bytes, keep);
        let node = store.read(io, &leaf.tree.address, leaf.tree.locator)?;
        for entry in merged(io, &node, edits, order)?.0 {
            let (key, value) = match entry {
                Merged::Old(i) => (node.key(i), node.value(i)),
                Merged::Put(entry) => (entry.key.as_slice(), entry.value.as_slice()),
            };
            let size = leaf_entry_size(key, value);
            match keep {
                true => step(&mut state, Step::Entry(key.to_vec(), size), &mut bytes, true),
                false => _ = state.as_mut().map(|splitter| splitter.add(key, size)),
            }
        }
        step(&mut state, Step::End(last), &mut bytes, keep);
    }
    Ok(Scan { whole, held: steps, end: state })
}

/// settle returns the state the range a scan walked ends in when a run reaches it in a state, or nothing when the
/// range must be walked again whole to find it: the scan's own end once the run meets the scan at a point from which
/// both go the same way.
fn settle(start: State, scan: &Scan, target: u32) -> Option<State> {
    let mut state = start;
    if state.is_none() {
        return Some(scan.end.clone());
    }
    for (step, scanned) in &scan.held {
        apply(&mut state, step, target);
        if *scanned != Mark::Partway && mark(&state) == *scanned {
            return Some(scan.end.clone());
        }
    }
    scan.whole.then_some(state)
}

/// write_range writes the nodes of the runs within a range from the state it starts in, but for the first node of a
/// run that reaches it, which it hands back with the node it leaves unfinished, for writing with the ranges beside it.
fn write_range<S: NodeStore + ?Sized>(
    io: &mut Io,
    store: &mut S,
    range: &Range<'_>,
    start: State,
    target: u32,
    shape: &Shape,
) -> Result<Written> {
    let order = &shape.order;
    let mut heading = start.is_some();
    let mut piece = heading.then(Piece::default);
    let (mut state, mut head, mut pieces, mut pending, mut from) = (start, None, Vec::new(), Vec::new(), 0);
    for (i, leaf) in range.leaves.iter().enumerate() {
        let last = range.last && i + 1 == range.leaves.len();
        let to = match last {
            true => range.edits.len(),
            false => from + landing(io, &range.edits[from..], &leaf.key, order)?,
        };
        let edits = &range.edits[from..to];
        from = to;
        if state.is_none() && edits.is_empty() {
            continue;
        }
        let splitter = state.get_or_insert_with(|| Splitter::new(0, target));
        let run = piece.get_or_insert_with(|| Piece { began: true, ..Piece::default() });
        let node = store.read(io, &leaf.tree.address, leaf.tree.locator)?;
        let stamps = cached_stamps(io, store, leaf.tree)?;
        let (entries, replaced) = merged(io, &node, edits, order)?;
        let puts = edits.iter().filter(|edit| matches!(edit, Edit::Put(_))).count();
        run.expected += (node.len() + puts - replaced) as i64;
        for entry in entries {
            let item = match entry {
                Merged::Old(index) => Item::Old { node: node.clone(), index, stamps: stamps.clone() },
                Merged::Put(entry) => Item::Leaf(entry.clone()),
            };
            item.check()?;
            let ends = splitter.add(item.key(), item.size());
            pending.push(item);
            if ends && heading {
                (head, heading) = (Some(std::mem::take(&mut pending)), false);
            } else if ends {
                run.produced.push(write_node(io, store, 0, &std::mem::take(&mut pending), shape)?);
            }
        }
        run.consumed.push((leaf.key.clone(), leaf.tree));
        if splitter.is_empty() && !last {
            state = None;
            pieces.extend(piece.take().map(|run| Piece { ended: true, ..run }));
        }
    }
    pieces.extend(piece);
    Ok(Written { head, pieces, tail: pending })
}

/// seams writes the nodes runs carry from one range into the next, joins the parts of each run, and returns the edits
/// the runs make to the level above the leaves.
fn seams<S: NodeStore + ?Sized>(
    io: &mut Io,
    store: &mut S,
    written: Vec<Written>,
    tree: Tree,
    shape: &Shape,
) -> Result<LevelEdits> {
    let (mut above, mut carry, mut open) = (LevelEdits::new(), Vec::new(), None::<Piece>);
    for Written { head, pieces, tail } in written {
        if let (Some(head), Some(run)) = (head, open.as_mut()) {
            carry.extend(head);
            run.produced.push(write_node(io, store, 0, &std::mem::take(&mut carry), shape)?);
        }
        for piece in pieces {
            let run = match (piece.began, open.take()) {
                (false, Some(mut run)) => {
                    run.consumed.extend(piece.consumed);
                    run.produced.extend(piece.produced);
                    Piece { ended: piece.ended, expected: run.expected + piece.expected, ..run }
                }
                _ => piece,
            };
            if !run.ended {
                open = Some(run);
                continue;
            }
            check_run(io, tree, 0, &run.produced, run.expected, &shape.order)?;
            run_edits(io, &run.consumed, &run.produced, &shape.order, &mut above)?;
        }
        carry.extend(tail);
    }
    if let Some(mut run) = open {
        if !carry.is_empty() {
            run.produced.push(write_node(io, store, 0, &carry, shape)?);
        }
        check_run(io, tree, 0, &run.produced, run.expected, &shape.order)?;
        run_edits(io, &run.consumed, &run.produced, &shape.order, &mut above)?;
    }
    Ok(above)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Builder, Entry, MemoryStore};

    #[test]
    fn a_range_whose_start_its_walk_cannot_settle_is_walked_again_and_folds_as_mutate_does() {
        let io = &mut Io::testing();
        let key = |n: u64| n.to_be_bytes().to_vec();
        let build = |io: &mut Io| {
            let mut store = MemoryStore::new();
            let mut builder = Builder::new(&mut store, 128);
            for n in 0..4000 {
                builder.add(io, Entry::new(key(n * 2), vec![n as u8; (n % 13) as usize])).unwrap();
            }
            let tree = builder.finish_tree(io).unwrap();
            (store, tree)
        };
        let edits: Vec<Edit> =
            (0..4000).step_by(3).map(|n| Edit::Put(Entry::new(key(n * 2 + 1), vec![7; 9]))).collect();
        let (mut serial, tree) = build(io);
        let before = serial.written();
        let expected = mutate_tree(io, &mut serial, tree, 128, edits.clone(), &Shape::default()).unwrap();
        let mut stores: Vec<MemoryStore> = (0..4).map(|_| build(io).0).collect();
        let built = stores[0].written();
        let mut stores: Vec<&mut MemoryStore> = stores.iter_mut().collect();
        let (folded, overflows) = fold(io, &mut stores, tree, 128, &edits, &Shape::default(), 0).unwrap();
        assert_eq!(folded, expected);
        assert!(overflows > 0, "no range start needed a walk of the range before it");
        let written: usize = stores.iter().map(|store| store.written() - built).sum();
        assert_eq!(written, serial.written() - before);
    }

    #[test]
    fn a_parallel_fold_that_drops_an_old_entry_fails_instead_of_writing_the_tree() {
        let io = &mut Io::testing();
        let key = |n: u32| format!("key{n:06}").into_bytes();
        let build = |io: &mut Io| {
            let mut store = MemoryStore::new();
            let mut builder = Builder::new(&mut store, 128);
            for n in 0..4000 {
                builder.add(io, Entry::new(key(n * 2), b"value".to_vec())).unwrap();
            }
            let tree = builder.finish_tree(io).unwrap();
            (store, tree)
        };
        let edits = vec![Edit::Put(Entry::new(key(3001), b"changed".to_vec()))];
        let tree = build(io).1;
        let mut stores: Vec<MemoryStore> = (0..4).map(|_| build(io).0).collect();
        let mut stores: Vec<&mut MemoryStore> = stores.iter_mut().collect();
        *SKIP_KEY.lock(io) = Some(key(3000));
        let folded = fold(io, &mut stores, tree, 128, &edits, &Shape::default(), 0);
        *SKIP_KEY.lock(io) = None;
        let err = folded.unwrap_err();
        assert!(err.to_string().contains("where its edits leave"), "{err}");
    }
}
