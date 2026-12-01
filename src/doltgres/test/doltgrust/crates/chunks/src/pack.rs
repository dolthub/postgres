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

//! Packs, the immutable files every chunk is stored in. A pack is a header, the chunks' records, a table of the zstd
//! dictionaries its leaves are compressed with, each with its checksum, its address table, and a footer. The address
//! table is the pack's own address-index run, every chunk's address with where its record lies, in blocks that each
//! carry their checksum, so that a run rebuilt from the pack takes each address from it rather than from a record that
//! damage may have changed. Each chunk is compressed on its own, so a read decompresses only what it
//! needs. Beside each pack is a run of the address index naming every chunk in it.

use std::cell::Cell;
use std::fs::File;
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use zstd::zstd_safe::{DCtx, DDict};

use crate::chunk::Chunk;
use crate::file::{create, read_at, remove_file, rename, sync, sync_dir, write_at};
use crate::index::Run;
use crate::io::{IO_NORMAL, IO_RELATION, IoOp, count_io, start_io};
use crate::packs::written_run;
use crate::thread::Io;
use crate::trace::{self, Event};
use crate::trailer::Stored;
use crate::varint::{put_varint, read_varint};
use crate::{Action, Address, Error, Locator, Result, header};

/// MAGIC starts and ends every pack.
const MAGIC: [u8; 8] = [0x9f, 0x3a, 0xd1, 0x5c, 0x07, 0xe2, 0x6b, 0x49];

/// FOOTER is the size of a pack's footer: the dictionary table's offset and length, the chunk count, the header's
/// length, the address table's offset, length, and block count, the checksum of the header and footer, and the magic.
const FOOTER: usize = 56;

/// HEADER is the length of a header: the magic, the pack id, and the compression descriptor.
const HEADER: usize = 25;

/// ZSTD is the pack header's compression descriptor for zstd.
const ZSTD: u8 = 1;

/// RAW is the flag of a chunk record stored uncompressed.
const RAW: u8 = 0;

/// COMPRESSED is the flag of a chunk record compressed with zstd.
const COMPRESSED: u8 = 1;

/// WITH_DICTIONARY is the flag of a chunk record compressed with zstd and one of the pack's dictionaries, whose slot
/// leads its data.
const WITH_DICTIONARY: u8 = 2;

/// MAX_DICTIONARIES is the most dictionaries a pack keeps: its own and those carried with records copied from other
/// packs.
pub const MAX_DICTIONARIES: usize = 8;

/// LEVEL is the zstd level chunks are compressed at.
const LEVEL: i32 = -1;

/// MAX_STORED is the largest stored length a locator can hold.
const MAX_STORED: usize = (1 << 24) - 1;

/// FLUSH is how much a pack writer buffers before writing.
const FLUSH: usize = 1 << 20;

/// TRAIN_LEAVES is how many of its first leaves a pack that trains keeps as the samples it trains its dictionary on once
/// it holds `TRAIN_AFTER` bytes, which compresses the pack's later leaves.
const TRAIN_LEAVES: usize = 64;

/// TRAIN_AFTER is how many bytes a pack holds before it trains its dictionary, so that the ~50 ms the training takes is
/// a small part of writing the pack, which a statement may wait for.
const TRAIN_AFTER: u64 = 16 << 20;

/// PACK_TARGET is the size at which writers close a pack and start another.
pub const PACK_TARGET: u64 = 256 << 20;

/// PackId names a pack: 128 bits, unique among every pack ever written.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PackId(pub [u8; 16]);

impl PackId {
    /// new returns an id that no other pack has, from the time, the process, and a counter.
    pub fn new() -> PackId {
        let mut hasher = blake3::Hasher::new();
        let nanos = crate::host::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
        hasher.update(&nanos.as_nanos().to_le_bytes());
        hasher.update(&crate::host::process_id().to_le_bytes());
        hasher.update(&crate::host::unique().to_le_bytes());
        PackId(hasher.finalize().as_bytes()[..16].try_into().unwrap())
    }

    /// file_name returns the pack's file name, with the extension.
    pub fn file_name(&self, extension: &str) -> String {
        let hex: String = self.0.iter().map(|b| format!("{b:02x}")).collect();
        format!("{hex}.{extension}")
    }
}

impl Default for PackId {
    fn default() -> PackId {
        PackId::new()
    }
}

/// SharedDictionary is the dictionary the writers of one fold of a tree on several threads share as each pack's own:
/// trained once, on the samples of the first pack to collect its own, and none when those are too few to train on.
pub type SharedDictionary = Arc<OnceLock<Option<Vec<u8>>>>;

/// train_dictionary returns a zstd dictionary trained on the samples, or nothing when they are too few to train
/// on.
fn train_dictionary(samples: &[&[u8]]) -> Option<Vec<u8>> {
    let total: usize = samples.iter().map(|s| s.len()).sum();
    if samples.len() < 64 || total < 64 << 10 {
        return None;
    }
    zstd::dict::from_samples(samples, (total / 16).clamp(4 << 10, 64 << 10)).ok()
}

