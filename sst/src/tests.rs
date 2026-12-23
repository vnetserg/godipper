use super::*;
use std::{
    fs,
    sync::atomic::{AtomicUsize, Ordering},
};

fn with_temp_file<T>(create: impl FnOnce(&Path) -> T) -> T {
    static NEXT_ID: AtomicUsize = AtomicUsize::new(0);
    let path = std::env::temp_dir().join(format!(
        "sst-test-{}-{}",
        std::process::id(),
        NEXT_ID.fetch_add(1, Ordering::Relaxed)
    ));
    let result = create(&path);
    fs::remove_file(path).unwrap();
    result
}

fn open_bytes(bytes: &[u8]) -> io::Result<SstHandle<Vec<u8>>> {
    with_temp_file(|path| {
        File::create_new(path).unwrap().write_all(bytes).unwrap();
        SstHandle::open(path)
    })
}

fn reopen_table<K: AsRef<[u8]>, V: Encode>(builder: SstBuilder<K, V>) -> SstHandle<Vec<u8>> {
    with_temp_file(|path| {
        builder.build_into_file(path).unwrap();
        SstHandle::open(path).unwrap()
    })
}

fn assert_empty_table<K: AsRef<[u8]>>(table: SstHandle<K>) {
    assert_eq!(table.record_count(), 0);
    assert_eq!(table.range_inclusive(), None);
    assert_eq!(table.get::<Vec<u8>>("").unwrap(), None);
    assert_eq!(table.get::<Vec<u8>>("missing").unwrap(), None);
    table.for_each(|_, _| panic!("unexpected record")).unwrap();
}

fn scan_records<K: AsRef<[u8]>>(table: &SstHandle<K>) -> Vec<(Vec<u8>, Vec<u8>)> {
    let mut records = Vec::new();
    table
        .for_each(|key, value| records.push((key.to_vec(), value.to_vec())))
        .unwrap();
    records
}

#[derive(Debug, PartialEq)]
struct Pair(u8, u8);

impl Encode for Pair {
    fn encoded_len(&self) -> usize {
        2
    }

    fn encode(&self, mut writer: impl Write) -> io::Result<()> {
        writer.write_all(&[self.0])?;
        writer.write_all(&[self.1])
    }
}

impl Decode for Pair {
    type Error = std::array::TryFromSliceError;

    fn decode(bytes: &[u8]) -> Result<Self, Self::Error> {
        let [a, b] = <[u8; 2]>::try_from(bytes)?;
        Ok(Self(a, b))
    }
}

#[test]
fn byte_vectors_decode_infallibly() {
    let decoded: Result<_, std::convert::Infallible> = Vec::<u8>::decode(b"\0\xff");
    assert_eq!(decoded, Ok(vec![0, 0xff]));
}

#[test]
fn custom_values_round_trip_as_typed_values_or_raw_bytes() {
    let mut builder = SstBuilder::new();
    builder.add("b", Pair(1, 2));
    builder.add("a", Pair(0xff, 0));
    builder.add("b", Pair(3, 4));
    let table = reopen_table(builder);

    assert_eq!(table.get("b").unwrap(), Some(Pair(3, 4)));
    assert_eq!(table.get::<Vec<u8>>("a").unwrap(), Some(vec![0xff, 0]));
    assert_eq!(
        scan_records(&table),
        vec![(b"a".to_vec(), vec![0xff, 0]), (b"b".to_vec(), vec![3, 4])]
    );
}

