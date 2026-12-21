use std::{collections::BTreeSet, error::Error, fs::File, ops::RangeInclusive, path::PathBuf};

use clap::Parser;
use sst::SstSortedBuilder;

mod common;

/// Generate an SST with distinct random binary keys and random values.
#[derive(Parser)]
struct Args {
    /// Key length in bytes, either N or inclusive MIN-MAX.
    #[arg(long, value_parser = parse_size)]
    key_size: RangeInclusive<u32>,

    /// Value length in bytes, either N or inclusive MIN-MAX.
    #[arg(long, value_parser = parse_size)]
    value_size: RangeInclusive<u32>,

    /// Number of records (k = thousand, m = million, g = billion).
    #[arg(long, value_parser = common::parse_count)]
    record_count: usize,

    /// Maximum records to sort in memory at once (k = thousand, m = million, g = billion).
    /// Defaults to one batch.
    /// The SST builder also keeps the sparse block index in memory.
    #[arg(long, value_parser = common::parse_count)]
    batch_size: Option<usize>,

    /// New SST file to create.
    #[arg(long)]
    output: PathBuf,
}

fn parse_size(input: &str) -> Result<RangeInclusive<u32>, &'static str> {
    let (min, max) = input.split_once('-').unwrap_or((input, input));
    let min = min.parse().map_err(|_| "invalid minimum size")?;
    let max = max.parse().map_err(|_| "invalid maximum size")?;
    if min > max {
        return Err("minimum size must not exceed maximum size");
    }
    Ok(min..=max)
}

fn random_bytes(sizes: &RangeInclusive<u32>) -> Vec<u8> {
    let mut bytes = vec![0; fastrand::u32(sizes.clone()) as usize];
    fastrand::fill(&mut bytes);
    bytes
}

// Eight bytes already distinguish more keys than a usize record count can request.
// Longer keys share their prefix's interval and get an independent random suffix.
const PREFIX_LEN: usize = size_of::<u64>();
type Boundary = [u128; PREFIX_LEN + 1];

// For each prefix length, count how many prefixes precede this batch boundary.
// For example, with 1-2 byte keys, each first byte starts a group of 257 keys.
// The byte itself comes first, followed by its 256 extensions.
// Splitting in proportion to the records written leaves room for a partial last
// batch even when every possible key is needed.
fn boundary(capacity: u128, written: usize, total: usize) -> Boundary {
    let (written, total) = (written as u128, total as u128);
    // floor(capacity * written / total), without overflowing the product.
    let mut rank = (capacity / total) * written + (capacity % total) * written / total;
    let mut limits = Boundary::default();
    let mut prefix = 0;
    let mut subtree = capacity;
    for limit in &mut limits {
        // The remainder counts the prefix itself, if its length is allowed.
        // The quotient is the size of each of the 256 child subtrees.
        if subtree % 256 == 1 {
            *limit = prefix + u128::from(rank > 0);
            rank = rank.saturating_sub(1);
        }
        subtree /= 256;
        if subtree == 0 {
            break;
        }
        prefix = prefix * 256 + rank / subtree;
        rank %= subtree;
    }
    limits
}

fn random_key(sizes: &RangeInclusive<u32>, lower: &Boundary, upper: &Boundary) -> Vec<u8> {
    loop {
        let len = fastrand::u32(sizes.clone()) as usize;
        let n = len.min(PREFIX_LEN);
        if lower[n] == upper[n] {
            continue; // This interval contains no keys of this length.
        }
        let prefix = fastrand::u128(lower[n]..upper[n]) as u64;
        let mut key = vec![0; len];
        key[..n].copy_from_slice(&prefix.to_be_bytes()[PREFIX_LEN - n..]);
        fastrand::fill(&mut key[n..]);
        return key;
    }
}

fn main() -> Result<(), Box<dyn Error>> {
    let args = Args::parse();
    let batch_size = args.batch_size.unwrap_or(args.record_count.max(1));
    if batch_size == 0 {
        return Err("--batch-size must be positive".into());
    }

    let min = (*args.key_size.start()).min(PREFIX_LEN as u32);
    let max = (*args.key_size.end()).min(PREFIX_LEN as u32);
    let capacity = (min..=max).map(|len| 256u128.pow(len)).sum();
    if capacity < args.record_count as u128 {
        return Err(format!("the requested key sizes allow only {capacity} distinct keys").into());
    }

    let mut builder = SstSortedBuilder::<File, _>::open_file(&args.output)?;
    let mut lower = Boundary::default();
    for start in (0..args.record_count).step_by(batch_size) {
        let count = batch_size.min(args.record_count - start);
        let upper = boundary(capacity, start + count, args.record_count);
        let mut keys = BTreeSet::new();
        while keys.len() < count {
            keys.insert(random_key(&args.key_size, &lower, &upper));
        }
        for key in keys {
            builder.append(key, random_bytes(&args.value_size))?;
        }
        lower = upper;
    }
    builder.finalize()?;
    Ok(())
}
