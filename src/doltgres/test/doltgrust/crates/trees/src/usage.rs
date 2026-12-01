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

//! The nodes, memtable blocks, and temporary blocks the current thread read and wrote, and the time it took, which
//! EXPLAIN's BUFFERS reports for each plan node from the counts' change across its calls, Postgres' `pgBufferUsage`.

use std::cell::Cell;
use std::time::{Duration, Instant};

use chunks::BLCKSZ;
use chunks::io::{IO_TEMP_RELATION, IoOp, count_io, io_context};

/// BufferUsage is the counts of blocks and the time spent reading and writing them, Postgres' `BufferUsage`: shared
/// blocks are a database's nodes and memtable blocks, local blocks those of a session's temporary space, and temporary
/// blocks those of spill runs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BufferUsage {
    /// The nodes read from the buffer pool or the thread's pinned nodes and the memtable blocks read, Postgres'
    /// `shared_blks_hit`.
    pub shared_blks_hit: u64,
    /// The nodes read from their packs, Postgres' `shared_blks_read`.
    pub shared_blks_read: u64,
    /// The memtable blocks a version was first written to, Postgres' `shared_blks_dirtied`.
    pub shared_blks_dirtied: u64,
    /// The blocks memtables grew by, Postgres' `shared_blks_written`.
    pub shared_blks_written: u64,
    pub local_blks_hit: u64,
    pub local_blks_read: u64,
    pub local_blks_dirtied: u64,
    pub local_blks_written: u64,
    /// The blocks read from spill runs, Postgres' `temp_blks_read`.
    pub temp_blks_read: u64,
    /// The blocks written to spill runs, Postgres' `temp_blks_written`.
    pub temp_blks_written: u64,
    pub shared_blk_read_time: Duration,
    pub shared_blk_write_time: Duration,
    pub local_blk_read_time: Duration,
    pub local_blk_write_time: Duration,
    pub temp_blk_read_time: Duration,
    pub temp_blk_write_time: Duration,
}

impl BufferUsage {
    /// add adds another count of blocks, Postgres' `BufferUsageAdd`.
    pub fn add(&mut self, add: &BufferUsage) {
        self.shared_blks_hit += add.shared_blks_hit;
        self.shared_blks_read += add.shared_blks_read;
        self.shared_blks_dirtied += add.shared_blks_dirtied;
        self.shared_blks_written += add.shared_blks_written;
        self.local_blks_hit += add.local_blks_hit;
        self.local_blks_read += add.local_blks_read;
        self.local_blks_dirtied += add.local_blks_dirtied;
        self.local_blks_written += add.local_blks_written;
        self.temp_blks_read += add.temp_blks_read;
        self.temp_blks_written += add.temp_blks_written;
        self.shared_blk_read_time += add.shared_blk_read_time;
        self.shared_blk_write_time += add.shared_blk_write_time;
        self.local_blk_read_time += add.local_blk_read_time;
        self.local_blk_write_time += add.local_blk_write_time;
        self.temp_blk_read_time += add.temp_blk_read_time;
        self.temp_blk_write_time += add.temp_blk_write_time;
    }
}

/// NONE is a count of no blocks.
const NONE: BufferUsage = BufferUsage {
    shared_blks_hit: 0,
    shared_blks_read: 0,
    shared_blks_dirtied: 0,
    shared_blks_written: 0,
    local_blks_hit: 0,
    local_blks_read: 0,
    local_blks_dirtied: 0,
    local_blks_written: 0,
    temp_blks_read: 0,
    temp_blks_written: 0,
    shared_blk_read_time: Duration::ZERO,
    shared_blk_write_time: Duration::ZERO,
    local_blk_read_time: Duration::ZERO,
    local_blk_write_time: Duration::ZERO,
    temp_blk_read_time: Duration::ZERO,
    temp_blk_write_time: Duration::ZERO,
};

thread_local! {
    /// USAGE is the current thread's counts.
    static USAGE: Cell<BufferUsage> = const { Cell::new(NONE) };
}