/// PackWriter writes a pack.
pub struct PackWriter {
    dir: PathBuf,
    id: PackId,
    number: u32,
    file: File,
    temp: PathBuf,
    header: Vec<u8>,
    /// The pack offset of the buffer's first byte, up to which the file is written.
    flushed: u64,
    buffer: Vec<u8>,
    entries: Vec<(Address, Locator)>,
    /// The leaves collected to train the pack's own dictionary on, until it is trained, none for a pack that trains
    /// none.
    samples: Option<Vec<Vec<u8>>>,
    /// The pack's dictionaries by slot, each prepared for reading back what the pack holds: those carried with records
    /// copied from other packs and its own once trained.
    dictionaries: Vec<(Vec<u8>, DDict<'static>)>,
    compressor: zstd::bulk::Compressor<'static>,
    /// The slot of the pack's own dictionary and its compressor, once trained.
    own: Option<(usize, zstd::bulk::Compressor<'static>)>,
    /// The dictionary the pack takes as its own from the packs it shares one with, rather than training its own.
    shared: Option<SharedDictionary>,
    /// The id of the packs of the repository the pack is written for, which tags its trace events.
    pub(crate) repo: u64,
    /// The error of a write to the file that failed, after which no write or finish goes on, since what the file
    /// holds is unknown.
    failed: Option<String>,
}

/// Raw is a chunk record as a pack stores it, for a copy that keeps its compressed bytes: its flag, its data past the
/// slot of the dictionary it was compressed with, and that slot, if any.
pub struct Raw {
    flag: u8,
    data: Vec<u8>,
    slot: Option<usize>,
}

impl PackWriter {
    /// create starts a pack in the directory, numbered in its repository's pack table, which trains no dictionary unless
    /// `train` or `share` asks for one.
    pub fn create(io: &mut Io, dir: &Path, number: u32) -> Result<PackWriter> {
        let id = PackId::new();
        let temp = dir.join(id.file_name("pack.tmp"));
        let file = create(io, &temp)?;
        let mut header = MAGIC.to_vec();
        header.extend_from_slice(&id.0);
        header.push(ZSTD);
        Ok(PackWriter {
            dir: dir.to_path_buf(),
            id,
            number,
            file,
            temp,
            flushed: 0,
            buffer: header.clone(),
            header,
            entries: Vec::new(),
            samples: None,
            dictionaries: Vec::new(),
            compressor: zstd::bulk::Compressor::new(LEVEL).map_err(compression)?,
            own: None,
            shared: None,
            repo: 0,
            failed: None,
        })
    }

    /// train makes the pack train a dictionary of its own on its first leaves once it holds `TRAIN_AFTER` bytes, which
    /// compresses its later leaves, for writers outside a statement, whose wait the training would lengthen.
    pub fn train(&mut self) {
        if self.own.is_none() {
            self.samples.get_or_insert_with(Vec::new);
        }
    }

    /// share makes the pack take its own dictionary from a shared one, which the first pack sharing it to collect its
    /// samples and hold `TRAIN_AFTER` bytes trains, and which a pack takes as soon as it collects its samples once it
    /// is trained.
    pub fn share(&mut self, shared: SharedDictionary) {
        self.train();
        self.shared = Some(shared);
    }

    /// id returns the pack's id.
    pub fn id(&self) -> PackId {
        self.id
    }

    /// is_empty reports whether the pack holds no chunks.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// number returns the number the pack is written under.
    pub fn number(&self) -> u32 {
        self.number
    }

    /// abandon removes the pack before it is finished.
    pub fn abandon(self, io: &mut Io) -> Result<()> {
        drop(self.file);
        remove_file(io, &self.temp)
    }

    /// unfinished closes the unfinished pack and returns its file, for a drop that queues the file's removal.
    pub(crate) fn unfinished(self) -> PathBuf {
        self.temp
    }

    /// size returns the bytes written so far.
    pub fn size(&self) -> u64 {
        self.flushed + self.buffer.len() as u64
    }

    /// write adds a chunk's stored bytes, compressed with the pack's own dictionary when it is a leaf and the pack has
    /// one, and returns its locator.
    pub fn write(&mut self, io: &mut Io, address: Address, stored: &[u8], leaf: bool) -> Result<Locator> {
        let size = self.size();
        let shared_trained = self.shared.as_ref().is_some_and(|shared| shared.get().is_some());
        if leaf && let Some(samples) = &mut self.samples {
            if samples.len() < TRAIN_LEAVES {
                samples.push(stored.to_vec());
            }
            if samples.len() == TRAIN_LEAVES && (size >= TRAIN_AFTER || shared_trained) {
                let samples = self.samples.take().unwrap_or_default();
                let train = || train_dictionary(&samples.iter().map(Vec::as_slice).collect::<Vec<_>>());
                let trained = match &self.shared {
                    Some(shared) => shared.get_or_init(train).clone(),
                    None => train(),
                };
                if let Some(dictionary) = trained.filter(|_| self.dictionaries.len() < MAX_DICTIONARIES) {
                    let compressor =
                        zstd::bulk::Compressor::with_dictionary(LEVEL, &dictionary).map_err(compression)?;
                    self.own = Some((self.dictionaries.len(), compressor));
                    let prepared = DDict::create(&dictionary);
                    self.dictionaries.push((dictionary, prepared));
                }
            }
        }
        let compressed = match (&mut self.own, leaf) {
            (Some((slot, compressor)), true) => {
                let mut data = Vec::new();
                put_varint(&mut data, *slot as u64);
                data.extend_from_slice(&compressor.compress(stored).map_err(compression)?);
                Some((WITH_DICTIONARY, data))
            }
            _ if stored.len() >= 64 => Some((COMPRESSED, self.compressor.compress(stored).map_err(compression)?)),
            _ => None,
        };
        let names = || trace::named(stored);
        match &compressed {
            Some((flag, data)) if data.len() < stored.len() => self.append(io, address, *flag, data, names),
            _ => self.append(io, address, RAW, stored, names),
        }
    }

    /// copy adds a chunk's record from another pack with its compressed bytes as they are, carrying the dictionary it
    /// was compressed with, and returns its locator, or None when the pack carries as many dictionaries as it can, one
    /// slot kept for its own, and lacks that one.
    pub fn copy(
        &mut self,
        io: &mut Io,
        address: Address,
        raw: &Raw,
        dictionary: Option<&[u8]>,
    ) -> Result<Option<Locator>> {
        let Some(dictionary) = dictionary.filter(|_| raw.slot.is_some()) else {
            return self.append(io, address, raw.flag, &raw.data, || None).map(Some);
        };
        let carried = self.dictionaries.len() - usize::from(self.own.is_some());
        let slot = match self.dictionaries.iter().position(|(bytes, _)| bytes.as_slice() == dictionary) {
            Some(slot) => slot,
            None if carried + 1 < MAX_DICTIONARIES => {
                self.dictionaries.push((dictionary.to_vec(), DDict::create(dictionary)));
                self.dictionaries.len() - 1
            }
            None => return Ok(None),
        };
        let mut data = Vec::with_capacity(raw.data.len() + 1);
        put_varint(&mut data, slot as u64);
        data.extend_from_slice(&raw.data);
        self.append(io, address, WITH_DICTIONARY, &data, || None).map(Some)
    }

    /// append adds a chunk's record of a flag and its data and returns its locator, tracing it with the locators
    /// `names` gives.
    fn append(
        &mut self,
        io: &mut Io,
        address: Address,
        flag: u8,
        data: &[u8],
        names: impl FnOnce() -> Option<Vec<Locator>>,
    ) -> Result<Locator> {
        self.usable()?;
        if data.len() + 1 > MAX_STORED {
            return Err(Error::corrupt(format!("chunk {address} is too large to store ({} bytes)", data.len())));
        }
        let offset = self.size();
        self.buffer.push(flag);
        self.buffer.extend_from_slice(data);
        let locator = Locator { pack: self.number, offset, len: data.len() as u32 + 1 };
        self.entries.push((address, locator));
        if self.buffer.len() >= FLUSH {
            self.flush(io)?;
        }
        trace::emit(self.repo, || Event::ChunkWritten { address, locator, names: names() });
        Ok(locator)
    }

    /// read returns the stored bytes of a chunk the pack holds at the locator, from its file or from what it has not
    /// written to it yet, after checking that its hashed bytes have the address.
    pub fn read(&self, io: &mut Io, locator: Locator, address: &Address) -> Result<Chunk> {
        let prepared = |slot: usize| Ok(self.dictionaries.get(slot).map(|(_, prepared)| prepared));
        let Some(at) = locator.offset.checked_sub(self.flushed) else {
            return stored_of(
                &read_at(io, &self.file, &self.temp, locator.offset, locator.len as usize)?,
                prepared,
                address,
            );
        };
        let record = (self.buffer.get(at as usize..at as usize + locator.len as usize))
            .ok_or_else(|| Error::corrupt(format!("chunk {address} is past the end of its pack")))?;
        stored_of(record, prepared, address)
    }

    /// usable refuses to go on with a pack a write to whose file failed.
    fn usable(&self) -> Result<()> {
        match &self.failed {
            Some(failed) => Err(Error::corrupt(format!(
                "could not write pack file \"{}\": an earlier write failed: {failed}",
                self.temp.display()
            ))),
            None => Ok(()),
        }
    }

    /// flush writes the buffer to the file, keeping the error of a write that fails so that nothing goes on after it.
    fn flush(&mut self, io: &mut Io) -> Result<()> {
        self.usable()?;
        let start = start_io(IO_RELATION);
        if let Err(err) = write_at(io, &self.file, &self.temp, self.flushed, &self.buffer) {
            self.failed = Some(err.to_string());
            return Err(err);
        }
        count_io(IO_RELATION, IO_NORMAL, IoOp::Write, start, 0, 0);
        self.flushed += self.buffer.len() as u64;
        self.buffer.clear();
        Ok(())
    }

    /// finish writes the dictionary table and the footer, syncs the pack, gives it its name, and writes its run of the
    /// address index. The pack is durable when it returns.
    pub fn finish(mut self, io: &mut Io) -> Result<Pack> {
        self.usable()?;
        let mut table = Vec::new();
        if !self.dictionaries.is_empty() {
            table.extend_from_slice(&(self.dictionaries.len() as u16).to_le_bytes());
            for (dictionary, _) in &self.dictionaries {
                table.extend_from_slice(&(dictionary.len() as u32).to_le_bytes());
                table.extend_from_slice(&xxhash_rust::xxh3::xxh3_64(dictionary).to_le_bytes());
            }
            for (dictionary, _) in &self.dictionaries {
                table.extend_from_slice(dictionary);
            }
        }
        let table_at = if table.is_empty() { 0 } else { self.size() };
        self.buffer.extend_from_slice(&table);
        let count = self.entries.len() as u64;
        let mut entries = std::mem::take(&mut self.entries);
        entries.sort_by_key(|(address, locator)| (*address, locator.offset));
        let addresses = Run::<Locator>::encode(&entries)?;
        let addresses_at = self.size();
        self.buffer.extend_from_slice(&addresses);
        let mut footer = Vec::with_capacity(FOOTER);
        footer.extend_from_slice(&table_at.to_le_bytes());
        footer.extend_from_slice(&(table.len() as u32).to_le_bytes());
        footer.extend_from_slice(&count.to_le_bytes());
        footer.extend_from_slice(&(self.header.len() as u32).to_le_bytes());
        footer.extend_from_slice(&addresses_at.to_le_bytes());
        footer.extend_from_slice(&(addresses.len() as u32).to_le_bytes());
        footer.extend_from_slice(&(entries.len().div_ceil(Run::<Locator>::per_block()) as u32).to_le_bytes());
        footer.extend_from_slice(&checksum(&self.header, &footer).to_le_bytes());
        footer.extend_from_slice(&MAGIC);
        self.buffer.extend_from_slice(&footer);
        self.flush(io)?;
        let start = start_io(IO_RELATION);
        sync(io, &self.file, &self.temp)?;
        count_io(IO_RELATION, IO_NORMAL, IoOp::Fsync, start, 1, 0);
        let path = self.dir.join(self.id.file_name("pack"));
        rename(io, &self.temp, &path)?;
        let run = written_run(io, &self.dir.join(self.id.file_name("idx")), &entries)?;
        sync_dir(io, &self.dir)?;
        trace::emit(self.repo, || Event::PackSynced { pack: self.number });
        Ok(Pack { id: self.id, number: self.number, path, run })
    }
}

/// stored_of returns a chunk record's stored bytes, decompressed with the dictionary of its slot that the function
/// gives, after checking that its hashed bytes have the address.
fn stored_of<'d>(
    record: &[u8],
    dictionary: impl FnOnce(usize) -> Result<Option<&'d DDict<'static>>>,
    address: &Address,
) -> Result<Chunk> {
    let stored = decompress(record, dictionary)?;
    let hashed = Stored::split(&stored, |hashed| Ok(header::Header::read(hashed)?.0.addresses.len()))?.hashed.len();
    Chunk::checked(address, stored, hashed)
        .ok_or_else(|| Error::corrupt(format!("chunk {address} does not match its address")))
}

/// address_of returns the address of a chunk's stored bytes, the hash of their hashed part.
pub fn address_of(stored: &[u8]) -> Result<Address> {
    let split = Stored::split(stored, |hashed| Ok(header::Header::read(hashed)?.0.addresses.len()))?;
    Ok(Address::of(split.hashed))
}

/// decompress returns a chunk record's stored bytes, decompressed with the dictionary of its slot that the function
/// gives.
fn decompress<'d>(
    record: &[u8],
    dictionary: impl FnOnce(usize) -> Result<Option<&'d DDict<'static>>>,
) -> Result<Vec<u8>> {
    let raw = raw_of(record)?;
    if raw.flag == RAW {
        return Ok(raw.data);
    }
    let size = zstd::zstd_safe::get_frame_content_size(&raw.data)
        .ok()
        .flatten()
        .filter(|&size| size <= MAX_STORED as u64 * 8)
        .ok_or_else(|| Error::corrupt("chunk record has no valid size"))?;
    let prepared = match raw.slot {
        Some(slot) => {
            Some(dictionary(slot)?.ok_or_else(|| Error::corrupt("chunk record names a dictionary its pack lacks"))?)
        }
        None => None,
    };
    let mut out = Vec::with_capacity(size as usize);
    let mut dctx = DECOMPRESSOR.take().unwrap_or_else(DCtx::create);
    let decompressed = match (raw.flag, prepared) {
        (COMPRESSED, None) => dctx.decompress(&mut out, &raw.data),
        (WITH_DICTIONARY, Some(prepared)) => dctx.decompress_using_ddict(&mut out, &raw.data, prepared),
        _ => Err(0),
    };
    DECOMPRESSOR.set(Some(dctx));
    match decompressed {
        Ok(len) if len as u64 == size => Ok(out),
        _ => Err(Error::corrupt("chunk record fails to decompress")),
    }
}

