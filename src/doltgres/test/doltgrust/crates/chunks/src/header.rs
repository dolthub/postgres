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

//! The header every chunk's hashed bytes start with: its kind, flags, and a table of where the addresses it refers
//! to are, so that garbage collection, pushes, and integrity checks can follow any chunk's references without knowing
//! its kind.

use crate::varint::{put_varint, read_varint};
use crate::{Address, Error, Result};

/// Kind says what a chunk holds. The values below 64 belong to this crate and the tree format. Records take the rest,
/// and the layers that write them assign their meanings.
pub type Kind = u8;

/// TREE_LEAF is the kind of a tree's leaf node.
pub const TREE_LEAF: Kind = 1;

/// TREE_INTERNAL is the kind of a tree's internal node.
pub const TREE_INTERNAL: Kind = 2;

/// BLOB_LEAF is the kind of a blob tree's leaf, which holds raw bytes.
pub const BLOB_LEAF: Kind = 3;

/// FIRST_RECORD is the first kind that a record can have.
pub const FIRST_RECORD: Kind = 64;

/// STRIDE is the flag of an address table written as a first offset and a stride.
const STRIDE: u8 = 1;

/// Addresses says where a chunk's addresses are in its body, the hashed bytes after the header.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Addresses {
    /// An offset per address.
    Offsets(Vec<u32>),
    /// `count` addresses, the first at `first` and each after it `stride` bytes further.
    Stride { first: u32, stride: u32, count: u32 },
}

impl Addresses {
    /// len returns the number of addresses.
    pub fn len(&self) -> usize {
        match self {
            Addresses::Offsets(offsets) => offsets.len(),
            Addresses::Stride { count, .. } => *count as usize,
        }
    }

    /// is_empty reports whether there are no addresses.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// offset returns the offset in the body of the address at the position.
    pub fn offset(&self, i: usize) -> usize {
        match self {
            Addresses::Offsets(offsets) => offsets[i] as usize,
            Addresses::Stride { first, stride, .. } => *first as usize + i * *stride as usize,
        }
    }
}

/// Header is a chunk's header.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Header {
    pub kind: Kind,
    /// Bits whose meaning depends on the kind.
    pub flags: u8,
    pub addresses: Addresses,
}

impl Header {
    /// write appends the header followed by the body, which is the chunk's hashed bytes.
    pub fn write(&self, body: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(body.len() + 16);
        out.push(self.kind);
        out.push(self.flags);
        match &self.addresses {
            Addresses::Offsets(offsets) => {
                out.push(0);
                put_varint(&mut out, offsets.len() as u64);
                for &offset in offsets {
                    put_varint(&mut out, offset as u64);
                }
            }
            Addresses::Stride { first, stride, count } => {
                out.push(STRIDE);
                put_varint(&mut out, *count as u64);
                put_varint(&mut out, *first as u64);
                put_varint(&mut out, *stride as u64);
            }
        }
        out.extend_from_slice(body);
        out
    }

    /// read reads the header of a chunk's hashed bytes and returns it with the offset of the body.
    pub fn read(bytes: &[u8]) -> Result<(Header, usize)> {
        if bytes.len() < 3 {
            return Err(Error::corrupt("chunk is shorter than its header"));
        }
        let (kind, flags, form) = (bytes[0], bytes[1], bytes[2]);
        let mut at = 3;
        let count = read_u32(bytes, &mut at)?;
        let addresses = match form {
            0 => {
                let mut offsets = Vec::with_capacity(count.min(4096) as usize);
                for _ in 0..count {
                    offsets.push(read_u32(bytes, &mut at)?);
                }
                Addresses::Offsets(offsets)
            }
            STRIDE => {
                let first = read_u32(bytes, &mut at)?;
                let stride = read_u32(bytes, &mut at)?;
                Addresses::Stride { first, stride, count }
            }
            _ => return Err(Error::corrupt(format!("unknown address table form {form}"))),
        };
        let header = Header { kind, flags, addresses };
        let body = bytes.len() - at;
        if header.addresses.len() > body / 32 {
            return Err(Error::corrupt("chunk lists more addresses than it has room for"));
        }
        if (0..header.addresses.len()).any(|i| header.addresses.offset(i) + 32 > body) {
            return Err(Error::corrupt("chunk address lies past the end of the chunk"));
        }
        Ok((header, at))
    }
}

/// read_u32 reads a varint that must fit 32 bits.
fn read_u32(bytes: &[u8], at: &mut usize) -> Result<u32> {
    u32::try_from(read_varint(bytes, at)?).map_err(|_| Error::corrupt("chunk header value is too large"))
}

/// addresses returns every address a chunk's hashed bytes refer to, in the order of its address table.
pub fn addresses(bytes: &[u8]) -> Result<Vec<Address>> {
    let (header, body) = Header::read(bytes)?;
    Ok((0..header.addresses.len())
        .map(|i| {
            let at = body + header.addresses.offset(i);
            Address(bytes[at..at + 32].try_into().unwrap())
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_addresses_of_either_form() {
        let (a, b) = (Address::of(b"a"), Address::of(b"b"));
        let mut body = vec![9u8; 5];
        body.extend_from_slice(&a.0);
        body.extend_from_slice(&b.0);
        let stride =
            Header { kind: TREE_INTERNAL, flags: 0, addresses: Addresses::Stride { first: 5, stride: 32, count: 2 } };
        assert_eq!(addresses(&stride.write(&body)).unwrap(), vec![a, b]);
        let offsets = Header { kind: FIRST_RECORD, flags: 3, addresses: Addresses::Offsets(vec![37, 5]) };
        let bytes = offsets.write(&body);
        assert_eq!(addresses(&bytes).unwrap(), vec![b, a]);
        assert_eq!(Header::read(&bytes).unwrap().0, offsets);
        let past = Header { kind: TREE_LEAF, flags: 0, addresses: Addresses::Offsets(vec![38]) };
        assert!(addresses(&past.write(&body)).is_err());
    }

    #[test]
    fn refuses_more_addresses_than_the_body_holds() {
        let body = [0u8; 64];
        let stride = |stride, count| Header {
            kind: TREE_INTERNAL,
            flags: 0,
            addresses: Addresses::Stride { first: 0, stride, count },
        };
        assert!(Header::read(&stride(0, u32::MAX).write(&body)).is_err());
        assert!(Header::read(&stride(32, 2).write(&body)).is_ok());
    }
}
