use std::{
    fs::File,
    io::{self, BufWriter, Write},
    os::unix::fs::FileExt,
    path::Path,
};

use crc32fast::Hasher as CrcHasher;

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

impl<K: AsRef<[u8]>, V: AsRef<[u8]>> SstBuilder<K, V> {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add(&mut self, key: K, value: V) {
        self.records.push(Record { key, value });
    }

    pub fn build_into(mut self, writer: impl Write) -> io::Result<()> {
        self.records
            .sort_unstable_by(|l, r| l.key.as_ref().cmp(r.key.as_ref()));

        let mut writer = SstWriter::new(writer);
        writer.write_header()?;
        for record in self.records {
            writer.write_record(record.key, record.value.as_ref())?;
        }
        writer.write_index_and_footer()
    }

    pub fn build_into_file(self, path: &Path) -> io::Result<()> {
        let writer = BufWriter::new(File::options().create_new(true).append(true).open(path)?);
        self.build_into(writer)
    }
}

struct IndexRecord<K> {
    key: K,
    offset: usize,
}

pub struct SstHandle {
    reader: SstReader,
    meta: SstMeta,
    index: Vec<IndexRecord<Vec<u8>>>,
}

impl SstHandle {
    pub fn open(path: &Path) -> io::Result<Self> {
        let file = File::open(path?);
        let mut reader = SstReader::new(file);

        reader.verify_header()?;

        let meta = reader.read_meta()?;
        let index = reader.read_index(meta.index_offset);

        Ok(Self {
            reader,
            meta,
            index,
        })
    }

    pub fn get(&mut self, key: impl AsRef<[u8]>) -> io::Result<Option<Vec<u8>>> {
        let Some((block_start, block_end)) = self.find_block(key.as_ref()) else {
            return Ok(None);
        };
        for mb_record in self.reader.iter_records_in_range(block_start, block_end) {
            let record = mb_record?;
            if record.key == key.as_ref() {
                return Ok(Some(record.value));
            }
        }
        Ok(None)
    }

    fn find_block(&self, key: &[u8]) -> Option<(usize, usize)> {
        let block_index = match self.index.binary_search_by(|v| v.key.cmp(key)) {
            Ok(i) => i,
            Err(0) => return None,
            Err(i) => i - 1,
        };
        let block_start = self.index[block_index].offset;
        let block_end = self
            .index
            .get(block_start + 1)
            .map(|r| r.offset)
            .unwrap_or(self.meta.index_offset);
        Some((block_start, block_end))
    }
}

struct SstMeta {
    index_offset: usize,
    crc: u32,
}

const SST_MAGIC_HEADER: &[u8] = b"\x42SSTGODEEPHEADER";
const SST_MAGIC_FOOTER: &[u8] = b"\x42SSTGODEEPFOOTER";
const SST_TARGET_BLOCK_SIZE: usize = 4096;

struct SstReader {
    file: File,
}

impl SstReader {
    fn new(file: File) -> Self {
        Self { file }
    }

    fn verify_header(&mut self) -> io::Result<()> {
        let mut buffer = [0u8; SST_MAGIC_HEADER.len()];
        self.file.read_exact_at(&mut buffer, 0);
        if &buffer != SST_MAGIC_HEADER {
            return Err(Self::data_error());
        }
        Ok(())
    }

    fn read_meta(&mut self) -> io::Result<SstMeta> {
        const FOOTER_LEN: usize = SST_MAGIC_FOOTER.len() + 8 + 4;

        let os_meta = self.file.metadata()?;
        let Some(sst_footer_offset) = (os_meta.len() as usize).checked_sub(FOOTER_LEN) else {
            return Err(Self::data_error());
        };

        let mut buffer = [0u8; FOOTER_LEN];
        self.file.read_exact_at(&mut buffer, sst_footer_offset)?;

        if &buffer[..SST_MAGIC_FOOTER.len()] != SST_MAGIC_FOOTER {
            return Err(Self::data_error());
        }
    }

    fn data_error() -> io::Error {
        io::Error::from(io::ErrorKind::InvalidData)
    }
}

struct SstWriter<W, K> {
    inner: W,
    crc: CrcHasher,
    index: Vec<IndexRecord<K>>,
    current_offset: usize,
    last_block_offset: usize,
}

impl<W: Write, K: AsRef<[u8]>> SstWriter<W, K> {
    fn new(writer: W) -> Self {
        Self {
            inner: writer,
            crc: CrcHasher::new(),
            index: Vec::new(),
            current_offset: 0,
            last_block_offset: 0,
        }
    }

    fn write_header(&mut self) -> io::Result<()> {
        self.write(SST_MAGIC_HEADER)
    }

    fn write_record(&mut self, key: K, value: &[u8]) -> io::Result<()> {
        let start_offset = self.current_offset;

        self.write_preflen(key.as_ref())?;
        self.write_preflen(value)?;

        if self.index.is_empty() || start_offset - self.last_block_offset >= SST_TARGET_BLOCK_SIZE {
            self.index.push(IndexRecord {
                key,
                offset: start_offset,
            });
            self.last_block_offset = start_offset;
        }

        Ok(())
    }

    fn write_index_and_footer(mut self) -> io::Result<()> {
        let index_offset = self.current_offset;

        for entry in std::mem::take(&mut self.index) {
            self.write_preflen(entry.key.as_ref())?;
            self.write(&entry.offset.to_le_bytes())?;
        }

        self.write(SST_MAGIC_FOOTER)?;
        self.write(&index_offset.to_le_bytes())?;
        self.inner.write_all(&self.crc.finalize().to_le_bytes())
    }

    fn write_preflen(&mut self, data: &[u8]) -> io::Result<()> {
        assert!(data.len() <= u32::MAX as usize);
        self.write(&(data.len() as u32).to_le_bytes())?;
        self.write(data.as_ref())
    }

    fn write(&mut self, data: &[u8]) -> io::Result<()> {
        self.crc.update(data);
        self.current_offset += data.len();
        self.inner.write_all(data)
    }
}
