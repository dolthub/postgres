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

//! Records, the form of every object that is not a tree node: fields in increasing number order, each written as its
//! number, its length, and its bytes.

use crate::header::{Addresses, Header, Kind};
use crate::varint::{put_varint, read_varint, varint_len};
use crate::{Address, Chunk, Error, Locator, Result};

/// Field is a record's field.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Field<'a> {
    pub number: u32,
    pub bytes: &'a [u8],
    /// The offset of the field's bytes in the record.
    pub at: usize,
}

/// RecordWriter writes a record's fields, which must come in increasing number order.
#[derive(Default)]
pub struct RecordWriter {
    out: Vec<u8>,
    last: Option<u32>,
    /// The offsets of the addresses written, with their locators.
    addresses: Vec<(u32, Locator)>,
}

impl RecordWriter {
    /// new returns a writer of an empty record.
    pub fn new() -> RecordWriter {
        RecordWriter::default()
    }

    /// with_capacity returns a writer of an empty record with room for about that many bytes.
    pub fn with_capacity(bytes: usize) -> RecordWriter {
        RecordWriter { out: Vec::with_capacity(bytes), ..RecordWriter::default() }
    }

    /// field appends a field, which must come after every field written so far.
    pub fn field(&mut self, number: u32, bytes: &[u8]) -> &mut RecordWriter {
        self.head(number, bytes.len());
        self.out.extend_from_slice(bytes);
        self
    }

    /// uint appends a field holding an unsigned integer as a varint.
    pub fn uint(&mut self, number: u32, value: u64) -> &mut RecordWriter {
        self.head(number, varint_len(value));
        put_varint(&mut self.out, value);
        self
    }

    /// head appends the number and length of a field, which must come after every field written so far.
    fn head(&mut self, number: u32, len: usize) {
        assert!(self.last.is_none_or(|last| last < number), "record fields must be written in increasing order");
        self.last = Some(number);
        put_varint(&mut self.out, number as u64);
        put_varint(&mut self.out, len as u64);
    }

    /// int appends a field holding a signed integer as a zigzag varint.
    pub fn int(&mut self, number: u32, value: i64) -> &mut RecordWriter {
        self.uint(number, zigzag(value))
    }

    /// addresses appends a field holding addresses back to back, which the record's chunk lists in its address table
    /// with their locators in its trailer.
    pub fn addresses(&mut self, number: u32, addresses: &[(Address, Locator)]) -> &mut RecordWriter {
        let bytes: Vec<u8> = addresses.iter().flat_map(|a| a.0.0).collect();
        self.field(number, &bytes);
        let start = self.out.len() - bytes.len();
        for (i, (_, locator)) in addresses.iter().enumerate() {
            self.addresses.push(((start + 32 * i) as u32, *locator));
        }
        self
    }

    /// record appends a field holding another record, whose addresses become the outer record's.
    pub fn record(&mut self, number: u32, mut inner: RecordWriter) -> &mut RecordWriter {
        let (bytes, addresses) = inner.finish_value();
        self.field(number, &bytes);
        let start = (self.out.len() - bytes.len()) as u32;
        self.addresses.extend(addresses.into_iter().map(|(o, l)| (start + o, l)));
        self
    }

    /// list appends a field holding records one after another, each preceded by its length.
    pub fn list(&mut self, number: u32, items: Vec<RecordWriter>) -> &mut RecordWriter {
        let mut bytes = Vec::new();
        let mut addresses = Vec::new();
        for mut item in items {
            let (item_bytes, item_addresses) = item.finish_value();
            put_varint(&mut bytes, item_bytes.len() as u64);
            addresses.extend(item_addresses.into_iter().map(|(o, l)| (bytes.len() as u32 + o, l)));
            bytes.extend_from_slice(&item_bytes);
        }
        self.field(number, &bytes);
        let start = (self.out.len() - bytes.len()) as u32;
        self.addresses.extend(addresses.into_iter().map(|(o, l)| (start + o, l)));
        self
    }

    /// finish returns the record's bytes, for a record that holds no addresses.
    pub fn finish(&mut self) -> Vec<u8> {
        crate::contract!(self.addresses.is_empty(), "a record with addresses is a chunk or a tree value");
        std::mem::take(&mut self.out)
    }

    /// finish_value returns the record as a tree value: its bytes and the offsets of its addresses with their
    /// locators.
    pub fn finish_value(&mut self) -> (Vec<u8>, Vec<(u32, Locator)>) {
        self.last = None;
        (std::mem::take(&mut self.out), std::mem::take(&mut self.addresses))
    }

    /// finish_chunk returns the record as a chunk of the kind: its hashed bytes and the locators of its addresses.
    pub fn finish_chunk(&mut self, kind: Kind) -> (Vec<u8>, Vec<Locator>) {
        let (offsets, locators) = std::mem::take(&mut self.addresses).into_iter().unzip();
        let hashed = Header { kind, flags: 0, addresses: Addresses::Offsets(offsets) }.write(&self.out);
        self.out.clear();
        (hashed, locators)
    }
}

