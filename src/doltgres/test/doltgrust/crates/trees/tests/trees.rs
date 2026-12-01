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

//! Tests that trees are history independent: every way of reaching the same entries makes the same tree.

#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::collections::BTreeMap;
use std::ops::Bound;
use std::sync::Arc;

use chunks::thread::Io;
use chunks::{Packs, Stamp};
use trees::{
    Branded, BufferPool, Builder, BulkReader, Change, Cursor, Edit, Entry, KeyOrder, LeafStamps, Loose, MemoryStore,
    Merger, Named, NodeStore, Reader, Ring, Shape, Summarizer, ThreeWayCursor, Tree, TreeRef, Writer, cached_stamps,
    count, diff, get, max_tuple, mutate, pin, read_blob, spread_keys, stamps_of, write_blob,
};

/// Random is a xorshift generator, so every run sees the same cases.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn key(n: u64) -> Vec<u8> {
    n.to_be_bytes().to_vec()
}

fn entry(rng: &mut Random, n: u64, stamps: bool) -> Entry {
    let value: Vec<u8> = (0..rng.below(40)).map(|_| rng.below(256) as u8).collect();
    let copies = if stamps { 1 + n % 3 } else { 0 };
    let stamps = (0..copies).map(|i| Stamp { txn: rng.below(1000), tuple: n * 4 + i }).collect();
    Entry { key: key(n), value, addresses: Vec::new(), stamps }
}

fn build(io: &mut Io, store: &mut (impl Branded + ?Sized), entries: &BTreeMap<Vec<u8>, Entry>, target: u32) -> TreeRef {
    let mut builder = Builder::new(store, target);
    for entry in entries.values() {
        builder.add(io, entry.clone()).unwrap();
    }
    builder.finish(io).unwrap().as_ref()
}

fn depth(io: &mut Io, store: &MemoryStore, tree: impl Named) -> u8 {
    let (address, locator) = tree.parts();
    store.read(io, &address, locator).unwrap().level() + 1
}

#[test]
fn mutation_gives_the_tree_a_build_gives() {
    let io = &mut Io::testing();
    let mut rng = Random(0x1234_5678);
    for round in 0..120 {
        let target = [128u32, 256, 512][round % 3];
        let stamps = round % 2 == 0;
        let mut store = MemoryStore::new();
        let mut entries = BTreeMap::new();
        let size = [0u64, 1, 5, 50, 500, 3000][round % 6];
        for _ in 0..size {
            let n = rng.below(size * 4 + 1);
            entries.insert(key(n), entry(&mut rng, n, stamps));
        }
        let mut tree = build(io, &mut store, &entries, target);
        for _ in 0..3 {
            let mut edits = BTreeMap::new();
            let edit_count = [1u64, 3, 40, 400][rng.below(4) as usize];
            for _ in 0..edit_count {
                let n = rng.below(size * 4 + 10);
                let edit = match rng.below(3) {
                    0 => Edit::Delete(key(n)),
                    _ => Edit::Put(entry(&mut rng, n, stamps)),
                };
                edits.insert(key(n), edit);
            }
            if rng.below(10) == 0 {
                edits = entries.keys().map(|k| (k.clone(), Edit::Delete(k.clone()))).collect();
            }
            for edit in edits.values() {
                match edit {
                    Edit::Put(e) => entries.insert(e.key.clone(), e.clone()),
                    Edit::Delete(k) => entries.remove(k),
                };
            }
            tree = mutate(io, &mut store, tree, target, edits.into_values().collect(), &Shape::default())
                .unwrap()
                .as_ref();
            let expected = build(io, &mut store, &entries, target);
            assert_eq!(tree, expected, "round {round}: mutation differs from a build of {} entries", entries.len());
            assert_eq!(count(io, &store, tree).unwrap(), entries.len() as u64);
        }
    }
}

#[test]
fn cursors_read_in_both_directions_and_by_position() {
    let io = &mut Io::testing();
    let mut rng = Random(99);
    let mut store = MemoryStore::new();
    let entries: BTreeMap<Vec<u8>, Entry> = (0..5000).map(|i| (key(i * 2), entry(&mut rng, i * 2, true))).collect();
    let tree = build(io, &mut store, &entries, 256);
    assert!(depth(io, &store, tree) >= 3);
    pin(&store, |pin| {
        let mut cursor = Cursor::first(io, pin, tree).unwrap();
        for (i, e) in entries.values().enumerate() {
            assert!(cursor.is_valid());
            assert_eq!(cursor.key(), e.key.as_slice());
            assert_eq!(cursor.value(), e.value.as_slice());
            assert_eq!(cursor.ordinal(io, pin).unwrap(), i as u64);
            assert_eq!(cursor.stamps(io, pin).unwrap(), e.stamps);
            cursor.next(io, pin).unwrap();
        }
        assert!(!cursor.is_valid());
        let mut cursor = Cursor::last(io, pin, tree).unwrap();
        for e in entries.values().rev() {
            assert_eq!(cursor.key(), e.key.as_slice());
            cursor.prev(io, pin).unwrap();
        }
        assert!(!cursor.is_valid());
        for n in [0u64, 1, 2, 4999, 5000, 9998, 9999, 20000] {
            let cursor = Cursor::seek(io, pin, tree, &key(n), &KeyOrder::Bytes).unwrap();
            let expected = entries.range(key(n)..).next();
            assert_eq!(cursor.is_valid(), expected.is_some());
            if let Some((k, e)) = expected {
                assert_eq!(cursor.key(), k.as_slice());
                assert_eq!(get(io, &store, tree, &key(n)).unwrap(), (n % 2 == 0).then(|| e.value.clone()));
            }
        }
        for ordinal in [0u64, 1, 77, 2500, 4999, 5000] {
            let cursor = Cursor::at_ordinal(io, pin, tree, ordinal).unwrap();
            assert_eq!(cursor.is_valid(), ordinal < 5000);
            if ordinal < 5000 {
                assert_eq!(cursor.key(), key(ordinal * 2).as_slice());
                assert_eq!(cursor.ordinal(io, pin).unwrap(), ordinal);
            }
        }
    });
}

#[test]
fn diffs_skip_shared_subtrees_and_find_every_change() {
    let io = &mut Io::testing();
    let mut rng = Random(5);
    let mut store = MemoryStore::new();
    let before: BTreeMap<Vec<u8>, Entry> = (0..20000).map(|i| (key(i), entry(&mut rng, i, false))).collect();
    let from = build(io, &mut store, &before, 512);
    let mut after = before.clone();
    let mut edits = BTreeMap::new();
    for _ in 0..30 {
        let n = rng.below(21000);
        let edit = if rng.below(2) == 0 { Edit::Delete(key(n)) } else { Edit::Put(entry(&mut rng, n, false)) };
        edits.insert(key(n), edit);
    }
    for edit in edits.values() {
        match edit {
            Edit::Put(e) => after.insert(e.key.clone(), e.clone()),
            Edit::Delete(k) => after.remove(k),
        };
    }
    let to = mutate(io, &mut store, from, 512, edits.into_values().collect(), &Shape::default()).unwrap().as_ref();
    let mut expected = Vec::new();
    for k in before.keys().chain(after.keys()).collect::<std::collections::BTreeSet<_>>() {
        match (before.get(k), after.get(k)) {
            (Some(a), Some(b)) if a.value != b.value => expected.push(format!("modified {k:?}")),
            (Some(_), None) => expected.push(format!("removed {k:?}")),
            (None, Some(_)) => expected.push(format!("added {k:?}")),
            _ => {}
        }
    }
    let mut found = Vec::new();
    diff(io, &store, from, to, &KeyOrder::Bytes, |_, change| {
        found.push(match change {
            Change::Added { key, .. } => format!("added {key:?}"),
            Change::Removed { key, .. } => format!("removed {key:?}"),
            Change::Modified { key, .. } => format!("modified {key:?}"),
        });
        Ok(true)
    })
    .unwrap();
    assert_eq!(found, expected);
    let mut reverse = 0;
    diff(io, &store, to, from, &KeyOrder::Bytes, |_, _| {
        reverse += 1;
        Ok(true)
    })
    .unwrap();
    assert_eq!(reverse, expected.len());
}

#[test]
fn blobs_round_trip_and_share_unchanged_leaves() {
    let io = &mut Io::testing();
    let mut rng = Random(77);
    let mut store = MemoryStore::new();
    for len in [0usize, 1, 2047, 2048, 100_000, 3_000_000] {
        let data: Vec<u8> = (0..len).map(|_| (rng.below(7) * 31) as u8).collect();
        let tree = write_blob(io, &mut store, &data, 8192).unwrap();
        assert_eq!(read_blob(io, &store, tree).unwrap(), data);
        assert_eq!(count(io, &store, tree).unwrap(), len as u64);
    }
    let data: Vec<u8> = (0..2_000_000).map(|_| rng.below(256) as u8).collect();
    write_blob(io, &mut store, &data, 8192).unwrap();
    let before = store.written();
    let mut edited = data.clone();
    edited.splice(1_000_000..1_000_000, b"inserted in the middle".iter().copied());
    let tree = write_blob(io, &mut store, &edited, 8192).unwrap();
    assert_eq!(read_blob(io, &store, tree).unwrap(), edited);
    let distinct_before = store.len();
    let _ = before;
    let again = write_blob(io, &mut store, &edited, 8192).unwrap();
    assert_eq!(again, tree);
    assert_eq!(store.len(), distinct_before);
}

