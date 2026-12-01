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

//! Tests that a cursor left open between steps, as a scan, an open SQL cursor, or a portal leaves its cursor while
//! control is outside the tree, keeps no thread's evicted nodes from being freed, measured by a counting allocator.

use chunks::Packs;
use chunks::io::{IO_NORMAL, IO_RELATION, IoOp, counted_io};
use chunks::thread::Io;
use trees::{BufferPool, Builder, Cursor, Entry, Reader, Writer, pin, release};

/// ALLOCATOR counts the test's allocations.
#[global_allocator]
static ALLOCATOR: dhat::Alloc = dhat::Alloc;

#[test]
fn a_cursor_left_open_between_steps_lets_another_threads_evicted_nodes_be_freed() {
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
    let pool = BufferPool::new(1 << 20);
    let reader = Reader { packs: &reopened, pool: &pool };
    release();
    let before = dhat::HeapStats::get().curr_bytes;
    let mut cursor = pin(&reader, |pin| Cursor::first(io, pin, tree)).unwrap();
    for _ in 0..1000 {
        pin(&reader, |pin| cursor.next(io, pin)).unwrap();
    }
    let read = chunks::thread::scope(io, |scope, io| {
        scope
            .spawn(|io| {
                let pool = BufferPool::new(1 << 20);
                let reader = Reader { packs: &reopened, pool: &pool };
                let ((), io) = counted_io(|| {
                    for n in 0..20000u64 {
                        trees::get(io, &reader, tree, &(n * 7919 % entries).to_be_bytes()).unwrap();
                    }
                });
                io.counts[IO_RELATION][IO_NORMAL][IoOp::Read as usize]
            })
            .join(io)
            .unwrap()
    });
    assert!(read > 10000, "the lookups read only {read} nodes, too few to evict much");
    release();
    let left = dhat::HeapStats::get().curr_bytes.saturating_sub(before);
    assert!(left < 2 << 20, "{left} bytes stayed while a cursor was open between steps");
    assert!(cursor.is_valid());
}
