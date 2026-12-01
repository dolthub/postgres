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

//! Following a copy's forwards to its last place, with a Verus proof that it follows the forwarding table's chain
//! from the copy, as far as the table's length of steps, stopping at a pack the table lists.

use vstd::prelude::*;

use std::collections::BTreeMap;

use crate::Locator;
use crate::hash::HashMap;

verus! {

/// key is the forwarding table's key of a locator's place: its pack number above its offset.
pub open spec fn key(l: Locator) -> u128 {
    ((l.pack as u128) * 0x1_0000_0000_0000_0000 + l.offset as u128) as u128
}

/// place returns the forwarding table's key of a place in a pack.
pub(crate) fn place(pack: u32, offset: u64) -> (place: u128)
    ensures
        place == (pack as u128) * 0x1_0000_0000_0000_0000 + offset as u128,
        place < 0x1_0000_0000_0000_0000_0000_0000,
{
    assert(((pack as u128) << 64u128 | offset as u128) == (pack as u128) * 0x1_0000_0000_0000_0000
        + offset as u128) by (bit_vector);
    (pack as u128) << 64 | offset as u128
}

/// forwards reports whether a forward leads on from a place, which a pack the table lists stops.
pub open spec fn forwards<V>(m: Map<u128, Locator>, listed: Map<u32, V>, l: Locator) -> bool {
    m.contains_key(key(l)) && !listed.contains_key(l.pack)
}

/// walk is a chain of forwards followed at most `n` steps.
pub open spec fn walk<V>(m: Map<u128, Locator>, listed: Map<u32, V>, l: Locator, n: nat) -> Locator
    decreases n,
{
    if n == 0 || !forwards(m, listed, l) {
        l
    } else {
        walk(m, listed, m[key(l)], (n - 1) as nat)
    }
}

/// follow returns the last place of a copy that later collections moved again, through a forwarding table, stopping at
/// a pack the table lists.
pub(super) fn follow<V>(
    forwarding: &HashMap<u128, Locator>,
    copy: Locator,
    listed: &BTreeMap<u32, V>,
) -> (found: Locator)
    ensures
        found == walk(forwarding@, listed@, copy, forwarding@.len()),
{
    broadcast use
        vstd::std_specs::btree::group_btree_axioms,
        vstd::std_specs::hash::group_hash_axioms,
        vstd::laws_cmp::group_laws_cmp,
    ;

    let ghost m = forwarding@;
    let mut copy = copy;
    let ghost start = copy;
    let mut i: usize = 0;
    let n = forwarding.len();
    while i < n
        invariant
            n == m.len(),
            m == forwarding@,
            i <= n,
            walk(m, listed@, start, n as nat) == walk(m, listed@, copy, (n - i) as nat),
        ensures
            walk(m, listed@, start, n as nat) == copy,
        decreases n - i,
    {
        let ghost before = copy;
        match forwarding.get(&place(copy.pack, copy.offset)) {
            Some(&next) if !listed.contains_key(&copy.pack) => {
                proof {
                    assert(m.contains_key(key(before)));
                    assert(m[key(before)] == next);
                    assert(!listed@.contains_key(before.pack));
                }
                copy = next
            },
            _ => {
                proof {
                    assert(!forwards(m, listed@, before));
                }
                break
            },
        }
        i += 1;
    }
    copy
}

/// unplace returns the pack number and offset a forwarding table's key holds, the ones `place` made it from.
pub(crate) fn unplace(place: u128) -> (pair: (u32, u64))
    ensures
        place < 0x1_0000_0000_0000_0000_0000_0000 ==> (pair.0 as u128) * 0x1_0000_0000_0000_0000
            + pair.1 as u128 == place,
{
    assert(place < 0x1_0000_0000_0000_0000_0000_0000 ==> ((place >> 64u128) as u32 as u128)
        * 0x1_0000_0000_0000_0000 + (place as u64 as u128) == place) by (bit_vector);
    ((place >> 64) as u32, place as u64)
}

} // verus!
