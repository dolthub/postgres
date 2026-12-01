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

//! Positioned reads and writes, syncs, and atomic file replacement on every platform.
#![allow(clippy::disallowed_methods)]

use std::collections::BTreeMap;
use std::fs::File;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::lock::{IoMutex, LongMutex, ShortMutex};
#[cfg(feature = "sim")]
use crate::sim::Change;
use crate::thread::{Held, Io, IoDoors};
use crate::{Action, Error, Result};

/// read_at reads exactly `len` bytes at the offset without moving the file's cursor, so readers can share the file.
pub fn read_at(io: &mut impl IoDoors, file: &File, path: &Path, offset: u64, len: usize) -> Result<Vec<u8>> {
    let mut buffer = vec![0; len];
    read_exact_at(io, file, path, &mut buffer, offset)?;
    Ok(buffer)
}

/// read_exact_at fills the buffer from the offset without moving the file's cursor.
pub fn read_exact_at(_: &mut impl IoDoors, file: &File, path: &Path, buffer: &mut [u8], offset: u64) -> Result<()> {
    let mut done = 0;
    while done < buffer.len() {
        #[cfg(unix)]
        let read = std::os::unix::fs::FileExt::read_at(file, &mut buffer[done..], offset + done as u64);
        #[cfg(windows)]
        let read = std::os::windows::fs::FileExt::seek_read(file, &mut buffer[done..], offset + done as u64);
        match read {
            Ok(0) => return Err(Error::ShortRead { path: path.to_path_buf(), read: done, wanted: buffer.len() }),
            Ok(read) => done += read,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(err) => return Err(Error::file(Action::Read, path)(err)),
        }
    }
    Ok(())
}

/// advise tells the operating system that the bytes at the offset will be read soon, where it takes such advice.
pub fn advise(_: &mut impl IoDoors, file: &File, offset: u64, len: u64) {
    #[cfg(target_os = "linux")]
    let _ = rustix::fs::fadvise(file, offset, std::num::NonZeroU64::new(len), rustix::fs::Advice::WillNeed);
    #[cfg(target_os = "macos")]
    let _ = rustix::fs::fcntl_rdadvise(file, offset, len);
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let _ = (file, offset, len);
}

/// simulated tells the storage simulation of a change a door is about to make, failing the door with a fault it planned.
#[cfg(feature = "sim")]
fn simulated(change: Change<'_>, action: Action, path: &Path) -> Result<()> {
    crate::sim::before(change).map_err(Error::file(action, path))
}

/// READ_ONLY is whether the process changes no file, which only the fsck subcommand's process sets, for good.
static READ_ONLY: AtomicBool = AtomicBool::new(false);

/// set_read_only makes every write of a file refuse for the rest of the process, and every open skip what it would
/// settle, as only the fsck subcommand's process does. It can't be undone, so a process that runs other tests never
/// calls it, and tests of fsck run it as a process of its own.
pub fn set_read_only() {
    READ_ONLY.store(true, Ordering::Relaxed);
}

/// read_only reports whether the process changes no file.
pub fn read_only() -> bool {
    READ_ONLY.load(Ordering::Relaxed)
}

/// writable fails, naming the action and the file, when the process changes no file.
pub fn writable(action: Action, path: &Path) -> Result<()> {
    match read_only() {
        true => Err(Error::file(action, path)(std::io::Error::other("fsck changes nothing"))),
        false => Ok(()),
    }
}

/// write_at writes all of the bytes at the offset without moving the file's cursor.
pub fn write_at(_: &mut impl IoDoors, file: &File, path: &Path, offset: u64, bytes: &[u8]) -> Result<()> {
    #[cfg(feature = "sim")]
    simulated(Change::Write(path, offset, bytes.len()), Action::Write, path)?;
    writable(Action::Write, path)?;
    #[cfg(feature = "sim")]
    let (bytes, cut) = crate::sim::cut(path, bytes);
    #[cfg(unix)]
    let written = std::os::unix::fs::FileExt::write_all_at(file, bytes, offset);
    #[cfg(windows)]
    let written = (|| {
        let mut done = 0;
        while done < bytes.len() {
            done += std::os::windows::fs::FileExt::seek_write(file, &bytes[done..], offset + done as u64)?;
        }
        Ok(())
    })();
    written.map_err(Error::file(Action::Write, path))?;
    #[cfg(feature = "sim")]
    crate::sim::wrote(path, bytes);
    #[cfg(feature = "sim")]
    cut.map_err(Error::file(Action::Write, path))?;
    Ok(())
}

/// ENABLE_FSYNC is whether `sync` and `sync_dir` reach the disk, Postgres' `enableFsync`, which `fsync = off` clears.
static ENABLE_FSYNC: AtomicBool = AtomicBool::new(true);

/// set_fsync sets whether `sync` and `sync_dir` reach the disk, as Postgres' `fsync` setting does for every file and
/// directory it syncs.
pub fn set_fsync(enabled: bool) {
    ENABLE_FSYNC.store(enabled, Ordering::Relaxed);
}

/// sync_tree makes every file and directory under a directory durable, each directory after what it holds, as
/// Postgres' `initdb --sync-only` does once a new data directory is written, passing over the entries named, and
/// does nothing while `fsync` is off. Only regular files and directories are synced, as Postgres' `walkdir` syncs them:
/// symbolic links, sockets, FIFOs, and devices are passed over, as a server's Unix socket in the data directory is, and
/// so is an entry that vanishes while the walk runs, as `walkdir` passes it over, since what deleted it made that
/// durable itself. A file Windows holds deleted while another handle keeps it open fails to open as
/// `PermissionDenied`, which is deliberately not passed over, as that would hide real permission errors: a bootstrap's
/// walk runs while nothing deletes files.
pub fn sync_tree(io: &mut impl IoDoors, dir: &Path, passed_over: &[&str]) -> Result<()> {
    if !ENABLE_FSYNC.load(Ordering::Relaxed) {
        return Ok(());
    }
    let entries = match std::fs::read_dir(dir) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        entries => entries.map_err(Error::file(Action::ReadDir, dir))?,
    };
    let mut entries = entries.collect::<std::io::Result<Vec<_>>>().map_err(Error::file(Action::ReadDir, dir))?;
    entries.sort_unstable_by_key(std::fs::DirEntry::file_name);
    for entry in entries {
        let path = entry.path();
        #[cfg(test)]
        if let Some(listed) = LISTED.take() {
            listed(&path);
        }
        if passed_over.iter().any(|name| entry.file_name() == **name) {
            continue;
        }
        let kind = match entry.file_type() {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            kind => kind.map_err(Error::file(Action::Stat, &path))?,
        };
        if kind.is_dir() {
            sync_tree(io, &path, &[])?;
        } else if kind.is_file() {
            match open_to_sync(io, &path) {
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                file => sync(io, &file.map_err(Error::file(Action::Open, &path))?, &path)?,
            }
        }
    }
    sync_dir(io, dir)
}

/// Listed is a test's function that `sync_tree` runs with the path of an entry it listed.
#[cfg(test)]
type Listed = Box<dyn FnOnce(&Path)>;

#[cfg(test)]
thread_local! {
    /// LISTED runs once on this thread with the path of the entry `sync_tree` lists next, before it syncs the entry, for
    /// the tests that delete it there.
    static LISTED: std::cell::Cell<Option<Listed>> = const { std::cell::Cell::new(None) };
}

/// open_to_sync opens a file to sync it: read-only where fsync accepts that, for write on Windows, whose
/// `FlushFileBuffers` needs it.
fn open_to_sync(_: &mut impl IoDoors, path: &Path) -> std::io::Result<File> {
    #[cfg(unix)]
    let file = File::open(path);
    #[cfg(not(unix))]
    let file = std::fs::OpenOptions::new().write(true).open(path);
    file
}

/// sync makes the file's contents durable as Postgres' default sync does on each platform: a plain fsync on macOS,
/// which Rust's `sync_data` would turn into the much slower `F_FULLFSYNC`, and does nothing while `fsync` is off.
pub fn sync(io: &mut impl IoDoors, file: &File, path: &Path) -> Result<()> {
    if !ENABLE_FSYNC.load(Ordering::Relaxed) {
        return Ok(());
    }
    #[cfg(feature = "sim")]
    simulated(Change::Sync(path), Action::Sync, path)?;
    fsync_handle(io, file, path)
}

/// fsync_handle syncs an open file's data, the work of `sync` and `sync_dir` after their one simulated call.
fn fsync_handle(_: &mut impl IoDoors, file: &File, path: &Path) -> Result<()> {
    #[cfg(target_os = "macos")]
    let synced = rustix::fs::fsync(file).map_err(std::io::Error::from);
    #[cfg(not(target_os = "macos"))]
    let synced = file.sync_data();
    synced.map_err(Error::file(Action::Sync, path))
}