#[test]
fn trees_live_in_packs() {
    let io = &mut Io::testing();
    let dir = tempfile::tempdir().unwrap();
    let packs = Packs::open(io, dir.path(), &[]).unwrap();
    let pool = BufferPool::new(1 << 20);
    let reader = Reader { packs: &packs, pool: &pool };
    let mut rng = Random(3);
    let entries: BTreeMap<Vec<u8>, Entry> = (0..20000).map(|i| (key(i), entry(&mut rng, i, true))).collect();
    let mut writer = Writer::new(io, reader, chunks::DEFAULT_SPACE).unwrap();
    let tree = build(io, &mut writer, &entries, 8192);
    let edits = vec![Edit::Delete(key(5)), Edit::Put(entry(&mut rng, 30000, true))];
    let changed = mutate(io, &mut writer, tree, 8192, edits, &Shape::default()).unwrap().as_ref();
    writer.finish(io).unwrap();
    assert!(tree.locator.is_known());
    let reopened = Packs::open(io, dir.path(), &[]).unwrap();
    let small = BufferPool::new(64 << 10);
    let reader = Reader { packs: &reopened, pool: &small };
    assert_eq!(count(io, &reader, tree).unwrap(), 20000);
    assert_eq!(count(io, &reader, changed).unwrap(), 20000);
    for e in entries.values().step_by(97) {
        assert_eq!(get(io, &reader, tree, &e.key).unwrap(), Some(e.value.clone()));
    }
    pin(&reader, |pin| {
        let cursor = Cursor::seek(io, pin, tree, &key(12345), &KeyOrder::Bytes).unwrap();
        assert_eq!(cursor.stamps(io, pin).unwrap(), entries[&key(12345)].stamps);
    });
    assert!(small.bytes() <= 128 << 10);
}

#[test]
fn bulk_scans_leave_the_pool_alone_and_upper_levels_stay() {
    let io = &mut Io::testing();
    let dir = tempfile::tempdir().unwrap();
    let packs = Packs::open(io, dir.path(), &[]).unwrap();
    let pool = BufferPool::new(1 << 20);
    let mut rng = Random(8);
    let entries: BTreeMap<Vec<u8>, Entry> = (0..20000).map(|i| (key(i), entry(&mut rng, i, false))).collect();
    let mut writer = Writer::new(io, Reader { packs: &packs, pool: &pool }, chunks::DEFAULT_SPACE).unwrap();
    let tree = build(io, &mut writer, &entries, 8192);
    writer.finish(io).unwrap();
    let reopened = Packs::open(io, dir.path(), &[]).unwrap();
    let scan = |io: &mut Io, reader: &dyn NodeStore| {
        pin(reader, |pin| {
            let mut cursor = Cursor::first(io, pin, tree).unwrap();
            let mut seen = 0;
            while cursor.is_valid() {
                seen += 1;
                cursor.next(io, pin).unwrap();
            }
            seen
        })
    };
    let quiet = BufferPool::new(64 << 20);
    assert_eq!(scan(io, &BulkReader(Reader { packs: &reopened, pool: &quiet }, &Ring::new(1))), 20000);
    let leaves_kept = BufferPool::new(64 << 20);
    assert_eq!(scan(io, &Reader { packs: &reopened, pool: &leaves_kept }), 20000);
    assert!(quiet.bytes() * 10 < leaves_kept.bytes());
    let small = BufferPool::new(96 << 10);
    let reader = Reader { packs: &reopened, pool: &small };
    chunks::thread::scope(io, |threads, io| assert_eq!(threads.spawn(|io| scan(io, &reader)).join(io).unwrap(), 20000));
    assert!(small.contains(reopened.id(), &tree));
}

#[test]
fn hot_nodes_survive_a_scan_larger_than_the_pool() {
    let io = &mut Io::testing();
    let mut store = MemoryStore::new();
    let leaf = |io: &mut Io, store: &mut MemoryStore, i: u32| {
        let mut builder = Builder::new(store, 8192);
        builder.add(io, Entry::new(i.to_be_bytes(), vec![1u8; 4000])).unwrap();
        let tree = builder.finish(io).unwrap().as_ref();
        (tree, store.read(io, &tree.address, tree.locator).unwrap())
    };
    let pool = BufferPool::new(4 << 20);
    let hot: Vec<_> = (0..400).map(|i| leaf(io, &mut store, i)).collect();
    for (tree, node) in &hot {
        pool.insert(io, 0, *tree, node.clone(), None, 0);
    }
    for _ in 0..3 {
        for (tree, _) in &hot {
            pool.get(0, tree).unwrap();
        }
    }
    for i in 1000..6000 {
        let (tree, node) = leaf(io, &mut store, i);
        pool.insert(io, 0, tree, node, None, 0);
    }
    let kept = hot.iter().filter(|(tree, _)| pool.contains(0, tree)).count();
    assert_eq!(kept, 400);
    assert!(pool.bytes() <= 4 << 20);
}

#[test]
fn cursors_advance_to_the_entries_seeks_find() {
    let io = &mut Io::testing();
    let mut rng = Random(7);
    let mut store = MemoryStore::new();
    let entries: BTreeMap<Vec<u8>, Entry> = (0..5000).map(|i| (key(i * 2), entry(&mut rng, i * 2, false))).collect();
    let tree = build(io, &mut store, &entries, 256);
    assert!(depth(io, &store, tree) >= 3);
    pin(&store, |pin| {
        let mut cursor = Cursor::first(io, pin, tree).unwrap();
        let mut n = 0;
        while n < 10_100 {
            let gap = [2, 40, 900][rng.below(3) as usize];
            n += 1 + rng.below(gap);
            cursor.advance_to(io, pin, &key(n), &KeyOrder::Bytes).unwrap();
            let sought = Cursor::seek(io, pin, tree, &key(n), &KeyOrder::Bytes).unwrap();
            assert_eq!(cursor.is_valid(), sought.is_valid(), "{n}");
            if sought.is_valid() {
                assert_eq!(
                    (cursor.key(), cursor.ordinal(io, pin).unwrap()),
                    (sought.key(), sought.ordinal(io, pin).unwrap())
                );
            }
        }
        let mut behind = Cursor::seek(io, pin, tree, &key(500), &KeyOrder::Bytes).unwrap();
        behind.advance_to(io, pin, &key(10), &KeyOrder::Bytes).unwrap();
        assert_eq!(behind.key(), key(500).as_slice());
        behind.next(io, pin).unwrap();
        assert_eq!(behind.key(), key(502).as_slice());
    });
}

/// span summarizes a subtree as the lowest and highest first byte of its values, as a GiST union bounds its keys.
fn span(level: u8, items: &[&[u8]]) -> chunks::Result<Vec<u8>> {
    let (mut low, mut high) = (u8::MAX, u8::MIN);
    for item in items {
        let (l, h) = match level {
            0 => (item.first().copied().unwrap_or(0), item.first().copied().unwrap_or(0)),
            _ => (item[0], item[1]),
        };
        (low, high) = (low.min(l), high.max(h));
    }
    Ok(vec![low, high])
}

/// summary_of checks that every summary under a node is the span of its subtree's values and returns the node's own.
fn summary_of(io: &mut Io, store: &MemoryStore, tree: impl Named) -> Vec<u8> {
    let (address, locator) = tree.parts();
    let node = store.read(io, &address, locator).unwrap();
    if node.is_leaf() {
        let values: Vec<&[u8]> = (0..node.len()).map(|i| node.value(i)).collect();
        return span(0, &values).unwrap();
    }
    let mut children = Vec::with_capacity(node.len());
    for i in 0..node.len() {
        let child = summary_of(io, store, node.child_tree(i));
        assert_eq!(node.summary(i), Some(child.as_slice()));
        children.push(child);
    }
    span(node.level(), &children.iter().map(Vec::as_slice).collect::<Vec<_>>()).unwrap()
}