/// raw_of splits a chunk record into its flag, the slot of its dictionary, and the rest of its data.
fn raw_of(record: &[u8]) -> Result<Raw> {
    let (&flag, data) = record.split_first().ok_or_else(|| Error::corrupt("empty chunk record"))?;
    if flag != WITH_DICTIONARY {
        return Ok(Raw { flag, data: data.to_vec(), slot: None });
    }
    let mut at = 0;
    let slot = read_varint(data, &mut at)? as usize;
    Ok(Raw { flag, data: data[at..].to_vec(), slot: Some(slot) })
}

/// compression returns the error of zstd failing to set up or compress, which only a lack of memory makes it do.
fn compression(err: std::io::Error) -> Error {
    Error::External(Box::new(err))
}

/// checksum returns the checksum of a pack's header and its footer up to the checksum.
fn checksum(header: &[u8], footer: &[u8]) -> u64 {
    let mut hasher = xxhash_rust::xxh3::Xxh3::new();
    hasher.update(header);
    hasher.update(&footer[..40]);
    hasher.digest()
}

/// Pack is a written pack and its run of the address index.
pub struct Pack {
    pub id: PackId,
    pub number: u32,
    pub path: PathBuf,
    pub run: Run,
}

thread_local! {
    /// DECOMPRESSOR is each thread's zstd decompression context, kept so that reads don't allocate one each.
    static DECOMPRESSOR: Cell<Option<DCtx<'static>>> = const { Cell::new(None) };
}

