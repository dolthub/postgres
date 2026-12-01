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

//! Tests that a writer of packs keeps where its chunks are rather than the chunks, measured by a counting allocator.

use chunks::Packs;
use chunks::thread::Io;
use trees::{BufferPool, Builder, Entry, Reader, Writer, get};

/// ALLOCATOR counts the test's allocations.
#[global_allocator]
static ALLOCATOR: dhat::Alloc = dhat::Alloc;

#[test]
fn a_writer_holds_little_of_the_nodes_it_writes_however_many_it_writes() {
    let io = &mut Io::testing();
    let _profiler = dhat::Profiler::builder().testing().build();
    let dir = tempfile::tempdir().unwrap();
    let packs = Packs::open(io, dir.path(), &[]).unwrap();
    let pool = BufferPool::new(1 << 20);
    let before = dhat::HeapStats::get().curr_bytes;
    let mut writer = Writer::new(io, Reader { packs: &packs, pool: &pool }, chunks::DEFAULT_SPACE).unwrap();
    let mut builder = Builder::new(&mut writer, 4096);
    let mut state = 1u64;
    for n in 0..400000u64 {
        let value: Vec<u8> = (0..100)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state as u8
            })
            .collect();
        builder
            .add(io, Entry { key: n.to_be_bytes().to_vec(), value, addresses: Vec::new(), stamps: Vec::new() })
            .unwrap();
    }
    let tree = builder.finish(io).unwrap().as_ref();
    let held = dhat::HeapStats::get().curr_bytes - before;
    assert!(get(io, &writer, tree, &7u64.to_be_bytes()).unwrap().is_some());
    writer.finish(io).unwrap();
    let written = std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().metadata().unwrap().len()).sum::<u64>();
    assert!(written > 36 << 20, "the writer wrote only {written} bytes");
    assert!(held < 8 << 20, "a writer holds {held} bytes after writing {written}");
}
