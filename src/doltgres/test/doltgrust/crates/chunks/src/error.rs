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

//! Errors of reading and writing chunks.

use std::fmt;
use std::path::{Path, PathBuf};

use crate::Address;

/// Error is a failure to read or write chunks.
#[derive(Debug)]
pub enum Error {
    /// The file system failed.
    Io { action: Action, path: PathBuf, err: std::io::Error },
    /// A read found a file shorter than it needed: how many bytes it read of how many.
    ShortRead { path: PathBuf, read: usize, wanted: usize },
    /// Stored data does not have the expected format.
    Corrupt(String),
    /// A durable file's bytes are damaged at an offset, as a crash never leaves them, with the message of what read
    /// them.
    Damaged { path: PathBuf, offset: u64, message: String },
    /// The store has no chunk with the address, with what it was read for when the reader said.
    Missing(Address, Option<Reading>),
    /// The request is refused in the store's state: a name already in use or not found, a data directory another
    /// server uses.
    Refused(String),
    /// Code outside storage that storage called failed, such as an operator class's comparison function, whose error
    /// storage passes back as it is.
    External(Box<dyn std::error::Error + Send + Sync>),
    /// A check of a plan invariant failed, with the invariant's name and what broke it.
    Invariant(String),
    /// A stop was raised for the reason, which ends a long loop at its next item or wait (L2).
    Stopped(crate::stop::StopReason),
}

/// Action is what a file operation did, which its failure's message names as Postgres' messages do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    Open,
    Create,
    Read,
    Write,
    /// A write past the end of a file, which disk space that ran out refuses.
    Extend,
    Sync,
    Remove,
    Truncate,
    Stat,
    CreateDir,
    ReadDir,
    RemoveDir,
    /// A rename to the path.
    Rename(PathBuf),
}

impl Action {
    /// describe returns what the action did to a path as Postgres' messages say it after "could not", the path with
    /// `/` between its parts on every platform.
    pub fn describe(&self, path: &Path) -> String {
        let shown = |path: &Path| path.to_string_lossy().replace('\\', "/");
        let path = shown(path);
        match self {
            Action::Open => format!("open file \"{path}\""),
            Action::Create => format!("create file \"{path}\""),
            Action::Read => format!("read file \"{path}\""),
            Action::Write => format!("write to file \"{path}\""),
            Action::Extend => format!("extend file \"{path}\""),
            Action::Sync => format!("fsync file \"{path}\""),
            Action::Remove => format!("remove file \"{path}\""),
            Action::Truncate => format!("truncate file \"{path}\""),
            Action::Stat => format!("stat file \"{path}\""),
            Action::CreateDir => format!("create directory \"{path}\""),
            Action::ReadDir => format!("read directory \"{path}\""),
            Action::RemoveDir => format!("remove directory \"{path}\""),
            Action::Rename(to) => format!("rename file \"{path}\" to \"{}\"", shown(to)),
        }
    }
}

/// Result is a chunk result.
pub type Result<T> = std::result::Result<T, Error>;

/// invariant fails the calling function with `Error::Invariant` when a condition a plan invariant guarantees is false,
/// in every build, so that no check of an invariant is a `debug_assert!` a release build skips.
#[macro_export]
macro_rules! invariant {
    ($condition:expr, $($message:tt)+) => {
        if !$condition {
            return Err($crate::Error::Invariant(format!($($message)+)).into());
        }
    };
}

/// contract checks, in debug builds only, a condition that a port of Postgres' `Assert` checks, or that this codebase's
/// own code guarantees to a function it calls, which no input reaches: never one over bytes read from storage or
/// arriving by push, pull, clone, restore, or conversion, which `invariant!` checks.
#[macro_export]
macro_rules! contract {
    ($($condition:tt)+) => {
        if cfg!(debug_assertions) {
            assert!($($condition)+);
        }
    };
}

/// twin checks, in debug builds only, a whole-state condition whose release check over what changed is the named
/// function, so that a twin without a release counterpart doesn't compile.
#[macro_export]
macro_rules! twin {
    ($release:path, $($condition:tt)+) => {
        let _ = $release;
        if cfg!(debug_assertions) {
            assert!($($condition)+);
        }
    };
}

impl Error {
    /// corrupt returns an error for stored data that does not have the expected format.
    pub fn corrupt(message: impl Into<String>) -> Error {
        Error::Corrupt(message.into())
    }

    /// file returns the conversion of a file operation's failure into an error naming what it did to the path.
    pub fn file(action: Action, path: impl Into<PathBuf>) -> impl FnOnce(std::io::Error) -> Error {
        let path = path.into();
        move |err| Error::Io { action, path, err }
    }

    /// refused returns an error for a request the store's state refuses.
    pub fn refused(message: impl Into<String>) -> Error {
        Error::Refused(message.into())
    }
}

/// Reading is what a missing chunk was read for: a tree, by its database's, branch's, and own ids, and the work that
/// read it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reading {
    pub db: u32,
    pub branch: u64,
    pub tree: u64,
    pub work: &'static str,
}

impl Error {
    /// reading says what a missing chunk was read for, unless the error already says or is another.
    pub fn reading(self, reading: Reading) -> Error {
        match self {
            Error::Missing(address, None) => Error::Missing(address, Some(reading)),
            err => err,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io { action, path, err } => {
                write!(f, "could not {}: {}", action.describe(path), crate::file::strerror(err))
            }
            Error::ShortRead { path, read, wanted } => {
                write!(f, "could not {}: read only {read} of {wanted} bytes", Action::Read.describe(path))
            }
            Error::Corrupt(message) | Error::Refused(message) | Error::Invariant(message) => write!(f, "{message}"),
            Error::Damaged { message, .. } => write!(f, "{message}"),
            Error::Missing(address, _) => write!(f, "chunk {address} is missing"),
            Error::External(err) => write!(f, "{err}"),
            Error::Stopped(reason) => write!(f, "{}", reason.message()),
        }
    }
}

impl std::error::Error for Error {}

#[cfg(test)]
mod tests {
    use std::fs::File;

    use super::*;

    #[test]
    fn file_failures_read_as_postgres_messages_do() {
        let missing = Path::new("databases").join("1").join("missing.pack");
        let open = File::open(&missing).map_err(Error::file(Action::Open, &missing)).unwrap_err();
        assert_eq!(open.to_string(), "could not open file \"databases/1/missing.pack\": No such file or directory");
        let renamed = Action::Rename(Path::new("pg_stat").join("pgstat.stat"));
        assert_eq!(
            renamed.describe(&Path::new("pg_stat").join("pgstat.tmp")),
            "rename file \"pg_stat/pgstat.tmp\" to \"pg_stat/pgstat.stat\""
        );
        let short = Error::ShortRead { path: PathBuf::from("wal/1"), read: 3, wanted: 8 };
        assert_eq!(short.to_string(), "could not read file \"wal/1\": read only 3 of 8 bytes");
        assert_eq!(Action::Write.describe(Path::new("a")), "write to file \"a\"");
    }
}