#[test]
fn lookup_decodes_only_the_matching_record() {
    let mut bytes = Vec::new();
    let mut builder = SstSortedBuilder::open(&mut bytes).unwrap();
    builder.append("a", [1]).unwrap();
    builder.append("b", Pair(2, 3)).unwrap();
    builder.append("d", []).unwrap();
    builder.finalize().unwrap();
    let table = open_bytes(&bytes).unwrap();

    assert_eq!(
        table.get::<Pair>("a").unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    assert_eq!(table.get::<Pair>("b").unwrap(), Some(Pair(2, 3)));
    assert_eq!(table.get::<Pair>("c").unwrap(), None);
}

#[test]
fn builder_rejects_incorrect_encoded_lengths() {
    struct WrongLength(usize);

    impl Encode for WrongLength {
        fn encoded_len(&self) -> usize {
            self.0
        }

        fn encode(&self, mut writer: impl Write) -> io::Result<()> {
            writer.write_all(&[1])
        }
    }

    for len in [0, 2, usize::MAX] {
        let mut builder = SstBuilder::new();
        builder.add("a", WrongLength(len));
        let error = builder.build_into(io::sink()).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "length {len}");
    }
}

#[test]
fn failed_encoding_prevents_finalizing_a_partial_record() {
    struct FailsMidway;

    impl Encode for FailsMidway {
        fn encoded_len(&self) -> usize {
            2
        }

        fn encode(&self, mut writer: impl Write) -> io::Result<()> {
            writer.write_all(&[1])?;
            Err(io::ErrorKind::BrokenPipe.into())
        }
    }

    let mut builder = SstSortedBuilder::open(io::sink()).unwrap();
    builder.append("a", "ok").unwrap();
    let error = builder.append("b", FailsMidway).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    assert!(builder.append("c", "later").is_err());
    assert!(builder.finalize().is_err());
}

#[test]
fn truncated_length_prefix_only_counts_and_checksums_accepted_bytes() {
    let mut output = [0; 2];
    let mut writer = SstWriter::<_, &str>::new(output.as_mut_slice());
    // Even an empty value needs all four bytes of its length prefix.
    let error = writer.write_preflen(&"").unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::WriteZero);
    assert_eq!(writer.current_offset, 2);
    assert_eq!(writer.crc.finalize(), crc32fast::hash(&[0, 0]));
}

#[test]
fn build_into_file_returns_a_readable_empty_table() {
    let builder = SstBuilder::<&str, &str>::new();
    let table = with_temp_file(|path| builder.build_into_file(path).unwrap());
    assert_empty_table(table);
}

#[test]
fn build_into_file_returns_a_searchable_table_with_borrowed_keys() {
    let mut builder = SstBuilder::new();
    builder.add("z", "last");
    builder.add("a", "old");
    builder.add("m", "middle");
    builder.add("a", "first");
    let table: SstHandle<&str> = with_temp_file(|path| builder.build_into_file(path).unwrap());

    assert_eq!(table.record_count(), 3);
    assert_eq!(table.range_inclusive(), Some((&b"a"[..], &b"z"[..])));
    assert_eq!(table.get("a").unwrap(), Some(b"first".to_vec()));
    assert_eq!(table.get("m").unwrap(), Some(b"middle".to_vec()));
    assert_eq!(table.get::<Vec<u8>>("n").unwrap(), None);
    assert_eq!(table.get("z").unwrap(), Some(b"last".to_vec()));
}

#[test]
fn build_into_file_and_open_scan_the_same_records_across_blocks() {
    let mut builder = SstBuilder::new();
    builder.add([3], vec![30]);
    builder.add([1], vec![10; 4096]);
    builder.add([2], vec![20; 4096]);
    let (built, reopened) = with_temp_file(|path| {
        let built = builder.build_into_file(path).unwrap();
        (built, SstHandle::open(path).unwrap())
    });

    let records = scan_records(&built);
    assert_eq!(records.len(), 3);
    assert_eq!(records, scan_records(&reopened));
}

#[test]
fn empty_table_has_no_matches() {
    let mut bytes = Vec::new();
    SstBuilder::<&str, &str>::new()
        .build_into(&mut bytes)
        .unwrap();
    assert_empty_table(open_bytes(&bytes).unwrap());
}

#[test]
fn single_record_is_both_ends_of_the_range() {
    let mut builder = SstBuilder::new();
    builder.add("key", "value");
    let table = reopen_table(builder);

    assert_eq!(table.record_count(), 1);
    assert_eq!(table.range_inclusive(), Some((&b"key"[..], &b"key"[..])));
}