#[test]
fn summarized_trees_are_history_independent_and_their_summaries_cover_their_subtrees() {
    let io = &mut Io::testing();
    let mut rng = Random(0x5eed);
    let build_summarized = |io: &mut Io, store: &mut MemoryStore, entries: &BTreeMap<Vec<u8>, Entry>, target: u32| {
        let mut builder =
            Builder::shaped(store, target, &Shape { summarizer: Some(Summarizer::Fn(span)), ..Shape::default() });
        for entry in entries.values() {
            builder.add(io, entry.clone()).unwrap();
        }
        builder.finish(io).unwrap().as_ref()
    };
    for round in 0..40 {
        let target = [128u32, 256][round % 2];
        let mut store = MemoryStore::new();
        let mut entries = BTreeMap::new();
        let size = [0u64, 1, 50, 2000][round % 4];
        for _ in 0..size {
            let n = rng.below(size * 4 + 1);
            entries.insert(key(n), entry(&mut rng, n, false));
        }
        let mut tree = build_summarized(io, &mut store, &entries, target);
        let plain = build(io, &mut store, &entries, target);
        assert!(entries.len() < 50 || tree != plain, "round {round}: a summarized tree is a plain one");
        for _ in 0..3 {
            let mut edits = BTreeMap::new();
            for _ in 0..[1u64, 40, 400][rng.below(3) as usize] {
                let n = rng.below(size * 4 + 10);
                let edit = match rng.below(3) {
                    0 => Edit::Delete(key(n)),
                    _ => Edit::Put(entry(&mut rng, n, false)),
                };
                edits.insert(key(n), edit);
            }
            for edit in edits.values() {
                match edit {
                    Edit::Put(e) => entries.insert(e.key.clone(), e.clone()),
                    Edit::Delete(k) => entries.remove(k),
                };
            }
            let shape = Shape { summarizer: Some(Summarizer::Fn(span)), ..Shape::default() };
            tree = mutate(io, &mut store, tree, target, edits.into_values().collect(), &shape).unwrap().as_ref();
            assert_eq!(tree, build_summarized(io, &mut store, &entries, target), "round {round}: mutation differs");
            summary_of(io, &store, tree);
        }
    }
}

/// Reversed orders keys by their bytes backward, a comparator whose order no byte order matches.
struct Reversed;

impl trees::KeyComparator for Reversed {
    fn compare(&self, _: &mut chunks::thread::Held, a: &[u8], b: &[u8]) -> chunks::Result<std::cmp::Ordering> {
        Ok(b.cmp(a))
    }
}

#[test]
fn comparator_trees_are_history_independent_and_read_in_their_order() {
    let io = &mut Io::testing();
    let order = KeyOrder::Compare(std::sync::Arc::new(Reversed));
    let shape = Shape { order: order.clone(), ..Shape::default() };
    let build_reversed = |io: &mut Io, store: &mut MemoryStore, entries: &BTreeMap<Vec<u8>, Entry>, target: u32| {
        let mut builder = Builder::shaped(store, target, &shape);
        for entry in entries.values().rev() {
            builder.add(io, entry.clone()).unwrap();
        }
        builder.finish(io).unwrap().as_ref()
    };
    let mut rng = Random(0xc0de);
    for round in 0..40 {
        let target = [128u32, 256][round % 2];
        let mut store = MemoryStore::new();
        let mut entries = BTreeMap::new();
        let size = [0u64, 1, 50, 2000][round % 4];
        for _ in 0..size {
            let n = rng.below(size * 4 + 1);
            entries.insert(key(n), entry(&mut rng, n, false));
        }
        let mut tree = build_reversed(io, &mut store, &entries, target);
        for _ in 0..3 {
            let mut edits = BTreeMap::new();
            for _ in 0..[1u64, 40, 400][rng.below(3) as usize] {
                let n = rng.below(size * 4 + 10);
                let edit = match rng.below(3) {
                    0 => Edit::Delete(key(n)),
                    _ => Edit::Put(entry(&mut rng, n, false)),
                };
                edits.insert(key(n), edit);
            }
            for edit in edits.values() {
                match edit {
                    Edit::Put(e) => entries.insert(e.key.clone(), e.clone()),
                    Edit::Delete(k) => entries.remove(k),
                };
            }
            let old = tree;
            tree = mutate(io, &mut store, tree, target, edits.into_values().rev().collect(), &shape).unwrap().as_ref();
            assert_eq!(tree, build_reversed(io, &mut store, &entries, target), "round {round}: mutation differs");
            let mut changes = 0;
            diff(io, &store, old, tree, &order, |_, _| {
                changes += 1;
                Ok(true)
            })
            .unwrap();
            assert!(old == tree || changes > 0, "round {round}: a changed tree has no diff");
        }
        pin(&store, |pin| {
            let mut cursor = Cursor::first(io, pin, tree)?;
            for (k, e) in entries.iter().rev() {
                assert_eq!((cursor.key(), cursor.value()), (k.as_slice(), e.value.as_slice()));
                cursor.next(io, pin)?;
            }
            assert!(!cursor.is_valid());
            if let Some((k, _)) = entries.iter().nth(entries.len() / 2) {
                let n = u64::from_be_bytes(k.as_slice().try_into().unwrap());
                let below = entries.range(..=key(n + 1)).next_back().map(|(k, _)| k.clone());
                assert_eq!(Some(Cursor::seek(io, pin, tree, &key(n + 1), &order)?.key().to_vec()), below);
                assert!(Cursor::seek(io, pin, tree, &key(n), &KeyOrder::Bytes).is_err());
            }
            Ok::<_, chunks::Error>(())
        })
        .unwrap();
    }
    let mut store = MemoryStore::new();
    let entries = (0..300).map(|n| (key(n), Entry::new(key(n), vec![n as u8; 3]))).collect();
    let tree = build_reversed(io, &mut store, &entries, 512);
    assert_eq!(tree.address.to_string(), "psjio5aoa6dduvqj92554toffmdp9luvvnqssl9gv0avsi74626g");
}

#[test]
fn a_writer_reads_back_what_it_wrote_to_its_unfinished_pack_and_a_crash_before_the_pack_is_durable_keeps_none_of_it() {
    let io = &mut Io::testing();
    let dir = tempfile::tempdir().unwrap();
    let pool = BufferPool::new(1 << 20);
    let mut rng = Random(11);
    let entries: BTreeMap<Vec<u8>, Entry> = (0..100000).map(|i| (key(i), entry(&mut rng, i, true))).collect();
    let packs = Packs::open(io, dir.path(), &[]).unwrap();
    let mut writer = Writer::new(io, Reader { packs: &packs, pool: &pool }, chunks::DEFAULT_SPACE).unwrap();
    let lost = build(io, &mut writer, &entries, 4096);
    for e in entries.values().step_by(97) {
        assert_eq!(get(io, &writer, lost, &e.key).unwrap(), Some(e.value.clone()));
    }
    pin(&writer, |pin| {
        let cursor = Cursor::seek(io, pin, lost, &key(54321), &KeyOrder::Bytes).unwrap();
        assert_eq!(cursor.stamps(io, pin).unwrap(), entries[&key(54321)].stamps);
    });
    drop(writer);
    drop(packs);
    let reopened = Packs::open(io, dir.path(), &[]).unwrap();
    let names: Vec<String> =
        std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    assert!(names.iter().all(|name| !name.ends_with(".pack.tmp")), "{names:?}");
    assert!(get(io, &Reader { packs: &reopened, pool: &BufferPool::new(1 << 20) }, lost, &key(5)).is_err());
    let mut writer = Writer::new(io, Reader { packs: &reopened, pool: &pool }, chunks::DEFAULT_SPACE).unwrap();
    let kept = build(io, &mut writer, &entries, 4096);
    writer.finish(io).unwrap();
    drop(reopened);
    let reopened = Packs::open(io, dir.path(), &[]).unwrap();
    let reader = Reader { packs: &reopened, pool: &BufferPool::new(1 << 20) };
    for e in entries.values().step_by(97) {
        assert_eq!(get(io, &reader, kept, &e.key).unwrap(), Some(e.value.clone()));
    }
}

#[test]
fn a_temporary_writer_reads_back_what_it_wrote_from_its_own_pack_and_the_next_drain_removes_the_pack_once_it_is_dropped()
 {
    let io = &mut Io::testing();
    let (dir, temp) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let packs = Packs::open(io, dir.path(), &[]).unwrap();
    let pool = BufferPool::new(1 << 20);
    let mut rng = Random(12);
    let entries: BTreeMap<Vec<u8>, Entry> = (0..100000).map(|i| (key(i), entry(&mut rng, i, true))).collect();
    let mut writer = Writer::temporary(io, Reader { packs: &packs, pool: &pool }, temp.path()).unwrap();
    let tree = build(io, &mut writer, &entries, 4096);
    assert!(tree.locator.is_known() && packs.read(io, &tree.address, tree.locator).is_err());
    for e in entries.values().step_by(97) {
        assert_eq!(get(io, &writer, tree, &e.key).unwrap(), Some(e.value.clone()));
    }
    assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 1);
    drop(writer);
    assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 1);
    packs.drain_removals(io).unwrap();
    assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 0);
    assert_eq!(
        std::fs::read_dir(dir.path())
            .unwrap()
            .filter(|e| e.as_ref().unwrap().path().extension().is_some_and(|x| x == "pack"))
            .count(),
        0
    );
}