/// PackReader reads chunks from a pack.
pub struct PackReader {
    pub id: PackId,
    file: File,
    path: PathBuf,
    /// The pack's dictionaries by slot, each prepared once a read first needs it.
    dictionaries: Vec<Slot>,
    count: u64,
    /// The bytes of its chunks' records.
    records: u64,
    /// Where its address table lies, with its length and block count.
    addresses: (u64, u32, u32),
}

/// Slot is a dictionary a pack keeps: where its bytes lie in the file, their checksum, and their prepared form once a
/// read needed it.
struct Slot {
    at: u64,
    len: u32,
    sum: u64,
    prepared: OnceLock<DDict<'static>>,
}

/// dictionary_table returns the dictionaries a pack's table, read from an offset of its file, names, or None when the
/// table's count or lengths pass its end or leave bytes over, or it names more than `MAX_DICTIONARIES`.
fn dictionary_table(table: &[u8], at: u64) -> Option<Vec<Slot>> {
    let count = u16::from_le_bytes(table.get(..2)?.try_into().ok()?) as usize;
    if count > MAX_DICTIONARIES {
        return None;
    }
    let lens = table.get(2..2 + 12 * count)?;
    let mut offset = at.checked_add((2 + 12 * count) as u64)?;
    let mut slots = Vec::with_capacity(count);
    for entry in lens.as_chunks::<12>().0 {
        let (len, sum) =
            (u32::from_le_bytes(entry[..4].try_into().unwrap()), u64::from_le_bytes(entry[4..].try_into().unwrap()));
        slots.push(Slot { at: offset, len, sum, prepared: OnceLock::new() });
        offset = offset.checked_add(len as u64)?;
    }
    (offset == at.checked_add(table.len() as u64)?).then_some(slots)
}

impl PackReader {
    /// path returns the pack's file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// open opens a pack, checking its header and footer.
    pub fn open(io: &mut Io, path: &Path) -> Result<PackReader> {
        let file = File::open(path).map_err(Error::file(Action::Open, path))?;
        let size = file.metadata().map_err(Error::file(Action::Stat, path))?.len();
        let corrupt = || Error::corrupt(format!("pack {} is corrupt", path.display()));
        if size < (FOOTER + MAGIC.len() + 16) as u64 {
            return Err(corrupt());
        }
        let footer = read_at(io, &file, path, size - FOOTER as u64, FOOTER)?;
        if footer[48..] != MAGIC {
            return Err(corrupt());
        }
        let header_len = u32::from_le_bytes(footer[20..24].try_into().unwrap()) as usize;
        if header_len != HEADER || header_len as u64 > size {
            return Err(corrupt());
        }
        let header = read_at(io, &file, path, 0, header_len)?;
        if header[..8] != MAGIC || checksum(&header, &footer) != u64::from_le_bytes(footer[40..48].try_into().unwrap())
        {
            return Err(corrupt());
        }
        if header.get(24) != Some(&ZSTD) {
            return Err(corrupt());
        }
        let table_at = u64::from_le_bytes(footer[..8].try_into().unwrap());
        let table_len = u32::from_le_bytes(footer[8..12].try_into().unwrap()) as usize;
        let dictionaries = match table_len {
            0 => Vec::new(),
            len if table_at < HEADER as u64 || table_at.saturating_add(len as u64) > size - FOOTER as u64 => {
                return Err(corrupt());
            }
            len => dictionary_table(&read_at(io, &file, path, table_at, len)?, table_at).ok_or_else(corrupt)?,
        };
        let count = u64::from_le_bytes(footer[12..20].try_into().unwrap());
        let addresses_at = u64::from_le_bytes(footer[24..32].try_into().unwrap());
        let addresses_len = u32::from_le_bytes(footer[32..36].try_into().unwrap());
        let blocks = u32::from_le_bytes(footer[36..40].try_into().unwrap());
        if addresses_at < HEADER as u64 || addresses_at.saturating_add(addresses_len as u64) != size - FOOTER as u64 {
            return Err(corrupt());
        }
        let (id, path) = (PackId(header[8..24].try_into().unwrap()), path.to_path_buf());
        let records = (size - FOOTER as u64)
            .checked_sub((header_len + table_len) as u64 + addresses_len as u64)
            .ok_or_else(corrupt)?;
        let addresses = (addresses_at, addresses_len, blocks);
        Ok(PackReader { id, file, path, dictionaries, count, records, addresses })
    }

