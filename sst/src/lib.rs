//! Immutable sorted string tables with bytewise key ordering and a sparse block index.
//!
//! The header is followed by length-prefixed key/value pairs, then index entries
//! containing each block's first key and file offset. The footer stores its magic,
//! the index offset, and a CRC32 of all preceding bytes. Lengths are little-endian
//! u32s and offsets are little-endian u64s.

use std::{
    cmp::Ordering,
    fs::File,
    io::{self, BufWriter, Write},
    os::unix::fs::FileExt,
    path::Path,
};

use crc32fast::Hasher as CrcHasher;

#[cfg(test)]
mod tests;

pub trait Encode {
    /// The exact number of bytes that `encode` will write, excluding the SST length prefix.
    fn encoded_len(&self) -> usize;

    /// Write the value payload. Returning success with a different length is an error.
    fn encode(&self, writer: impl Write) -> io::Result<()>;
}

impl<T: AsRef<[u8]>> Encode for T {
    fn encoded_len(&self) -> usize {
        self.as_ref().len()
    }

    fn encode(&self, mut writer: impl Write) -> io::Result<()> {
        writer.write_all(self.as_ref())
    }
}

pub trait Decode: Sized {
    /// Decode one complete payload. A rejected payload becomes `InvalidData` in `get`.
    #[expect(
        clippy::result_unit_err,
        reason = "all decode failures mean invalid data"
    )]
    fn decode(bytes: &[u8]) -> Result<Self, ()>;
}

impl Decode for Vec<u8> {
    fn decode(bytes: &[u8]) -> Result<Self, ()> {
        Ok(bytes.to_vec())
    }
}

pub struct SstBuilder<K, V> {
    records: Vec<Record<K, V>>,
}

impl<K, V> Default for SstBuilder<K, V> {
    fn default() -> Self {
        Self {
            records: Vec::new(),
        }
    }
}

struct Record<K, V> {
    key: K,
    value: V,
}

impl<K: AsRef<[u8]>, V: Encode> SstBuilder<K, V> {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add(&mut self, key: K, value: V) {
        self.records.push(Record { key, value });
    }

    pub fn build_into(self, writer: impl Write) -> io::Result<()> {
        self.build_inner(writer).map(|_| ())
    }

    pub fn build_into_file(self, path: &Path) -> io::Result<SstHandle<K>> {
        let mut file = File::create_new(path)?;
        let (meta, index) = self.build_inner(BufWriter::new(&mut file))?;
        file.sync_data()?;

        Ok(SstHandle {
            reader: SstReader::new(File::open(path)?),
            meta,
            index,
        })
    }

    fn build_inner(mut self, writer: impl Write) -> io::Result<(SstMeta, SstIndex<K>)> {
        self.records.reverse();
        self.records
            .sort_by(|l, r| l.key.as_ref().cmp(r.key.as_ref()));
        self.records
            .dedup_by(|l, r| l.key.as_ref().eq(r.key.as_ref()));

        let mut writer = SstWriter::new(writer);
        writer.write_header()?;
        for record in self.records {
            writer.write_record(record.key, record.value)?;
        }
        writer.write_index_and_footer()
    }
}

pub struct SstSortedBuilder<W, K> {
    writer: SstWriter<W, K>,
    failed: bool,
}

impl<W: Write, K: AsRef<[u8]>> SstSortedBuilder<W, K> {
    pub fn open(writer: W) -> io::Result<Self> {
        let mut writer = SstWriter::new(writer);
        writer.write_header()?;
        Ok(Self {
            writer,
            failed: false,
        })
    }

    pub fn open_file(path: &Path) -> io::Result<SstSortedBuilder<impl Write, K>> {
        let writer = BufWriter::new(File::create_new(path)?);
        SstSortedBuilder::open(writer)
    }

    /// An error may leave a partial record in the output, so the builder must be discarded.
    pub fn append(&mut self, key: K, value: impl Encode) -> io::Result<()> {
        self.check_state()?;
        self.failed = true;
        self.writer.write_record(key, value)?;
        self.failed = false;
        Ok(())
    }

    pub fn finalize(self) -> io::Result<()> {
        self.check_state()?;
        self.writer.write_index_and_footer().map(|_| ())
    }

    fn check_state(&self) -> io::Result<()> {
        if self.failed {
            return Err(io::Error::other("a previous SST append failed"));
        }
        Ok(())
    }
}

type SstIndex<K> = Vec<IndexRecord<K>>;

struct IndexRecord<K> {
    key: K,
    offset: u64,
}

pub struct SstHandle<K> {
    reader: SstReader,
    meta: SstMeta,
    index: SstIndex<K>,
}

impl SstHandle<Vec<u8>> {
    pub fn open(path: &Path) -> io::Result<Self> {
        let reader = SstReader::new(File::open(path)?);
        let meta = reader.read_meta()?;
        reader.verify_header()?;
        reader.verify_crc(&meta)?;
        let index = reader.read_index(&meta)?;

        Ok(Self {
            reader,
            meta,
            index,
        })
    }
}

