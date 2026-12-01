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

//! Where nodes end. A node ends after an entry when the hash of the entry's key falls below a threshold that rises
//! with the node's size, so boundaries depend only on the keys and their sizes, and the same entries always make the
//! same nodes. The threshold follows a Weibull distribution of node sizes (shape 4, scale the target size), computed
//! with integers only so that every platform and compiler draws the same boundaries.

use crate::node::shared_prefix;
use vstd::prelude::*;

/// DEFAULT_TARGET is the default target node size.
pub const DEFAULT_TARGET: u32 = 8192;

/// LEVEL_SEEDS are the seeds of the key hash at each level, fixed random numbers.
const LEVEL_SEEDS: [u64; 16] = [
    0xcf75ee5039503236,
    0x6c9bebb1ab8562ab,
    0xcfb35c4509fb9e0d,
    0x483011df819ef277,
    0x8efc41986acddaf2,
    0x5a2320ec707e41bb,
    0x6dbc3f07f47fcf25,
    0xde7b8b197bd9cb54,
    0x592d5237aff30929,
    0x455caa3722dd4da6,
    0x48586e353695eb44,
    0xf4b76b46840aa3b5,
    0x302d3812c5427116,
    0x62d665b31e99e23b,
    0x34604aaaa477099b,
    0xcdc9d8256fb4cd53,
];

/// MAX_LEVEL is the highest level a tree can have.
pub const MAX_LEVEL: u8 = LEVEL_SEEDS.len() as u8 - 1;

/// MAX_ENTRY is the largest size of one entry (key and value), which keeps every node's data under 64 KB.
pub const MAX_ENTRY: usize = 16 << 10;

/// mean_node_size returns the mean size of a node of the target size, which Γ(5/4) of the target is for the
/// Weibull distribution of shape 4.
pub fn mean_node_size(target: u32) -> u64 {
    target as u64 * 9064 / 10_000
}

/// leaf_entry_size returns the size a leaf entry counts for with its key whole, from which a splitter takes off the
/// prefix the key shares with the key before it.
pub fn leaf_entry_size(key: &[u8], value: &[u8]) -> u64 {
    (key.len() + value.len() + 4) as u64
}

/// internal_entry_size returns the size an internal entry counts for, which leaves out the subtree count so that a
/// change below never moves a boundary by changing a count's length.
pub fn internal_entry_size(key: &[u8]) -> u64 {
    (key.len() + 40) as u64
}

verus! {

/// Splitter decides where the nodes of one level end. Every field but `last` resets at a node's end, and `last` is
/// unread at a node's first entry, so where nodes end after a boundary depends only on the entries after it, which
/// parallel builds rely on (`lemma_first_entry` proves it); a field that survives a boundary breaks them.
#[derive(Clone, Debug, Default)]
pub struct Splitter {
    level: u8,
    target: u64,
    size: u64,
    /// The node's size with every leaf key counted whole, which bounds the node once decoded.
    whole: u64,
    count: u32,
    /// At the leaves, the key of the node's last entry.
    last: Vec<u8>,
}

/// grown is a splitter's state, its level, target, size, whole size, count, and last key, after an entry with the key and size, sizes kept at their largest rather than wrapping:
/// at the leaves, after a node's first entry, the entry counts for its size less the prefix its key shares with the
/// node's last key, which becomes its key.
pub open spec fn grown(state: (u8, u64, u64, u64, u32, Seq<u8>), key: Seq<u8>, size: u64) -> (
    u8,
    u64,
    u64,
    u64,
    u32,
    Seq<u8>,
) {
    let (level, target, sized, whole, count, last) = state;
    let added = sized.saturating_add(size);
    (
        level,
        target,
        if level == 0 && count > 0 {
            added.saturating_sub(crate::node::shared_len(last, key) as u64)
        } else {
            added
        },
        whole.saturating_add(size),
        count.saturating_add(1),
        if level == 0 {
            key
        } else {
            last
        },
    )
}

/// lemma_first_entry proves that a node's first entry grows splitters that differ only in their last key alike, and
/// at the leaves leaves them the same last key.
pub proof fn lemma_first_entry(
    a: (u8, u64, u64, u64, u32, Seq<u8>),
    b: (u8, u64, u64, u64, u32, Seq<u8>),
    key: Seq<u8>,
    size: u64,
)
    requires
        a.4 == 0,
        (a.0, a.1, a.2, a.3, a.4) == (b.0, b.1, b.2, b.3, b.4),
    ensures
        ({
            let (x, y) = (grown(a, key, size), grown(b, key, size));
            &&& (x.0, x.1, x.2, x.3, x.4) == (y.0, y.1, y.2, y.3, y.4)
            &&& a.0 == 0 ==> x.5 == y.5
        }),
{
}

impl Splitter {
    /// state is the splitter's fields as its specification reads them.
    pub closed spec fn state(&self) -> (u8, u64, u64, u64, u32, Seq<u8>) {
        (self.level, self.target, self.size, self.whole, self.count, self.last@)
    }

    /// grow counts an entry with the key and size into the node and returns the node's size before it.
    fn grow(&mut self, key: &[u8], size: u64) -> (before: u64)
        ensures
            before == old(self).state().2,
            final(self).state() == grown(old(self).state(), key@, size),
    {
        let before = self.size;
        self.size = self.size.saturating_add(size);
        self.whole = self.whole.saturating_add(size);
        if self.level == 0 {
            if self.count > 0 {
                let shared = shared_prefix(&self.last, key) as u64;
                self.size = self.size.saturating_sub(shared);
            }
            self.last.clear();
            self.last.extend_from_slice(key);
        }
        self.count = self.count.saturating_add(1);
        before
    }

    /// reset starts the next node, leaving the splitter as a new one of its level and target but for its last key.
    fn reset(&mut self)
        ensures
            final(self).state() == (
                old(self).state().0,
                old(self).state().1,
                0u64,
                0u64,
                0u32,
                old(self).state().5,
            ),
    {
        self.size = 0;
        self.whole = 0;
        self.count = 0;
    }
}

} // verus!

