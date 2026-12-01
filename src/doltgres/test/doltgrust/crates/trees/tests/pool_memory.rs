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

//! Tests that a buffer pool's budget bounds the memory its nodes take, the tables decoded internal nodes keep included,
//! measured by a counting allocator.

use chunks::Packs;
use chunks::thread::Io;
use trees::{BufferPool, Builder, Entry, Reader, Writer, node_counts};

/// ALLOCATOR counts the test's allocations.
#[global_allocator]
static ALLOCATOR: dhat::Alloc = dhat::Alloc;

#[test]
fn a_pool_charges_the_memory_its_nodes_take() {
    let io = &mut Io::testing();
    let _profiler = dhat::Profiler::builder().testing().build();
    let dir = tempfile::tempdir().unwrap();
    let packs = Packs::open(io, dir.path(), &[]).unwrap();
    let pool = BufferPool::new(1 << 20);
    let mut writer = Writer::new(io, Reader { packs: &packs, pool: &pool }, chunks::DEFAULT_SPACE).unwrap();
    let mut builder = Builder::new(&mut writer, 1024);
    let key = |n: u64| n.to_be_bytes().to_vec();
    for n in 0..300000u64 {
        builder
            .add(io, Entry { key: key(n), value: vec![n as u8; 12], addresses: Vec::new(), stamps: Vec::new() })
            .unwrap();
    }
    let tree = builder.finish(io).unwrap().as_ref();
    writer.finish(io).unwrap();
    drop(pool);
    let reopened = Packs::open(io, dir.path(), &[]).unwrap();
    let pool = BufferPool::new(256 << 20);
    trees::release();
    let before = dhat::HeapStats::get().curr_bytes;
    let reader = Reader { packs: &reopened, pool: &pool };
    let (internal, _) = node_counts(io, &reader, tree).unwrap();
    trees::release();
    let taken = dhat::HeapStats::get().curr_bytes - before;
    let charged = pool.bytes();
    assert!(internal > 100, "the tree has {internal} internal nodes");
    let off = charged.abs_diff(taken) as f64 / taken as f64;
    assert!(off < 0.1, "the pool charges {charged} bytes for nodes that take {taken}");
}