#[test]
fn a_leaf_of_long_keys_sharing_a_prefix_stays_bounded_once_decoded() {
    let io = &mut Io::testing();
    let mut store = MemoryStore::new();
    let target = 8192;
    let mut builder = Builder::new(&mut store, target);
    for n in 0..2000u64 {
        let mut key = vec![b'x'; 2048];
        key.extend_from_slice(&n.to_be_bytes());
        builder.add(io, Entry::new(key, n.to_be_bytes())).unwrap();
    }
    let tree = builder.finish(io).unwrap().as_ref();
    pin(&store, |pin| {
        let mut cursor = Cursor::first(io, pin, tree)?;
        let mut leaves = 0;
        while cursor.is_valid() {
            if cursor.index() == 0 {
                leaves += 1;
                let bytes = cursor.node().heap_bytes();
                assert!(bytes <= 4 * target as usize + 4096, "a leaf takes {bytes} bytes decoded");
            }
            cursor.next(io, pin)?;
        }
        assert!(leaves > 100, "the tree has {leaves} leaves");
        Ok::<_, chunks::Error>(())
    })
    .unwrap();
}

/// Event is a key of a three-way walk with the base's, our, and their values.
type Event = (Vec<u8>, Option<Vec<u8>>, Option<Vec<u8>>, Option<Vec<u8>>);

fn three_way_events(
    io: &mut Io,
    store: &MemoryStore,
    base: impl Named,
    ours: impl Named,
    theirs: impl Named,
) -> Vec<Event> {
    let mut cursor = ThreeWayCursor::new(io, store, base, ours, theirs, &KeyOrder::Bytes).unwrap();
    let mut events = Vec::new();
    while let Some(change) = cursor.change() {
        let owned = |value: Option<&[u8]>| value.map(<[u8]>::to_vec);
        events.push((change.key().to_vec(), owned(change.base()), owned(change.ours()), owned(change.theirs())));
        cursor.advance(io).unwrap();
    }
    events
}

fn expected_events(trees: [&BTreeMap<Vec<u8>, Entry>; 3]) -> Vec<Event> {
    let keys: std::collections::BTreeSet<&Vec<u8>> = trees.iter().flat_map(|entries| entries.keys()).collect();
    let value = |entries: &BTreeMap<Vec<u8>, Entry>, key: &Vec<u8>| entries.get(key).map(|e| e.value.clone());
    let [base, ours, theirs] = trees;
    keys.into_iter()
        .map(|key| (key.clone(), value(base, key), value(ours, key), value(theirs, key)))
        .filter(|(_, base, ours, theirs)| ours != base || theirs != base)
        .collect()
}

fn edits_of_diff(io: &mut Io, store: &MemoryStore, from: impl Named, to: impl Named) -> Vec<Edit> {
    let mut edits = Vec::new();
    diff(io, store, from, to, &KeyOrder::Bytes, |_, change| {
        edits.push(match change.to() {
            Some(value) => Edit::Put(Entry::new(change.key(), value)),
            None => Edit::Delete(change.key().to_vec()),
        });
        Ok(true)
    })
    .unwrap();
    edits
}

#[test]
fn three_way_walks_report_every_changed_key_once_in_order_with_each_sides_value() {
    let io = &mut Io::testing();
    let states = [None, Some(b"a".to_vec()), Some(b"b".to_vec())];
    for case in 0..27usize.pow(3) {
        let mut store = MemoryStore::new();
        let mut maps = [BTreeMap::new(), BTreeMap::new(), BTreeMap::new()];
        for k in 0..3u64 {
            let mut code = case / 27usize.pow(k as u32) % 27;
            for map in &mut maps {
                if let Some(value) = &states[code % 3] {
                    map.insert(key(k), Entry::new(key(k), value.clone()));
                }
                code /= 3;
            }
        }
        let [base, ours, theirs] = [&maps[0], &maps[1], &maps[2]].map(|entries| build(io, &mut store, entries, 128));
        assert_eq!(
            three_way_events(io, &store, base, ours, theirs),
            expected_events([&maps[0], &maps[1], &maps[2]]),
            "case {case}"
        );
    }
    let mut rng = Random(77);
    for round in 0..20 {
        let mut store = MemoryStore::new();
        let base: BTreeMap<Vec<u8>, Entry> = (0..3000).map(|i| (key(i), entry(&mut rng, i, false))).collect();
        let [mut ours, mut theirs] = [base.clone(), base.clone()];
        for side in [&mut ours, &mut theirs] {
            for _ in 0..[1, 10, 200][round % 3] {
                let n = rng.below(3200);
                match rng.below(3) {
                    0 => side.remove(&key(n)),
                    _ => side.insert(key(n), entry(&mut rng, n, false)),
                };
            }
        }
        let n = rng.below(3000);
        ours.insert(key(n), entry(&mut rng, n, false));
        theirs.insert(key(n), ours[&key(n)].clone());
        let trees = [&base, &ours, &theirs].map(|entries| build(io, &mut store, entries, 128));
        assert_eq!(
            three_way_events(io, &store, trees[0], trees[1], trees[2]),
            expected_events([&base, &ours, &theirs]),
            "round {round}"
        );
    }
}

#[test]
fn a_diffs_changes_applied_to_its_first_tree_make_its_second() {
    let io = &mut Io::testing();
    let mut rng = Random(31);
    for round in 0..60 {
        let mut store = MemoryStore::new();
        let size = [0u64, 1, 4, 300, 3000][round % 5];
        let from: BTreeMap<Vec<u8>, Entry> = (0..size).map(|i| (key(i * 2), entry(&mut rng, i * 2, false))).collect();
        let mut to = from.clone();
        for _ in 0..[0, 1, 5, 100][round % 4] {
            let n = rng.below(size * 2 + 6);
            match rng.below(2) {
                0 => to.remove(&key(n)),
                _ => to.insert(key(n), entry(&mut rng, n, false)),
            };
        }
        let (a, b) = (build(io, &mut store, &from, 128), build(io, &mut store, &to, 128));
        let edits = edits_of_diff(io, &store, a, b);
        assert_eq!(edits.is_empty(), a == b, "round {round}");
        assert_eq!(mutate(io, &mut store, a, 128, edits, &Shape::default()).unwrap().as_ref(), b, "round {round}");
    }
}

#[test]
fn entries_written_one_at_a_time_in_any_order_make_the_tree_a_build_makes() {
    let io = &mut Io::testing();
    let mut rng = Random(11);
    let entries: Vec<Entry> = (0..5).map(|i| entry(&mut rng, i * 7, false)).collect();
    let sorted: BTreeMap<Vec<u8>, Entry> = entries.iter().map(|e| (e.key.clone(), e.clone())).collect();
    let mut store = MemoryStore::new();
    let expected = build(io, &mut store, &sorted, 64);
    let empty = build(io, &mut store, &BTreeMap::new(), 64);
    let mut order: Vec<usize> = (0..entries.len()).collect();
    let mut orders = 0;
    loop {
        let mut tree = empty;
        for &i in &order {
            tree = mutate(io, &mut store, tree, 64, vec![Edit::Put(entries[i].clone())], &Shape::default())
                .unwrap()
                .as_ref();
        }
        assert_eq!(tree, expected, "order {order:?}");
        orders += 1;
        let Some(i) = (0..order.len() - 1).rev().find(|&i| order[i] < order[i + 1]) else { break };
        let j = (i + 1..order.len()).rev().find(|&j| order[j] > order[i]).unwrap();
        order.swap(i, j);
        order[i + 1..].reverse();
    }
    assert_eq!(orders, 120);
}

#[test]
fn a_trees_root_gives_its_highest_tuple_id_after_builds_and_mutations() {
    let io = &mut Io::testing();
    let mut rng = Random(0x7363);
    let highest = |entries: &BTreeMap<Vec<u8>, Entry>| {
        entries.values().flat_map(|e| e.stamps.iter().map(|s| s.tuple)).max().unwrap_or(0)
    };
    for round in 0..60 {
        let target = [128u32, 256][round % 2];
        let mut store = MemoryStore::new();
        let size = [1u64, 50, 3000][round % 3];
        let mut entries = BTreeMap::new();
        for _ in 0..size {
            let n = rng.below(size * 4 + 1);
            entries.insert(key(n), entry(&mut rng, n, true));
        }
        let mut tree = build(io, &mut store, &entries, target);
        assert_eq!(max_tuple(io, &store, tree).unwrap(), highest(&entries), "round {round}: build");
        for _ in 0..3 {
            let mut edits = BTreeMap::new();
            for _ in 0..[1u64, 40, 400][rng.below(3) as usize] {
                let n = rng.below(size * 4 + 10);
                let edit = if rng.below(2) == 0 { Edit::Delete(key(n)) } else { Edit::Put(entry(&mut rng, n, true)) };
                edits.insert(key(n), edit);
            }
            if let Some(last) = entries.keys().next_back().cloned().filter(|_| rng.below(4) == 0) {
                edits.insert(last.clone(), Edit::Delete(last));
            }
            for edit in edits.values() {
                match edit {
                    Edit::Put(e) => entries.insert(e.key.clone(), e.clone()),
                    Edit::Delete(k) => entries.remove(k),
                };
            }
            tree = mutate(io, &mut store, tree, target, edits.into_values().collect(), &Shape::default())
                .unwrap()
                .as_ref();
            assert_eq!(max_tuple(io, &store, tree).unwrap(), highest(&entries), "round {round}: mutation");
        }
    }
    let mut store = MemoryStore::new();
    let blob = write_blob(io, &mut store, &vec![7u8; 1 << 20], 256).unwrap();
    assert_eq!(max_tuple(io, &store, blob).unwrap(), 0);
}

