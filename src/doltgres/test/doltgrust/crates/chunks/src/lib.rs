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

#![forbid(unsafe_code)]
#![deny(clippy::disallowed_macros)]

//! Content-addressed chunks, the unit everything Doltgrust stores is made of. A chunk is named by the BLAKE3 hash of
//! its hashed bytes, starts with a header naming the addresses it refers to, and is stored in an immutable pack with
//! a trailer of hints (where each referenced chunk is, and row stamps) that its address does not cover.

mod address;
mod chunk;
mod error;
pub mod file;
pub mod hash;
pub mod header;
pub mod host;
mod index;
pub mod io;
pub mod lock;
mod pack;
mod packs;
pub mod record;
#[cfg(feature = "sim")]
pub mod sim;
pub mod stop;
pub mod thread;
pub mod trace;
pub mod trailer;
pub mod varint;

pub use address::{Address, AddressState, TEXT_LEN};
pub use chunk::Chunk;
pub use error::{Action, Error, Reading, Result};
pub use index::{AddressIndex, Fixed, Run};
pub use pack::{
    Lost, MAX_DICTIONARIES, PACK_TARGET, Pack, PackId, PackReader, PackWriter, Raw, SharedDictionary, Verified,
    address_of,
};
pub use packs::{
    Checked, DEFAULT_SPACE, Dead, Forwarded, HELD, ListsCompacted, Noted, Packs, Pending, Pin, ReadPack, Retired,
    SETTLED, SyncedLists, TABLE, TableEntry, add_verification_failures, check, fallen_back, is_table_file,
    map_in_parallel, missing_space, read_pack, take_verification_failures,
};
pub use trailer::{Locator, Stamp, Stamps, Stored};

/// SIM is whether this build has the storage simulation, which only the simulation's own tests enable.
pub const SIM: bool = cfg!(feature = "sim");

/// simulated reports whether the storage simulation runs over the directory a path is in, which only a `sim` build's
/// tests make true.
pub fn simulated(path: &std::path::Path) -> bool {
    #[cfg(feature = "sim")]
    let simulated = sim::covers(path);
    #[cfg(not(feature = "sim"))]
    let simulated = {
        let _ = path;
        false
    };
    simulated
}

/// BLCKSZ is a block's size, Postgres' `BLCKSZ`, which temporary files and relation sizes are counted in.
pub const BLCKSZ: usize = 8192;
