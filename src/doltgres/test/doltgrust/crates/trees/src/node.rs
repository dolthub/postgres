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

//! Tree nodes. After the chunk header, a node's body is its level (for an internal node only), its entry count, its
//! key width (0 when keys vary in
//! length), its keys, and its values: for a leaf an offset per value and the value bytes, for an internal node each
//! child's address and then each child's subtree entry count. An internal node's keys are an offset per key and the
//! key bytes, or the fixed-width keys back to back. A leaf's keys are front coded: each is the length of the prefix it
//! shares with the key before it, its remaining length when keys vary in length, and its remaining bytes. An internal
//! node whose header has the `SUMMARIES` flag then has an offset per child and each child's summary. A node whose
//! header has the `COMPARATOR` flag belongs to a tree ordered by a comparator.

use chunks::header::{Addresses, BLOB_LEAF, Header, TREE_INTERNAL, TREE_LEAF};
use chunks::thread::Io;
use chunks::varint::{put_varint, read_varint};
use chunks::{Address, Chunk, Error, Locator, Result};
use vstd::prelude::*;

use crate::KeyOrder;

/// Node is a decoded tree node. It holds the node's hashed bytes, with a leaf's keys written out whole and keys that
/// vary in length after a four-byte offset per key, and its address table's locators. A leaf's row stamps stay in the
/// stored chunk.
#[derive(Debug)]
pub struct Node {
    address: Address,
    bytes: Box<[u8]>,
    level: u8,
    count: usize,
    /// The offset of the body, after the chunk header.
    body: usize,
    key_width: usize,
    keys_at: usize,
    key_data_at: usize,
    values_at: usize,
    value_data_at: usize,
    /// For an internal node, the entry count of the subtrees before each child and after the last.
    prefix: Vec<u64>,
    /// For an internal node with summaries, where their offsets start, or 0.
    summaries_at: usize,
    /// For a leaf, the body offsets of the addresses its values hold, in increasing order.
    table: Vec<u32>,
    /// Whether the node is a blob leaf, whose body is raw bytes.
    blob: bool,
    /// Whether the node's tree orders its keys by a comparator rather than by their bytes.
    comparator: bool,
    locators: Vec<Locator>,
}

/// SUMMARIES is the header flag of an internal node that carries a summary of each child's subtree.
const SUMMARIES: u8 = 1;

/// COMPARATOR is the header flag of a node of a tree whose keys a comparator orders.
const COMPARATOR: u8 = 2;

/// u16_at reads a little-endian u16.
fn u16_at(bytes: &[u8], at: usize) -> usize {
    u16::from_le_bytes([bytes[at], bytes[at + 1]]) as usize
}

/// u32_at reads a little-endian u32.
fn u32_at(bytes: &[u8], at: usize) -> usize {
    u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) as usize
}

/// ascending reports whether the `n + 1` little-endian u16 offsets at the position never decrease.
fn ascending(bytes: &[u8], at: usize, n: usize) -> bool {
    (0..n).all(|i| u16_at(bytes, at + 2 * i) <= u16_at(bytes, at + 2 * i + 2))
}

verus! {

/// shared_len is how many bytes two keys start with alike.
pub open spec fn shared_len(a: Seq<u8>, b: Seq<u8>) -> nat
    decreases a.len(),
{
    if a.len() == 0 || b.len() == 0 || a[0] != b[0] {
        0
    } else {
        1 + shared_len(a.drop_first(), b.drop_first())
    }
}

/// lemma_shared_at proves that keys alike up to a place, where one ends or they differ, share that many bytes.
proof fn lemma_shared_at(a: Seq<u8>, b: Seq<u8>, i: nat)
    requires
        i <= a.len(),
        i <= b.len(),
        forall|j: int| 0 <= j < i ==> a[j] == b[j],
        i == a.len() || i == b.len() || a[i as int] != b[i as int],
    ensures
        shared_len(a, b) == i,
    decreases i,
{
    if i > 0 {
        lemma_shared_at(a.drop_first(), b.drop_first(), (i - 1) as nat);
    }
}

/// shared_prefix returns the length of the prefix two keys share.
pub(crate) fn shared_prefix(a: &[u8], b: &[u8]) -> (shared: usize)
    ensures
        shared == shared_len(a@, b@),
{
    let mut i = 0;
    while i < a.len() && i < b.len() && a[i] == b[i]
        invariant
            i <= a@.len(),
            i <= b@.len(),
            forall|j: int| 0 <= j < i ==> a@[j] == b@[j],
        decreases a@.len() - i,
    {
        i += 1;
    }
    proof {
        lemma_shared_at(a@, b@, i as nat);
    }
    i
}

} // verus!