/// Flush is how far a sync of a file reaches, as the WAL's sync methods choose it.
#[derive(Clone, Copy)]
pub enum Flush {
    /// The data and metadata, by the plain `fsync`, which on macOS does not flush the drive's cache.
    Fsync,
    /// The data, by `fdatasync` where the platform has it, else `fsync`.
    Fdatasync,
    /// The data and metadata through the drive's cache, `F_FULLFSYNC` on macOS.
    Full,
}

/// flush makes a file durable as far as `how` reaches, whatever `fsync` says, since the WAL's sync method decides it.
pub fn flush(_: &mut impl IoDoors, file: &File, path: &Path, how: Flush) -> Result<()> {
    #[cfg(feature = "sim")]
    simulated(Change::Sync(path), Action::Sync, path)?;
    #[cfg(unix)]
    let fsync = || rustix::fs::fsync(file).map_err(std::io::Error::from);
    #[cfg(not(unix))]
    let fsync = || file.sync_all();
    let flushed = match how {
        Flush::Fsync => fsync(),
        #[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
        Flush::Fdatasync => rustix::fs::fdatasync(file).map_err(std::io::Error::from),
        #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "freebsd")))]
        Flush::Fdatasync => fsync(),
        Flush::Full => file.sync_all(),
    };
    flushed.map_err(Error::file(Action::Sync, path))
}

/// Through is which writes to a file `open_through` opens are durable once they return, as the WAL's `open_datasync`
/// and `open_sync` methods ask.
#[derive(Clone, Copy)]
pub enum Through {
    /// The data, `O_DSYNC`.
    Data,
    /// The data and metadata, `O_SYNC`.
    All,
}

/// FILE_FLAG_WRITE_THROUGH is the Windows flag that makes each write durable before it returns, which Postgres
/// opens WAL files with for `open_datasync` there.
#[cfg(windows)]
const FILE_FLAG_WRITE_THROUGH: u32 = 0x8000_0000;

/// open_through opens a file to read, and to write when `write` is set, each write durable before it returns when
/// `through` says, which a storage simulation counts as a sync of each write.
pub fn open_through(_: &mut impl IoDoors, path: &Path, write: bool, through: Option<Through>) -> Result<File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(write);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let flags = match through {
            Some(Through::Data) => rustix::fs::OFlags::DSYNC,
            Some(Through::All) => rustix::fs::OFlags::SYNC,
            None => rustix::fs::OFlags::empty(),
        };
        options.custom_flags(flags.bits() as i32);
    }
    #[cfg(windows)]
    if through.is_some() {
        std::os::windows::fs::OpenOptionsExt::custom_flags(&mut options, FILE_FLAG_WRITE_THROUGH);
    }
    let file = options.open(path).map_err(Error::file(Action::Open, path))?;
    #[cfg(feature = "sim")]
    if through.is_some() {
        crate::sim::opened_through(path);
    }
    Ok(file)
}

/// sync_dir makes the directory's entries durable where the platform allows it, and does nothing while `fsync` is off.
pub fn sync_dir(io: &mut impl IoDoors, dir: &Path) -> Result<()> {
    if !ENABLE_FSYNC.load(Ordering::Relaxed) {
        return Ok(());
    }
    #[cfg(feature = "sim")]
    simulated(Change::SyncDir(dir), Action::Sync, dir)?;
    #[cfg(unix)]
    fsync_handle(io, &File::open(dir).map_err(Error::file(Action::Open, dir))?, dir)?;
    #[cfg(not(unix))]
    let _ = (io, dir);
    Ok(())
}

/// write_file writes a file whole and durably: to a temporary name, synced, renamed over the path, and the directory
/// synced, so a reader sees the old file or the new one and never a part.
pub fn write_file(io: &mut impl IoDoors, path: &Path, bytes: &[u8]) -> Result<()> {
    let temp = write_beside(io, path, bytes)?;
    rename(io, &temp, path)?;
    sync_dir(io, path.parent().unwrap_or(Path::new(".")))
}

/// write_beside writes a file's new bytes durably under a temporary name beside it and returns that name, for a writer
/// that renames it over the file.
fn write_beside(io: &mut impl IoDoors, path: &Path, bytes: &[u8]) -> Result<PathBuf> {
    writable(Action::Write, path)?;
    let temp = path.with_extension("tmp");
    #[cfg(feature = "sim")]
    simulated(Change::Create(&temp), Action::Create, &temp)?;
    let file = File::create(&temp).map_err(Error::file(Action::Create, &temp))?;
    write_at(io, &file, &temp, 0, bytes)?;
    sync(io, &file, &temp)?;
    Ok(temp)
}

/// create creates a file to read and write, emptying one of that name, for a writer that renames it into place once it
/// is whole.
pub fn create(io: &mut impl IoDoors, path: &Path) -> Result<File> {
    #[cfg(feature = "sim")]
    simulated(Change::Create(path), Action::Create, path)?;
    writable(Action::Create, path)?;
    let new = !path.exists();
    let file = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(true).open(path);
    let file = file.map_err(Error::file(Action::Create, path))?;
    sync_created(io, path, new)?;
    Ok(file)
}

/// sync_created makes a file's or directory's entry durable when a door just created it, before the door returns, so
/// that nothing relies on an entry a crash can take back (I9g).
fn sync_created(io: &mut impl IoDoors, path: &Path, new: bool) -> Result<()> {
    match new {
        true => sync_dir(io, path.parent().unwrap_or(Path::new("."))),
        false => Ok(()),
    }
}

/// open_rw opens a file to read and write without emptying it, creating it first when `create` is set and it is
/// missing.
pub fn open_rw(io: &mut impl IoDoors, path: &Path, create: bool) -> Result<File> {
    if create {
        writable(Action::Create, path)?;
        #[cfg(feature = "sim")]
        simulated(Change::Create(path), Action::Create, path)?;
    }
    let new = create && !path.exists();
    let file = std::fs::OpenOptions::new().read(true).write(true).create(create).truncate(false).open(path);
    let file = file.map_err(Error::file(Action::Open, path))?;
    sync_created(io, path, new)?;
    Ok(file)
}

/// cut shortens the file a tail is of durably to where its whole records end, dropping the bytes past it, as an open
/// does to the torn tail a crash left, and returns where the next record goes.
pub fn cut(io: &mut impl IoDoors, tail: TornTail) -> Result<TornTail> {
    let file = open_rw(io, &tail.path, false)?;
    truncate(io, &file, &tail)?;
    sync(io, &file, &tail.path)?;
    Ok(tail)
}

/// truncate shortens an open file of a tail to where its whole records end.
fn truncate(_: &mut impl IoDoors, file: &File, tail: &TornTail) -> Result<()> {
    let path = tail.path.as_path();
    #[cfg(feature = "sim")]
    simulated(Change::Truncate(path), Action::Truncate, path)?;
    writable(Action::Truncate, path)?;
    file.set_len(tail.end).map_err(Error::file(Action::Truncate, path))
}

/// Temporary is a file a process makes for itself alone, closed and then removed when it is dropped.
pub struct Temporary {
    /// The file's handle, which is None only while the file is dropped.
    file: Option<File>,
    path: PathBuf,
}

impl Temporary {
    /// create creates a file that doesn't exist yet, to read and write.
    pub fn create(_: &mut impl IoDoors, path: PathBuf) -> Result<Temporary> {
        #[cfg(feature = "sim")]
        simulated(Change::Create(&path), Action::Create, &path)?;
        writable(Action::Create, &path)?;
        let file = std::fs::OpenOptions::new().read(true).write(true).create_new(true).open(&path);
        Ok(Temporary { file: Some(file.map_err(Error::file(Action::Create, &path))?), path })
    }

    /// file returns the file's handle.
    pub fn file(&self) -> &File {
        self.file.as_ref().expect("a temporary file stays open until it is dropped")
    }

    /// path returns where the file is.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for Temporary {
    fn drop(&mut self) {
        drop(self.file.take());
        let _ = std::fs::remove_file(&self.path);
    }
}

/// create_temp creates a temporary file of the process's own to read and write, or empties one of that name, leaving the
/// error for the caller to word. A process that changes no stored file may make one too, since its sorts may spill.
pub fn create_temp(io: &mut impl IoDoors, path: &Path) -> std::io::Result<File> {
    #[cfg(feature = "sim")]
    crate::sim::before(crate::sim::Change::Create(path))?;
    refuse_lasting(io, path)?;
    std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(true).open(path)
}

/// remove_temp removes a temporary file, as `create_temp` allows it to be made.
pub fn remove_temp(io: &mut impl IoDoors, path: &Path) -> std::io::Result<()> {
    #[cfg(feature = "sim")]
    crate::sim::before(crate::sim::Change::Remove(path))?;
    refuse_lasting(io, path)?;
    std::fs::remove_file(path)
}

