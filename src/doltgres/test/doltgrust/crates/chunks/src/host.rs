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

//! The storage crates' one door to the clock and the process: the times they record or decide by, the process id,
//! numbers no other call in the process returns, and the free space of a disk, which the simulation a thread started,
//! or the one over a directory, answers from its seed instead.

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

/// now returns the time of day.
pub fn now() -> SystemTime {
    #[cfg(feature = "sim")]
    if let Some(sim) = crate::sim::current() {
        return sim.now();
    }
    SystemTime::now()
}

/// instant returns a reading of the monotonic clock.
pub fn instant() -> Instant {
    #[cfg(feature = "sim")]
    if let Some(sim) = crate::sim::current() {
        return sim.instant();
    }
    Instant::now()
}

/// elapsed returns the time since a reading of `instant`.
pub fn elapsed(since: Instant) -> Duration {
    instant().saturating_duration_since(since)
}

/// process_id returns the process's id.
pub fn process_id() -> u32 {
    #[cfg(feature = "sim")]
    if crate::sim::current().is_some() {
        return 1;
    }
    std::process::id()
}

/// disk_space returns the free and the total bytes of the disk a directory is on.
pub fn disk_space(dir: &Path) -> std::io::Result<(u64, u64)> {
    #[cfg(feature = "sim")]
    if let Some(space) = crate::sim::disk_space(dir) {
        return Ok(space);
    }
    Ok((fs4::available_space(dir)?, fs4::total_space(dir)?))
}

/// unique returns a number no other call in the process returns, or under a simulation no other call of it.
pub fn unique() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    #[cfg(feature = "sim")]
    if let Some(sim) = crate::sim::current() {
        return sim.unique();
    }
    NEXT.fetch_add(1, Ordering::Relaxed)
}
