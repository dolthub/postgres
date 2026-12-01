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

//! A proof of compacted pack lists kept past the packs it was made for, as a checkpoint keeping one for a later
//! checkpoint would.

fn main() {}

fn case(io: &mut chunks::thread::Io) {
    let dir = std::env::temp_dir();
    let kept = {
        let packs = chunks::Packs::open(io, &dir, &[]).unwrap();
        packs.compact_lists(io).unwrap()
    };
    drop(kept);
}