/// remove_temp_dir removes a directory of temporary files and everything in it, as `create_temp` allows them to be
/// made.
pub fn remove_temp_dir(io: &mut impl IoDoors, dir: &Path) -> std::io::Result<()> {
    #[cfg(feature = "sim")]
    crate::sim::before(crate::sim::Change::RemoveDir(dir))?;
    refuse_lasting(io, dir)?;
    std::fs::remove_dir_all(dir)
}

/// refuse_lasting fails a temporary-file door given a path that is no temporary file or directory, which only the doors
/// for stored files may change (I6).
fn refuse_lasting(_: &mut impl IoDoors, path: &Path) -> std::io::Result<()> {
    match is_temp(path) {
        true => Ok(()),
        false => Err(std::io::Error::other(format!("I6: {} is no temporary file", path.display()))),
    }
}

/// is_temp reports whether a path is a temporary file or directory, or lies in one: whether a part of it is named for
/// Postgres' temporary files, starting `pgsql_tmp`, or is a data directory's or tablespace's `temp` directory.
fn is_temp(path: &Path) -> bool {
    let temp = |part: &str| part.starts_with("pgsql_tmp") || part == "temp";
    path.components().any(|part| part.as_os_str().to_str().is_some_and(temp))
}

/// create_new creates a file no file holds the name of yet, open to write, for a write that takes a name exclusively.
pub fn create_new(io: &mut impl IoDoors, path: &Path) -> Result<File> {
    writable(Action::Create, path)?;
    #[cfg(feature = "sim")]
    simulated(Change::Create(path), Action::Create, path)?;
    let file = std::fs::OpenOptions::new().write(true).create_new(true).open(path);
    let file = file.map_err(Error::file(Action::Create, path))?;
    sync_created(io, path, true)?;
    Ok(file)
}

/// hard_link gives a file a second name, failing with the file system's own error, so that a caller can tell a name
/// taken from links the file system doesn't support.
pub fn hard_link(_: &mut impl IoDoors, from: &Path, to: &Path) -> std::io::Result<()> {
    #[cfg(feature = "sim")]
    crate::sim::before(Change::Create(to))?;
    std::fs::hard_link(from, to)
}

/// link_or_copy puts a pack's file under a second name, as a hard link where the file system allows one and as a durable
/// copy elsewhere, leaving a name that exists already as it is.
pub fn link_or_copy(io: &mut impl IoDoors, from: &Path, to: &Path) -> Result<()> {
    writable(Action::Create, to)?;
    match hard_link(io, from, to) {
        Ok(()) => sync_dir(io, to.parent().unwrap_or(Path::new("."))),
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(_) => copy_file(io, from, to),
    }
}

/// copy_file copies a pack's file whole and durably: to `<name>.pack.tmp` beside the target, which an open of the
/// packs deletes, synced, renamed over it, and the directory synced, so that the target is complete or absent, for a
/// file that must not leave the directory it is in. A copy that fails removes what it wrote.
pub fn copy_file(io: &mut impl IoDoors, from: &Path, to: &Path) -> Result<()> {
    writable(Action::Write, to)?;
    let temp = to.with_extension("pack.tmp");
    #[cfg(feature = "sim")]
    simulated(Change::Create(&temp), Action::Write, &temp)?;
    let copied = std::fs::copy(from, &temp).map_err(Error::file(Action::Write, &temp)).and_then(|_| {
        let file = std::fs::OpenOptions::new().write(true).open(&temp).map_err(Error::file(Action::Open, &temp))?;
        sync(io, &file, &temp)
    });
    if copied.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    copied?;
    rename(io, &temp, to)?;
    sync_dir(io, to.parent().unwrap_or(Path::new(".")))
}

/// hold_file moves a file into a held directory under its name, dropping it when the held file of that name holds
/// its bytes or begins with them, and taking the first free name `<name>.1`, `<name>.2`, and so on when that file
/// differs, so that no held file is ever replaced.
pub fn hold_file(io: &mut impl IoDoors, file: &Path, held: &Path, name: &str) -> Result<()> {
    writable(Action::Rename(held.join(name)), file)?;
    create_dir_all(io, held)?;
    let (mut target, mut taken) = (held.join(name), 0);
    while target.exists() {
        if same_or_prefix(io, file, &target)? {
            return remove_file(io, file);
        }
        taken += 1;
        target = held.join(format!("{name}.{taken}"));
    }
    rename(io, file, &target)?;
    sync_dir(io, held)
}

/// same_or_prefix reports whether a file's bytes equal another file's or begin them, reading both in 1 MB blocks.
pub fn same_or_prefix(io: &mut impl IoDoors, file: &Path, other: &Path) -> Result<bool> {
    let open = |path: &Path| File::open(path).map_err(Error::file(Action::Read, path));
    let (mut file_bytes, mut other_bytes) = ((open(file)?, file), (open(other)?, other));
    let (mut block, mut twin) = (vec![0; 1 << 20], vec![0; 1 << 20]);
    loop {
        let read = read_block(io, &mut file_bytes, &mut block)?;
        if read == 0 {
            return Ok(true);
        }
        if read_block(io, &mut other_bytes, &mut twin[..read])? < read || block[..read] != twin[..read] {
            return Ok(false);
        }
    }
}

/// read_block reads a file into a block until the block is full or the file ends, and returns how much it read.
fn read_block(_: &mut impl IoDoors, (file, path): &mut (File, &Path), block: &mut [u8]) -> Result<usize> {
    use std::io::Read;
    let mut read = 0;
    while read < block.len() {
        match file.read(&mut block[read..]).map_err(Error::file(Action::Read, *path))? {
            0 => break,
            more => read += more,
        }
    }
    Ok(read)
}

/// previous returns the path of the previous generation of a file `write_kept` writes, `<name>.prev`.
pub fn previous(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".prev");
    PathBuf::from(name)
}

/// older returns the path `replace` keeps a file's previous generation under while it rotates the newest into its
/// place, `<name>.older`.
fn older(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".older");
    PathBuf::from(name)
}

/// generations returns where the newest and previous generations of a file `write_kept` or `write_appended` writes
/// are, reading the names a rotation of `replace` left as a crash at that step implies: before the newest moved, the
/// previous generation is still under `older`'s name; after it moved and before the new newest was whole, the newest
/// is under the previous name and the previous generation under `older`'s; once the new newest is whole, `older`'s name
/// holds only the generation the rotation drops. It changes no file, so that a reader meeting a rotation in progress
/// reads it as a crash there would leave it.
pub(crate) fn generations(path: &Path) -> (PathBuf, PathBuf) {
    let (prev, old) = (previous(path), older(path));
    match (old.exists(), path.exists(), prev.exists()) {
        (true, true, false) => (path.to_path_buf(), old),
        (true, false, _) => (prev, old),
        _ => (path.to_path_buf(), prev),
    }
}

/// ROTATION counts the renames of the generations of each file `write_kept` and `write_appended` write, by its path,
/// held only while a writer renames them, so that a reader takes their names and the file's count under it, reads with
/// nothing held, and reads again when the count changed meanwhile, never seeing their names part way through.
static ROTATION: ShortMutex<BTreeMap<PathBuf, u64>> = ShortMutex::new(BTreeMap::new());

/// WRITERS keep one writer of each file `write_kept`, `write_appended`, and `replace` write at a time, by its path,
/// across its read of the file it replaces, its write of the new one, and its renames.
static WRITERS: IoMutex<BTreeMap<PathBuf, Arc<LongMutex<()>>>> = IoMutex::new(BTreeMap::new());

/// SETTLED_READS is how many reads of a file `settled_read` runs with nothing held before it reads under the file's
/// writer lock, so that rotations of the file keep no reader from finishing.
const SETTLED_READS: usize = 3;

/// writer returns the lock that keeps one writer of a file at a time by the file's `rotation_key`, cloning its handle
/// out of `WRITERS` so that it is taken after `WRITERS` is released, and the key into `WRITERS` the first time.
fn writer(held: &mut Held, key: &Path) -> Arc<LongMutex<()>> {
    WRITERS.lock(held).entry(key.to_path_buf()).or_default().clone()
}

/// rotation_key returns the one name `ROTATION` and `WRITERS` know a file by however its callers spell its path: its
/// directory's canonical path joined with its name, or the path as given while its directory does not exist, when there
/// is nothing to read or rotate. It walks the path, so a caller takes it before any lock.
fn rotation_key(path: &Path) -> PathBuf {
    let dir = path.parent().filter(|dir| !dir.as_os_str().is_empty()).unwrap_or(Path::new("."));
    match (std::fs::canonicalize(dir), path.file_name()) {
        (Ok(dir), Some(name)) => dir.join(name),
        _ => path.to_path_buf(),
    }
}

