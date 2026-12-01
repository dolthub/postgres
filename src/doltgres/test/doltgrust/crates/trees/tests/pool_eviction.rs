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

//! Tests that a buffer pool frees the nodes it evicts, measured by a counting allocator.

use chunks::Packs;
use chunks::thread::Io;
use trees::{BufferPool, Builder, Cursor, Entry, Reader, Writer, pin, release};

/// ALLOCATOR counts the test's allocations.
#[global_allocator]
static ALLOCATOR: dhat::Alloc = dhat::Alloc;

#[test]
fn a_pool_frees_the_nodes_it_evicts_once_the_thread_that_evicted_them_releases_them() {
    let io = &mut Io::testing();
    let _profiler = dhat::Profiler::builder().testing().build();
    let dir = tempfile::tempdir().unwrap();
    let packs = Packs::open(io, dir.path(), &[]).unwrap();
    let pool = BufferPool::new(1 << 20);
    let mut writer = Writer::new(io, Reader { packs: &packs, pool: &pool }, chunks::DEFAULT_SPACE).unwrap();
    let mut builder = Builder::new(&mut writer, 4096);
    for n in 0..300000u64 {
        let entry = Entry {
            key: n.to_be_bytes().to_vec(),
            value: vec![n as u8; 40],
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
    let before = dhat::HeapStats::get().curr_bytes;
    let reader = Reader { packs: &reopened, pool: &pool };
    chunks::thread::scope(io, |scope, _| {
        scope.spawn(|io| {
            let mut cursor = pin(&reader, |pin| Cursor::first(io, pin, tree)).unwrap();
            while cursor.is_valid() {
                pin(&reader, |pin| cursor.next(io, pin)).unwrap();
            }
            release();
            let held = dhat::HeapStats::get().curr_bytes - before;
            assert!(held < (1 << 20) * 13 / 10, "a pool of 1 MB holds {held} bytes after a scan of its tree");
        });
    });
}
