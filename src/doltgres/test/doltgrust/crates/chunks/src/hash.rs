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

//! The hashers of the storage crates' maps: the standard library's and foldhash's random ones in production, and a
//! fixed one in a `sim` build, whose seed alone then decides the maps' order and with it the order of what they drive.

/// StdState is the hasher of the storage crates' standard maps.
#[cfg(not(feature = "sim"))]
pub type StdState = std::collections::hash_map::RandomState;

/// StdState is the hasher of the storage crates' standard maps.
#[cfg(feature = "sim")]
pub type StdState = foldhash::fast::FixedState;

/// FastState is the hasher of the storage crates' maps that hash the most, foldhash's.
#[cfg(not(feature = "sim"))]
pub type FastState = foldhash::fast::RandomState;

/// FastState is the hasher of the storage crates' maps that hash the most, foldhash's.
#[cfg(feature = "sim")]
pub type FastState = foldhash::fast::FixedState;

/// HashMap is a standard map with the storage crates' standard hasher.
pub type HashMap<K, V> = std::collections::HashMap<K, V, StdState>;

/// HashSet is a standard set with the storage crates' standard hasher.
pub type HashSet<T> = std::collections::HashSet<T, StdState>;

/// FastMap is a map with foldhash's hasher.
pub type FastMap<K, V> = std::collections::HashMap<K, V, FastState>;

/// FastSet is a set with foldhash's hasher.
pub type FastSet<T> = std::collections::HashSet<T, FastState>;
