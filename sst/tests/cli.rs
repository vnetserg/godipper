use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

use sst::{SstBuilder, SstHandle};

fn temp_path() -> PathBuf {
    std::env::temp_dir().join(format!("sst-cli-{}.sst", fastrand::u64(..)))
}

fn generate(path: &Path, key_size: &str, count: &str) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_gensst"));
    cmd.args([
        "--key-size",
        key_size,
        "--value-size",
        "64-65",
        "--record-count",
        count,
    ])
    .arg("--output")
    .arg(path);
    cmd
}

#[test]
fn generates_the_requested_number_of_distinct_records_despite_collisions() {
    let path = temp_path();
    let output = generate(&path, "1-2", "1k").output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let table = SstHandle::open(&path).unwrap();
    fs::remove_file(path).unwrap();

    let mut keys = HashSet::new();
    let mut key_sizes = HashSet::new();
    let mut value_sizes = HashSet::new();
    table
        .for_each(|key, value| {
            assert!(keys.insert(key.to_vec()));
            key_sizes.insert(key.len());
            value_sizes.insert(value.len());
        })
        .unwrap();
    assert_eq!(keys.len(), 1000);
    assert_eq!(key_sizes, HashSet::from([1, 2]));
    assert_eq!(value_sizes, HashSet::from([64, 65]));
}

#[test]
fn rejects_invalid_ranges_and_impossible_record_counts() {
    let path = temp_path();
    for (size, count) in [
        ("12-8", "1"),
        ("1-1", "257"),
        ("8-12", "18446744073709551615k"),
    ] {
        let output = generate(&path, size, count).output().unwrap();
        assert!(!output.status.success(), "{output:?}");
        assert!(!path.exists());
    }
}

fn generate_batched(key_size: &str, count: &str, batch: &str) -> SstHandle<Vec<u8>> {
    let path = temp_path();
    let output = generate(&path, key_size, count)
        .args(["--batch-size", batch])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let table = SstHandle::open(&path).unwrap();
    fs::remove_file(path).unwrap();
    table
}

#[test]
fn each_batch_samples_its_own_key_interval() {
    let table = generate_batched("1", "128", "32");
    let mut keys = Vec::new();
    table.for_each(|key, _| keys.push(key[0])).unwrap();
    assert_eq!(keys.len(), 128);
    assert!(keys.windows(2).all(|pair| pair[0] < pair[1]));
    for (i, key) in keys.iter().enumerate() {
        assert_eq!(usize::from(*key) / 64, i / 32);
    }
}

#[test]
fn batches_preserve_order_and_lengths_across_the_last_partial_batch() {
    let table = generate_batched("8-12", "2501", "1k");
    let mut previous = Vec::new();
    let mut count = 0;
    table
        .for_each(|key, value| {
            assert!(previous.as_slice() < key);
            assert!((8..=12).contains(&key.len()));
            assert!((64..=65).contains(&value.len()));
            previous = key.to_vec();
            count += 1;
        })
        .unwrap();
    assert_eq!(count, 2501);
}

#[test]
fn batches_can_use_every_key_in_a_variable_length_space() {
    let table = generate_batched("0-1", "257", "100");
    let mut keys = Vec::new();
    table.for_each(|key, _| keys.push(key.to_vec())).unwrap();
    assert_eq!(keys.len(), 257);
    assert!(keys[0].is_empty());
    for (i, key) in keys[1..].iter().enumerate() {
        assert_eq!(key, &[i as u8]);
    }
}

#[test]
fn zero_records_still_produce_a_valid_sst() {
    let table = generate_batched("8", "0", "1");
    table.for_each(|_, _| panic!("unexpected record")).unwrap();
}

#[test]
fn rejects_zero_batch_size_before_creating_the_file() {
    let path = temp_path();
    let output = generate(&path, "8", "1")
        .args(["--batch-size", "0"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(!path.exists());
}

fn benchmark(path: &Path, count: &str, rate: &str) -> Output {
    Command::new(env!("CARGO_BIN_EXE_benchsst"))
        .arg("--input")
        .arg(path)
        .args(["--lookup-count", count, "--hit-rate", rate])
        .output()
        .unwrap()
}

#[test]
fn benchmark_can_sample_the_same_key_many_times() {
    let path = temp_path();
    let mut builder = SstBuilder::new();
    builder.add("a", "value");
    builder.build_into_file(&path).unwrap();
    let output = benchmark(&path, "1k", "0.5");
    fs::remove_file(path).unwrap();
    assert!(output.status.success(), "{output:?}");
    let report = String::from_utf8(output.stdout).unwrap();
    assert!(report.contains("500 hits, 500 misses"), "{report}");
    assert!(report.contains("lookups/s"), "{report}");
}

#[test]
fn empty_table_only_allows_misses() {
    let path = temp_path();
    SstBuilder::<&str, &str>::new()
        .build_into_file(&path)
        .unwrap();
    let misses = benchmark(&path, "10", "0");
    let hits = benchmark(&path, "10", "1");
    fs::remove_file(path).unwrap();
    assert!(misses.status.success(), "{misses:?}");
    assert!(
        String::from_utf8(misses.stdout)
            .unwrap()
            .contains("0 hits, 10 misses")
    );
    assert!(!hits.status.success());
}

#[test]
fn rejects_invalid_lookup_counts_and_hit_rates() {
    let path = temp_path();
    let mut builder = SstBuilder::new();
    builder.add("a", "");
    builder.build_into_file(&path).unwrap();
    for (count, rate) in [("0", "0.5"), ("1", "1.1"), ("1", "NaN")] {
        let output = benchmark(&path, count, rate);
        assert!(!output.status.success(), "{output:?}");
    }
    fs::remove_file(path).unwrap();
}