/// settle puts the generations of a file back under their own names as `generations` reads them, dropping the one a
/// finished rotation left under `older`'s name, for a writer of the file before it writes. Each rename is durable
/// before the next takes over the name it vacated, so that no subset of them a crash keeps loses a generation.
fn settle(io: &mut impl IoDoors, path: &Path) -> Result<()> {
    let old = older(path);
    if !old.exists() {
        return Ok(());
    }
    let dir = path.parent().unwrap_or(Path::new("."));
    let (newest, prev) = generations(path);
    if newest != path && newest.exists() {
        rename(io, &newest, path)?;
        sync_dir(io, dir)?;
    }
    match prev == old {
        true => rename(io, &old, &previous(path))?,
        false => remove_file(io, &old)?,
    }
    sync_dir(io, dir)
}

/// write_kept writes a file whole and durably as `write_file` does, with an xxh3 trailer over its bytes, keeping the
/// file it replaces as its previous generation, which `read_kept` reads when the newest is missing or damaged. A
/// damaged newest file moves aside under `damaged_name` rather than becoming the previous generation, which stays the
/// good one it was, so that no damage is written over.
pub fn write_kept(io: &mut Io, path: &Path, bytes: &[u8]) -> Result<()> {
    writable(Action::Write, path)?;
    let key = rotation_key(path);
    let writer = writer(io, &key);
    let mut writing = writer.lock(io)?;
    let io = writing.io();
    let mut kept = Vec::with_capacity(bytes.len() + 8);
    kept.extend_from_slice(bytes);
    kept.extend_from_slice(&xxhash_rust::xxh3::xxh3_64(bytes).to_le_bytes());
    let (keep, aside) = match appended_records(io, &generations(path).0)? {
        Records::Other(bytes) if verified(&bytes).is_some() => (true, false),
        Records::Missing | Records::Appended(_, Some(_), None) => (false, false),
        _ => (false, true),
    };
    rotate(io, path, &key, &kept, keep, aside)
}

/// replace writes a file whole and durably as `write_file` does, first keeping the file it replaces as its previous
/// generation when `keep` says, and putting that file back when the write fails, so that a failed write leaves the
/// newest file where its readers and appenders expect it, failing with the put-back's error when it fails too. The
/// previous generation waits under `older`'s name until the new newest is whole and goes back under its own when the
/// write fails, so that a failed write keeps both generations, as a crash there would.
pub fn replace(io: &mut Io, path: &Path, bytes: &[u8], keep: bool) -> Result<()> {
    let key = rotation_key(path);
    let writer = writer(io, &key);
    let mut writing = writer.lock(io)?;
    rotate(writing.io(), path, &key, bytes, keep, false)
}

/// rotate is `replace` for a writer holding the writer lock of the file with the `rotation_key`, which writes the new
/// newest beside the file with no lock held and renames the generations under `ROTATION`, counting the rename under the
/// key copied into `ROTATION` the first time, and moving the newest aside under `damaged_name` first when `aside` says.
/// Each rename, the put-back's included, is durable before the next takes over the name it vacated, so that no subset
/// of them a crash keeps loses a generation. A write that failed once the new newest took its name leaves the names as
/// they are, which read as the new pair, or as the old one while that rename is not durable, since a put-back's rename
/// onto that name could land in either order with it.
fn rotate(io: &mut Io, path: &Path, key: &Path, bytes: &[u8], keep: bool, aside: bool) -> Result<()> {
    let temp = write_beside(io, path, bytes)?;
    let mut rotating = ROTATION.lock(io);
    let (rotations, io) = rotating.split();
    *rotations.entry(key.to_path_buf()).or_default() += 1;
    settle(io, path)?;
    if aside {
        rename(io, path, &damaged_name(path))?;
    }
    let dir = path.parent().unwrap_or(Path::new("."));
    if !keep {
        rename(io, &temp, path)?;
        return sync_dir(io, dir);
    }
    let (prev, old) = (previous(path), older(path));
    let had_previous = prev.exists();
    let (mut kept_older, mut moved) = (false, false);
    let mut steps = || {
        if had_previous {
            rename(io, &prev, &old)?;
            kept_older = true;
            sync_dir(io, dir)?;
        }
        rename(io, path, &prev)?;
        moved = true;
        sync_dir(io, dir)?;
        #[cfg(test)]
        run_path_hook(&ROTATION_HOOKS, io, path);
        rename(io, &temp, path)?;
        sync_dir(io, dir)
    };
    let written = steps();
    let Err(err) = written else {
        return match had_previous {
            true => remove_file(io, &old),
            false => Ok(()),
        };
    };
    if moved && path.exists() {
        return Err(err);
    }
    let mut put_back = || {
        if moved {
            rename(io, &prev, path)?;
            sync_dir(io, dir)?;
        }
        if kept_older {
            rename(io, &old, &prev)?;
            sync_dir(io, dir)?;
        }
        Ok(())
    };
    put_back().and(Err(err))
}

/// Fallback is why a read of a file `write_kept` wrote read its previous generation, or kept only some of its records.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fallback {
    /// The newest is missing, as a crash between a write's rotation of the newest and its new file leaves it.
    Missing,
    /// The newest is there but fails its checksum.
    Damaged,
    /// The file ends in damage that a search too long to finish could not tell from a last record a crash cut short,
    /// so its records before it are kept, with what of its previous generation they don't replace, the file as it was
    /// is kept beside it under `damaged_name`, and it is written again from those.
    Unclear,
    /// Neither generation reads, so the file counts as empty, as only a list of files safe to delete may.
    Unreadable,
    /// The file of appended records is damaged at the offset past its first record, so only its records before the
    /// damage are kept, the file as it was is kept beside it under `damaged_name`, it is written again from those, and
    /// the WAL's replay restores what the records after the damage held.
    Kept(u64),
}

/// damaged_name returns where a damaged file is kept: beside it as `<name>.damaged`, or the first of `<name>.damaged.1`,
/// `<name>.damaged.2`, and so on that is free, so that no damaged copy is ever replaced.
pub fn damaged_name(path: &Path) -> PathBuf {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let at = |n: usize| match n {
        0 => path.with_file_name(format!("{name}.damaged")),
        n => path.with_file_name(format!("{name}.damaged.{n}")),
    };
    (0..).map(at).find(|kept| !kept.exists()).unwrap_or_default()
}

/// replace_records writes a file of records whole as `replace` does and returns where its records end.
pub fn replace_records(io: &mut Io, path: &Path, bytes: &[u8], keep: bool) -> Result<TornTail> {
    replace(io, path, bytes, keep)?;
    Ok(TornTail { path: path.to_path_buf(), end: bytes.len() as u64, generation: 0 })
}

/// read_kept returns the bytes of a file `write_kept` wrote, or of its previous generation when the newest is missing
/// or its trailer does not match, with why when they are the previous generation's, or None when neither exists. Both
/// damaged is corrupt.
pub fn read_kept(io: &mut Io, path: &Path) -> Result<Option<(Vec<u8>, Option<Fallback>)>> {
    settled_read(io, path, |io, newest_path, previous_path| {
        let newest = read_if_present(io, newest_path)?;
        if let Some(bytes) = newest.as_deref().and_then(verified) {
            return Ok(Some((bytes.to_vec(), (newest_path != path).then_some(Fallback::Missing))));
        }
        let why = if newest.is_some() { Fallback::Damaged } else { Fallback::Missing };
        #[cfg(test)]
        run_path_hook(&READ_HOOKS, io, path);
        let previous = read_if_present(io, previous_path)?.as_deref().and_then(verified).map(<[u8]>::to_vec);
        match (previous, newest) {
            (Some(bytes), _) => Ok(Some((bytes, Some(why)))),
            (None, None) if !previous_path.exists() => Ok(None),
            _ => Err(Error::corrupt(format!("{} and its previous generation are damaged", path.display()))),
        }
    })
}

/// settled_read runs a read of a file's generations, given the names `generations` returns for them under `ROTATION`,
/// with nothing held, and runs it again whenever a rename of them came between, so that it never reads them part way
/// through a rotation, failing once the thread's stop is raised. After `SETTLED_READS` reads it reads under the file's
/// writer lock, which no rotation of the file comes between.
fn settled_read<R>(io: &mut Io, path: &Path, mut read: impl FnMut(&mut Io, &Path, &Path) -> Result<R>) -> Result<R> {
    let key = rotation_key(path);
    for _ in 0..SETTLED_READS {
        let (seen, (newest, previous)) = (ROTATION.lock(io).get(&key).copied(), generations(path));
        let read = read(io, &newest, &previous);
        if ROTATION.lock(io).get(&key).copied() == seen {
            return read;
        }
        io.check()?;
    }
    let writer = writer(io, &key);
    let mut writing = writer.lock(io)?;
    let (newest, previous) = generations(path);
    read(writing.io(), &newest, &previous)
}

/// read_previous returns the bytes of the previous generation of a file `write_kept` wrote, if it has one whose
/// trailer matches.
pub fn read_previous(io: &mut Io, path: &Path) -> Result<Option<Vec<u8>>> {
    settled_read(io, path, |io, _, previous| {
        Ok(read_if_present(io, previous)?.as_deref().and_then(verified).map(<[u8]>::to_vec))
    })
}