#[test]
fn sorted_table_includes_the_last_key_when_it_starts_a_new_block() {
    let mut bytes = Vec::new();
    let mut builder = SstSortedBuilder::open(&mut bytes).unwrap();
    builder.append("a", "").unwrap();
    builder.append("b", "").unwrap();
    builder.append("c", vec![0; 4096]).unwrap();
    builder.finalize().unwrap();
    let table = open_bytes(&bytes).unwrap();

    assert_eq!(table.record_count(), 3);
    assert_eq!(table.range_inclusive(), Some((&b"a"[..], &b"c"[..])));
}

#[test]
fn scan_visits_all_records_in_key_order_across_blocks() {
    let mut builder = SstBuilder::new();
    builder.add("z", vec![3]);
    builder.add("", vec![1; 8192]);
    builder.add("a", vec![]);
    let table = reopen_table(builder);

    assert_eq!(
        scan_records(&table),
        vec![
            (vec![], vec![1; 8192]),
            (b"a".to_vec(), vec![]),
            (b"z".to_vec(), vec![3]),
        ]
    );
}

#[test]
fn unsorted_binary_records_round_trip() {
    let mut builder = SstBuilder::<&[u8], &[u8]>::new();
    builder.add(b"\xff", b"");
    builder.add(b"ab\0", b"\0\xfe");
    builder.add(b"", b"empty key");
    builder.add(b"ab", b"prefix");
    let table = reopen_table(builder);

    assert_eq!(table.record_count(), 4);
    assert_eq!(table.range_inclusive(), Some((&b""[..], &b"\xff"[..])));
    assert_eq!(table.get(b"ab").unwrap(), Some(b"prefix".to_vec()));
    assert_eq!(table.get(b"").unwrap(), Some(b"empty key".to_vec()));
    assert_eq!(table.get(b"\xff").unwrap(), Some(Vec::new()));
    assert_eq!(table.get(b"ab\0").unwrap(), Some(vec![0, 0xfe]));
    assert_eq!(table.get::<Vec<u8>>(b"a").unwrap(), None);
    assert_eq!(table.get::<Vec<u8>>(b"\xff\0").unwrap(), None);
}

#[test]
fn lookups_stay_in_the_selected_block() {
    let mut builder = SstBuilder::new();
    builder.add("d", vec![4; 8192]);
    builder.add("b", vec![2; 4087]); // Two lengths and a one-byte key fill 4096 bytes.
    builder.add("f", vec![6]);
    builder.add("c", vec![3]);
    let table = reopen_table(builder);

    let start = SST_MAGIC_HEADER.len() as u64;
    assert_eq!(table.find_block(b"b"), Some((start, start + 4096)));
    assert_eq!(table.get::<Vec<u8>>("a").unwrap(), None);
    assert_eq!(table.get("b").unwrap(), Some(vec![2; 4087]));
    assert_eq!(table.get::<Vec<u8>>("bb").unwrap(), None);
    assert_eq!(table.get("c").unwrap(), Some(vec![3]));
    assert_eq!(table.get("d").unwrap(), Some(vec![4; 8192]));
    assert_eq!(table.get::<Vec<u8>>("e").unwrap(), None);
    assert_eq!(table.get("f").unwrap(), Some(vec![6]));
    assert_eq!(table.get::<Vec<u8>>("g").unwrap(), None);
}

#[test]
fn repeated_keys_return_the_last_value_added() {
    let mut builder = SstBuilder::new();
    builder.add("a", vec![1]);
    builder.add("b", vec![2; 4096]);
    builder.add("a", vec![3]);
    builder.add("b", vec![4; 4096]);
    builder.add("b", vec![5]);
    let table = reopen_table(builder);

    assert_eq!(table.record_count(), 2);
    assert_eq!(table.get("a").unwrap(), Some(vec![3]));
    assert_eq!(table.get("b").unwrap(), Some(vec![5]));
}

