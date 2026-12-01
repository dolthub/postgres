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

//! Tests that a walk over a whole tree takes memory for a batch of its leaves, not for the tree, and that the nodes
//! another thread evicts meanwhile wait for reclamation no longer than they were evicted and are all freed, measured
//! by a counting allocator.

use std::sync::atomic::{AtomicBool, Ordering};

use chunks::Packs;
use chunks::io::{IO_NORMAL, IO_RELATION, IoOp, counted_io};
use chunks::thread::Io;
use trees::{BufferPool, Builder, Cursor, Entry, Reader, Writer, pin, release, walk};

/// ALLOCATOR counts the test's allocations.
#[global_allocator]
static ALLOCATOR: dhat::Alloc = dhat::Alloc;

#[test]
fn a_walk_over_a_tree_larger_than_its_pool_frees_its_leaves_and_another_threads_evicted_nodes_as_it_goes() {
    let io = &mut Io::testing();
    let _profiler = dhat::Profiler::builder().testing().build();
    let dir = tempfile::tempdir().unwrap();
    let packs = Packs::open(io, dir.path(), &[]).unwrap();
    let pool = BufferPool::new(1 << 20);
    let mut writer = Writer::new(io, Reader { packs: &packs, pool: &pool }, chunks::DEFAULT_SPACE).unwrap();
    let mut builder = Builder::new(&mut writer, 1024);
    let entries = 300000u64;
    for n in 0..entries {
        let entry = Entry {
            key: n.to_be_bytes().to_vec(),
            value: vec![n as u8; 100],
            addresses: Vec::new(),
            stamps: Vec::new(),
        };
        builder.add(io, entry).unwrap();
    }
    let tree = builder.finish(io).unwrap().as_ref();
    writer.finish(io).unwrap();
    drop(pool);
    let reopened = Packs::open(io, dir.path(), &[]).unwrap();
    let size = entries as usize * 108;
    let mut largest_node = 0;
    for alongside in [false, true] {
        let pool = BufferPool::new(1 << 20);
        let reader = Reader { packs: &reopened, pool: &pool };
        release();
        let before = dhat::HeapStats::get().curr_bytes;
        let (mut cursor, mut walked, mut peak) = (pin(&reader, |pin| Cursor::first(io, pin, tree)).unwrap(), 0, 0);
        let stop = AtomicBool::new(!alongside);
        let read = chunks::thread::scope(io, |scope, io| {
            let lookups = scope.spawn(|io| {
                let pool = BufferPool::new(1 << 20);
                let reader = Reader { packs: &reopened, pool: &pool };
                let ((), io) = counted_io(|| {
                    let mut n = 0u64;
                    while !stop.load(Ordering::Relaxed) {
                        trees::get(io, &reader, tree, &(n * 7919 % entries).to_be_bytes()).unwrap();
                        n += 1;
                    }
                });
                io.counts[IO_RELATION][IO_NORMAL][IoOp::Read as usize] as usize
            });
            walk(io, &reader, &mut cursor, |_, _, cursor| {
                walked += 1;
                largest_node = largest_node.max(size_of::<trees::Node>() + cursor.node().heap_bytes());
                peak = peak.max(dhat::HeapStats::get().curr_bytes.saturating_sub(before));
                Ok(false)
            })
            .unwrap();
            stop.store(true, Ordering::Relaxed);
            lookups.join(io).unwrap()
        });
        assert_eq!(walked, entries);
        let evicted = read * (largest_node + 512);
        assert!(peak < size / 4 + evicted, "the walk took {peak} bytes over a tree of {size} bytes of entries");
        drop(cursor);
        release();
        let left = dhat::HeapStats::get().curr_bytes.saturating_sub(before);
        assert!(left < 2 << 20, "{left} bytes stayed after the walk and the lookups beside it ended");
    }
}
