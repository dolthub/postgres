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

//! A temporary writer's root held, though no repository ever adds the pack that holds it.

fn scratch<'a>(held: &mut chunks::thread::Held, holder: &trees::Writer<'_, trees::Id<'a>>, root: trees::Fresh<trees::Scratch>) -> trees::Held<'a> {
    holder.hold(held, root)
}

fn main() {
    let _ = scratch;
}
