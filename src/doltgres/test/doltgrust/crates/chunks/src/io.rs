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

//! The I/O the current thread did that `pg_stat_io` counts, by object, context, and operation, Postgres'
//! `PendingIOStats`, and whether the thread times it, Postgres' `track_io_timing` and `track_wal_io_timing`.

use std::cell::Cell;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

/// IO_OBJECTS name the objects I/O is counted of, Postgres' `IOObject`.
pub const IO_OBJECTS: [&str; 3] = ["relation", "temp relation", "wal"];

/// IO_RELATION, IO_TEMP_RELATION, and IO_WAL are the objects' places in `IO_OBJECTS`.
pub const IO_RELATION: usize = 0;
pub const IO_TEMP_RELATION: usize = 1;
pub const IO_WAL: usize = 2;

/// IO_CONTEXTS name the contexts I/O is counted in, Postgres' `IOContext`.
pub const IO_CONTEXTS: [&str; 5] = ["bulkread", "bulkwrite", "init", "normal", "vacuum"];

/// IO_BULKREAD, IO_BULKWRITE, IO_INIT, IO_NORMAL, and IO_VACUUM are the contexts' places in `IO_CONTEXTS`.
pub const IO_BULKREAD: usize = 0;
pub const IO_BULKWRITE: usize = 1;
pub const IO_INIT: usize = 2;
pub const IO_NORMAL: usize = 3;
pub const IO_VACUUM: usize = 4;

/// IoOp is an operation I/O is counted as, Postgres' `IOOp` in its order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IoOp {
    Evict,
    Fsync,
    Hit,
    Reuse,
    Writeback,
    Extend,
    Read,
    Write,
}

/// IO_OPS are the operations in Postgres' order.
pub const IO_OPS: [IoOp; 8] =
    [IoOp::Evict, IoOp::Fsync, IoOp::Hit, IoOp::Reuse, IoOp::Writeback, IoOp::Extend, IoOp::Read, IoOp::Write];

/// Grid is a value for each object, context, and operation.
pub type Grid = [[[i64; 8]; 5]; 3];

/// IoCounts are the operations, their bytes, and their microseconds, by object, context, and operation, Postgres'
/// `PgStat_BktypeIO`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct IoCounts {
    pub counts: Grid,
    pub bytes: Grid,
    pub times: Grid,
}

impl IoCounts {
    /// add adds other counts, or takes them away with a sign of -1.
    pub fn add(&mut self, other: &IoCounts, sign: i64) {
        for (grid, other) in [&mut self.counts, &mut self.bytes, &mut self.times].into_iter().zip(other.grids()) {
            for (value, add) in grid.iter_mut().flatten().flatten().zip(other.iter().flatten().flatten()) {
                *value += sign * add;
            }
        }
    }

    /// grids returns the counts, the bytes, and the times.
    pub fn grids(&self) -> [&Grid; 3] {
        [&self.counts, &self.bytes, &self.times]
    }

    /// is_empty reports whether nothing was counted.
    pub fn is_empty(&self) -> bool {
        self.grids().iter().all(|grid| grid.iter().flatten().flatten().all(|&value| value == 0))
    }
}

/// CELLS is how many values a thread keeps: counts, bytes, and nanoseconds for each object, context, and operation.
const CELLS: usize = 3 * 3 * 5 * 8;

thread_local! {
    /// PENDING is the current thread's counts, bytes, and nanoseconds, in `IoCounts`' order.
    static PENDING: [Cell<i64>; CELLS] = const { [const { Cell::new(0) }; CELLS] };

    /// TIMING is the timing of the session the current thread runs, None for a thread that runs none.
    static TIMING: Cell<Option<Arc<IoTiming>>> = const { Cell::new(None) };
}

thread_local! {
    /// CONTEXT is the context the current thread's relation I/O counts in, Postgres' buffer access strategy.
    static CONTEXT: Cell<usize> = const { Cell::new(IO_NORMAL) };

    /// RING is whether the ring of the current thread's context holds a leaf read through it.
    static RING: Cell<bool> = const { Cell::new(false) };
}

/// io_context returns the context the current thread's relation I/O counts in.
pub fn io_context() -> usize {
    CONTEXT.get()
}

/// in_io_context runs work with the current thread's relation I/O counted in a context, as Postgres' buffer access
/// strategies of VACUUM and of bulk writes count it, with a ring of its own.
pub fn in_io_context<R>(context: usize, work: impl FnOnce() -> R) -> R {
    let (outer, outer_ring) = (CONTEXT.replace(context), RING.replace(false));
    let result = work();
    CONTEXT.set(outer);
    RING.set(outer_ring);
    result
}

