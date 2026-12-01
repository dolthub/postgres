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
//! A file door called while a waitable's state is locked with the thread's Io, as one under the WAL's state would be.

fn main() {}

fn case(io: &mut chunks::thread::Io) {
    let waitable = chunks::stop::Waitable::new(0u32);
    let state = waitable.lock(io);
    chunks::file::write_file(io, std::path::Path::new("file"), b"bytes").unwrap();
    drop(state);
}