/// fields reads a record's fields, checking that they are in increasing number order with no field repeated.
pub fn fields(bytes: &[u8]) -> Result<Vec<Field<'_>>> {
    let mut out = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        let key = read_varint(bytes, &mut at)?;
        let len = read_varint(bytes, &mut at)? as usize;
        let number = u32::try_from(key).map_err(|_| Error::corrupt("record field number is too large"))?;
        if out.last().is_some_and(|f: &Field| f.number >= number) {
            return Err(Error::corrupt("record fields are out of order"));
        }
        let end = at.checked_add(len).filter(|&end| end <= bytes.len());
        let end = end.ok_or_else(|| Error::corrupt("record field runs past the end of the record"))?;
        out.push(Field { number, bytes: &bytes[at..end], at });
        at = end;
    }
    Ok(out)
}

/// int reads a field holding a signed integer as a zigzag varint.
pub fn int(field: &Field) -> Result<i64> {
    Ok(unzigzag(uint(field)?))
}

/// zigzag returns a signed integer as the unsigned one a zigzag varint holds.
pub fn zigzag(value: i64) -> u64 {
    ((value << 1) ^ (value >> 63)) as u64
}

/// unzigzag returns the signed integer a zigzag varint holds.
pub fn unzigzag(value: u64) -> i64 {
    (value >> 1) as i64 ^ -((value & 1) as i64)
}

/// Record is a record chunk read back: its kind, its fields, and where each address it holds was stored.
#[derive(Debug)]
pub struct Record<'a> {
    pub kind: Kind,
    pub fields: Vec<Field<'a>>,
    /// The body offsets of the record's addresses, in increasing order.
    offsets: Vec<u32>,
    locators: Vec<Locator>,
}

