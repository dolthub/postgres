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

//! Compile-fail tests showing that a root a writer wrote reaches a stored name only through its own writer's hold and
//! publish, and that a published name never becomes a stored tree name, which would leave it without the registration
//! that keeps it a root (I4, I4a), and that a node decodes only from a chunk a read checked (I11e).

/// roots_publish_only_through_their_writers builds each program under `tests/ui` and expects it to fail with the error
/// beside it.
#[test]
fn roots_publish_only_through_their_writers() {
    trybuild::TestCases::new().compile_fail("tests/ui/*.rs");
}
