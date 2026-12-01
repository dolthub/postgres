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

//! A read door called in the same expression as a lock whose guard is a temporary, as a lock that extends its list with
//! a file's bytes would hold the lock across the read.

fn main() {}

fn case(io: &mut chunks::thread::Io, list: &chunks::lock::IoMutex<Vec<u8>>, path: &std::path::Path) -> chunks::Result<()> {
    list.lock(io).extend(chunks::file::read_file(io, path)?);
    Ok(())
}