#[test]
fn edits_merged_in_parts_with_pauses_anywhere_make_the_tree_a_build_makes() {
    let io = &mut Io::testing();
    let mut rng = Random(0x8274);
    for round in 0..80 {
        let target = [64u32, 128, 512][round % 3];
        let mut store = MemoryStore::new();
        let size = [0u64, 1, 40, 700, 4000][round % 5];
        let mut entries: BTreeMap<Vec<u8>, Entry> =
            (0..size).map(|i| (key(i * 3), entry(&mut rng, i * 3, round % 2 == 0))).collect();
        let mut tree = build(io, &mut store, &entries, target);
        let mut edits = BTreeMap::new();
        for _ in 0..[1u64, 30, 600, 3000][rng.below(4) as usize] {
            let n = rng.below(size * 3 + 50);
            let edit = match rng.below(3) {
                0 => Edit::Delete(key(n)),
                _ => Edit::Put(entry(&mut rng, n, round % 2 == 0)),
            };
            edits.insert(key(n), edit);
        }
        for edit in edits.values() {
            match edit {
                Edit::Put(e) => entries.insert(e.key.clone(), e.clone()),
                Edit::Delete(k) => entries.remove(k),
            };
        }
        let every = round % 4 == 0;
        let mut edits = edits.into_values().peekable();
        let mut merger = Merger::new(io, &store, tree, target, &Shape::default()).unwrap();
        while edits.peek().is_some() {
            let part = if every { 1 } else { 1 + rng.below(200) as usize };
            merger.feed(io, &mut store, edits.by_ref().take(part).collect()).unwrap();
            if every || rng.below(5) == 0 {
                tree = merger.finish(io, &mut store).unwrap().as_ref();
                merger = Merger::new(io, &store, tree, target, &Shape::default()).unwrap();
            }
        }
        tree = merger.finish(io, &mut store).unwrap().as_ref();
        assert_eq!(tree, build(io, &mut store, &entries, target), "round {round}");
    }
}

#[test]
fn moves_within_a_node_walk_as_next_and_prev_do_and_report_false_on_an_invalid_cursor() {
    let io = &mut Io::testing();
    let mut rng = Random(77);
    let mut store = MemoryStore::new();
    let entries: BTreeMap<Vec<u8>, Entry> = (0..2000).map(|i| (key(i), entry(&mut rng, i, false))).collect();
    let tree = build(io, &mut store, &entries, 256);
    assert!(depth(io, &store, tree) >= 2);
    pin(&store, |pin| {
        let invalid = |cursor: &mut Cursor| !cursor.next_in_node() && !cursor.prev_in_node() && !cursor.is_valid();
        let mut cursor = Cursor::first(io, pin, tree).unwrap();
        let (mut walked, mut within) = (Vec::new(), 0);
        while cursor.is_valid() {
            walked.push(cursor.key().to_vec());
            match cursor.next_in_node() {
                true => within += 1,
                false => cursor.next(io, pin).unwrap(),
            }
        }
        assert_eq!(walked, entries.keys().cloned().collect::<Vec<_>>());
        assert!(within > 0 && within < entries.len() - 1);
        assert!(invalid(&mut cursor));
        let mut cursor = Cursor::last(io, pin, tree).unwrap();
        let mut walked = Vec::new();
        while cursor.is_valid() {
            walked.push(cursor.key().to_vec());
            if !cursor.prev_in_node() {
                cursor.prev(io, pin).unwrap();
            }
        }
        assert_eq!(walked, entries.keys().rev().cloned().collect::<Vec<_>>());
        assert!(invalid(&mut cursor));
        let mut past = Cursor::seek(io, pin, tree, &key(5000), &KeyOrder::Bytes).unwrap();
        assert!(invalid(&mut past));
    });
}

#[test]
fn a_writer_dropped_unfinished_leaves_its_pack_s_file_for_the_next_drain_to_remove() {
    let io = &mut Io::testing();
    let dir = tempfile::tempdir().unwrap();
    let packs = Packs::open(io, dir.path(), &[]).unwrap();
    let pool = BufferPool::new(1 << 20);
    let mut rng = Random(13);
    let entries: BTreeMap<Vec<u8>, Entry> = (0..1000).map(|i| (key(i), entry(&mut rng, i, true))).collect();
    let mut writer = Writer::new(io, Reader { packs: &packs, pool: &pool }, chunks::DEFAULT_SPACE).unwrap();
    build(io, &mut writer, &entries, 4096);
    let names = || std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name()).collect::<Vec<_>>();
    assert!(names().iter().any(|name| name.to_string_lossy().ends_with(".pack.tmp")));
    drop(writer);
    assert!(names().iter().any(|name| name.to_string_lossy().ends_with(".pack.tmp")), "the drop removed the file");
    assert!(packs.numbers(io).is_empty(), "a dropped writer's pack was listed");
    packs.drain_removals(io).unwrap();
    assert_eq!(names().iter().filter(|name| name.to_string_lossy().contains(".pack")).count(), 0);
}

#[test]
fn a_walk_reading_each_leaf_s_stamps_once_reads_every_entry_s_stamps() {
    let io = &mut Io::testing();
    let mut store = MemoryStore::new();
    let mut rng = Random(14);
    let entries: BTreeMap<Vec<u8>, Entry> = (0..2000).map(|i| (key(i), entry(&mut rng, i, true))).collect();
    let tree = build(io, &mut store, &entries, 512);
    pin(&store, |pin| {
        let (mut cursor, mut leaf) = (Cursor::first(io, pin, tree)?, LeafStamps::default());
        for entry in entries.values() {
            assert_eq!(leaf.of(io, pin, &cursor)?, entry.stamps);
            assert_eq!(leaf.of(io, pin, &cursor)?, cursor.stamps(io, pin)?);
            cursor.next(io, pin)?;
        }
        Ok::<_, chunks::Error>(())
    })
    .unwrap();
}

#[test]
fn a_pooled_leaf_s_stamps_are_read_from_its_pack_once_and_match_the_stored_chunk_s() {
    let io = &mut Io::testing();
    let dir = tempfile::tempdir().unwrap();
    let packs = Packs::open(io, dir.path(), &[]).unwrap();
    let pool = BufferPool::new(1 << 20);
    let mut rng = Random(15);
    let entries: BTreeMap<Vec<u8>, Entry> = (0..5000).map(|i| (key(i), entry(&mut rng, i, true))).collect();
    let mut writer = Writer::new(io, Reader { packs: &packs, pool: &pool }, chunks::DEFAULT_SPACE).unwrap();
    let tree = build(io, &mut writer, &entries, 8192);
    writer.finish(io).unwrap();
    let reopened = Packs::open(io, dir.path(), &[]).unwrap();
    let pool = BufferPool::new(64 << 20);
    let reader = Reader { packs: &reopened, pool: &pool };
    pin(&reader, |pin| {
        let cursor = Cursor::seek(io, pin, tree, &key(2345), &KeyOrder::Bytes).unwrap();
        let leaf = cursor.node_tree();
        let before = pool.bytes();
        let first = pin.stamps(io, leaf).unwrap();
        assert_eq!(pool.bytes(), before, "the pool didn't keep and charge the leaf's stamps with its read");
        assert!(Arc::ptr_eq(&first, &pin.stamps(io, leaf).unwrap()), "the leaf's stamps were read again");
        assert!(Arc::ptr_eq(
            &first,
            &pool.stamps(io, reopened.id(), &leaf, |_| panic!("the leaf's stamps were read again")).unwrap()
        ));
        assert_eq!(*first, stamps_of(&reopened.read(io, &leaf.address, leaf.locator).unwrap()).unwrap());
        assert_eq!(cursor.stamps(io, pin).unwrap(), entries[&key(2345)].stamps);
    });
}