    /// len returns the number of chunk records.
    pub fn len(&self) -> u64 {
        self.count
    }

    /// is_empty reports whether the pack holds no chunks.
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// records_len returns the bytes of the pack's chunk records, all of the file but its header, dictionary table,
    /// and footer.
    pub fn records_len(&self) -> u64 {
        self.records
    }

    /// has_dictionaries reports whether the pack holds any dictionary.
    pub fn has_dictionaries(&self) -> bool {
        !self.dictionaries.is_empty()
    }

    /// read returns the stored bytes of the chunk at the locator, after checking that its hashed bytes have the
    /// address unless the process found that they do already, refusing a record that doesn't decompress or hash to it
    /// as damage at its offset in the pack.
    pub fn read(&self, io: &mut Io, locator: Locator, address: &Address) -> Result<Chunk> {
        let record = read_at(io, &self.file, &self.path, locator.offset, locator.len as usize)?;
        let read = stored_of(&record, |slot| self.prepared(io, slot), address);
        read.map_err(|err| match err {
            Error::Corrupt(why) => Error::Damaged {
                path: self.path.clone(),
                offset: locator.offset,
                message: format!(
                    "chunk at offset {} of pack \"{}\" is damaged: {why}",
                    locator.offset,
                    self.path.display()
                ),
            },
            err => err,
        })
    }

    /// raw returns the record at the locator as the pack stores it, for a copy that keeps its compressed bytes, after
    /// checking that its stored bytes have the address.
    pub fn raw(&self, io: &mut Io, locator: Locator, address: &Address) -> Result<Raw> {
        let record = read_at(io, &self.file, &self.path, locator.offset, locator.len as usize)?;
        stored_of(&record, |slot| self.prepared(io, slot), address)?;
        raw_of(&record)
    }

    /// dictionary returns the bytes of the pack's dictionary in a slot, for a copy that carries it.
    pub fn dictionary(&self, io: &mut Io, slot: usize) -> Result<Vec<u8>> {
        let entry = self.dictionaries.get(slot).ok_or_else(|| Error::corrupt("a pack lacks a dictionary slot"))?;
        read_at(io, &self.file, &self.path, entry.at, entry.len as usize)
    }

    /// prepared returns the pack's dictionary in a slot prepared for decompressing, reading it the first time.
    fn prepared(&self, io: &mut Io, slot: usize) -> Result<Option<&DDict<'static>>> {
        let Some(entry) = self.dictionaries.get(slot) else { return Ok(None) };
        if let Some(prepared) = entry.prepared.get() {
            return Ok(Some(prepared));
        }
        let bytes = read_at(io, &self.file, &self.path, entry.at, entry.len as usize)?;
        if xxhash_rust::xxh3::xxh3_64(&bytes) != entry.sum {
            let message =
                format!("dictionary at offset {} of pack \"{}\" fails its checksum", entry.at, self.path.display());
            return Err(Error::Damaged { path: self.path.clone(), offset: entry.at, message });
        }
        Ok(Some(entry.prepared.get_or_init(|| DDict::create(&bytes))))
    }

    /// dictionaries checks every dictionary the pack keeps against its checksum, returning the damage of the first that
    /// fails.
    pub fn dictionaries(&self, io: &mut Io) -> Result<()> {
        (0..self.dictionaries.len()).try_for_each(|slot| self.prepared(io, slot).map(drop))
    }

    /// table returns the pack's address table, as a run named by the pack's file, whose blocks each refuse their
    /// damage as they are read.
    pub fn table(&self, io: &mut Io) -> Result<Run> {
        let (at, len, blocks) = self.addresses;
        let bytes = read_at(io, &self.file, &self.path, at, len as usize)?;
        let table = Run::decode(io, &self.path, at, bytes)?;
        if table.blocks() != blocks as usize {
            return Err(Error::corrupt(format!("pack {} has an address table of the wrong size", self.path.display())));
        }
        Ok(table)
    }

    /// advise tells the operating system that the chunk at the locator will be read soon.
    pub fn advise(&self, io: &mut Io, locator: Locator) {
        crate::file::advise(io, &self.file, locator.offset, locator.len as u64);
    }

    /// verified calls the function with each chunk the pack's address table names whose record hashes to its address,
    /// under its number in the pack table, in pack order, for copying, checking, and indexing whole packs, and returns
    /// what it lost: the address table's blocks that fail their checksums, by where their entries' addresses begin,
    /// and the chunks whose records don't read whole or don't hash to their addresses, by address and locator. No
    /// address it takes comes from anywhere but the table.
    pub fn verified(
        &self,
        io: &mut Io,
        number: u32,
        mut f: impl for<'v> FnMut(&mut Io, Verified<'v>) -> Result<()>,
    ) -> Result<Lost> {
        let table = self.table(io)?;
        let mut lost = Lost::default();
        let mut entries = Vec::with_capacity(table.len() as usize);
        for i in 0..table.blocks() {
            match table.block(io, i) {
                Ok(block) => entries.extend(block),
                Err(Error::Damaged { offset, .. }) => {
                    lost.blocks.push((table.fence(i), (i + 1 < table.blocks()).then(|| table.fence(i + 1)), offset))
                }
                Err(err) => return Err(err),
            }
        }
        entries.sort_by_key(|(_, locator)| locator.offset);
        let end = HEADER as u64 + self.records;
        for (address, at) in entries {
            io.check()?;
            let locator = Locator { pack: number, ..at };
            if locator.offset < HEADER as u64 || locator.offset.saturating_add(locator.len as u64) > end {
                lost.records.push((address, locator));
                continue;
            }
            let record = read_at(io, &self.file, &self.path, locator.offset, locator.len as usize)?;
            let slot = match record.split_first() {
                Some((&WITH_DICTIONARY, data)) => read_varint(data, &mut 0).ok().map(|slot| slot as usize),
                _ => None,
            };
            match decompress(&record, |slot| self.prepared(io, slot)) {
                Ok(stored) if address_of(&stored).is_ok_and(|hashed| hashed == address) => {
                    f(io, Verified { address, locator, slot, stored, walk: PhantomData })?
                }
                _ => lost.records.push((address, locator)),
            }
        }
        Ok(lost)
    }
}

