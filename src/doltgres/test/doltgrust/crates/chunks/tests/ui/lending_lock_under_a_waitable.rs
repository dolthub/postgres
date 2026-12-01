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

//! A lending lock taken while a waitable's state is locked, which would order the lending lock after the state.

fn main() {}

fn case(io: &mut chunks::thread::Io, lock: &chunks::lock::LongMutex<u32>) {
    let waitable = chunks::stop::Waitable::new(0u32);
    let state = waitable.lock(io);
    drop(lock.lock(io));
    drop(state);
}