impl<K: AsRef<[u8]>> SstHandle<K> {
    pub fn range_inclusive(&self) -> Option<(&[u8], &[u8])> {
        match (self.index.first(), self.index.last()) {
            (Some(first), Some(last)) => Some((first.key.as_ref(), last.key.as_ref())),
            _ => None,
        }
    }

    pub fn record_count(&self) -> u64 {
        self.meta.record_count
    }

    pub fn get<V: Decode>(&self, key: impl AsRef<[u8]>) -> io::Result<Option<V>> {
        let key = key.as_ref();

        let Some((block_start, block_end)) = self.find_block(key) else {
            return Ok(None);
        };
        let block = self.reader.read_range(block_start, block_end)?;

        let mut input = block.as_slice();
        let found = loop {
            if input.is_empty() {
                break None;
            }

            let (record_key, value) = read_record(&mut input)?;
            match record_key.cmp(key) {
                Ordering::Less => continue,
                Ordering::Equal => break Some(value),
                Ordering::Greater => break None,
            }
        };

        found
            .map(|bytes| V::decode(bytes).map_err(|_| data_error()))
            .transpose()
    }

    pub fn scan(&self, mut visit: impl FnMut(&[u8], &[u8])) -> io::Result<()> {
        for i in 0..self.index.len() {
            let (start, end) = self.block_bounds(i);
            let block = self.reader.read_range(start, end)?;
            let mut input = block.as_slice();
            while !input.is_empty() {
                let (key, value) = read_record(&mut input)?;
                visit(key, value);
            }
        }
        Ok(())
    }

    fn find_block(&self, key: &[u8]) -> Option<(u64, u64)> {
        let next = self
            .index
            .partition_point(|entry| entry.key.as_ref() <= key);
        Some(self.block_bounds(next.checked_sub(1)?))
    }

    fn block_bounds(&self, i: usize) -> (u64, u64) {
        let end = self
            .index
            .get(i + 1)
            .map_or(self.meta.index_offset, |r| r.offset);
        (self.index[i].offset, end)
    }
}

struct SstMeta {
    index_offset: u64,
    footer_offset: u64,
    record_count: u64,
    crc: u32,
}

const SST_MAGIC_HEADER: &[u8] = b"\x42SSTGODIPPERHEADER";
const SST_MAGIC_FOOTER: &[u8] = b"\x42SSTGODIPPERFOOTER";
const SST_TARGET_BLOCK_SIZE: u64 = 4096;

fn read_array<const N: usize>(input: &mut &[u8]) -> io::Result<[u8; N]> {
    let (bytes, rest) = input.split_first_chunk().ok_or_else(data_error)?;
    *input = rest;
    Ok(*bytes)
}

fn read_preflen<'a>(input: &mut &'a [u8]) -> io::Result<&'a [u8]> {
    let len = u32::from_le_bytes(read_array(input)?) as usize;
    input.split_off(..len).ok_or_else(data_error)
}

fn read_record<'a>(input: &mut &'a [u8]) -> io::Result<(&'a [u8], &'a [u8])> {
    Ok((read_preflen(input)?, read_preflen(input)?))
}

fn data_error() -> io::Error {
    io::Error::from(io::ErrorKind::InvalidData)
}

struct SstReader {
    file: File,
}

impl SstReader {
    fn new(file: File) -> Self {
        Self { file }
    }

    fn verify_header(&self) -> io::Result<()> {
        let mut buffer = [0u8; SST_MAGIC_HEADER.len()];
        self.file.read_exact_at(&mut buffer, 0)?;
        if buffer != SST_MAGIC_HEADER {
            return Err(data_error());
        }
        Ok(())
    }

    fn read_meta(&self) -> io::Result<SstMeta> {
        const FOOTER_LEN: usize = SST_MAGIC_FOOTER.len() + 8 + 8 + 4;

        let footer_offset = self
            .file
            .metadata()?
            .len()
            .checked_sub(FOOTER_LEN as u64)
            .ok_or_else(data_error)?;
        let mut buffer = [0u8; FOOTER_LEN];
        self.file.read_exact_at(&mut buffer, footer_offset)?;
        let mut input = buffer
            .strip_prefix(SST_MAGIC_FOOTER)
            .ok_or_else(data_error)?;
        let index_offset = u64::from_le_bytes(read_array(&mut input)?);
        let record_count = u64::from_le_bytes(read_array(&mut input)?);
        let crc = u32::from_le_bytes(read_array(&mut input)?);
        if !(SST_MAGIC_HEADER.len() as u64..=footer_offset).contains(&index_offset) {
            return Err(data_error());
        }
        Ok(SstMeta {
            index_offset,
            footer_offset,
            record_count,
            crc,
        })
    }

