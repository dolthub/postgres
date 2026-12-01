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

//! The stop door's wait reached through a short lender's view, which derefs to the `Held` a waitable's plain lock takes.

fn main() {}

fn case(io: &mut chunks::thread::Io, lock: &chunks::lock::ShortMutex<u32>, waitable: &std::sync::Arc<chunks::stop::Waitable<u32>>) {
    let mut guard = lock.lock(io);
    let stop = chunks::stop::Stop::new();
    let mut state = waitable.lock(guard.io());
    let _ = stop.wait(&mut state);
}