/// Verified is a chunk a pack's address table names whose record, read where the table says, hashes to the table's
/// address, which only `PackReader::verified` makes, so that no address a run, a check, or a copy takes is one a
/// damaged record hashes to.
pub struct Verified<'v> {
    address: Address,
    locator: Locator,
    slot: Option<usize>,
    stored: Vec<u8>,
    /// The brand of the walk that verified it, so that it lives only for that call of `PackReader::verified`.
    walk: PhantomData<&'v ()>,
}

impl Verified<'_> {
    /// address returns the chunk's address.
    pub fn address(&self) -> Address {
        self.address
    }

    /// locator returns where the chunk's record lies, under the pack's number in the table.
    pub fn locator(&self) -> Locator {
        self.locator
    }

    /// slot returns the slot of the dictionary the record was compressed with, if any.
    pub fn slot(&self) -> Option<usize> {
        self.slot
    }

    /// stored returns the chunk's stored bytes.
    pub fn stored(&self) -> &[u8] {
        &self.stored
    }

    /// split reads the chunk's trailer, as `Stored::split` reads it.
    pub fn split(&self, addresses: impl FnOnce(&[u8]) -> Result<usize>) -> Result<Stored<'_>> {
        Stored::split(&self.stored, addresses)
    }
}

/// Lost is what a walk of a pack's chunks could not verify: each address table block that fails its checksum, by
/// where its entries' addresses begin, where the next block's begin, and its offset in the pack, and each chunk whose
/// record doesn't read whole or doesn't hash to its address, by address and locator.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Lost {
    pub blocks: Vec<(Address, Option<Address>, u64)>,
    pub records: Vec<(Address, Locator)>,
}

impl Lost {
    /// message returns what the walk of the pack's chunks lost, naming the pack, each address table block that fails by
    /// where its entries' addresses begin, and each chunk whose record doesn't hash to its address by address and
    /// offset, or None when it lost nothing.
    pub fn message(&self, pack: &Path) -> Option<String> {
        let blocks = self.blocks.iter().map(|(from, ..)| format!("the address table block of addresses from {from}"));
        let records = self.records.iter().map(|(address, at)| format!("chunk {address} at offset {}", at.offset));
        let lost: Vec<String> = blocks.chain(records).collect();
        (!lost.is_empty()).then(|| format!("pack \"{}\" lost {}", pack.display(), lost.join(", ")))
    }

    /// offset returns the offset of the first chunk the walk lost, or 0 when it lost only address table blocks.
    pub fn offset(&self) -> u64 {
        self.records.first().map_or(0, |(_, at)| at.offset)
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;
    use crate::header::{Addresses, Header, TREE_LEAF};
    use crate::trailer::{Stamp, store};

    fn chunk(i: u32) -> (Address, Vec<u8>) {
        let body: Vec<u8> = (0..1100 + i % 300).map(|j| (j * 7 + i) as u8 % 13 + b'a').collect();
        let hashed = Header { kind: TREE_LEAF, flags: 0, addresses: Addresses::Offsets(vec![]) }.write(&body);
        let stored = store(&hashed, &[], &vec![Stamp { txn: i as u64, tuple: 1 }].into());
        (Address::of(&hashed), stored)
    }

    /// pad writes incompressible chunks that are not leaves until the pack holds `TRAIN_AFTER` bytes, so that a pack
    /// that trains trains on its next leaves, and returns them as written.
    fn pad(io: &mut Io, writer: &mut PackWriter) -> Vec<(Address, Vec<u8>, Locator)> {
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut written = Vec::new();
        while writer.size() < TRAIN_AFTER {
            let body: Vec<u8> = (0..1 << 20)
                .map(|_| {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    state as u8
                })
                .collect();
            let hashed = Header { kind: TREE_LEAF, flags: 0, addresses: Addresses::Offsets(vec![]) }.write(&body);
            let (address, stored) = (Address::of(&hashed), store(&hashed, &[], &Default::default()));
            written.push((address, stored.clone(), writer.write(io, address, &stored, false).unwrap()));
        }
        written
    }

    #[test]
    fn writes_and_reads_chunks() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let mut writer = PackWriter::create(io, dir.path(), 7).unwrap();
        writer.train();
        let mut written = pad(io, &mut writer);
        for i in 0..3000 {
            let (address, stored) = chunk(i);
            let locator = writer.write(io, address, &stored, i % 2 == 0).unwrap();
            written.push((address, stored, locator));
        }
        assert_eq!(writer.dictionaries.len(), 1);
        let (address, stored) = (Address::of(b"tiny"), store(b"tiny", &[], &Default::default()));
        let tiny = writer.write(io, address, &stored, false).unwrap();
        let pack = writer.finish(io).unwrap();
        let reader = PackReader::open(io, &pack.path).unwrap();
        assert_eq!(reader.len(), written.len() as u64 + 1);
        assert_eq!(reader.id, pack.id);
        for (address, stored, locator) in &written {
            assert_eq!(locator.pack, 7);
            assert_eq!(&reader.read(io, *locator, address).unwrap().into_bytes(), stored);
            assert_eq!(pack.run.get(io, address, |_| true).unwrap(), Some(*locator));
        }
        assert!(reader.read(io, tiny, &Address::of(b"tinx")).is_err());
        let mut seen = 0;
        let lost = reader
            .verified(io, 7, |_, chunk| {
                assert_eq!(chunk.locator(), written.get(seen).map_or(tiny, |w| w.2));
                assert_eq!(chunk.address(), written.get(seen).map_or(address, |w| w.0));
                assert_eq!(chunk.stored(), written.get(seen).map_or(&stored[..], |w| &w.1[..]));
                seen += 1;
                Ok(())
            })
            .unwrap();
        assert_eq!(lost, Lost::default());
        assert_eq!(seen, written.len() + 1);
        let mut bytes = std::fs::read(&pack.path).unwrap();
        bytes[9] ^= 1;
        std::fs::write(&pack.path, &bytes).unwrap();
        assert!(PackReader::open(io, &pack.path).is_err());
    }