/// verified returns a file's bytes without their xxh3 trailer, when the trailer matches them.
fn verified(kept: &[u8]) -> Option<&[u8]> {
    let (bytes, trailer) = kept.split_at_checked(kept.len().checked_sub(8)?)?;
    (xxhash_rust::xxh3::xxh3_64(bytes).to_le_bytes() == trailer).then_some(bytes)
}

/// APPENDED begins a file of appended records, which tells it from a file `write_kept` wrote.
const APPENDED: &[u8; 8] = b"DGRECS01";

/// Appended is what a file of appended records holds: its records in order, where the next record goes when records
/// may be appended to it, and why its records are its previous generation's, if they are. Records go only after a file
/// `write_appended` wrote, so a file `write_kept` wrote, or a previous generation, reads as records with nowhere to
/// append.
#[derive(Debug, Default)]
pub struct Appended {
    pub records: Vec<Vec<u8>>,
    pub end: Option<Whole>,
    pub fallback: Option<Fallback>,
    /// Whether the records are the bytes of a file `write_kept` wrote, as one record.
    pub kept: bool,
    /// Where the file is damaged past the records, when it is, which keeps only the records before the damage.
    pub damage: Option<Damage>,
}

/// Damage is where a file of appended records is damaged: the offset of the first record that fails, and the whole
/// records found after it, which only the WAL can restore, since they may depend on what the damage hid.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Damage {
    pub offset: u64,
    pub after: Vec<Vec<u8>>,
}

/// TornTail is where in a file its whole records end when all that follows them is a last record a crash cut short,
/// which only `scan` finds in a file it finds no damage in and the doors that write there return, consuming the one
/// they write at, so that nothing cuts off damage or writes over records appended since.
#[derive(Debug, PartialEq, Eq)]
pub struct TornTail {
    path: PathBuf,
    end: u64,
    /// The generation the file's header names, which only a write of the whole file changes, or 0 for a file of a
    /// kind without one.
    generation: u64,
}

impl TornTail {
    /// end returns where the whole records end.
    pub fn end(&self) -> u64 {
        self.end
    }

    /// path returns the file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// generation returns the generation the file's header names.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// of_generation returns the tail of a file whose header names the generation, as its writer wrote it.
    pub fn of_generation(self, generation: u64) -> TornTail {
        TornTail { generation, ..self }
    }
}

/// Whole is where a read of a file found its whole records end, with the generation its header names, which says
/// what the file holds and grants nothing: only `tail` makes a tail of it, in the file's owner's open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Whole {
    pub end: u64,
    pub generation: u64,
}

impl Whole {
    /// of_generation returns where the whole records of a file whose header names the generation end.
    pub fn of_generation(self, generation: u64) -> Whole {
        Whole { generation, ..self }
    }
}

/// tail returns the tail of a file whose whole records a read of it found end where `whole` says, the one tail of the
/// file, which only the file's owner takes, in its open, and holds for the file's life, so that no second tail goes
/// stale under the owner's appends.
pub fn tail(path: &Path, whole: Whole) -> TornTail {
    TornTail { path: path.to_path_buf(), end: whole.end, generation: whole.generation }
}

/// Synced is the generation of a file of records and the length a checkpoint knew durable in it, as a repository's
/// manifest records it, so that whole records of that generation ending short of the length read as damage rather
/// than as a crash's cut-short append.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Synced {
    pub generation: u64,
    pub len: u64,
}

impl Synced {
    /// cuts reports whether whole records ending where a tail does fall short of the length, in its generation.
    pub fn cuts(&self, whole: &Whole) -> bool {
        self.generation == whole.generation && whole.end < self.len
    }
}

/// GENERATION_HEADER is the length of the header that begins a file of records whose synced length a manifest
/// records: the kind's magic, the generation of the write of the whole file, and an xxh3 of both.
pub const GENERATION_HEADER: usize = 24;

/// generation_header returns the header that begins a file of a kind written whole, with a generation new to the
/// write, and the generation.
pub fn generation_header(magic: &[u8; 8]) -> (Vec<u8>, u64) {
    let generation = u64::from_le_bytes(crate::PackId::new().0[..8].try_into().unwrap());
    let mut header = [&magic[..], &generation.to_le_bytes()[..]].concat();
    header.extend_from_slice(&xxhash_rust::xxh3::xxh3_64(&header).to_le_bytes());
    (header, generation)
}

/// read_generation returns the generation a file's header names, when its bytes begin with the kind's magic and the
/// header's checksum matches.
pub fn read_generation(bytes: &[u8], magic: &[u8; 8]) -> Option<u64> {
    let header = bytes.get(..GENERATION_HEADER)?;
    let whole = header.starts_with(magic) && xxhash_rust::xxh3::xxh3_64(&header[..16]).to_le_bytes() == header[16..];
    whole.then(|| u64::from_le_bytes(header[8..16].try_into().unwrap()))
}

/// Scan is what `scan` found in a file: the bytes it read, each whole record, where the whole records from the first end
/// unbroken, and the damaged regions that whole records follow, as places in the bytes read, and where the whole
/// records end when it found no damage.
#[derive(Debug)]
pub struct Scan {
    pub bytes: Vec<u8>,
    pub records: Vec<Range<usize>>,
    pub end: usize,
    pub damaged: Vec<Range<usize>>,
    pub torn: Option<Whole>,
}

/// scan reads a file from the place `from` on, which must be where a record starts, a missing file as empty, and its
/// records in the bytes read, each as long as `record` says a whole one at a place in them is, or None where none is.
/// After a record that fails it looks for the next whole one every `stride` bytes on: one found makes the bytes between
/// damage, which it steps over, since only a file's last record can be cut short, and none found makes them a crash's
/// cut-short tail. Its cost is a damaged region's length over `stride` times `record`'s, so it suits small record files,
/// never packs.
pub fn scan(
    io: &mut Io,
    path: &Path,
    from: u64,
    stride: usize,
    record: impl Fn(&[u8], usize) -> Option<usize>,
) -> Result<Scan> {
    let (bytes, from) = match File::open(path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => (Vec::new(), 0),
        file => {
            let file = file.map_err(Error::file(Action::Open, path))?;
            let len = file.metadata().map_err(Error::file(Action::Stat, path))?.len();
            let from = from.min(len);
            (read_at(io, &file, path, from, (len - from) as usize)?, from)
        }
    };
    let record = |at: usize| record(&bytes, at);
    let (mut records, mut damaged, mut at, mut end) = (Vec::new(), Vec::new(), 0, None);
    while at < bytes.len() {
        io.check()?;
        if let Some(len) = record(at) {
            crate::contract!(len > 0, "a whole record takes at least a byte");
            records.push(at..at + len);
            at += len;
            continue;
        }
        end.get_or_insert(at);
        match (at + stride..bytes.len()).step_by(stride).find(|&next| record(next).is_some()) {
            Some(next) => {
                damaged.push(at..next);
                at = next;
            }
            None => break,
        }
    }
    let end = end.unwrap_or(at);
    let torn = damaged.is_empty().then_some(Whole { end: from + end as u64, generation: 0 });
    Ok(Scan { bytes, records, end, damaged, torn })
}

/// appended_record returns a record as a file of appended records stores it: its length, its bytes, and an xxh3 of
/// both.
fn appended_record(bytes: &[u8]) -> Vec<u8> {
    let mut record = Vec::with_capacity(bytes.len() + 12);
    record.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    record.extend_from_slice(bytes);
    record.extend_from_slice(&xxhash_rust::xxh3::xxh3_64(&record).to_le_bytes());
    record
}

/// Records is what `appended_records` read of a file: none when it is missing, its bytes when it is of another kind, or
/// its whole records in order with where they end.
enum Records {
    Missing,
    Other(Vec<u8>),
    Appended(Vec<Vec<u8>>, Option<Whole>, Option<Damage>),
}

/// appended_records reads the whole records of a file of appended records in order, stopping at the first record a
/// crash cut short or damaged, with where they end unless the file is damaged rather than cut short, which its first
/// record failing or a whole record after the one that failed shows, since only the last record can be cut short.
fn appended_records(io: &mut Io, path: &Path) -> Result<Records> {
    let whole = |bytes: &[u8], at: usize| {
        if at == 0 {
            return bytes.starts_with(APPENDED.as_slice()).then_some(APPENDED.len());
        }
        let len = u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().unwrap()) as usize;
        let record = bytes.get(at..at + 4 + len + 8)?;
        let (body, sum) = record.split_at(4 + len);
        (xxhash_rust::xxh3::xxh3_64(body).to_le_bytes() == sum).then_some(record.len())
    };
    let scanned = scan(io, path, 0, 1, whole)?;
    if scanned.bytes.is_empty() && !path.exists() {
        return Ok(Records::Missing);
    }
    if !scanned.bytes.starts_with(APPENDED.as_slice()) {
        return Ok(Records::Other(scanned.bytes));
    }
    let body = |record: &Range<usize>| scanned.bytes[record.start + 4..record.end - 8].to_vec();
    let records: Vec<Vec<u8>> =
        scanned.records.iter().skip(1).take_while(|record| record.end <= scanned.end).map(body).collect();
    let torn = scanned.torn.filter(|_| !records.is_empty() || scanned.end == scanned.bytes.len());
    let damage = torn.is_none().then(|| {
        let past = scanned.damaged.first().map_or(scanned.bytes.len(), |damaged| damaged.end);
        let after = scanned.records.iter().filter(|record| record.start >= past).map(body).collect();
        Damage { offset: scanned.end as u64, after }
    });
    Ok(Records::Appended(records, torn, damage))
}