/// next_key reads a front-coded leaf key's shared prefix length and remaining length, moving past them, and checks that
/// it shares no more than the key before it and that its remaining bytes are there.
fn next_key(hashed: &[u8], at: &mut usize, width: usize, before: usize) -> Option<(usize, usize)> {
    let shared = usize::try_from(read_varint(hashed, at).ok()?).ok()?;
    let rest = match width {
        0 => usize::try_from(read_varint(hashed, at).ok()?).ok()?,
        _ => width.checked_sub(shared)?,
    };
    (shared <= before && rest <= hashed.len() - *at).then_some((shared, rest))
}

/// wide_offsets returns an internal node's hashed bytes with the offsets of its keys starting at `keys_at` widened to
/// four bytes, as a leaf's whole keys have them, with where the keys start, where the values start, and how far the
/// values moved, or None for offsets that run past the bytes or decrease.
fn wide_offsets(hashed: &[u8], keys_at: usize, count: usize) -> Option<(Vec<u8>, usize, usize, i64)> {
    let data_at = keys_at + 2 * (count + 1);
    if data_at > hashed.len() || !ascending(hashed, keys_at, count) {
        return None;
    }
    let mut bytes = Vec::with_capacity(hashed.len() + 2 * (count + 1));
    bytes.extend_from_slice(&hashed[..keys_at]);
    (0..=count).for_each(|i| bytes.extend_from_slice(&(u16_at(hashed, keys_at + 2 * i) as u32).to_le_bytes()));
    let moved = bytes.len() - data_at;
    bytes.extend_from_slice(&hashed[data_at..]);
    let key_data_at = data_at + moved;
    Some((bytes, key_data_at, key_data_at + u16_at(hashed, keys_at + 2 * count), moved as i64))
}

/// whole_keys returns a leaf's hashed bytes with the front-coded keys starting at `keys_at` written out whole, after
/// an offset per key and the end when they vary in length, with where the whole keys start, where the values start,
/// and how far the values moved, or None for keys that run past the bytes.
fn whole_keys(hashed: &[u8], keys_at: usize, count: usize, width: usize) -> Option<(Vec<u8>, usize, usize, i64)> {
    let (mut at, mut before, mut total) = (keys_at, 0, 0);
    for _ in 0..count {
        let (shared, rest) = next_key(hashed, &mut at, width, before)?;
        at += rest;
        before = shared + rest;
        total += before;
    }
    let offsets = if width == 0 { 4 * (count + 1) } else { 0 };
    let mut bytes = Vec::with_capacity(keys_at + offsets + total + hashed.len() - at);
    bytes.extend_from_slice(&hashed[..keys_at]);
    bytes.resize(keys_at + offsets, 0);
    let data_at = bytes.len();
    let (mut at, mut previous, mut before) = (keys_at, data_at, 0);
    for i in 0..count {
        let (shared, rest) = next_key(hashed, &mut at, width, before)?;
        let start = bytes.len();
        if width == 0 {
            bytes[keys_at + 4 * i..keys_at + 4 * i + 4].copy_from_slice(&((start - data_at) as u32).to_le_bytes());
        }
        bytes.extend_from_within(previous..previous + shared);
        bytes.extend_from_slice(&hashed[at..at + rest]);
        (at, previous, before) = (at + rest, start, shared + rest);
    }
    if width == 0 {
        bytes[keys_at + 4 * count..keys_at + 4 * count + 4].copy_from_slice(&(total as u32).to_le_bytes());
    }
    let values_at = bytes.len();
    bytes.extend_from_slice(&hashed[at..]);
    Some((bytes, data_at, values_at, values_at as i64 - at as i64))
}

