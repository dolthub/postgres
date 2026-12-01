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

//! Chunk addresses: the BLAKE3 hash of a chunk's hashed bytes, written as 52 base32 characters.

use std::fmt;
use std::hash::{Hash, Hasher};

use vstd::prelude::*;

/// ALPHABET is the base32 alphabet addresses are written in, Dolt's.
const ALPHABET: &[u8; 32] = b"0123456789abcdefghijklmnopqrstuv";

/// TEXT_LEN is the length of an address written out.
pub const TEXT_LEN: usize = 52;

verus! {

/// Address names a chunk by the BLAKE3 hash of its hashed bytes.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub struct Address(pub [u8; 32]);

/// address_spec is the address BLAKE3 gives bytes. The hasher is trusted to give the same bytes the same address, a
/// third-party fact.
pub uninterp spec fn address_spec(bytes: Seq<u8>) -> Address;

impl Address {
    /// of returns the address of the hashed bytes.
    #[verifier::external_body]
    pub fn of(bytes: &[u8]) -> (address: Address)
        ensures
            address == address_spec(bytes@),
    {
        Address(*blake3::hash(bytes).as_bytes())
    }

    /// same reports whether two addresses are the same bytes.
    pub fn same(&self, other: &Address) -> (same: bool)
        ensures
            same == (*self == *other),
    {
        let mut i = 0;
        while i < 32
            invariant
                i <= 32,
                forall|j: int| 0 <= j < i ==> self.0[j] == other.0[j],
            decreases 32 - i,
        {
            if self.0[i] != other.0[i] {
                return false;
            }
            i += 1;
        }
        proof {
            vstd::array::axiom_array_ext_equal(self.0, other.0);
            assert(self.0 =~= other.0);
        }
        true
    }
}

} // verus!

/// AddressState builds the hashers of maps keyed by address, seeded at random per process so that chunks someone
/// crafts can't be made to share buckets.
pub type AddressState = crate::hash::FastState;

impl Hash for Address {
    fn hash<H: Hasher>(&self, state: &mut H) {
        state.write_u64(u64::from_le_bytes(self.0[..8].try_into().unwrap()));
    }
}

impl Address {
    /// LEN is the length of an address in bytes.
    pub const LEN: usize = 32;

    /// is_empty reports whether the address is all zeros, which no chunk has and which stands for no chunk.
    pub fn is_empty(&self) -> bool {
        self.0 == [0; 32]
    }

    /// parse reads an address written out in full.
    pub fn parse(text: &str) -> Option<Address> {
        let bits = decode_bits(text)?;
        (text.len() == TEXT_LEN && bits.last() == Some(&0)).then(|| Address(bits[..32].try_into().unwrap()))
    }

    /// prefix_range returns the lowest and highest addresses whose text starts with the prefix, or None when the
    /// prefix isn't base32 or is longer than an address.
    pub fn prefix_range(prefix: &str) -> Option<(Address, Address)> {
        if prefix.len() > TEXT_LEN {
            return None;
        }
        let low: [u8; 32] = decode_bits(prefix)?[..32].try_into().unwrap();
        let mut high = low;
        for bit in (prefix.len() * 5).min(256)..256 {
            high[bit / 8] |= 0x80 >> (bit % 8);
        }
        Some((Address(low), Address(high)))
    }

    /// has_prefix reports whether the address written out starts with the text.
    pub fn has_prefix(&self, prefix: &str) -> bool {
        self.to_string().starts_with(prefix)
    }
}

/// decode_bits reads base32 text into bytes, five bits per character from the high bit down, with one extra byte
/// for the bits past the 32nd byte.
fn decode_bits(text: &str) -> Option<[u8; 33]> {
    let mut out = [0u8; 33];
    for (i, c) in text.bytes().enumerate() {
        let value = ALPHABET.iter().position(|&a| a == c)? as u32;
        let bit = i * 5;
        if bit >= 264 {
            return None;
        }
        let window = (value << 11) >> (bit % 8);
        out[bit / 8] |= (window >> 8) as u8;
        if bit / 8 + 1 < out.len() {
            out[bit / 8 + 1] |= window as u8;
        }
    }
    Some(out)
}

impl fmt::Display for Address {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut text = [0u8; TEXT_LEN];
        for (i, c) in text.iter_mut().enumerate() {
            let bit = i * 5;
            let hi = self.0[bit / 8] as u32;
            let lo = self.0.get(bit / 8 + 1).copied().unwrap_or(0) as u32;
            let window = (hi << 8 | lo) >> (11 - bit % 8);
            *c = ALPHABET[(window & 31) as usize];
        }
        f.write_str(std::str::from_utf8(&text).unwrap())
    }
}

impl fmt::Debug for Address {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_round_trips() {
        for seed in 0..100u8 {
            let address = Address::of(&[seed]);
            let text = address.to_string();
            assert_eq!(text.len(), TEXT_LEN);
            assert_eq!(Address::parse(&text), Some(address));
            assert!(address.has_prefix(&text[..8]));
        }
        assert_eq!(Address([0xff; 32]).to_string(), format!("{}g", "v".repeat(51)));
        assert_eq!(Address::parse(&format!("{}h", "v".repeat(51))), None);
        assert_eq!(Address::parse("0"), None);
    }

    #[test]
    fn hashes_with_blake3() {
        assert_eq!(Address::of(b"").to_string(), Address(*blake3::hash(b"").as_bytes()).to_string());
        assert!(!Address::of(b"").is_empty());
    }
}