thread_local! {
    /// NODES_WRITTEN counts the nodes the current thread wrote to packs, which a checkpoint counts as the blocks it
    /// wrote, Postgres' `buffers_written`.
    static NODES_WRITTEN: Cell<u64> = const { Cell::new(0) };
}

/// nodes_written returns how many nodes the current thread wrote to packs so far.
pub fn nodes_written() -> u64 {
    NODES_WRITTEN.get()
}

/// elapsed returns the time since an operation's start, or none when it was not timed.
fn elapsed(start: Option<Instant>) -> Duration {
    start.map_or(Duration::ZERO, chunks::host::elapsed)
}

/// count_written counts a node of an object written to a pack, with the time since its start when it was timed.
pub(crate) fn count_written(object: usize, start: Option<Instant>, bytes: usize) {
    NODES_WRITTEN.set(NODES_WRITTEN.get() + 1);
    let time = elapsed(start);
    count(|c| match object {
        IO_TEMP_RELATION => c.local_blk_write_time += time,
        _ => c.shared_blk_write_time += time,
    });
    count_io(object, io_context(), IoOp::Write, start, 1, bytes as i64);
}

/// buffer_usage returns the current thread's counts so far.
pub fn buffer_usage() -> BufferUsage {
    USAGE.get()
}

/// add_buffer_usage adds counts to the current thread's, as a parallel query's leader adds its workers' counts,
/// Postgres' `BufferUsageAdd` on `pgBufferUsage`.
pub fn add_buffer_usage(add: &BufferUsage) {
    count(|c| c.add(add));
}

/// count changes the current thread's counts.
fn count(f: impl FnOnce(&mut BufferUsage)) {
    USAGE.with(|usage| {
        let mut counts = usage.get();
        f(&mut counts);
        usage.set(counts);
    });
}

/// count_hit counts a node of an object read from its pool or the thread's pinned nodes, or a memtable block of one a
/// scan or get read.
pub fn count_hit(object: usize) {
    count(|c| match object {
        IO_TEMP_RELATION => c.local_blks_hit += 1,
        _ => c.shared_blks_hit += 1,
    });
    count_io(object, io_context(), IoOp::Hit, None, 1, 0);
}

/// count_read counts a node of an object read from its pack in a context, with the time since its start when it was
/// timed.
pub(crate) fn count_read(object: usize, context: usize, start: Option<Instant>, bytes: usize) {
    let time = elapsed(start);
    count(|c| match object {
        IO_TEMP_RELATION => {
            c.local_blks_read += 1;
            c.local_blk_read_time += time;
        }
        _ => {
            c.shared_blks_read += 1;
            c.shared_blk_read_time += time;
        }
    });
    count_io(object, context, IoOp::Read, start, 1, bytes as i64);
}

/// count_extended counts the blocks a memtable of an object grew by, each written as it is added and dirtied by its
/// first version, Postgres' `ExtendBufferedRel` and `MarkBufferDirty` of a new page.
pub fn count_extended(object: usize, blocks: u64) {
    count(|c| match object {
        IO_TEMP_RELATION => {
            c.local_blks_written += blocks;
            c.local_blks_dirtied += blocks;
        }
        _ => {
            c.shared_blks_written += blocks;
            c.shared_blks_dirtied += blocks;
        }
    });
    count_io(object, io_context(), IoOp::Extend, None, blocks as i64, (blocks * BLCKSZ as u64) as i64);
}

/// count_temp_read counts the blocks of a number of bytes read from a temporary file, with the time since its start
/// when it was timed.
pub fn count_temp_read(bytes: u64, start: Option<Instant>) {
    let time = elapsed(start);
    count(|c| {
        c.temp_blks_read += bytes.div_ceil(BLCKSZ as u64);
        c.temp_blk_read_time += time;
    });
}

/// count_temp_written counts the blocks of a number of bytes written to a temporary file, with the time since its
/// start when it was timed.
pub fn count_temp_written(bytes: u64, start: Option<Instant>) {
    let time = elapsed(start);
    count(|c| {
        c.temp_blks_written += bytes.div_ceil(BLCKSZ as u64);
        c.temp_blk_write_time += time;
    });
}