/// read_appended returns the records of a file `write_appended` and `append` wrote, up to one a crash cut short, or
/// those of its previous generation when the newest is missing or, as a file `write_kept` wrote, damaged, with why, or
/// None when neither exists. A file `write_kept` wrote reads as its bytes in one record, as `read_kept` reads it. Both
/// damaged is corrupt. A newest file of appended records damaged past its first record reads as its records before the
/// damage, with the damage, and one whose first record, the whole write the records after it change, is damaged is
/// refused, since nothing restores what that record held.
pub fn read_appended(io: &mut Io, path: &Path) -> Result<Option<Appended>> {
    let read = |records: Records| match records {
        Records::Appended(records, Some(end), _) => Some((records, Some(end), false)),
        Records::Other(bytes) => verified(&bytes).map(|bytes| (vec![bytes.to_vec()], None, true)),
        Records::Appended(_, None, _) | Records::Missing => None,
    };
    settled_read(io, path, |io, newest_path, previous_path| {
        let newest = appended_records(io, newest_path)?;
        if let Records::Appended(records, None, Some(damage)) = newest {
            if records.is_empty() {
                let message = format!(
                    "file \"{}\" is damaged at offset {} in its first record, which no WAL record restores",
                    path.display(),
                    damage.offset
                );
                return Err(Error::Damaged { path: path.to_path_buf(), offset: damage.offset, message });
            }
            return Ok(Some(Appended { records, damage: Some(damage), ..Appended::default() }));
        }
        let missing = matches!(newest, Records::Missing);
        if let Some((records, end, kept)) = read(newest) {
            return Ok(Some(match newest_path == path {
                true => Appended { records, end, kept, ..Appended::default() },
                false => Appended { records, fallback: Some(Fallback::Missing), kept, ..Appended::default() },
            }));
        }
        let why = if missing { Fallback::Missing } else { Fallback::Damaged };
        match (read(appended_records(io, previous_path)?), missing) {
            (Some((records, _, kept)), _) => {
                Ok(Some(Appended { records, fallback: Some(why), kept, ..Appended::default() }))
            }
            (None, true) if !previous_path.exists() => Ok(None),
            _ => Err(Error::corrupt(format!("{} and its previous generation are damaged", path.display()))),
        }
    })
}

/// previous_damaged reports whether the previous generation `write_kept` or `write_appended` kept of a file, when there
/// is one, is damaged, as a read that falls back to it would find it: a kept file whose trailer fails, or a file of
/// appended records damaged anywhere.
pub fn previous_damaged(io: &mut Io, path: &Path) -> Result<bool> {
    settled_read(io, path, |io, _, previous| {
        Ok(match appended_records(io, previous)? {
            Records::Missing => false,
            Records::Other(bytes) => verified(&bytes).is_none(),
            Records::Appended(_, _, damage) => damage.is_some(),
        })
    })
}

/// write_appended writes a file of appended records whole and durably as `write_file` does, with one record, keeping
/// the file it replaces as its previous generation when that file reads, as `write_kept` does, and returns where the
/// next record goes.
pub fn write_appended(io: &mut Io, path: &Path, record: &[u8]) -> Result<TornTail> {
    writable(Action::Write, path)?;
    let key = rotation_key(path);
    let writer = writer(io, &key);
    let mut writing = writer.lock(io)?;
    let io = writing.io();
    let readable = match appended_records(io, &generations(path).0)? {
        Records::Missing => false,
        Records::Other(bytes) => verified(&bytes).is_some(),
        Records::Appended(_, end, _) => end.is_some(),
    };
    let mut bytes = APPENDED.to_vec();
    bytes.extend_from_slice(&appended_record(record));
    rotate(io, path, &key, &bytes, readable, false)?;
    Ok(TornTail { path: path.to_path_buf(), end: bytes.len() as u64, generation: 0 })
}

/// append adds a record durably to a file `write_appended` wrote, where its whole records end, writing over whatever a
/// crash left past them, and returns where the next record goes.
pub fn append(io: &mut impl IoDoors, end: TornTail, record: &[u8]) -> Result<TornTail> {
    write_end(io, end, &appended_record(record), false)
}

/// write_end writes bytes durably where a file's whole records end, writing over whatever a crash left past them, and
/// returns where the next bytes go. A missing file is created, and its directory synced, when `create` is set.
pub fn write_end(io: &mut impl IoDoors, end: TornTail, bytes: &[u8], create: bool) -> Result<TornTail> {
    let TornTail { path, end, generation } = end;
    writable(Action::Write, &path)?;
    let file = open_rw(io, &path, create)?;
    write_at(io, &file, &path, end, bytes)?;
    let end = TornTail { path, end: end + bytes.len() as u64, generation };
    truncate(io, &file, &end)?;
    #[cfg(test)]
    run_append_hook(io, &end.path);
    sync(io, &file, &end.path)?;
    Ok(end)
}

/// AppendHook runs inside an append, before its fsync, for the tests of what an append holds up.
#[cfg(test)]
pub(crate) type AppendHook = Box<dyn FnOnce(&mut Held) + Send>;

/// APPEND_HOOKS are the hooks the next appends to files run, by the file's path.
#[cfg(test)]
pub(crate) static APPEND_HOOKS: crate::lock::IoMutex<Vec<(PathBuf, AppendHook)>> =
    crate::lock::IoMutex::new(Vec::new());

/// ROTATION_HOOKS are the hooks the next rotations of files run, by the file's path, once the newest generation moved
/// to the previous one's name and before the new one is written, for the tests of what a rotation holds up.
#[cfg(test)]
static ROTATION_HOOKS: crate::lock::IoMutex<Vec<(PathBuf, AppendHook)>> = crate::lock::IoMutex::new(Vec::new());

/// READ_HOOKS are the hooks the next reads of kept files run, by the file's path, once the newest generation failed to
/// read and before the previous one is read, for the tests of a rotation that comes between them.
#[cfg(test)]
static READ_HOOKS: crate::lock::IoMutex<Vec<(PathBuf, AppendHook)>> = crate::lock::IoMutex::new(Vec::new());

/// run_append_hook runs and drops the first hook for an append to the file.
#[cfg(test)]
fn run_append_hook(io: &mut impl IoDoors, path: &Path) {
    run_path_hook(&APPEND_HOOKS, io, path);
}

/// run_path_hook runs and drops the first hook of a list for the file.
#[cfg(test)]
fn run_path_hook(hooks: &crate::lock::IoMutex<Vec<(PathBuf, AppendHook)>>, held: &mut Held, path: &Path) {
    let hook = {
        let mut hooks = hooks.lock(held);
        hooks.iter().position(|(file, _)| file == path).map(|at| hooks.remove(at).1)
    };
    if let Some(hook) = hook {
        hook(held);
    }
}

/// read_if_present reads a whole file, or returns None when it does not exist.
fn read_if_present(_: &mut impl IoDoors, path: &Path) -> Result<Option<Vec<u8>>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(Error::file(Action::Read, path)(err)),
    }
}

/// rename renames a file or directory over the target, retrying for up to 10 s on Windows while another process, such
/// as a virus scanner, has it or a file inside it open, Postgres' `pgrename`.
pub fn rename(_: &mut impl IoDoors, from: &Path, to: &Path) -> Result<()> {
    #[cfg(feature = "sim")]
    simulated(Change::Rename(from, to), Action::Rename(to.to_path_buf()), from)?;
    writable(Action::Rename(to.to_path_buf()), from)?;
    let mut loops = 0;
    loop {
        match std::fs::rename(from, to) {
            Err(err) if cfg!(windows) && matches!(err.raw_os_error(), Some(5 | 32 | 33)) && loops < 100 => {
                loops += 1;
                std::thread::sleep(Duration::from_millis(100));
            }
            renamed => return renamed.map_err(Error::file(Action::Rename(to.to_path_buf()), from)),
        }
    }
}

/// location returns the directory a tablespace's files go in, from its link in the data directory: the location the
/// link holds, or the link itself for an in-place tablespace.
pub fn location(io: &mut impl IoDoors, link: &Path) -> Result<PathBuf> {
    match link.is_dir() {
        true => Ok(link.to_path_buf()),
        false => Ok(PathBuf::from(
            String::from_utf8(read_file(io, link)?)
                .map_err(|_| Error::corrupt(format!("tablespace link {} is not UTF-8", link.display())))?,
        )),
    }
}

