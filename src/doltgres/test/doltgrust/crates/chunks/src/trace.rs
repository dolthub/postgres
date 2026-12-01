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

//! The storage protocol's transitions, recorded in order for each repository behind the `trace` feature, which the
//! verification plan's step-2 trace check replays through the protocol model. Each event is emitted inside the lock or
//! at the ordering point that makes its transition visible, so the record is an order the transitions really took.

use crate::header::{Header, addresses};
use crate::{Address, Locator, PackId, Stored};

/// Source is where a root a ref stores came from, which picks the model step the store replays as.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    /// The root a tree writer wrote, by the writer's id.
    Writer(u64),
    /// A name a snapshot read, by the snapshot's commit sequence number.
    Snapshot(u64),
    /// A name a tree writer read into its own memory under its snapshot, by the writer's id.
    Cached(u64),
}

/// Event is one transition of the storage protocol, recorded where it becomes durable or visible.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// A tree writer began a pack, its first or the next one once the last filled.
    WriterOpened { writer: u64, pack: u32 },
    /// A pack writer started a pack.
    PackOpened { pack: u32 },
    /// A chunk was written into a pack, with the locators its trailer names, or None for a record copied with its
    /// bytes as they were, which names what its source names, and for bytes without a trailer, which only chunks' own
    /// tests write.
    ChunkWritten { address: Address, locator: Locator, names: Option<Vec<Locator>> },
    /// A pack's file and its name were made durable.
    PackSynced { pack: u32 },
    /// A finished pack was added to the table, by its writer or by recovery replaying the WAL's add after `Crashed`.
    PackAdded { pack: u32 },
    /// A pack writer's unfinished pack was removed.
    PackAbandoned { pack: u32 },
    /// A tree writer registered the root it will publish.
    Registered { writer: u64, root: Locator },
    /// A tree writer's registration was dropped.
    Released { writer: u64 },
    /// A ref stored a root durably.
    RefStored { name: String, root: Locator, from: Source },
    /// A ref was deleted.
    RefCleared { name: String },
    /// A snapshot read a ref's root.
    SnapshotRead { csn: u64, name: String },
    /// A snapshot ended.
    SnapshotEnded { csn: u64 },
    /// A tree writer read a ref's root into its own memory under its snapshot.
    Cached { writer: u64, csn: u64, name: String },
    /// A fold rewrote the stored roots and the versions snapshots keep through the forwards.
    Relocated,
    /// A collection captured its roots, for a full collection or a young one.
    Captured { full: bool },
    /// Packs were taken out of the table, by number and id.
    Retired { packs: Vec<(u32, PackId)> },
    /// A collection copied a pack's live chunks into another pack.
    Copied { from: u32, to: u32 },
    /// Forwards from old locators to their copies were written durably.
    Forwarded { moves: Vec<(Locator, Locator)> },
    /// A collection ended.
    CollectionEnded,
    /// Retired packs a verify marking cleared.
    Settled { packs: Vec<PackId> },
    /// A retired pack's file was deleted.
    PackDeleted { pack: PackId },
    /// Entries of the forwarding table were dropped durably, by retired pack and offset.
    ForwardsDropped { entries: Vec<(u32, u64)> },
    /// A base backup began.
    BackupStarted,
    /// A base backup ended.
    BackupEnded,
    /// A pack's records in the pack table's and runs files were made durable.
    ListRecorded { pack: u32 },
    /// A checkpoint chose its redo point.
    CheckpointBegan,
    /// The pack table's and runs files were written whole.
    ListsCompacted,
    /// A checkpoint wrote its control file.
    CheckpointEnded,
    /// The store was dropped without shutting down.
    Crashed,
}

/// EVENTS is each repository's events in order, by its packs' id.
#[cfg(feature = "trace")]
#[expect(
    clippy::disallowed_types,
    reason = "the trace feature's event log, which emitters with no Held append to under no other lock"
)]
pub(crate) static EVENTS: parking_lot::Mutex<std::collections::BTreeMap<u64, Vec<Event>>> =
    parking_lot::Mutex::new(std::collections::BTreeMap::new());

/// emit records an event of the repository whose packs have the id, building it only with the `trace` feature.
#[inline]
pub fn emit(repo: u64, event: impl FnOnce() -> Event) {
    #[cfg(feature = "trace")]
    EVENTS.lock().entry(repo).or_default().push(event());
    #[cfg(not(feature = "trace"))]
    let _ = (repo, event);
}

/// take removes and returns the events of the repository whose packs have the id, in order.
#[cfg(feature = "trace")]
pub fn take(repo: u64) -> Vec<Event> {
    EVENTS.lock().remove(&repo).unwrap_or_default()
}

/// named returns the locators a stored chunk's trailer names, or None for bytes without a trailer.
pub(crate) fn named(stored: &[u8]) -> Option<Vec<Locator>> {
    let split = Stored::split(stored, |hashed| Ok(Header::read(hashed)?.0.addresses.len())).ok()?;
    let count = addresses(split.hashed).ok()?.len();
    Some((0..count).map(|i| split.locator(i)).collect())
}