impl<'a> Record<'a> {
    /// parse reads a record chunk.
    pub fn parse(chunk: &'a Chunk) -> Result<Record<'a>> {
        let split = chunk.split(|hashed| Ok(Header::read(hashed)?.0.addresses.len()))?;
        let (header, body) = Header::read(split.hashed)?;
        let offsets = match header.addresses {
            Addresses::Offsets(offsets) => offsets,
            Addresses::Stride { .. } => return Err(Error::corrupt("a record's address table lists offsets")),
        };
        if offsets.windows(2).any(|w| w[0] + 32 > w[1]) {
            return Err(Error::corrupt("a record's addresses are out of order"));
        }
        let locators = (0..offsets.len()).map(|i| split.locator(i)).collect();
        Ok(Record { kind: header.kind, fields: fields(&split.hashed[body..])?, offsets, locators })
    }

    /// value reads a record held as a tree value, with the offsets of its addresses and their locators.
    pub fn value(bytes: &'a [u8], addresses: &[(u32, Locator)]) -> Result<Record<'a>> {
        let (offsets, locators) = addresses.iter().copied().unzip();
        Ok(Record { kind: 0, fields: fields(bytes)?, offsets, locators })
    }

    /// nested reads a record that a field holds.
    pub fn nested(&self, field: &Field<'a>) -> Result<Record<'a>> {
        self.inner(field.bytes, field.at)
    }

    /// inner reads a record at an offset of this record.
    fn inner(&self, bytes: &'a [u8], at: usize) -> Result<Record<'a>> {
        let within = self.within(at, bytes.len());
        Ok(Record {
            kind: 0,
            fields: fields(bytes)?,
            offsets: self.offsets[within.clone()].iter().map(|&o| o - at as u32).collect(),
            locators: self.locators[within].to_vec(),
        })
    }

    /// within returns the positions in the address table of the addresses stored in the bytes at an offset.
    fn within(&self, at: usize, len: usize) -> std::ops::Range<usize> {
        let first = self.offsets.partition_point(|&o| (o as usize) < at);
        first..self.offsets.partition_point(|&o| (o as usize) < at + len)
    }

    /// list reads the records a list field holds.
    pub fn list(&self, field: &Field<'a>) -> Result<Vec<Record<'a>>> {
        let mut out = Vec::new();
        let mut at = 0;
        while at < field.bytes.len() {
            let len = read_varint(field.bytes, &mut at)? as usize;
            let end = at.checked_add(len).filter(|&e| e <= field.bytes.len());
            let end = end.ok_or_else(|| Error::corrupt("record list item runs past its field"))?;
            out.push(self.inner(&field.bytes[at..end], field.at + at)?);
            at = end;
        }
        Ok(out)
    }

    /// bytes returns the bytes of the field with the number, or nothing.
    pub fn bytes(&self, number: u32) -> Option<&'a [u8]> {
        self.field(number).map(|f| f.bytes)
    }

    /// uint returns the unsigned integer of the field with the number, or zero when it is absent.
    pub fn uint(&self, number: u32) -> Result<u64> {
        self.field(number).map_or(Ok(0), uint)
    }

    /// int returns the signed integer of the field with the number, or zero when it is absent.
    pub fn int(&self, number: u32) -> Result<i64> {
        self.field(number).map_or(Ok(0), int)
    }

    /// address returns the one address the field with the number holds, or nothing when it is absent.
    pub fn address(&self, number: u32) -> Result<Option<(Address, Locator)>> {
        match self.field(number) {
            None => Ok(None),
            Some(f) => match self.addresses(f)?[..] {
                [one] => Ok(Some(one)),
                _ => Err(Error::corrupt(format!("record field {number} holds more than one address"))),
            },
        }
    }

    /// field returns the field with the number.
    pub fn field(&self, number: u32) -> Option<&Field<'a>> {
        self.fields.iter().find(|f| f.number == number)
    }

    /// addresses returns the addresses a field holds with their locators.
    pub fn addresses(&self, field: &Field) -> Result<Vec<(Address, Locator)>> {
        if !field.bytes.len().is_multiple_of(32) {
            return Err(Error::corrupt(format!("record field {} holds no addresses", field.number)));
        }
        let first = self.offsets.partition_point(|&o| (o as usize) < field.at);
        Ok(field
            .bytes
            .chunks(32)
            .enumerate()
            .map(|(i, a)| {
                let locator = match self.offsets.get(first + i) {
                    Some(&o) if o as usize == field.at + 32 * i => self.locators[first + i],
                    _ => Locator::default(),
                };
                (Address(a.try_into().unwrap()), locator)
            })
            .collect())
    }
}

/// uint reads a field holding an unsigned integer as a varint.
pub fn uint(field: &Field) -> Result<u64> {
    let mut at = 0;
    let value = read_varint(field.bytes, &mut at)?;
    if at != field.bytes.len() {
        return Err(Error::corrupt("record integer field has trailing bytes"));
    }
    Ok(value)
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_fields_in_order() {
        let bytes = RecordWriter::new().uint(1, 300).field(2, b"index").field(64, b"note").finish();
        let read = fields(&bytes).unwrap();
        assert_eq!(read.len(), 3);
        assert_eq!(uint(&read[0]).unwrap(), 300);
        assert_eq!((read[1].number, read[1].bytes), (2, &b"index"[..]));
        assert_eq!((read[2].number, read[2].bytes), (64, &b"note"[..]));
        assert_eq!(bytes[bytes.len() - 6..bytes.len() - 4], [64, 4]);
    }

    #[test]
    fn records_hold_addresses_and_signed_integers() {
        let (a, b) = (Address::of(b"a"), Address::of(b"b"));
        let la = Locator { pack: 1, offset: 10, len: 20 };
        let mut writer = RecordWriter::new();
        writer.int(1, -5).addresses(2, &[(a, la), (b, Locator::default())]).field(3, b"x");
        let (hashed, locators) = writer.finish_chunk(crate::header::FIRST_RECORD + 1);
        assert_eq!(crate::header::addresses(&hashed).unwrap(), vec![a, b]);
        let stored = Chunk::stored(&hashed, &locators, &Default::default());
        let record = Record::parse(&stored).unwrap();
        assert_eq!(record.kind, crate::header::FIRST_RECORD + 1);
        assert_eq!(int(record.field(1).unwrap()).unwrap(), -5);
        assert_eq!(record.addresses(record.field(2).unwrap()).unwrap(), vec![(a, la), (b, Locator::default())]);
        assert_eq!(record.field(3).unwrap().bytes, b"x");

        let mut inner = RecordWriter::new();
        inner.addresses(1, &[(b, la)]);
        let mut item = RecordWriter::new();
        item.uint(1, 7).addresses(2, &[(a, la)]);
        let mut outer = RecordWriter::new();
        outer.field(1, b"head").record(2, inner).list(3, vec![RecordWriter::new(), item]);
        let (bytes, addresses) = outer.finish_value();
        let record = Record::value(&bytes, &addresses).unwrap();
        assert_eq!(record.nested(record.field(2).unwrap()).unwrap().address(1).unwrap(), Some((b, la)));
        let items = record.list(record.field(3).unwrap()).unwrap();
        assert_eq!(items.len(), 2);
        assert!(items[0].fields.is_empty());
        assert_eq!((items[1].uint(1).unwrap(), items[1].address(2).unwrap()), (7, Some((a, la))));
        for v in [0i64, -1, 1, i64::MIN, i64::MAX] {
            let bytes = RecordWriter::new().int(1, v).finish();
            assert_eq!(int(&fields(&bytes).unwrap()[0]).unwrap(), v);
        }
    }

    #[test]
    fn rejects_bad_records() {
        let mut bytes = RecordWriter::new().field(2, b"a").finish();
        bytes.extend(RecordWriter::new().field(1, b"b").finish());
        assert!(fields(&bytes).is_err());
        assert!(fields(&[4, 5, 1]).is_err());
    }

    #[test]
    fn rejects_addresses_out_of_order() {
        let body = RecordWriter::new().field(1, &[0u8; 64]).finish();
        let parse = |offsets: Vec<u32>| {
            let header = Header { kind: crate::header::FIRST_RECORD, flags: 0, addresses: Addresses::Offsets(offsets) };
            let stored = Chunk::stored(&header.write(&body), &[Locator::default(); 2], &Default::default());
            Record::parse(&stored).map(drop)
        };
        assert!(parse(vec![2, 34]).is_ok());
        assert!(parse(vec![34, 2]).is_err());
        assert!(parse(vec![2, 20]).is_err());
    }
}