#[test]
fn a_pool_frees_the_stamps_it_keeps_with_the_nodes_it_evicts() {
    let io = &mut Io::testing();
    let mut store = MemoryStore::new();
    let mut rng = Random(16);
    let entries: BTreeMap<Vec<u8>, Entry> = (0..60).map(|i| (key(i), entry(&mut rng, i, true))).collect();
    let big = build(io, &mut store, &entries, 1 << 20);
    let small = build(io, &mut store, &BTreeMap::from([(key(0), entries[&key(0)].clone())]), 1 << 20);
    let read = |io: &mut Io, tree: TreeRef| store.read(io, &tree.address, tree.locator).unwrap();
    let pool = BufferPool::new(1 << 20);
    let node = read(io, big);
    pool.insert(io, 0, big, node, None, 0);
    let with_node = pool.bytes();
    let stamps = pool.stamps(io, 0, &big, |io| store.stamps(io, &big.address, big.locator)).unwrap();
    assert_eq!(*stamps, store.stamps(io, &big.address, big.locator).unwrap());
    assert!(pool.bytes() > with_node, "the pool doesn't charge the stamps it keeps");
    pool.set_budget(0);
    let node = read(io, small);
    pool.insert(io, 0, small, node, None, 0);
    assert!(!pool.contains(0, &big));
    let alone = BufferPool::new(1 << 20);
    let node = read(io, small);
    alone.insert(io, 0, small, node, None, 0);
    assert_eq!(pool.bytes(), alone.bytes(), "the pool still charges an evicted node's stamps");
    pool.stamps(io, 0, &big, |io| store.stamps(io, &big.address, big.locator)).unwrap();
    assert_eq!(pool.bytes(), alone.bytes(), "the pool charges the stamps of a node it doesn't have");
}

#[test]
fn a_fold_through_a_writer_that_wrote_another_copy_of_a_leaf_keeps_its_own_copys_stamps() {
    let io = &mut Io::testing();
    let dir = tempfile::tempdir().unwrap();
    let packs = Packs::open(io, dir.path(), &[]).unwrap();
    let pool = BufferPool::new(1 << 20);
    fn entry(n: u64, tuple: u64) -> Entry {
        Entry { key: key(n), value: b"same".to_vec(), addresses: Vec::new(), stamps: vec![Stamp { txn: 1, tuple }] }
    }
    fn fold(io: &mut Io, writer: &mut impl Branded) -> TreeRef {
        let ours: BTreeMap<_, _> = (0..3).map(|n| (key(n), entry(n, 100 + n))).collect();
        let theirs: BTreeMap<_, _> = (0..3).map(|n| (key(n), entry(n, n + 1))).collect();
        let ours = build(io, &mut *writer, &ours, 8192);
        let theirs = build(io, &mut *writer, &theirs, 8192);
        assert_eq!(ours.address, theirs.address);
        assert_ne!(ours.locator, theirs.locator);
        mutate(io, &mut *writer, ours, 8192, vec![Edit::Put(entry(3, 103))], &Shape::default()).unwrap().as_ref()
    }
    let stamps = |io: &mut Io, store: &dyn NodeStore, tree: TreeRef| {
        pin(store, |pin| {
            let (mut cursor, mut stamps) = (Cursor::first(io, pin, tree)?, Vec::new());
            while cursor.is_valid() {
                stamps.push(cursor.stamps(io, pin)?);
                cursor.next(io, pin)?;
            }
            Ok::<_, chunks::Error>(stamps)
        })
        .unwrap()
    };
    let expected: Vec<Vec<Stamp>> = (0..4).map(|n| vec![Stamp { txn: 1, tuple: 100 + n }]).collect();
    let mut writer = Writer::new(io, Reader { packs: &packs, pool: &pool }, chunks::DEFAULT_SPACE).unwrap();
    let folded = fold(io, &mut writer);
    assert_eq!(stamps(io, &writer, folded), expected);
    writer.finish(io).unwrap();
    assert_eq!(stamps(io, &Reader { packs: &packs, pool: &pool }, folded), expected);
    let mut temporary = Writer::temporary(io, Reader { packs: &packs, pool: &pool }, dir.path()).unwrap();
    let folded = fold(io, &mut temporary);
    assert_eq!(stamps(io, &temporary, folded), expected);
}

#[test]
fn seeks_past_a_key_find_the_first_key_above_it_in_the_leaf_that_holds_it() {
    let io = &mut Io::testing();
    let mut rng = Random(11);
    let mut store = MemoryStore::new();
    let entries: BTreeMap<Vec<u8>, Entry> = (0..5000).map(|i| (key(i * 2), entry(&mut rng, i * 2, false))).collect();
    let tree = build(io, &mut store, &entries, 256);
    assert!(depth(io, &store, tree) >= 3);
    pin(&store, |pin| {
        let (mut cursor, mut ends) = (Cursor::first(io, pin, tree).unwrap(), Vec::new());
        while cursor.is_valid() {
            if !cursor.next_in_node() {
                ends.push((u64::from_be_bytes(cursor.key().try_into().unwrap()), cursor.node_tree()));
                cursor.next(io, pin).unwrap();
            }
        }
        assert!(ends.len() > 10);
        for &(end, leaf) in &ends {
            for (sought, in_leaf) in [(end, false), (end + 1, false), (end - 1, true), (end - 4, true)] {
                let cursor = Cursor::seek_past(io, pin, tree, &key(sought), &KeyOrder::Bytes).unwrap();
                let expected = entries.range((Bound::Excluded(key(sought)), Bound::Unbounded)).next();
                assert_eq!(cursor.is_valid(), expected.is_some(), "{sought}");
                if let Some((k, _)) = expected {
                    assert_eq!(cursor.key(), k.as_slice(), "{sought}");
                    assert_eq!(cursor.node_tree() == leaf, in_leaf, "{sought} in the leaf ending at {end}");
                }
            }
            let at = Cursor::seek(io, pin, tree, &key(end), &KeyOrder::Bytes).unwrap();
            assert_eq!((at.key(), at.node_tree()), (key(end).as_slice(), leaf));
        }
    });
}

/// Recorded is a store over a shared one that records the address of every chunk it writes.
struct Recorded {
    store: Arc<std::sync::Mutex<MemoryStore>>,
    written: Vec<chunks::Address>,
}

impl Branded for Recorded {
    type Brand = Loose;

    fn wrote(&self, _: chunks::Locator) -> bool {
        true
    }
}

impl NodeStore for Recorded {
    fn read(
        &self,
        io: &mut Io,
        address: &chunks::Address,
        locator: chunks::Locator,
    ) -> chunks::Result<Arc<trees::Node>> {
        self.store.lock().unwrap().read(io, address, locator)
    }

    fn stamps(
        &self,
        io: &mut Io,
        address: &chunks::Address,
        locator: chunks::Locator,
    ) -> chunks::Result<chunks::Stamps> {
        self.store.lock().unwrap().stamps(io, address, locator)
    }

    fn read_record(
        &self,
        io: &mut Io,
        address: &chunks::Address,
        locator: chunks::Locator,
    ) -> chunks::Result<chunks::Chunk> {
        self.store.lock().unwrap().read_record(io, address, locator)
    }

    fn write(
        &mut self,
        io: &mut Io,
        hashed: Vec<u8>,
        locators: &[chunks::Locator],
        stamps: &chunks::Stamps,
    ) -> chunks::Result<TreeRef> {
        let tree = self.store.lock().unwrap().write(io, hashed, locators, stamps)?;
        self.written.push(tree.address);
        Ok(tree)
    }

    fn as_dyn(&self) -> &dyn NodeStore {
        self
    }
}

