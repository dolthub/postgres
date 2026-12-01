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

//! A short lender taken under another, whose view lends no lender on.

fn main() {}

fn case(io: &mut chunks::thread::Io, outer: &chunks::lock::ShortMutex<u32>, inner: &chunks::lock::ShortMutex<u32>) {
    let mut guard = outer.lock(io);
    drop(inner.lock(guard.io()));
}
