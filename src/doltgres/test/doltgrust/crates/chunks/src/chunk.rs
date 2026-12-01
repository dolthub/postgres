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

//! Chunk tokens: a chunk's stored bytes whose hashed part has the chunk's address, which only hashing in verified code
//! makes.

use vstd::prelude::*;

use crate::Result;
use crate::address::Address;
use crate::trailer::{Locator, Stamps, Stored, store};

verus! {

/// Chunk is a chunk's stored bytes whose hashed part has the chunk's address, which only a read that checked it or a
/// write that hashed it makes, so that no decoder takes bytes a damaged record holds.
#[derive(Debug, PartialEq, Eq)]
pub struct Chunk {
    address: Address,
    stored: Vec<u8>,
    /// How many of the stored bytes are the hashed part.
    hashed: usize,
}

impl Chunk {
    /// wf is that the address is the hash of the stored bytes' hashed part.
    #[verifier::type_invariant]
    spec fn wf(self) -> bool {
        &&& self.hashed <= self.stored@.len()
        &&& self.address == crate::address::address_spec(self.stored@.take(self.hashed as int))
    }

    /// address_view is the chunk's address.
    pub closed spec fn address_view(self) -> Address {
        self.address
    }

    /// bytes_view is the chunk's stored bytes.
    pub closed spec fn bytes_view(self) -> Seq<u8> {
        self.stored@
    }

    /// hashed_view is how many of the chunk's stored bytes are its hashed part.
    pub closed spec fn hashed_view(self) -> nat {
        self.hashed as nat
    }

    /// lemma_hashes proves that a chunk's address is the hash of its stored bytes' hashed part.
    pub proof fn lemma_hashes(tracked &self)
        ensures
            self.hashed_view() <= self.bytes_view().len(),
            self.address_view() == crate::address::address_spec(
                self.bytes_view().take(self.hashed_view() as int),
            ),
    {
        use_type_invariant(self);
    }

    /// checked returns a chunk's stored bytes under an address when their first `hashed` bytes hash to it, or none.
    pub(crate) fn checked(address: &Address, stored: Vec<u8>, hashed: usize) -> (chunk: Option<
        Chunk,
    >)
        ensures
            chunk matches Some(c) ==> c.address_view() == *address,
    {
        if hashed > stored.len() {
            return None;
        }
        let found = Address::of(&stored.as_slice()[..hashed]);
        proof {
            assert(stored@.take(hashed as int) =~= stored@.subrange(0, hashed as int));
        }
        if found.same(address) {
            Some(Chunk { address: found, stored, hashed })
        } else {
            None
        }
    }

    /// written returns the stored bytes of a chunk being written, whose first `hashed` bytes are its hashed part, under
    /// their address.
    pub(crate) fn written(stored: Vec<u8>, hashed: usize) -> Chunk {
        let hashed = if hashed <= stored.len() {
            hashed
        } else {
            stored.len()
        };
        let address = Address::of(&stored.as_slice()[..hashed]);
        proof {
            assert(stored@.take(hashed as int) =~= stored@.subrange(0, hashed as int));
        }
        Chunk { address, stored, hashed }
    }

    /// address returns the chunk's address.
    pub fn address(&self) -> (address: Address)
        ensures
            address == self.address_view(),
    {
        self.address
    }

    /// bytes returns the chunk's stored bytes.
    pub fn bytes(&self) -> (bytes: &[u8])
        ensures
            bytes@ == self.bytes_view(),
    {
        self.stored.as_slice()
    }

    /// into_bytes returns the chunk's stored bytes, taking them.
    pub fn into_bytes(self) -> Vec<u8> {
        self.stored
    }
}

impl Clone for Chunk {
    fn clone(&self) -> (chunk: Chunk)
        ensures
            chunk.address_view() == self.address_view(),
            chunk.bytes_view() == self.bytes_view(),
            chunk.hashed_view() == self.hashed_view(),
    {
        proof {
            use_type_invariant(self);
        }
        let stored = self.stored.clone();
        proof {
            assert(stored@ =~= self.stored@);
        }
        Chunk { address: self.address, stored, hashed: self.hashed }
    }
}

} // verus!

impl Chunk {
    /// stored returns the stored bytes of a chunk being written, its hashed bytes with a trailer of its locators and
    /// stamps, under the address of its hashed bytes.
    pub fn stored(hashed: &[u8], locators: &[Locator], stamps: &Stamps) -> Chunk {
        Chunk::written(store(hashed, locators, stamps), hashed.len())
    }

    /// split reads the chunk's trailer, as `Stored::split` reads it.
    pub fn split(&self, addresses: impl FnOnce(&[u8]) -> Result<usize>) -> Result<Stored<'_>> {
        Stored::split(&self.stored, addresses)
    }
}