impl Node {
    /// decode decodes a node from a chunk's stored bytes.
    pub fn decode(chunk: &Chunk) -> Result<Node> {
        let mut count = 0;
        let split = chunk.split(|hashed| {
            count = Header::read(hashed)?.0.addresses.len();
            Ok(count)
        })?;
        let mut node = Node::decode_hashed(chunk.address(), split.hashed)?;
        node.locators = (0..count).map(|i| split.locator(i)).collect();
        Ok(node)
    }

    /// heap_bytes returns the bytes the node's own allocations take: its stored bytes and the tables decoding it made.
    pub fn heap_bytes(&self) -> usize {
        self.bytes.len()
            + self.prefix.capacity() * size_of::<u64>()
            + self.table.capacity() * size_of::<u32>()
            + self.locators.capacity() * size_of::<Locator>()
    }

    /// decode_hashed decodes a node from its hashed bytes, with every locator unknown.
    fn decode_hashed(address: Address, hashed: &[u8]) -> Result<Node> {
        let corrupt = || Error::corrupt(format!("tree node {address} is corrupt"));
        let (header, body) = Header::read(hashed)?;
        if header.kind == BLOB_LEAF {
            return Ok(Node {
                address,
                bytes: hashed.into(),
                level: 0,
                count: 0,
                body,
                key_width: 0,
                keys_at: 0,
                key_data_at: 0,
                values_at: 0,
                value_data_at: 0,
                prefix: Vec::new(),
                summaries_at: 0,
                table: Vec::new(),
                blob: true,
                comparator: false,
                locators: Vec::new(),
            });
        }
        let leaf = match header.kind {
            TREE_LEAF => true,
            TREE_INTERNAL => false,
            _ => return Err(corrupt()),
        };
        let mut at = body;
        let level = match leaf {
            true => 0,
            false => {
                at += 1;
                *hashed.get(at - 1).ok_or_else(corrupt)?
            }
        };
        let count = read_varint(hashed, &mut at)? as usize;
        let key_width = *hashed.get(at).ok_or_else(corrupt)? as usize;
        at += 1;
        if leaf != (level == 0) || count > hashed.len() {
            return Err(corrupt());
        }
        let keys_at = at;
        let (bytes, key_data_at, values_at, moved) = match (leaf, key_width) {
            (true, _) => whole_keys(hashed, keys_at, count, key_width).ok_or_else(corrupt)?,
            (false, 0) => wide_offsets(hashed, keys_at, count).ok_or_else(corrupt)?,
            (false, _) => (hashed.to_vec(), keys_at, keys_at + key_width * count, 0),
        };
        let hashed = &bytes[..];
        let (value_data_at, end) = if leaf {
            let value_data_at = values_at + 2 * (count + 1);
            if value_data_at > hashed.len() || !ascending(hashed, values_at, count) {
                return Err(corrupt());
            }
            (value_data_at, value_data_at + u16_at(hashed, values_at + 2 * count))
        } else {
            (values_at + 32 * count, values_at + 32 * count)
        };
        if end > hashed.len() {
            return Err(corrupt());
        }
        let mut prefix = Vec::new();
        let mut at = end;
        if !leaf {
            prefix.reserve(count + 1);
            let mut total = 0u64;
            prefix.push(0);
            for _ in 0..count {
                total = total.checked_add(read_varint(hashed, &mut at)?).ok_or_else(corrupt)?;
                prefix.push(total);
            }
        }
        let mut summaries_at = 0;
        if !leaf && header.flags & SUMMARIES != 0 {
            summaries_at = at;
            let data_at = at + 2 * (count + 1);
            if data_at > hashed.len() || !ascending(hashed, at, count) {
                return Err(corrupt());
            }
            at = data_at + u16_at(hashed, at + 2 * count);
        }
        let values = (value_data_at - body) as i64..=(end - body) as i64 - 32;
        let table: Vec<u32> = match header.addresses {
            Addresses::Offsets(offsets) if leaf => offsets
                .into_iter()
                .map(|offset| Some(offset as i64 + moved).filter(|at| values.contains(at)).map(|at| at as u32))
                .collect::<Option<_>>()
                .ok_or_else(corrupt)?,
            _ => Vec::new(),
        };
        if at != hashed.len() || table.windows(2).any(|w| w[0] + 32 > w[1]) {
            return Err(corrupt());
        }
        Ok(Node {
            address,
            bytes: bytes.into_boxed_slice(),
            level,
            count,
            body,
            key_width,
            keys_at,
            key_data_at,
            values_at,
            value_data_at,
            prefix,
            summaries_at,
            table,
            blob: false,
            comparator: header.flags & COMPARATOR != 0,
            locators: Vec::new(),
        })
    }

