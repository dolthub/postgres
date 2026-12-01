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

//! Blob trees, which hold values too large for a row. Leaves are raw bytes cut where the content says (FastCDC with a
//! fixed gear table), so an edit in the middle of a large value rewrites only the leaves around it. Internal nodes
//! hold each child's address and length, and end where the hash of a child's address says, so they too depend only
//! on the content.

use chunks::header::{Addresses, BLOB_LEAF, Header};
use chunks::{Error, Locator, Result, Stamps};

use crate::chunker::Splitter;
use crate::node::encode_internal;
use crate::{NodeStore, Tree, TreeRef};
use chunks::thread::Io;

/// MIN_LEAF is the smallest leaf, except a blob's last.
const MIN_LEAF: usize = 2 << 10;

/// AVG_LEAF is the leaf size the cut points aim for.
const AVG_LEAF: usize = 8 << 10;

/// MAX_LEAF is the largest leaf.
const MAX_LEAF: usize = 32 << 10;

/// MASK_SMALL is the cut mask below the average size, which makes a cut less likely there.
const MASK_SMALL: u64 = ((1 << 15) - 1) << 49;

/// MASK_LARGE is the cut mask above the average size, which makes a cut more likely there.
const MASK_LARGE: u64 = ((1 << 11) - 1) << 53;

/// gear returns the gear table, fixed numbers from SplitMix64 with a fixed seed.
fn gear() -> &'static [u64; 256] {
    static GEAR: std::sync::OnceLock<[u64; 256]> = std::sync::OnceLock::new();
    GEAR.get_or_init(|| {
        let mut state = 0x6a09e667f3bcc908u64;
        std::array::from_fn(|_| {
            state = state.wrapping_add(0x9e3779b97f4a7c15);
            let mut z = state;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
            z ^ (z >> 31)
        })
    })
}

/// cut returns the length of the first leaf of the bytes.
fn cut(data: &[u8]) -> usize {
    if data.len() <= MIN_LEAF {
        return data.len();
    }
    let gear = gear();
    let end = data.len().min(MAX_LEAF);
    let mut hash = 0u64;
    for (i, &byte) in data.iter().enumerate().take(end).skip(MIN_LEAF) {
        hash = (hash << 1).wrapping_add(gear[byte as usize]);
        let mask = if i < AVG_LEAF { MASK_SMALL } else { MASK_LARGE };
        if hash & mask == 0 {
            return i + 1;
        }
    }
    end
}

/// write_blob writes the bytes as a blob tree with internal nodes of the target size.
pub fn write_blob(io: &mut Io, store: &mut (impl NodeStore + ?Sized), data: &[u8], target: u32) -> Result<TreeRef> {
    let mut children: Vec<(Tree, u64)> = Vec::new();
    let mut rest = data;
    loop {
        let len = cut(rest);
        let hashed =
            Header { kind: BLOB_LEAF, flags: 0, addresses: Addresses::Offsets(Vec::new()) }.write(&rest[..len]);
        children.push((store.write(io, hashed, &[], &Default::default())?.tree(), len as u64));
        rest = &rest[len..];
        if rest.is_empty() {
            break;
        }
    }
    let mut level = 1u8;
    while children.len() > 1 {
        let mut splitter = Splitter::new(level, target);
        let mut parents = Vec::new();
        let mut start = 0;
        for i in 0..children.len() {
            if splitter.add(&children[i].0.address.0, 40) || i + 1 == children.len() {
                parents.push(write_internal(io, store, level, &children[start..=i])?);
                start = i + 1;
            }
        }
        children = parents;
        level += 1;
    }
    Ok(TreeRef::of(children[0].0))
}

/// write_internal writes a blob tree's internal node over the children and returns it with its length.
fn write_internal(
    io: &mut Io,
    store: &mut (impl NodeStore + ?Sized),
    level: u8,
    children: &[(Tree, u64)],
) -> Result<(Tree, u64)> {
    let keys: Vec<&[u8]> = vec![&[]; children.len()];
    let addresses: Vec<_> = children.iter().map(|c| c.0.address).collect();
    let counts: Vec<u64> = children.iter().map(|c| c.1).collect();
    let locators: Vec<Locator> = children.iter().map(|c| c.0.locator).collect();
    let stamps = Stamps::subtrees(vec![0; children.len()]);
    let tree = store.write(io, encode_internal(level, &keys, &addresses, &counts), &locators, &stamps)?.tree();
    Ok((tree, counts.iter().sum()))
}

/// read_blob returns the bytes of a blob tree.
pub fn read_blob(io: &mut Io, store: &(impl NodeStore + ?Sized), tree: impl crate::Named) -> Result<Vec<u8>> {
    let tree = crate::store::name(&tree);
    let mut out = Vec::new();
    read_into(io, store, tree, &mut out)?;
    Ok(out)
}

/// read_into appends the bytes of a blob tree.
fn read_into(io: &mut Io, store: &(impl NodeStore + ?Sized), tree: Tree, out: &mut Vec<u8>) -> Result<()> {
    let node = store.read(io, &tree.address, tree.locator)?;
    if let Some(data) = node.blob_data() {
        out.extend_from_slice(data);
        return Ok(());
    }
    if node.is_leaf() {
        return Err(Error::corrupt(format!("{} is not a blob tree", tree.address)));
    }
    out.reserve(node.total() as usize);
    for i in 0..node.len() {
        read_into(io, store, node.child_tree(i), out)?;
    }
    Ok(())
}
