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

//! A torn tail used after an append moved the end of the file past it, which would cut off what the append wrote.

fn main() {}

fn case(io: &mut chunks::thread::Io) {
    let tail = chunks::file::write_appended(io, std::path::Path::new("file"), b"record").unwrap();
    let next = chunks::file::append(io, tail, b"next");
    drop((next, chunks::file::cut(io, tail)));
}