    /// address returns the node's address.
    pub fn address(&self) -> Address {
        self.address
    }

    /// bytes returns the node's hashed bytes.
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// level returns the node's height above the leaves.
    pub fn level(&self) -> u8 {
        self.level
    }

    /// is_leaf reports whether the node is a leaf.
    pub fn is_leaf(&self) -> bool {
        self.level == 0
    }

    /// len returns the number of entries.
    pub fn len(&self) -> usize {
        self.count
    }

    /// is_empty reports whether the node has no entries, which only the root of an empty tree has.
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// key returns the key of the entry at the position: a leaf's key, or the last key of an internal node's child.
    pub fn key(&self, i: usize) -> &[u8] {
        if self.key_width != 0 {
            let at = self.keys_at + i * self.key_width;
            return &self.bytes[at..at + self.key_width];
        }
        let start = u32_at(&self.bytes, self.keys_at + 4 * i);
        let end = u32_at(&self.bytes, self.keys_at + 4 * i + 4);
        &self.bytes[self.key_data_at + start..self.key_data_at + end]
    }

    /// value returns a leaf entry's value.
    pub fn value(&self, i: usize) -> &[u8] {
        let start = u16_at(&self.bytes, self.values_at + 2 * i);
        let end = u16_at(&self.bytes, self.values_at + 2 * i + 2);
        &self.bytes[self.value_data_at + start..self.value_data_at + end]
    }

    /// child returns the address of an internal node's child.
    pub fn child(&self, i: usize) -> Address {
        let at = self.values_at + 32 * i;
        Address(self.bytes[at..at + 32].try_into().unwrap())
    }

    /// locator returns where the address at the position of the node's address table was stored: an internal node's
    /// child, or a leaf's out-of-line value.
    pub fn locator(&self, i: usize) -> Locator {
        self.locators.get(i).copied().unwrap_or_default()
    }

    /// child_tree returns the name of the child at an index of an internal node, as the node stores it.
    pub fn child_tree(&self, i: usize) -> crate::Tree {
        crate::Tree::at(self.child(i), self.locator(i))
    }

    /// locators returns the locators of the node's address table.
    pub fn locators(&self) -> &[Locator] {
        &self.locators
    }

    /// value_addresses returns the addresses a leaf entry's value holds, as their offsets in the value with their
    /// locators.
    pub fn value_addresses(&self, i: usize) -> Vec<(u32, Locator)> {
        let mut addresses = Vec::new();
        self.value_addresses_into(i, &mut addresses);
        addresses
    }

    /// value_addresses_into puts the addresses a leaf entry's value holds into a vector in place of what it held, as
    /// `value_addresses` returns them.
    pub fn value_addresses_into(&self, i: usize, addresses: &mut Vec<(u32, Locator)>) {
        addresses.clear();
        if self.table.is_empty() {
            return;
        }
        let start = (self.value_data_at - self.body + u16_at(&self.bytes, self.values_at + 2 * i)) as u32;
        let end = (self.value_data_at - self.body + u16_at(&self.bytes, self.values_at + 2 * i + 2)) as u32;
        let first = self.table.partition_point(|&o| o < start);
        let last = self.table.partition_point(|&o| o < end);
        addresses.extend((first..last).map(|t| (self.table[t] - start, self.locator(t))));
    }

    /// summary returns the summary of an internal node's child's subtree, or None for a node without summaries.
    pub fn summary(&self, i: usize) -> Option<&[u8]> {
        if self.summaries_at == 0 {
            return None;
        }
        let data_at = self.summaries_at + 2 * (self.count + 1);
        let start = u16_at(&self.bytes, self.summaries_at + 2 * i);
        let end = u16_at(&self.bytes, self.summaries_at + 2 * i + 2);
        Some(&self.bytes[data_at + start..data_at + end])
    }

    /// subtree returns the number of leaf entries under an internal node's child.
    pub fn subtree(&self, i: usize) -> u64 {
        self.prefix[i + 1] - self.prefix[i]
    }

