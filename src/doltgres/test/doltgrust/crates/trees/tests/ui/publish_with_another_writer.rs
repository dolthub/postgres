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

//! A root one writer held published by another writer's finish, which adds only its own packs.

fn mixed<'a, 'b>(io: &mut chunks::thread::Io, publisher: trees::Writer<'_, trees::Id<'a>>, held: trees::Held<'b>) -> trees::Published {
    publisher.publish(io, held).unwrap()
}

fn main() {
    let _ = mixed;
}