#[test]
fn a_parallel_fold_writes_the_nodes_a_fold_on_one_thread_writes() {
    let io = &mut Io::testing();
    let mut rng = Random(0x7406_c2c2);
    let (mut ranges, mut overflows) = (0, 0);
    for round in 0..500 {
        let target = [128u32, 256, 512][round % 3];
        let stamps = round % 2 == 0;
        let shape = match round % 5 {
            0 => Shape { summarizer: Some(Summarizer::Fn(span)), ..Shape::default() },
            1 => Shape { order: KeyOrder::Compare(Arc::new(Reversed)), ..Shape::default() },
            _ => Shape::default(),
        };
        let reversed = round % 5 == 1;
        let value = |rng: &mut Random| -> Vec<u8> {
            let len = if rng.below(8) == 0 { rng.below(4 * target as u64 + 200) } else { rng.below(40) };
            (0..len).map(|_| rng.below(256) as u8).collect()
        };
        let size = [50u64, 500, 3000, 12000][round % 4];
        let mut entries = BTreeMap::new();
        for _ in 0..size {
            let n = rng.below(size * 4 + 1);
            let stamps = (0..stamps as u64).map(|_| Stamp { txn: rng.below(1000), tuple: n }).collect();
            entries.insert(key(n), Entry { key: key(n), value: value(&mut rng), addresses: Vec::new(), stamps });
        }
        let mut edits = BTreeMap::new();
        let edit_count = [1u64, 10, 100, 1000, size][rng.below(5) as usize];
        let (low, span_of) = match rng.below(3) {
            0 => (rng.below(size * 4), size / 4 + 1),
            _ => (0, size * 4 + 10),
        };
        for _ in 0..edit_count {
            let n = low + rng.below(span_of);
            let edit = match rng.below(3) {
                0 => Edit::Delete(key(n)),
                _ => {
                    let stamps = (0..stamps as u64).map(|_| Stamp { txn: rng.below(1000), tuple: n }).collect();
                    Edit::Put(Entry { key: key(n), value: value(&mut rng), addresses: Vec::new(), stamps })
                }
            };
            edits.insert(key(n), edit);
        }
        if rng.below(20) == 0 {
            edits = entries.keys().map(|k| (k.clone(), Edit::Delete(k.clone()))).collect();
        }
        let mut edits: Vec<Edit> = edits.into_values().collect();
        if reversed {
            edits.reverse();
        }
        let old_target = if round % 11 == 0 { target * 2 } else { target };
        let shared = |io: &mut Io| {
            let mut store = MemoryStore::new();
            let mut builder = Builder::shaped(&mut store, old_target, &shape);
            let ordered: Vec<&Entry> =
                if reversed { entries.values().rev().collect() } else { entries.values().collect() };
            for entry in ordered {
                builder.add(io, entry.clone()).unwrap();
            }
            let tree = builder.finish(io).unwrap().as_ref();
            (Arc::new(std::sync::Mutex::new(store)), tree)
        };
        let (serial_store, tree) = shared(io);
        let mut serial = Recorded { store: serial_store, written: Vec::new() };
        let expected = mutate(io, &mut serial, tree, target, edits.clone(), &shape).unwrap().as_ref();
        let (parallel_store, same) = shared(io);
        assert_eq!(same, tree);
        let workers = 2 + round % 7;
        let mut stores: Vec<Recorded> =
            (0..workers).map(|_| Recorded { store: parallel_store.clone(), written: Vec::new() }).collect();
        let (main, rest) = stores.split_first_mut().unwrap();
        let mut helpers: Vec<&mut (dyn NodeStore + Send)> = rest.iter_mut().map(|store| store as _).collect();
        let (folded, overflowed) = trees::fold_parallel(io, main, &mut helpers, tree, target, &edits, &shape).unwrap();
        assert_eq!(folded.as_ref(), expected, "round {round}: a parallel fold made another tree");
        let mut written: Vec<_> = stores.iter().flat_map(|store| store.written.iter().copied()).collect();
        let mut serial_written = serial.written;
        written.sort();
        serial_written.sort();
        assert_eq!(written, serial_written, "round {round}: a parallel fold wrote other nodes");
        (ranges, overflows) = (ranges + workers - 1, overflows + overflowed);
    }
    println!("{overflows} of {ranges} range starts settled by walking a range again");
    assert!(overflows * 200 <= ranges, "{overflows} of {ranges} range starts were settled by walking a range again");
}

#[test]
fn a_mutation_that_leaves_a_deep_tree_one_leaf_gives_the_tree_a_build_gives() {
    let io = &mut Io::testing();
    for kept in [1, 2, 3, 40] {
        let mut store = MemoryStore::new();
        let entries: BTreeMap<_, _> = (0..3000).map(|n| (key(n), Entry::new(key(n), vec![n as u8; 8]))).collect();
        let tree = build(io, &mut store, &entries, 128);
        assert!(depth(io, &store, tree) > 2);
        let edits = entries.keys().skip(kept).map(|key| Edit::Delete(key.clone())).collect();
        let entries: BTreeMap<_, _> = entries.into_iter().take(kept).collect();
        let tree = mutate(io, &mut store, tree, 128, edits, &Shape::default()).unwrap().as_ref();
        assert_eq!(tree, build(io, &mut store, &entries, 128), "{kept} entries kept");
        if kept == 1 {
            assert_eq!(depth(io, &store, tree), 1);
        }
    }
}

#[test]
fn a_parallel_build_writes_the_nodes_a_builder_writes() {
    let io = &mut Io::testing();
    let mut rng = Random(0x7406_b3b3);
    let (mut ranges, mut again) = (0, 0);
    for round in 0..500 {
        let target = [128u32, 256, 512][round % 3];
        let stamps = round % 2 == 0;
        let shape = match round % 5 {
            0 => Shape { summarizer: Some(Summarizer::Fn(span)), ..Shape::default() },
            1 => Shape { order: KeyOrder::Compare(Arc::new(Reversed)), ..Shape::default() },
            _ => Shape::default(),
        };
        let value = |rng: &mut Random| -> Vec<u8> {
            let len = if rng.below(8) == 0 { rng.below(4 * target as u64 + 200) } else { rng.below(40) };
            (0..len).map(|_| rng.below(256) as u8).collect()
        };
        let size = [0u64, 1, 50, 500, 3000, 12000][round % 6];
        let mut entries = BTreeMap::new();
        for _ in 0..size {
            let n = rng.below(size * 4 + 1);
            let stamps = (0..stamps as u64).map(|_| Stamp { txn: rng.below(1000), tuple: n }).collect();
            entries.insert(key(n), Entry { key: key(n), value: value(&mut rng), addresses: Vec::new(), stamps });
        }
        let mut entries: Vec<Entry> = entries.into_values().collect();
        if round % 5 == 1 {
            entries.reverse();
        }
        let count = [1usize, 2, 64, 1 + rng.below(16) as usize][round % 4];
        let mut cuts: Vec<usize> = (1..count).map(|_| rng.below(entries.len() as u64 + 1) as usize).collect();
        cuts.sort();
        let bounds: Vec<(usize, usize)> =
            [0].into_iter().chain(cuts.iter().copied()).zip(cuts.iter().copied().chain([entries.len()])).collect();
        let open = |_: &mut chunks::thread::Io, range: usize| {
            Ok(entries[bounds[range].0..bounds[range].1].iter().cloned().map(Ok))
        };
        let mut serial = Recorded { store: Arc::default(), written: Vec::new() };
        let mut builder = Builder::shaped(&mut serial, target, &shape);
        for entry in &entries {
            builder.add(io, entry.clone()).unwrap();
        }
        let expected = builder.finish(io).unwrap().as_ref();
        let shared = Arc::default();
        let workers = [1usize, 2, 8, 2 + round % 7][round % 4];
        let mut stores: Vec<Recorded> =
            (0..workers).map(|_| Recorded { store: Arc::clone(&shared), written: Vec::new() }).collect();
        let (main, rest) = stores.split_first_mut().unwrap();
        let mut helpers: Vec<&mut (dyn NodeStore + Send)> = rest.iter_mut().map(|store| store as _).collect();
        let (built, streamed) = trees::build_parallel(io, main, &mut helpers, target, &shape, count, open).unwrap();
        assert_eq!(built.as_ref(), expected, "round {round}: a parallel build made another tree");
        let mut written: Vec<_> = stores.iter().flat_map(|store| store.written.iter().copied()).collect();
        let mut serial_written = serial.written;
        written.sort();
        serial_written.sort();
        assert_eq!(written, serial_written, "round {round}: a parallel build wrote other nodes");
        (ranges, again) = (ranges + count, again + streamed);
    }
    println!("{again} of {ranges} ranges streamed again");
    assert!(again * 50 <= ranges, "{again} of {ranges} ranges were streamed again");
}

#[test]
fn a_leaf_read_from_its_pack_keeps_its_stamps_with_it_in_the_pool_only_when_it_has_them() {
    let io = &mut Io::testing();
    let dir = tempfile::tempdir().unwrap();
    let packs = Packs::open(io, dir.path(), &[]).unwrap();
    let pool = BufferPool::new(1 << 24);
    let mut writer = Writer::new(io, Reader { packs: &packs, pool: &pool }, chunks::DEFAULT_SPACE).unwrap();
    let mut trees = Vec::new();
    for stamped in [true, false] {
        let mut builder = Builder::new(&mut writer, 4096);
        for n in 0..2000u64 {
            let stamps = if stamped { vec![Stamp { txn: 7, tuple: n + 1 }] } else { Vec::new() };
            builder.add(io, Entry { key: key(n), value: vec![n as u8; 40], addresses: Vec::new(), stamps }).unwrap();
        }
        trees.push(builder.finish(io).unwrap().as_ref());
    }
    writer.finish(io).unwrap();
    drop(pool);
    let reopened = Packs::open(io, dir.path(), &[]).unwrap();
    let pool = BufferPool::new(1 << 24);
    let reader = Reader { packs: &reopened, pool: &pool };
    let leaf =
        |io: &mut Io, tree| pin(&reader, |pin| Cursor::first(io, pin, tree).map(|cursor| cursor.node_tree())).unwrap();
    let (stamped, unstamped) = (leaf(io, trees[0]), leaf(io, trees[1]));
    let again = |_: &mut Io| Err(chunks::Error::corrupt("the leaf was read again"));
    let stamps = pool.stamps(io, reopened.id(), &stamped, again).unwrap();
    assert_eq!(stamps.first(0), Some(Stamp { txn: 7, tuple: 1 }));
    assert!(pool.stamps(io, reopened.id(), &unstamped, again).is_err());
}