    /// before returns the number of leaf entries under an internal node's children before the position.
    pub fn before(&self, i: usize) -> u64 {
        self.prefix[i]
    }

    /// total returns the number of leaf entries under the node, which for a blob tree is its number of bytes.
    pub fn total(&self) -> u64 {
        match () {
            _ if self.blob => (self.bytes.len() - self.body) as u64,
            _ if self.is_leaf() => self.count as u64,
            _ => self.prefix[self.count],
        }
    }

    /// blob_data returns a blob leaf's bytes.
    pub fn blob_data(&self) -> Option<&[u8]> {
        self.blob.then(|| &self.bytes[self.body..])
    }

    /// search returns the position of the first entry whose key is not below the key in the tree's order, which for
    /// an internal node is the child that would hold it (or the count when the key is past every key), failing for an
    /// order other than the one the node was written in.
    pub fn search(&self, io: &mut Io, key: &[u8], order: &KeyOrder) -> Result<usize> {
        self.search_from(io, key, order, 0)
    }

    /// search_from returns the position, at or after a starting one, of the first key not below the key, for a key
    /// the node holds no entry below before that position.
    pub fn search_from(&self, io: &mut Io, key: &[u8], order: &KeyOrder, from: usize) -> Result<usize> {
        self.partition(io, key, order, from, false)
    }

    /// search_past returns the position of the first entry whose key is above the key in the tree's order, which for
    /// an internal node is the child that holds the first key past it (or the count when no key is past it).
    pub fn search_past(&self, io: &mut Io, key: &[u8], order: &KeyOrder) -> Result<usize> {
        self.partition(io, key, order, 0, true)
    }

    /// partition returns the position, at or after a starting one, of the first key not below the key, or above it
    /// when `past`.
    fn partition(&self, io: &mut Io, key: &[u8], order: &KeyOrder, from: usize, past: bool) -> Result<usize> {
        if self.comparator == order.is_bytes() {
            return Err(Error::corrupt(format!(
                "tree node {} is read in an order it was not written in",
                self.address
            )));
        }
        let (mut lo, mut hi) = (from, self.count);
        while lo < hi {
            let mid = (lo + hi) / 2;
            let ordering = order.compare(io, self.key(mid), key)?;
            if ordering.is_lt() || (past && ordering.is_eq()) { lo = mid + 1 } else { hi = mid }
        }
        Ok(lo)
    }
}

/// key_width returns the length every key has when it is the same nonzero length below 256, or 0.
fn key_width(keys: &[&[u8]]) -> u8 {
    let width = keys.first().map_or(0, |k| k.len());
    if width > 0 && width < 256 && keys.iter().all(|k| k.len() == width) { width as u8 } else { 0 }
}

/// key_layout appends the keys, fixed-width when every key has the same nonzero length, and returns the width.
fn key_layout(out: &mut Vec<u8>, keys: &[&[u8]]) -> u8 {
    let width = key_width(keys);
    out.push(width);
    if width > 0 {
        keys.iter().for_each(|k| out.extend_from_slice(k));
        return width;
    }
    offsets(out, keys);
    0
}

/// front_code appends a leaf's key width and its keys, each as the length of the prefix it shares with the key before
/// it, its remaining length when the keys vary in length, and its remaining bytes.
fn front_code(out: &mut Vec<u8>, keys: &[&[u8]]) {
    let width = key_width(keys);
    out.push(width);
    let mut before: &[u8] = &[];
    for key in keys {
        let shared = shared_prefix(before, key);
        put_varint(out, shared as u64);
        if width == 0 {
            put_varint(out, (key.len() - shared) as u64);
        }
        out.extend_from_slice(&key[shared..]);
        before = key;
    }
}

/// offsets appends an offset per item and the end, then the items.
fn offsets(out: &mut Vec<u8>, items: &[&[u8]]) {
    let mut at = 0usize;
    for item in items {
        out.extend_from_slice(&(at as u16).to_le_bytes());
        at += item.len();
    }
    assert!(at <= u16::MAX as usize, "tree node data is larger than 64 KB");
    out.extend_from_slice(&(at as u16).to_le_bytes());
    items.iter().for_each(|i| out.extend_from_slice(i));
}