/// IoTiming is whether I/O of relations and of the WAL is timed, as `track_io_timing` and `track_wal_io_timing` say.
#[derive(Debug, Default)]
pub struct IoTiming {
    pub io: AtomicBool,
    pub wal: AtomicBool,
}

impl IoTiming {
    /// set sets whether I/O of relations and of the WAL is timed.
    pub fn set(&self, io: bool, wal: bool) {
        self.io.store(io, Ordering::Relaxed);
        self.wal.store(wal, Ordering::Relaxed);
    }
}

/// SERVER_TIMING is the timing of the threads that run no session, as the server's configuration sets it.
pub static SERVER_TIMING: IoTiming = IoTiming { io: AtomicBool::new(false), wal: AtomicBool::new(false) };

/// time_io_as makes the current thread time its I/O as a session's settings say, from now on.
pub fn time_io_as(timing: Arc<IoTiming>) {
    TIMING.set(Some(timing));
}

/// times_io reports whether the current thread times its I/O of an object, as `track_io_timing` and
/// `track_wal_io_timing` say.
pub fn times_io(object: usize) -> bool {
    let session = TIMING.take();
    let timing = session.as_deref().unwrap_or(&SERVER_TIMING);
    let on = if object == IO_WAL { &timing.wal } else { &timing.io }.load(Ordering::Relaxed);
    TIMING.set(session);
    on
}

/// start_io returns when an operation on an object starts if the current thread times it, Postgres'
/// `pgstat_prepare_io_time`.
pub fn start_io(object: usize) -> Option<Instant> {
    times_io(object).then(crate::host::instant)
}

/// count_io counts operations of an object in a context and their bytes, with the time since a start when the
/// operation was timed, Postgres' `pgstat_count_io_op_time`. Temporary relations' operations count in the normal
/// context, since Postgres' local buffers take no buffer access strategy.
pub fn count_io(object: usize, context: usize, op: IoOp, start: Option<Instant>, count: i64, bytes: i64) {
    let context = if object == IO_TEMP_RELATION { IO_NORMAL } else { context };
    let at = (object * 5 + context) * 8 + op as usize;
    PENDING.with(|pending| {
        let add = |cell: &Cell<i64>, value: i64| cell.set(cell.get() + value);
        add(&pending[at], count);
        add(&pending[CELLS / 3 + at], bytes);
        if let Some(start) = start {
            add(&pending[2 * CELLS / 3 + at], crate::host::elapsed(start).as_nanos() as i64);
        }
    });
}

/// pending_time returns the nanoseconds the current thread spent on an operation of an object in every context since
/// its counts were last taken, Postgres' `pgStatBlockReadTime` and `pgStatBlockWriteTime` for relations' reads and
/// writes.
pub fn pending_time(object: usize, op: IoOp) -> i64 {
    PENDING.with(|pending| {
        (0..IO_CONTEXTS.len())
            .map(|context| pending[2 * CELLS / 3 + (object * 5 + context) * 8 + op as usize].get())
            .sum()
    })
}

/// take_io returns the current thread's counts, its times in microseconds, and starts them over, as Postgres'
/// `pgstat_io_flush_cb` does.
pub fn take_io() -> IoCounts {
    let mut counts = IoCounts::default();
    PENDING.with(|pending| {
        let grids = [&mut counts.counts, &mut counts.bytes, &mut counts.times];
        let values = grids.into_iter().flat_map(|grid| grid.iter_mut().flatten().flatten());
        for (value, cell) in values.zip(pending) {
            *value = cell.take();
        }
    });
    counts.times.iter_mut().flatten().flatten().for_each(|time| *time /= 1000);
    counts
}

/// counted_io runs work and returns what it returns with the I/O it did, leaving the current thread's counts as they
/// were before.
pub fn counted_io<R>(work: impl FnOnce() -> R) -> (R, IoCounts) {
    let before = PENDING.with(|pending| pending.each_ref().map(Cell::take));
    let result = work();
    let counts = take_io();
    PENDING.with(|pending| pending.iter().zip(before).for_each(|(cell, value)| cell.set(value)));
    (result, counts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counted_work_keeps_its_counts_apart() {
        count_io(IO_RELATION, IO_NORMAL, IoOp::Hit, None, 2, 0);
        let ((), counts) = counted_io(|| count_io(IO_WAL, IO_NORMAL, IoOp::Write, None, 1, 100));
        assert_eq!(counts.bytes[IO_WAL][IO_NORMAL][IoOp::Write as usize], 100);
        assert_eq!(counts.counts[IO_RELATION][IO_NORMAL][IoOp::Hit as usize], 0);
        let rest = take_io();
        assert_eq!(rest.counts[IO_RELATION][IO_NORMAL][IoOp::Hit as usize], 2);
        assert_eq!(rest.counts[IO_WAL][IO_NORMAL][IoOp::Write as usize], 0);
    }
}