/// file_names returns the names of a directory's entries in order, so that what they drive happens in one order.
pub fn file_names(_: &mut impl IoDoors, dir: &Path) -> Result<Vec<String>> {
    let read = Error::file(Action::ReadDir, dir);
    let entries = std::fs::read_dir(dir).map_err(Error::file(Action::ReadDir, dir))?;
    let names: std::io::Result<Vec<String>> =
        entries.map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned())).collect();
    let mut names = names.map_err(read)?;
    names.sort_unstable();
    Ok(names)
}

/// read_file returns a file's bytes.
pub fn read_file(_: &mut impl IoDoors, path: &Path) -> Result<Vec<u8>> {
    std::fs::read(path).map_err(Error::file(Action::Read, path))
}

/// create_dir_all creates a directory and the directories above it that are missing.
pub fn create_dir_all(io: &mut impl IoDoors, dir: &Path) -> Result<()> {
    #[cfg(feature = "sim")]
    simulated(Change::CreateDir(dir), Action::CreateDir, dir)?;
    if dir.is_dir() {
        return Ok(());
    }
    writable(Action::CreateDir, dir)?;
    let new: Vec<&Path> =
        dir.ancestors().take_while(|above| !above.as_os_str().is_empty() && !above.is_dir()).collect();
    std::fs::create_dir_all(dir).map_err(Error::file(Action::CreateDir, dir))?;
    new.into_iter().rev().try_for_each(|created| sync_created(io, created, true))
}

/// create_dir creates a directory in one that exists, unless it exists already, failing when the one it goes in is
/// missing.
pub fn create_dir(io: &mut impl IoDoors, dir: &Path) -> Result<()> {
    #[cfg(feature = "sim")]
    simulated(Change::CreateDir(dir), Action::CreateDir, dir)?;
    if dir.is_dir() {
        return Ok(());
    }
    writable(Action::CreateDir, dir)?;
    match std::fs::create_dir(dir) {
        Err(err) if err.kind() != std::io::ErrorKind::AlreadyExists => Err(Error::file(Action::CreateDir, dir)(err)),
        Err(_) => Ok(()),
        Ok(()) => sync_created(io, dir, true),
    }
}

/// remove_dir_all removes a directory and everything in it.
pub fn remove_dir_all(_: &mut impl IoDoors, dir: &Path) -> Result<()> {
    #[cfg(feature = "sim")]
    simulated(Change::RemoveDir(dir), Action::RemoveDir, dir)?;
    writable(Action::RemoveDir, dir)?;
    std::fs::remove_dir_all(dir).map_err(Error::file(Action::RemoveDir, dir))
}

/// remove_file removes a file.
pub fn remove_file(_: &mut impl IoDoors, path: &Path) -> Result<()> {
    #[cfg(feature = "sim")]
    simulated(Change::Remove(path), Action::Remove, path)?;
    writable(Action::Remove, path)?;
    std::fs::remove_file(path).map_err(Error::file(Action::Remove, path))
}

/// DOS_ERRORS maps Windows' error codes to the C library's description of the `errno` that Postgres' `_dosmaperr`
/// maps each to.
#[cfg(windows)]
const DOS_ERRORS: &[(i32, &str)] = &[
    (1, "Invalid argument"),
    (2, "No such file or directory"),
    (3, "No such file or directory"),
    (4, "Too many open files"),
    (5, "Permission denied"),
    (6, "Bad file descriptor"),
    (7, "Not enough space"),
    (8, "Not enough space"),
    (9, "Not enough space"),
    (10, "Arg list too long"),
    (11, "Exec format error"),
    (12, "Invalid argument"),
    (13, "Invalid argument"),
    (15, "No such file or directory"),
    (16, "Permission denied"),
    (17, "Improper link"),
    (18, "No such file or directory"),
    (32, "Permission denied"),
    (33, "Permission denied"),
    (53, "No such file or directory"),
    (65, "Permission denied"),
    (67, "No such file or directory"),
    (80, "File exists"),
    (82, "Permission denied"),
    (83, "Permission denied"),
    (87, "Invalid argument"),
    (89, "Resource temporarily unavailable"),
    (108, "Permission denied"),
    (109, "Broken pipe"),
    (112, "No space left on device"),
    (114, "Bad file descriptor"),
    (123, "No such file or directory"),
    (128, "No child processes"),
    (129, "No child processes"),
    (130, "Bad file descriptor"),
    (131, "Invalid argument"),
    (132, "Permission denied"),
    (145, "Directory not empty"),
    (158, "Permission denied"),
    (161, "No such file or directory"),
    (164, "Resource temporarily unavailable"),
    (167, "Permission denied"),
    (183, "File exists"),
    (206, "No such file or directory"),
    (215, "Resource temporarily unavailable"),
    (303, "No such file or directory"),
    (1816, "Not enough space"),
    (1921, "No such file or directory"),
];