/// encode_leaf returns a leaf's hashed bytes, given in `addresses` the offsets of the addresses each value holds
/// (out-of-line parts).
pub fn encode_leaf(keys: &[&[u8]], values: &[&[u8]], addresses: &[Vec<u32>], comparator: bool) -> Vec<u8> {
    let mut body = Vec::new();
    put_varint(&mut body, keys.len() as u64);
    front_code(&mut body, keys);
    let value_data_at = body.len() + 2 * (values.len() + 1);
    offsets(&mut body, values);
    let mut table = Vec::new();
    let mut at = value_data_at;
    for (value, inner) in values.iter().zip(addresses) {
        table.extend(inner.iter().map(|&o| (at + o as usize) as u32));
        at += value.len();
    }
    let flags = if comparator { COMPARATOR } else { 0 };
    Header { kind: TREE_LEAF, flags, addresses: Addresses::Offsets(table) }.write(&body)
}

/// encode_internal returns an internal node's hashed bytes.
pub fn encode_internal(level: u8, keys: &[&[u8]], children: &[Address], counts: &[u64]) -> Vec<u8> {
    encode_internal_with_summaries(level, keys, children, counts, None, false)
}

/// encode_internal_with_summaries returns an internal node's hashed bytes, with each child's summary when given.
pub fn encode_internal_with_summaries(
    level: u8,
    keys: &[&[u8]],
    children: &[Address],
    counts: &[u64],
    summaries: Option<&[&[u8]]>,
    comparator: bool,
) -> Vec<u8> {
    let mut body = vec![level];
    put_varint(&mut body, keys.len() as u64);
    key_layout(&mut body, keys);
    let first = body.len() as u32;
    children.iter().for_each(|c| body.extend_from_slice(&c.0));
    counts.iter().for_each(|&c| put_varint(&mut body, c));
    if let Some(summaries) = summaries {
        offsets(&mut body, summaries);
    }
    let addresses = Addresses::Stride { first, stride: 32, count: children.len() as u32 };
    let flags = if summaries.is_some() { SUMMARIES } else { 0 } | if comparator { COMPARATOR } else { 0 };
    Header { kind: TREE_INTERNAL, flags, addresses }.write(&body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leaves_and_internal_nodes_round_trip() {
        let keys: Vec<&[u8]> = vec![b"apple", b"banana", b"cherry"];
        let blob = Address::of(b"blob");
        let mut with_address = b"xx".to_vec();
        with_address.extend_from_slice(&blob.0);
        let values: Vec<&[u8]> = vec![b"1", &with_address, b""];
        let hashed = encode_leaf(&keys, &values, &[vec![], vec![2], vec![]], false);
        let node = Node::decode_hashed(Address::of(&hashed), &hashed).unwrap();
        assert!(node.is_leaf());
        assert_eq!(node.len(), 3);
        for i in 0..3 {
            assert_eq!(node.key(i), keys[i]);
            assert_eq!(node.value(i), values[i]);
        }
        assert_eq!(chunks::header::addresses(&hashed).unwrap(), vec![blob]);
        assert_eq!(node.value_addresses(1), vec![(2, Locator::default())]);
        assert!(node.value_addresses(0).is_empty() && node.value_addresses(2).is_empty());
        let io = &mut Io::testing();
        assert_eq!(node.search(io, b"b", &KeyOrder::Bytes).unwrap(), 1);
        assert_eq!(node.search(io, b"banana", &KeyOrder::Bytes).unwrap(), 1);
        assert_eq!(node.search(io, b"z", &KeyOrder::Bytes).unwrap(), 3);

        let fixed: Vec<&[u8]> = vec![&[0, 1], &[0, 2]];
        let children = [Address::of(b"a"), Address::of(b"b")];
        let hashed = encode_internal(2, &fixed, &children, &[300, 5]);
        let node = Node::decode_hashed(Address::of(&hashed), &hashed).unwrap();
        assert_eq!((node.level(), node.len(), node.total()), (2, 2, 305));
        assert_eq!((node.child(1), node.subtree(1), node.before(1)), (children[1], 5, 300));
        assert_eq!(node.key(1), &[0, 2]);
        assert_eq!(chunks::header::addresses(&hashed).unwrap(), children.to_vec());

        let empty = encode_leaf(&[], &[], &[], false);
        assert!(Node::decode_hashed(Address::of(&empty), &empty).unwrap().is_empty());
        assert!(Node::decode_hashed(Address::of(b""), &hashed[..hashed.len() - 1]).is_err());
    }

    #[test]
    fn front_coded_leaf_keys_round_trip_at_prefix_boundaries() {
        let long: Vec<Vec<u8>> = (0..100u8).map(|n| [vec![b'k'; 1000], vec![n]].concat()).collect();
        let mut varying: Vec<&[u8]> = vec![b"", b"a", b"ab", b"abc", b"b", b"b\0", &[0xff; 300]];
        varying.extend(long.iter().map(Vec::as_slice));
        let fixed: Vec<&[u8]> = vec![&[0, 0, 0, 1], &[0, 0, 0, 2], &[0, 0, 1, 0], &[0, 0, 1, 0], &[1, 2, 3, 4]];
        for keys in [varying, fixed] {
            let values: Vec<&[u8]> = keys.iter().map(|k| &k[..k.len().min(3)]).collect();
            let hashed = encode_leaf(&keys, &values, &vec![vec![]; keys.len()], false);
            let node = Node::decode_hashed(Address::of(&hashed), &hashed).unwrap();
            assert_eq!(node.len(), keys.len());
            for (i, key) in keys.iter().enumerate() {
                assert_eq!((node.key(i), node.value(i)), (*key, values[i]));
            }
        }
        let hashed = encode_leaf(&[b"a", b"ab"], &[b"", b""], &[vec![], vec![]], false);
        let at = Header::read(&hashed).unwrap().1 + 2;
        let mut corrupt = hashed.clone();
        corrupt[at] = 1;
        assert!(Node::decode_hashed(Address::of(&corrupt), &corrupt).is_err());
        assert!(Node::decode_hashed(Address::of(&hashed), &hashed[..hashed.len() - 6]).is_err());
    }

    #[test]
    fn refuses_offsets_and_counts_its_accessors_cannot_read() {
        let decode = |kind, flags, offsets: Vec<u32>, body: &[u8]| {
            let hashed = Header { kind, flags, addresses: Addresses::Offsets(offsets) }.write(body);
            Node::decode_hashed(Address::of(&hashed), &hashed).map(drop)
        };
        let leaf = |offsets: [u8; 6]| [&[2, 1, 0, b'a', 0, b'b'][..], &offsets, b"xy"].concat();
        assert!(decode(TREE_LEAF, 0, vec![], &leaf([0, 0, 1, 0, 2, 0])).is_ok());
        assert!(decode(TREE_LEAF, 0, vec![], &leaf([0, 0, 3, 0, 2, 0])).is_err());
        let internal = |offsets: [u8; 6], counts: &[u8], summaries: &[u8]| {
            [&[1, 2, 0][..], &offsets, b"k", &[7; 64], counts, summaries].concat()
        };
        assert!(decode(TREE_INTERNAL, 0, vec![], &internal([0, 0, 1, 0, 1, 0], &[1, 1], &[])).is_ok());
        assert!(decode(TREE_INTERNAL, 0, vec![], &internal([0, 0, 2, 0, 1, 0], &[1, 1], &[])).is_err());
        let overflowing = [0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x01, 0x01];
        assert!(decode(TREE_INTERNAL, 0, vec![], &internal([0, 0, 1, 0, 1, 0], &overflowing, &[])).is_err());
        let summaries = |offsets: [u8; 6]| internal([0, 0, 1, 0, 1, 0], &[1, 1], &[&offsets[..], b"s"].concat());
        assert!(decode(TREE_INTERNAL, SUMMARIES, vec![], &summaries([0, 0, 1, 0, 1, 0])).is_ok());
        assert!(decode(TREE_INTERNAL, SUMMARIES, vec![], &summaries([0, 0, 2, 0, 1, 0])).is_err());
        let addressed = [&[1, 1, 0, b'a', 0, 0, 64, 0][..], &[0; 64]].concat();
        assert!(decode(TREE_LEAF, 0, vec![8, 40], &addressed).is_ok());
        assert!(decode(TREE_LEAF, 0, vec![40, 8], &addressed).is_err());
        assert!(decode(TREE_LEAF, 0, vec![0], &addressed).is_err());
    }
}