    fn verify_crc(&self, meta: &SstMeta) -> io::Result<()> {
        // The checksum covers everything up to its own four bytes.
        let end = meta.footer_offset + SST_MAGIC_FOOTER.len() as u64 + 8 + 8;
        let mut crc = CrcHasher::new();
        let mut buffer = [0; 64 * 1024];
        let mut offset = 0;
        while offset < end {
            let len = (end - offset).min(buffer.len() as u64) as usize;
            self.file.read_exact_at(&mut buffer[..len], offset)?;
            crc.update(&buffer[..len]);
            offset += len as u64;
        }
        if crc.finalize() != meta.crc {
            return Err(data_error());
        }
        Ok(())
    }

    fn read_range(&self, start: u64, end: u64) -> io::Result<Vec<u8>> {
        let len = end.checked_sub(start).ok_or_else(data_error)?;
        let mut bytes = vec![0; usize::try_from(len).map_err(|_| data_error())?];
        self.file.read_exact_at(&mut bytes, start)?;
        Ok(bytes)
    }

    fn read_index(&self, meta: &SstMeta) -> io::Result<Vec<IndexRecord<Vec<u8>>>> {
        let bytes = self.read_range(meta.index_offset, meta.footer_offset)?;
        let mut input = bytes.as_slice();
        let mut index: Vec<IndexRecord<Vec<u8>>> = Vec::new();
        while !input.is_empty() {
            let key = read_preflen(&mut input)?.to_vec();
            let offset = u64::from_le_bytes(read_array(&mut input)?);
            if offset >= meta.index_offset
                || index
                    .last()
                    .is_some_and(|prev| prev.offset >= offset || prev.key > key)
            {
                return Err(data_error());
            }
            index.push(IndexRecord { key, offset });
        }
        // The first block starts immediately after the header, or the table is empty.
        let data_start = index
            .first()
            .map_or(meta.index_offset, |entry| entry.offset);
        if data_start != SST_MAGIC_HEADER.len() as u64 {
            return Err(data_error());
        }
        Ok(index)
    }
}

struct SstWriter<W, K> {
    inner: W,
    crc: CrcHasher,
    index: Vec<IndexRecord<K>>,
    current_offset: u64,
    last_block_offset: u64,
    mb_last_key: Option<K>,
    last_key_offset: u64,
    record_count: u64,
}

impl<W: Write, K: AsRef<[u8]>> SstWriter<W, K> {
    fn new(writer: W) -> Self {
        Self {
            inner: writer,
            crc: CrcHasher::new(),
            index: Vec::new(),
            current_offset: 0,
            last_block_offset: 0,
            mb_last_key: None,
            last_key_offset: 0,
            record_count: 0,
        }
    }

    fn write_header(&mut self) -> io::Result<()> {
        self.write_all(SST_MAGIC_HEADER)
    }

    fn write_record(&mut self, key: K, value: impl Encode) -> io::Result<()> {
        self.record_count += 1;
        self.last_key_offset = self.current_offset;

        self.write_preflen(&key)?;
        self.write_preflen(&value)?;

        if self.index.is_empty()
            || self.current_offset - self.last_block_offset >= SST_TARGET_BLOCK_SIZE
        {
            self.index.push(IndexRecord {
                key,
                offset: self.last_key_offset,
            });
            self.last_block_offset = self.last_key_offset;
        } else {
            self.mb_last_key = Some(key);
        }

        Ok(())
    }

    fn write_index_and_footer(mut self) -> io::Result<(SstMeta, SstIndex<K>)> {
        if self.last_block_offset != self.last_key_offset {
            self.index.push(IndexRecord {
                key: self.mb_last_key.take().unwrap(),
                offset: self.last_key_offset,
            });
        }

        let index_offset = self.current_offset;

        let index = std::mem::take(&mut self.index);
        for entry in index.iter() {
            self.write_preflen(&entry.key)?;
            self.write_all(&entry.offset.to_le_bytes())?;
        }

        let footer_offset = self.current_offset;

        self.write_all(SST_MAGIC_FOOTER)?;
        self.write_all(&index_offset.to_le_bytes())?;
        self.write_all(&self.record_count.to_le_bytes())?;

        let crc = self.crc.finalize();
        self.inner.write_all(&crc.to_le_bytes())?;
        self.inner.flush()?;

        let meta = SstMeta {
            index_offset,
            footer_offset,
            record_count: self.record_count,
            crc,
        };
        Ok((meta, index))
    }

    fn write_preflen(&mut self, value: &impl Encode) -> io::Result<()> {
        let len = u32::try_from(value.encoded_len()).map_err(|_| io::ErrorKind::InvalidInput)?;
        self.write_all(&len.to_le_bytes())?;
        let start = self.current_offset;
        value.encode(&mut *self)?;
        if self.current_offset - start != u64::from(len) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "encoded length differs from encoded_len()",
            ));
        }
        Ok(())
    }
}

impl<W: Write, K> Write for SstWriter<W, K> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.crc.update(&buf[..n]);
        self.current_offset += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}