#[test]
fn many_blocks_round_trip_across_checksum_chunks() {
    let mut builder = SstBuilder::new();
    for i in (0..1000u16).rev() {
        builder.add((2 * i).to_be_bytes(), vec![i as u8; 100]);
    }
    let table = reopen_table(builder);
    for i in 0..1000u16 {
        assert_eq!(
            table.get((2 * i).to_be_bytes()).unwrap(),
            Some(vec![i as u8; 100])
        );
        assert_eq!(
            table.get::<Vec<u8>>((2 * i + 1).to_be_bytes()).unwrap(),
            None
        );
    }
}

#[test]
fn open_rejects_truncation_and_corruption() {
    let mut builder = SstBuilder::new();
    builder.add("k", "v");
    let mut bytes = Vec::new();
    builder.build_into(&mut bytes).unwrap();

    for len in [0, 1, bytes.len() - 1] {
        assert_eq!(
            open_bytes(&bytes[..len]).err().unwrap().kind(),
            io::ErrorKind::InvalidData
        );
    }

    // Flip a bit in the header, value, index, footer magic, record count, and checksum.
    let value = SST_MAGIC_HEADER.len() + 4 + 1 + 4;
    let index = value + 1;
    let record_count = bytes.len() - 4 - 8;
    let footer = record_count - 8 - SST_MAGIC_FOOTER.len();
    for pos in [0, value, index, footer, record_count, bytes.len() - 1] {
        bytes[pos] ^= 1;
        assert_eq!(
            open_bytes(&bytes).err().unwrap().kind(),
            io::ErrorKind::InvalidData
        );
        bytes[pos] ^= 1;
    }
}

fn update_checksum(bytes: &mut [u8]) {
    let (body, checksum) = bytes.split_at_mut(bytes.len() - 4);
    checksum.copy_from_slice(&crc32fast::hash(body).to_le_bytes());
}

#[test]
fn open_rejects_invalid_index_entries_even_with_a_valid_checksum() {
    let mut builder = SstBuilder::new();
    builder.add("a", vec![0; 4087]);
    builder.add("b", vec![]);
    let mut bytes = Vec::new();
    builder.build_into(&mut bytes).unwrap();

    // Two blocks of 4096 and 9 bytes, then two 13-byte index entries.
    let first = SST_MAGIC_HEADER.len() + 4096 + 9;
    let second = first + 13;
    for (pos, replacement) in [
        (first, 0xff),       // key length exceeds the index
        (first + 5, 17),     // skips the first byte of data
        (second + 4, 0),     // keys are out of order
        (second + 6, 0),     // repeats the first offset
        (second + 12, 0xff), // offset beyond the data section
    ] {
        let mut bad = bytes.clone();
        bad[pos] = replacement;
        update_checksum(&mut bad);
        assert_eq!(
            open_bytes(&bad).err().unwrap().kind(),
            io::ErrorKind::InvalidData,
            "modified byte {pos}"
        );
    }
}

#[test]
fn record_lengths_cannot_cross_the_block_boundary() {
    let mut builder = SstBuilder::new();
    builder.add("a", vec![0; 4087]);
    builder.add("b", vec![1]);
    let mut bytes = Vec::new();
    builder.build_into(&mut bytes).unwrap();
    let value_len = SST_MAGIC_HEADER.len() + 5;
    bytes[value_len..value_len + 4].copy_from_slice(&4088u32.to_le_bytes());
    update_checksum(&mut bytes);

    let result = open_bytes(&bytes).and_then(|table| table.get::<Vec<u8>>("a"));
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidData);

    let scan = open_bytes(&bytes).and_then(|table| table.for_each(|_, _| {}));
    assert_eq!(scan.unwrap_err().kind(), io::ErrorKind::InvalidData);
}

#[test]
fn build_into_propagates_buffered_write_errors() {
    let mut output = [0; 1];
    let writer = BufWriter::new(output.as_mut_slice());
    let result = SstBuilder::<&str, &str>::new().build_into(writer);
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::WriteZero);
}