/// strerror returns an I/O failure's description as Postgres' `%m` prints it: on Windows the C library's text for the
/// `errno` Postgres' `_dosmaperr` maps the system's code to, and elsewhere the same text on every platform for the
/// failures files meet, or the system's own text without the error number Rust adds.
pub fn strerror(err: &std::io::Error) -> String {
    use std::io::ErrorKind::*;
    #[cfg(windows)]
    if let Some(code) = err.raw_os_error().filter(|code| !(10000..=11999).contains(code)) {
        let text = DOS_ERRORS.iter().find(|(dos, _)| *dos == code).map_or("Invalid argument", |(_, text)| text);
        return text.to_string();
    }
    let known = match err.kind() {
        PermissionDenied => Some("Permission denied"),
        ReadOnlyFilesystem => Some("Read-only file system"),
        NotFound => Some("No such file or directory"),
        AlreadyExists => Some("File exists"),
        NotADirectory => Some("Not a directory"),
        IsADirectory => Some("Is a directory"),
        DirectoryNotEmpty => Some("Directory not empty"),
        StorageFull => Some("No space left on device"),
        OutOfMemory => Some("Cannot allocate memory"),
        InvalidFilename => Some("File name too long"),
        BrokenPipe => Some("Broken pipe"),
        _ => None,
    };
    if let Some(text) = known {
        return text.to_string();
    }
    let text = err.to_string();
    let text = match text.rfind(" (os error ") {
        Some(at) if text.ends_with(')') => text[..at].to_string(),
        _ => text,
    };
    #[cfg(windows)]
    if err.raw_os_error().is_some() {
        return text + "\n";
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_file_is_described_as_postgres_describes_it() {
        let err = File::open("a file that does not exist").unwrap_err();
        assert_eq!(strerror(&err), "No such file or directory");
    }

    #[test]
    fn a_rename_waits_while_another_holder_keeps_a_file_open() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("from"), dir.path().join("to"));
        std::fs::create_dir(&from).unwrap();
        let mut options = std::fs::OpenOptions::new();
        options.create(true).write(true);
        #[cfg(windows)]
        std::os::windows::fs::OpenOptionsExt::share_mode(&mut options, 0);
        let held = options.open(from.join("file")).unwrap();
        let holder = crate::thread::spawn("holder", crate::stop::Stop::new(), move |_| {
            std::thread::sleep(Duration::from_millis(300));
            drop(held);
        })
        .unwrap();
        rename(io, &from, &to).unwrap();
        holder.join(io).unwrap();
        assert!(to.join("file").exists());
    }

    #[test]
    fn every_failure_reads_the_same_text_whichever_caller_describes_it() {
        let kinds = [
            (std::io::ErrorKind::PermissionDenied, "Permission denied"),
            (std::io::ErrorKind::AlreadyExists, "File exists"),
            (std::io::ErrorKind::StorageFull, "No space left on device"),
        ];
        for (kind, text) in kinds {
            assert_eq!(strerror(&std::io::Error::from(kind)), text);
        }
        #[cfg(windows)]
        assert_eq!(strerror(&std::io::Error::from_raw_os_error(32)), "Permission denied");
    }

    #[test]
    fn fsync_off_syncs_nothing_as_postgres_fsync_off_does() {
        let io = &mut Io::testing();
        let missing = Path::new("a directory that does not exist");
        set_fsync(false);
        let off = sync_dir(io, missing);
        set_fsync(true);
        assert!(off.is_ok());
        #[cfg(unix)]
        assert!(sync_dir(io, missing).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_sync_of_a_tree_passes_over_a_unix_socket_in_it() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let _listening = std::os::unix::net::UnixListener::bind(dir.path().join(".s.PGSQL.5432")).unwrap();
        std::fs::write(dir.path().join("kept"), b"kept").unwrap();
        sync_tree(io, dir.path(), &[]).unwrap();
    }

    #[test]
    fn a_sync_of_a_tree_passes_over_a_file_and_a_directory_deleted_after_it_listed_them() {
        let io = &mut Io::testing();
        let (file, sub) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        std::fs::write(file.path().join("gone.idx"), b"run").unwrap();
        std::fs::create_dir(sub.path().join("gone")).unwrap();
        std::fs::write(sub.path().join("gone").join("inner"), b"inner").unwrap();
        LISTED.set(Some(Box::new(|path: &Path| std::fs::remove_file(path).unwrap())));
        sync_tree(io, file.path(), &[]).unwrap();
        LISTED.set(Some(Box::new(|path: &Path| std::fs::remove_dir_all(path).unwrap())));
        sync_tree(io, sub.path(), &[]).unwrap();
    }

    #[test]
    fn a_kept_file_whose_newest_generation_is_damaged_reads_its_previous_and_keeps_it_through_the_next_write() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("manifest");
        write_kept(io, &path, b"first").unwrap();
        write_kept(io, &path, b"second").unwrap();
        assert_eq!(read_kept(io, &path).unwrap(), Some((b"second".to_vec(), None)));
        let mut damaged = std::fs::read(&path).unwrap();
        damaged[0] ^= 0xff;
        std::fs::write(&path, damaged).unwrap();
        assert_eq!(read_kept(io, &path).unwrap(), Some((b"first".to_vec(), Some(Fallback::Damaged))));
        write_kept(io, &path, b"third").unwrap();
        assert_eq!(
            (read_kept(io, &path).unwrap(), read_previous(io, &path).unwrap()),
            (Some((b"third".to_vec(), None)), Some(b"first".to_vec()))
        );
        std::fs::remove_file(&path).unwrap();
        assert_eq!(read_kept(io, &path).unwrap(), Some((b"first".to_vec(), Some(Fallback::Missing))));
        std::fs::write(&path, b"x").unwrap();
        std::fs::write(previous(&path), b"y").unwrap();
        assert!(read_kept(io, &path).is_err());
    }

    #[test]
    fn a_temporary_file_is_removed_when_it_is_dropped() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spill");
        let temporary = Temporary::create(io, path.clone()).unwrap();
        write_at(io, temporary.file(), temporary.path(), 0, b"versions").unwrap();
        assert!(path.exists());
        drop(temporary);
        assert!(!path.exists());
    }

    #[test]
    fn a_cut_by_the_tail_an_append_returns_keeps_what_the_append_wrote() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("records");
        let first = write_appended(io, &path, b"first").unwrap();
        let tail = append(io, first, b"second").unwrap();
        std::io::Write::write_all(&mut std::fs::OpenOptions::new().append(true).open(&path).unwrap(), b"torn").unwrap();
        let tail = cut(io, tail).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), tail.end());
        let records = read_appended(io, &path).unwrap().unwrap().records;
        assert_eq!(records, [b"first".to_vec(), b"second".to_vec()]);
    }

    #[test]
    fn a_read_of_a_kept_file_while_a_write_rotates_its_generations_waits_and_reads_the_new_one() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kept");
        write_kept(io, &path, b"a").unwrap();
        let (paused, release) = (std::sync::mpsc::channel(), std::sync::mpsc::channel::<()>());
        let (paused_tx, release_rx) = (paused.0, release.1);
        let hook: AppendHook = Box::new(move |_| {
            paused_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        });
        ROTATION_HOOKS.lock(io).push((path.clone(), hook));
        crate::thread::scope(io, |scope, io| {
            let writing = scope.spawn(|io| write_kept(io, &path, b"b").unwrap());
            paused.1.recv().unwrap();
            let reading = scope.spawn(|io| read_kept(io, &path).unwrap());
            let started = std::time::Instant::now();
            while !reading.is_finished() && started.elapsed() < std::time::Duration::from_secs(1) {
                std::thread::yield_now();
            }
            release.0.send(()).unwrap();
            writing.join(io).unwrap();
            assert_eq!(
                reading.join(io).unwrap(),
                Some((b"b".to_vec(), None)),
                "a read saw a rotation part way through"
            );
        });
    }

    #[test]
    fn a_scan_of_a_file_of_records_stops_within_a_record_once_the_threads_stop_is_raised() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("records");
        std::fs::write(&path, [1u8; 10]).unwrap();
        io.stop().raise_at(3);
        let scanned = scan(io, &path, 0, 1, |bytes, at| (at < bytes.len()).then_some(1));
        assert!(matches!(scanned, Err(Error::Stopped(_))), "a scan went on past a raised stop");
    }

    #[test]
    fn a_read_of_a_kept_file_that_a_rotation_came_between_reads_it_again_and_returns_the_new_generation() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kept");
        write_kept(io, &path, b"a").unwrap();
        write_kept(io, &path, b"b").unwrap();
        std::fs::write(&path, b"damaged").unwrap();
        let writer = path.clone();
        let hook: AppendHook = Box::new(move |_| write_kept(&mut Io::testing(), &writer, b"c").unwrap());
        READ_HOOKS.lock(io).push((path.clone(), hook));
        let read = read_kept(io, &path).unwrap();
        assert_eq!(read, Some((b"c".to_vec(), None)), "a read returned a generation a rotation replaced");
    }

    /// damaged_kept writes two generations of a kept file and damages the newest, so that a read of it reads the
    /// previous one after its read hooks.
    fn damaged_kept(io: &mut Io, path: &Path) {
        write_kept(io, path, b"a").unwrap();
        write_kept(io, path, b"b").unwrap();
        std::fs::write(path, b"damaged").unwrap();
    }

    #[test]
    fn a_read_of_a_kept_file_reads_it_once_while_another_file_rotates() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let (path, other) = (dir.path().join("kept"), dir.path().join("other"));
        damaged_kept(io, &path);
        let again = Arc::new(AtomicBool::new(false));
        let reread = again.clone();
        let rotate: AppendHook = Box::new(move |_| write_kept(&mut Io::testing(), &other, b"c").unwrap());
        let read_again: AppendHook = Box::new(move |_| reread.store(true, Ordering::SeqCst));
        READ_HOOKS.lock(io).extend([(path.clone(), rotate), (path.clone(), read_again)]);
        let read = read_kept(io, &path).unwrap();
        READ_HOOKS.lock(io).retain(|(hooked, _)| *hooked != path);
        assert_eq!(read, Some((b"a".to_vec(), Some(Fallback::Damaged))));
        assert!(!again.load(Ordering::SeqCst), "a rotation of another file made a read of this one read again");
    }

    #[test]
    fn a_read_of_a_kept_file_whose_rotations_keep_coming_between_ends_once_its_stop_is_raised() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kept");
        damaged_kept(io, &path);
        let (rotated, stop) = (path.clone(), io.stop().clone());
        let hook: AppendHook = Box::new(move |held| {
            write_kept(&mut Io::testing(), &rotated, b"c").unwrap();
            stop.raise(held, crate::stop::StopReason::Shutdown);
        });
        READ_HOOKS.lock(io).push((path.clone(), hook));
        let read = read_kept(io, &path);
        assert!(matches!(read, Err(Error::Stopped(_))), "a read went on past a raised stop: {read:?}");
    }

    #[test]
    fn a_read_of_a_kept_file_that_a_rotation_of_it_under_another_spelling_came_between_reads_it_again() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kept");
        damaged_kept(io, &path);
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        let spelled = dir.path().join("sub").join("..").join("kept");
        let hook: AppendHook = Box::new(move |_| write_kept(&mut Io::testing(), &path, b"c").unwrap());
        READ_HOOKS.lock(io).push((spelled.clone(), hook));
        let read = read_kept(io, &spelled).unwrap();
        assert_eq!(read, Some((b"c".to_vec(), None)), "a read missed a rotation of its file under another spelling");
    }

    #[test]
    fn a_read_of_a_kept_file_that_rotations_keep_coming_between_reads_it_under_its_writer_lock() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kept");
        damaged_kept(io, &path);
        let locked = Arc::new(AtomicBool::new(false));
        let mut hooks: Vec<(PathBuf, AppendHook)> = (0..SETTLED_READS)
            .map(|_| {
                let rotated = path.clone();
                let hook: AppendHook = Box::new(move |_| {
                    write_kept(&mut Io::testing(), &rotated, b"c").unwrap();
                    std::fs::write(&rotated, b"damaged").unwrap();
                });
                (path.clone(), hook)
            })
            .collect();
        let (checked, seen) = (rotation_key(&path), locked.clone());
        let check: AppendHook = Box::new(move |held| {
            seen.store(writer(held, &checked).try_lock().is_none(), Ordering::SeqCst);
        });
        hooks.push((path.clone(), check));
        READ_HOOKS.lock(io).extend(hooks);
        read_kept(io, &path).unwrap();
        READ_HOOKS.lock(io).retain(|(hooked, _)| *hooked != path);
        assert!(locked.load(Ordering::SeqCst), "a read went on reading with nothing held as rotations kept coming");
    }
}
