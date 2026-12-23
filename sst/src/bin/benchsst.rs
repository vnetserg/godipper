use std::{error::Error, hint::black_box, path::PathBuf, time::Instant};

use clap::Parser;
use sst::SstHandle;

mod common;

/// Time point lookups in an SST, excluding workload preparation.
#[derive(Parser)]
struct Args {
    /// SST file to read.
    #[arg(long)]
    input: PathBuf,

    /// Number of lookups (k = thousand, m = million, g = billion).
    #[arg(long, value_parser = common::parse_count)]
    lookup_count: usize,

    /// Fraction of lookups sampled from the table with replacement (0 to 1).
    /// The hit count is rounded to the nearest whole lookup.
    /// Random eight-byte keys are assumed to miss.
    #[arg(long)]
    hit_rate: f64,
}

fn prepare_lookups(
    table: &SstHandle<Vec<u8>>,
    count: usize,
    hit_count: usize,
) -> Result<Vec<Vec<u8>>, Box<dyn Error>> {
    let mut keys = Vec::new();
    keys.try_reserve_exact(count)?;
    if hit_count > 0 {
        if table.record_count() == 0 {
            return Err("cannot sample hits from an empty SST".into());
        }

        // Sample with replacement, then collect all selected keys in one forward scan.
        let mut indices: Vec<_> = (0..hit_count)
            .map(|_| fastrand::usize(..table.record_count() as usize))
            .collect();
        indices.sort_unstable();
        let mut selected = indices.into_iter().peekable();
        let mut index = 0;
        table.for_each(|key, _| {
            while selected.next_if_eq(&index).is_some() {
                keys.push(key.to_vec());
            }
            index += 1;
        })?;
    }

    keys.resize_with(count, || fastrand::u64(..).to_le_bytes().to_vec());
    fastrand::shuffle(&mut keys);
    Ok(keys)
}

fn main() -> Result<(), Box<dyn Error>> {
    let args = Args::parse();
    if args.lookup_count == 0 {
        return Err("--lookup-count must be positive".into());
    }
    if !(0.0..=1.0).contains(&args.hit_rate) {
        return Err("--hit-rate must be between 0 and 1".into());
    }

    let table = SstHandle::open(&args.input)?;
    let hit_count = (args.lookup_count as f64 * args.hit_rate).round() as usize;
    let keys = prepare_lookups(&table, args.lookup_count, hit_count)?;

    let mut hits = 0usize;
    let start = Instant::now();
    for key in &keys {
        if black_box(table.get::<Vec<u8>>(key)?).is_some() {
            hits += 1;
        }
    }
    let elapsed = start.elapsed();

    let misses = keys.len() - hits;
    let seconds = elapsed.as_secs_f64();
    println!("{} lookups, {hits} hits, {misses} misses", keys.len());
    println!(
        "{elapsed:.3?} elapsed, {:.1} ns/lookup, {:.0} lookups/s",
        seconds * 1e9 / keys.len() as f64,
        keys.len() as f64 / seconds
    );
    Ok(())
}