impl Splitter {
    /// new returns a splitter at the start of a node of the level.
    pub fn new(level: u8, target: u32) -> Splitter {
        assert!(level <= MAX_LEVEL, "trees have at most {} levels", MAX_LEVEL + 1);
        Splitter { level, target: target as u64, ..Default::default() }
    }

    /// add counts an entry with the key and size and reports whether the node ends after it, which also starts the
    /// next node. At the leaves, the entry counts for its size less the prefix its key shares with the node's last key.
    pub fn add(&mut self, key: &[u8], size: u64) -> bool {
        chunks::contract!(
            self.level > 0 || self.count == 0 || size >= shared_prefix(&self.last, key) as u64,
            "an entry's size leaves out the key it shares a prefix of"
        );
        let before = self.grow(key, size);
        let ends = self.ends(key, before);
        if ends {
            self.reset();
        }
        ends
    }

    /// ends reports whether the node ends after an entry with the key that grew it from `before` bytes, which depends
    /// on nothing of the splitter but its level, target, size, whole size, and count.
    fn ends(&self, key: &[u8], before: u64) -> bool {
        if self.level > 0 && self.count == 1 {
            return false;
        }
        if self.whole >= self.target * 4 {
            return true;
        }
        if self.size < self.target / 8 {
            return false;
        }
        let hash = xxhash_rust::xxh3::xxh3_64_with_seed(key, LEVEL_SEEDS[self.level as usize]) as u32;
        let t = self.target as u128;
        let (a, b) = (self.size as u128, before as u128);
        (hash as u128) * (t * t * t * t) < (a * a * a * a - b * b * b * b) << 32
    }

    /// is_empty reports whether the current node has no entries yet.
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_sizes_follow_the_target() {
        for target in [4096u32, 8192, 16384] {
            let mut splitter = Splitter::new(0, target);
            let (mut nodes, mut size, mut sizes) = (0u64, 0u64, Vec::new());
            for i in 0..2_000_000u64 {
                let key = i.to_be_bytes();
                size += 200;
                if splitter.add(&key, 200) {
                    nodes += 1;
                    sizes.push(size);
                    size = 0;
                }
            }
            let mean = sizes.iter().sum::<u64>() as f64 / nodes as f64;
            assert!((0.85..0.97).contains(&(mean / target as f64)), "target {target}: mean {mean}");
            assert!(sizes.iter().all(|&s| s >= target as u64 / 8 && s <= target as u64 * 4 + 200));
        }
    }

    #[test]
    fn internal_nodes_never_end_after_one_entry() {
        let mut splitter = Splitter::new(1, 64);
        assert!(!splitter.add(b"k", 10_000));
        assert!(splitter.add(b"l", 10_000));
    }
}