    #[test]
    fn refuses_a_footer_with_a_short_header() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let mut writer = PackWriter::create(io, dir.path(), 7).unwrap();
        let (address, stored) = chunk(1);
        writer.write(io, address, &stored, false).unwrap();
        let pack = writer.finish(io).unwrap();
        let mut bytes = std::fs::read(&pack.path).unwrap();
        let at = bytes.len() - FOOTER + 20;
        for len in [0u32, 8, 24] {
            bytes[at..at + 4].copy_from_slice(&len.to_le_bytes());
            std::fs::write(&pack.path, &bytes).unwrap();
            assert!(matches!(PackReader::open(io, &pack.path), Err(Error::Corrupt(_))));
        }
    }

    /// trained_pack writes a pack padded to `TRAIN_AFTER` bytes and then 400 leaves whose bodies vary with a seed, which
    /// trains its own dictionary, returning the leaves as written.
    fn trained_pack(io: &mut Io, dir: &Path, number: u32, seed: u32) -> (Pack, Vec<(Address, Vec<u8>, Locator)>) {
        let mut writer = PackWriter::create(io, dir, number).unwrap();
        writer.train();
        pad(io, &mut writer);
        let mut written = Vec::new();
        for i in 0..400 {
            let (address, stored) = chunk(i * 7 + seed * 1000);
            let locator = writer.write(io, address, &stored, true).unwrap();
            written.push((address, stored, locator));
        }
        assert_eq!(writer.dictionaries.len(), 1);
        (writer.finish(io).unwrap(), written)
    }

    #[test]
    fn copies_keep_their_compressed_bytes_with_the_dictionaries_they_name_one_slot_each() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let sources: Vec<_> = (0..3).map(|seed| trained_pack(io, dir.path(), seed + 1, seed)).collect();
        let mut writer = PackWriter::create(io, dir.path(), 9).unwrap();
        let mut copied = Vec::new();
        for (pack, written) in sources.iter().chain(&sources[..1]) {
            let reader = PackReader::open(io, &pack.path).unwrap();
            for (address, stored, locator) in written.iter().skip(200) {
                let raw = reader.raw(io, *locator, address).unwrap();
                let dictionary = raw.slot.map(|slot| reader.dictionary(io, slot).unwrap());
                let copy = writer.copy(io, *address, &raw, dictionary.as_deref()).unwrap().unwrap();
                assert_eq!(copy.len, locator.len);
                copied.push((*address, stored.clone(), copy));
            }
        }
        assert_eq!(writer.dictionaries.len(), 3);
        let pack = writer.finish(io).unwrap();
        let reader = PackReader::open(io, &pack.path).unwrap();
        for (address, stored, locator) in &copied {
            assert_eq!(&reader.read(io, *locator, address).unwrap().into_bytes(), stored);
        }
        drop(reader);
        let reopened = PackReader::open(io, &pack.path).unwrap();
        assert_eq!(&reopened.read(io, copied[0].2, &copied[0].0).unwrap().into_bytes(), &copied[0].1);
    }

    #[test]
    fn a_pack_carries_at_most_its_bound_of_dictionaries_keeping_a_slot_for_its_own() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let mut writer = PackWriter::create(io, dir.path(), 20).unwrap();
        for seed in 0..MAX_DICTIONARIES as u32 {
            let (pack, written) = trained_pack(io, dir.path(), seed + 1, seed);
            let reader = PackReader::open(io, &pack.path).unwrap();
            let (address, _, locator) = written[300];
            let raw = reader.raw(io, locator, &address).unwrap();
            let dictionary = reader.dictionary(io, raw.slot.unwrap()).unwrap();
            let copied = writer.copy(io, address, &raw, Some(&dictionary)).unwrap();
            assert_eq!(copied.is_some(), (seed as usize) < MAX_DICTIONARIES - 1);
        }
    }

    #[test]
    fn a_record_or_a_table_naming_a_dictionary_the_pack_lacks_is_corrupt() {
        let none = |_: usize| Ok(None);
        assert!(matches!(decompress(&[WITH_DICTIONARY, 5, 0x28, 0xb5], none), Err(Error::Corrupt(_))));
        let table = |count: u16, lens: &[u32], bytes: usize| {
            let mut table = count.to_le_bytes().to_vec();
            for len in lens {
                table.extend_from_slice(&len.to_le_bytes());
                table.extend_from_slice(&[0; 8]);
            }
            table.extend(std::iter::repeat_n(0u8, bytes));
            table
        };
        assert!(dictionary_table(&table(2, &[3, 4], 7), 100).is_some_and(|slots| slots[1].at == 100 + 26 + 3));
        assert!(dictionary_table(&table(2, &[3, 4], 6), 100).is_none());
        assert!(dictionary_table(&table(2, &[3, 4], 8), 100).is_none());
        assert!(dictionary_table(&table(3, &[3, 4], 7), 100).is_none());
        assert!(dictionary_table(&table(2, &[u32::MAX, 4], 7), 100).is_none());
        assert!(dictionary_table(&table(MAX_DICTIONARIES as u16 + 1, &[0; MAX_DICTIONARIES + 1], 0), 100).is_none());
        assert!(dictionary_table(&[1], 100).is_none());
    }

    #[test]
    fn packs_that_share_a_dictionary_take_the_one_the_first_to_collect_its_samples_trained() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let shared = SharedDictionary::default();
        let write = |io: &mut Io, number: u32, seed: u32, shared: Option<&SharedDictionary>| {
            let mut writer = PackWriter::create(io, dir.path(), number).unwrap();
            match shared {
                Some(shared) => writer.share(shared.clone()),
                None => writer.train(),
            }
            pad(io, &mut writer);
            let mut written = Vec::new();
            for i in 0..400 {
                let (address, stored) = chunk(i * 7 + seed * 1000);
                written.push((address, stored.clone(), writer.write(io, address, &stored, true).unwrap()));
            }
            let own = writer.dictionaries[0].0.clone();
            (writer.finish(io).unwrap(), written, own)
        };
        let (first, first_written, first_own) = write(io, 1, 0, Some(&shared));
        let (second, second_written, second_own) = write(io, 2, 1, Some(&shared));
        let (_, _, alone) = write(io, 3, 1, None);
        assert_eq!(second_own, first_own);
        assert_ne!(alone, first_own);
        for (pack, written) in [(first, first_written), (second, second_written)] {
            let reader = PackReader::open(io, &pack.path).unwrap();
            for (address, stored, locator) in &written {
                assert_eq!(&reader.read(io, *locator, address).unwrap().into_bytes(), stored);
            }
        }
    }

    #[test]
    fn a_pack_that_trains_none_compresses_its_leaves_without_a_dictionary() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let mut writer = PackWriter::create(io, dir.path(), 7).unwrap();
        let written: Vec<_> = (0..400)
            .map(|i| {
                let (address, stored) = chunk(i);
                (address, stored.clone(), writer.write(io, address, &stored, true).unwrap())
            })
            .collect();
        assert!(writer.dictionaries.is_empty());
        let pack = writer.finish(io).unwrap();
        let reader = PackReader::open(io, &pack.path).unwrap();
        for (address, stored, locator) in &written {
            assert!(stored.len() > locator.len as usize);
            assert_eq!(&reader.read(io, *locator, address).unwrap().into_bytes(), stored);
        }
    }

    #[test]
    fn a_pack_that_trains_takes_no_dictionary_until_it_holds_its_threshold_of_bytes() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let mut writer = PackWriter::create(io, dir.path(), 7).unwrap();
        writer.train();
        let mut written: Vec<_> = (0..400)
            .map(|i| {
                let (address, stored) = chunk(i);
                (address, stored.clone(), writer.write(io, address, &stored, true).unwrap())
            })
            .collect();
        assert!(writer.dictionaries.is_empty());
        written.extend(pad(io, &mut writer));
        let (address, stored) = chunk(400);
        written.push((address, stored.clone(), writer.write(io, address, &stored, true).unwrap()));
        assert_eq!(writer.dictionaries.len(), 1);
        let pack = writer.finish(io).unwrap();
        let reader = PackReader::open(io, &pack.path).unwrap();
        for (address, stored, locator) in &written {
            assert_eq!(&reader.read(io, *locator, address).unwrap().into_bytes(), stored);
        }
    }

    #[test]
    fn a_pack_sharing_a_trained_dictionary_takes_it_once_it_collects_its_samples() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let samples: Vec<Vec<u8>> = (0..TRAIN_LEAVES as u32).map(|i| chunk(i * 7 + 5000).1).collect();
        let dictionary = train_dictionary(&samples.iter().map(Vec::as_slice).collect::<Vec<_>>());
        assert!(dictionary.is_some());
        let shared = SharedDictionary::default();
        shared.set(dictionary.clone()).unwrap();
        let mut writer = PackWriter::create(io, dir.path(), 7).unwrap();
        writer.share(shared);
        let written: Vec<_> = (0..TRAIN_LEAVES as u32 + 1)
            .map(|i| {
                let (address, stored) = chunk(i);
                (address, stored.clone(), writer.write(io, address, &stored, true).unwrap())
            })
            .collect();
        assert_eq!(
            writer.dictionaries.iter().map(|(bytes, _)| bytes.clone()).collect::<Vec<_>>(),
            [dictionary.unwrap()]
        );
        let pack = writer.finish(io).unwrap();
        let reader = PackReader::open(io, &pack.path).unwrap();
        for (address, stored, locator) in &written {
            assert_eq!(&reader.read(io, *locator, address).unwrap().into_bytes(), stored);
        }
    }
    #[test]
    fn a_pack_keeps_each_write_of_an_address_whose_trailer_differs_and_walks_them_all() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let mut writer = PackWriter::create(io, dir.path(), 3).unwrap();
        let hashed = [&[1u8, 0, 0, 0][..], b"one address, two trailers"].concat();
        let address = Address::of(&hashed);
        let stamped = |txn: u64| {
            let mut stamp = vec![0; crate::trailer::STAMP_LEN];
            stamp[..8].copy_from_slice(&txn.to_le_bytes());
            store(&hashed, &[], &vec![crate::trailer::Stamp::read(&stamp)].into())
        };
        let (first, second) = (stamped(7), stamped(8));
        let at_first = writer.write(io, address, &first, true).unwrap();
        let at_second = writer.write(io, address, &second, true).unwrap();
        assert_ne!(at_first, at_second);
        let pack = writer.finish(io).unwrap();
        let reader = PackReader::open(io, &pack.path).unwrap();
        assert_eq!(reader.len(), 2);
        assert_eq!(reader.read(io, at_first, &address).unwrap().into_bytes(), first);
        assert_eq!(reader.read(io, at_second, &address).unwrap().into_bytes(), second);
        let mut walked = Vec::new();
        let lost = reader
            .verified(io, 3, |_, chunk| {
                walked.push((chunk.locator(), chunk.stored().to_vec()));
                Ok(())
            })
            .unwrap();
        assert_eq!(lost, Lost::default());
        assert_eq!(walked, [(at_first, first), (at_second, second)]);
        assert_eq!(pack.run.get(io, &address, |_| true).unwrap(), Some(at_first));
    }

    #[test]
    fn a_copy_takes_no_record_whose_stored_bytes_lack_its_address() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let mut writer = PackWriter::create(io, dir.path(), 4).unwrap();
        let (address, stored) = chunk(1);
        let locator = writer.write(io, address, &stored, false).unwrap();
        let pack = writer.finish(io).unwrap();
        let mut bytes = std::fs::read(&pack.path).unwrap();
        bytes[locator.offset as usize + 20] ^= 1;
        std::fs::write(&pack.path, &bytes).unwrap();
        let reader = PackReader::open(io, &pack.path).unwrap();
        assert!(matches!(reader.raw(io, locator, &address), Err(Error::Corrupt(_))));
    }

    #[test]
    fn a_walk_of_a_packs_chunks_stops_within_a_chunk_once_the_threads_stop_is_raised() {
        let io = &mut Io::testing();
        let dir = tempfile::tempdir().unwrap();
        let mut writer = PackWriter::create(io, dir.path(), 4).unwrap();
        for n in 1..=10 {
            let (address, stored) = chunk(n);
            writer.write(io, address, &stored, false).unwrap();
        }
        let pack = writer.finish(io).unwrap();
        let reader = PackReader::open(io, &pack.path).unwrap();
        let mut walked = 0;
        io.stop().raise_at(3);
        let read = reader.verified(io, 4, |_, _| {
            walked += 1;
            Ok(())
        });
        assert!(matches!(read, Err(Error::Stopped(_))), "a walk of a pack went on past a raised stop");
        assert_eq!(walked, 3);
    }
}
