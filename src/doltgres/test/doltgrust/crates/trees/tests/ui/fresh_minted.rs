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

//! A root made by hand rather than by a store's top-level write, which would let a writer hold a chunk it never wrote.

fn minted(tree: trees::TreeRef) -> trees::Fresh<trees::Loose> {
    trees::Fresh::of(tree)
}

fn main() {
    let _ = minted;
}