#[test]
fn repositories_sharing_a_pool_read_the_stamps_of_their_own_copy_of_a_node() {
    let io = &mut Io::testing();
    let pool = BufferPool::new(1 << 24);
    let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    let packs: Vec<Packs> = dirs.iter().map(|dir| Packs::open(io, dir.path(), &[]).unwrap()).collect();
    let mut roots = Vec::new();
    for (txn, packs) in [1000, 1001].into_iter().zip(&packs) {
        let mut writer = Writer::new(io, Reader { packs, pool: &pool }, chunks::DEFAULT_SPACE).unwrap();
        let mut builder = Builder::new(&mut writer, 4096);
        for n in 0..4u64 {
            let stamps = vec![Stamp { txn, tuple: n + 1 }];
            builder.add(io, Entry { key: key(n), value: vec![n as u8; 40], addresses: Vec::new(), stamps }).unwrap();
        }
        roots.push(builder.finish(io).unwrap().as_ref());
        writer.finish(io).unwrap();
    }
    assert_eq!(roots[0], roots[1], "the two copies of the leaf are at different places");
    for (txn, packs) in [1000, 1001].into_iter().zip(&packs) {
        let reader = Reader { packs, pool: &pool };
        let stamps =
            pin(&reader, |pin| Cursor::first(io, pin, roots[0]).and_then(|_| pin.stamps(io, roots[0]))).unwrap();
        assert_eq!(stamps.first(0), Some(Stamp { txn, tuple: 1 }), "a repository read another's stamps");
    }
}

#[test]
fn a_purge_takes_out_the_nodes_read_through_unlisted_packs_and_turns_away_nodes_read_before_it() {
    let io = &mut Io::testing();
    let mut store = MemoryStore::new();
    let mut rng = Random(17);
    let entries: BTreeMap<Vec<u8>, Entry> = (0..60).map(|i| (key(i), entry(&mut rng, i, true))).collect();
    let built = build(io, &mut store, &entries, 1 << 20);
    let node = store.read(io, &built.address, built.locator).unwrap();
    let at = |pack: u32| Tree::decoded(built.address, chunks::Locator { pack, offset: 0, len: 1 });
    let pool = BufferPool::new(1 << 20);
    let before = pool.purges();
    pool.insert(io, 1, at(5), node.clone(), None, before);
    pool.insert(io, 1, at(6), node.clone(), None, before);
    pool.insert(io, 2, at(5), node.clone(), None, before);
    let full = pool.bytes();
    pool.purge(io, 1, |_, pack| pack == 6);
    assert!(!pool.contains(1, &at(5)));
    assert!(pool.contains(1, &at(6)) && pool.contains(2, &at(5)), "a purge took out another pack's or packs' node");
    assert!(pool.bytes() < full, "the pool still charges a purged node");
    pool.insert(io, 1, at(5), node.clone(), None, before);
    assert!(!pool.contains(1, &at(5)), "a node read before a purge came back after it");
    pool.insert(io, 1, at(5), node, None, pool.purges());
    assert!(pool.contains(1, &at(5)));
}

#[test]
fn spread_keys_take_leaves_last_keys_and_whole_leaves_evenly_in_key_order() {
    let io = &mut Io::testing();
    let mut store = MemoryStore::new();
    let mut rng = Random(23);
    let entries: BTreeMap<Vec<u8>, Entry> = (0..20_000).map(|i| (key(i), entry(&mut rng, i, false))).collect();
    let tree = build(io, &mut store, &entries, 512);
    let every = spread_keys(io, &store, tree, usize::MAX, usize::MAX).unwrap();
    assert_eq!((every.entries, every.lasts_entries), (20_000, 20_000));
    assert_eq!(every.lasts.last().unwrap().0, key(19_999));
    assert!(every.lasts.windows(2).all(|pair| pair[0].0 < pair[1].0));
    let read: Vec<Vec<u8>> = every.leaves.concat();
    assert_eq!(read, entries.keys().cloned().collect::<Vec<_>>());
    let few = spread_keys(io, &store, tree, 2, 3).unwrap();
    assert!(few.leaves.len() <= 3 && few.lasts.len() < every.lasts.len() && few.lasts_entries < 20_000);
    assert!(few.lasts.windows(2).all(|pair| pair[0].0 < pair[1].0));
    assert_eq!(spread_keys(io, &store, tree, 2, 3).unwrap().lasts, few.lasts);
    for spread in [&every, &few] {
        assert_eq!(spread.leaf_lasts.len(), spread.leaves.len());
        assert!(
            spread.leaves.iter().zip(&spread.leaf_lasts).all(|(leaf, &at)| *leaf.last().unwrap() == spread.lasts[at].0)
        );
    }
    let small: BTreeMap<Vec<u8>, Entry> = entries.iter().take(5).map(|(k, e)| (k.clone(), e.clone())).collect();
    let leaf = build(io, &mut store, &small, 1 << 20);
    let one = spread_keys(io, &store, leaf, 2, 3).unwrap();
    assert!(one.lasts.is_empty() && one.leaf_lasts.is_empty());
    assert_eq!((one.entries, one.leaves.concat()), (5, small.keys().cloned().collect::<Vec<_>>()));
}

#[test]
fn a_writer_reads_the_stamps_of_a_pooled_node_from_the_pool() {
    let io = &mut Io::testing();
    let dir = tempfile::tempdir().unwrap();
    let packs = Packs::open(io, dir.path(), &[]).unwrap();
    let pool = BufferPool::new(1 << 20);
    let reader = Reader { packs: &packs, pool: &pool };
    let mut rng = Random(5);
    let entries: BTreeMap<Vec<u8>, Entry> = (0..50).map(|i| (key(i), entry(&mut rng, i, true))).collect();
    let mut writer = Writer::new(io, reader, chunks::DEFAULT_SPACE).unwrap();
    let tree = build(io, &mut writer, &entries, 1 << 20);
    writer.finish(io).unwrap();
    assert_eq!(count(io, &reader, tree).unwrap(), 50);
    let pooled = cached_stamps(io, &reader, tree).unwrap();
    let writer = Writer::new(io, reader, chunks::DEFAULT_SPACE).unwrap();
    let (first, again) = (cached_stamps(io, &writer, tree).unwrap(), cached_stamps(io, &writer, tree).unwrap());
    assert!(Arc::ptr_eq(&first, &pooled) && Arc::ptr_eq(&again, &pooled));
}

#[test]
fn a_mutate_that_changes_nothing_writes_its_root_again_into_the_writers_own_pack() {
    let io = &mut Io::testing();
    let dir = tempfile::tempdir().unwrap();
    let (packs, pool) = (Packs::open(io, dir.path(), &[]).unwrap(), BufferPool::new(1 << 20));
    let mut rng = Random(5);
    let named = |n: u64| format!("a shared prefix/{n:0width$}", width = 1 + n as usize % 4).into_bytes();
    let entries: BTreeMap<Vec<u8>, Entry> =
        (0..20).map(|n| (named(n), Entry { key: named(n), ..entry(&mut rng, n, true) })).collect();
    let mut writer = Writer::new(io, Reader { packs: &packs, pool: &pool }, chunks::DEFAULT_SPACE).unwrap();
    let stored = build(io, &mut writer, &entries, 4096);
    writer.finish(io).unwrap();
    let mut writer = Writer::new(io, Reader { packs: &packs, pool: &pool }, chunks::DEFAULT_SPACE).unwrap();
    let again = mutate(io, &mut writer, stored, 4096, Vec::new(), &Shape::default()).unwrap().as_ref();
    assert_eq!(again.address, stored.address, "a mutate that changes nothing made another tree");
    assert!(writer.wrote(again.locator), "the root it returns isn't in the writer's own pack");
    for e in entries.values() {
        assert_eq!(get(io, &writer, again, &e.key).unwrap(), Some(e.value.clone()));
    }
    pin(&writer, |pin| {
        let cursor = Cursor::seek(io, pin, again, &named(12), &KeyOrder::Bytes).unwrap();
        assert_eq!(cursor.stamps(io, pin).unwrap(), entries[&named(12)].stamps);
    });
}
#[test]
fn a_walk_of_a_tree_the_pool_holds_whole_stops_within_a_node_once_the_threads_stop_is_raised() {
    let io = &mut Io::testing();
    let dir = tempfile::tempdir().unwrap();
    let packs = Packs::open(io, dir.path(), &[]).unwrap();
    let pool = BufferPool::new(64 << 20);
    let mut rng = Random(17);
    let entries: BTreeMap<Vec<u8>, Entry> = (0..20000).map(|i| (key(i), entry(&mut rng, i, true))).collect();
    let mut writer = Writer::new(io, Reader { packs: &packs, pool: &pool }, chunks::DEFAULT_SPACE).unwrap();
    let tree = build(io, &mut writer, &entries, 4096);
    writer.finish(io).unwrap();
    let reader = Reader { packs: &packs, pool: &pool };
    let walk = |io: &mut Io| {
        pin(&reader, |pin| {
            let (mut cursor, mut walked) = (Cursor::first(io, pin, tree)?, 0);
            while cursor.is_valid() {
                walked += 1;
                cursor.next(io, pin)?;
            }
            Ok::<_, chunks::Error>(walked)
        })
    };
    assert_eq!(walk(io).unwrap(), 20000);
    io.stop().raise_at(3);
    assert!(matches!(walk(io), Err(chunks::Error::Stopped(_))), "a walk of pooled nodes went on past a raised stop");
}
