use super::*;
use sst::SstBuilder;
use std::sync::atomic::{AtomicUsize, Ordering};

fn table<V: Encode>(records: impl IntoIterator<Item = (&'static str, V)>) -> SstHandle<Vec<u8>> {
    static NEXT_ID: AtomicUsize = AtomicUsize::new(0);
    let path = std::env::temp_dir().join(format!(
        "lsm-test-{}-{}",
        std::process::id(),
        NEXT_ID.fetch_add(1, Ordering::Relaxed)
    ));
    let mut builder = SstBuilder::new();
    for (key, value) in records {
        builder.add(key.as_bytes().to_vec(), value);
    }
    let table = builder.build_into_file(&path).unwrap();
    std::fs::remove_file(path).unwrap();
    table
}

fn tree(tables: Vec<SstHandle<Vec<u8>>>) -> LsmTree {
    LsmTree {
        state: RwLock::new(LsmState {
            index: Arc::new(LsmIndex { tables }),
            edem: HashMap::new(),
            frozen_edem: HashMap::new(),
        }),
    }
}

#[test]
fn empty_values_and_tombstones_both_shadow_older_records() {
    let newer = table([
        ("a", LsmValue::Some(vec![])),
        ("c", LsmValue::Tombstone),
        ("e", LsmValue::Some(vec![0, 0xff])),
    ]);
    assert_eq!(newer.get::<Vec<u8>>("a").unwrap(), Some(vec![1]));
    assert_eq!(newer.get::<Vec<u8>>("c").unwrap(), Some(vec![0]));

    let older = table([("a", [1, 4]), ("b", [1, 5]), ("c", [1, 6])]);
    let tree = tree(vec![newer, older]);
    assert_eq!(tree.get("a").unwrap(), Some(vec![]));
    assert_eq!(tree.get("b").unwrap(), Some(vec![5]));
    assert_eq!(tree.get("c").unwrap(), None);
    assert_eq!(tree.get("d").unwrap(), None);
    assert_eq!(tree.get("e").unwrap(), Some(vec![0, 0xff]));
}

#[test]
fn malformed_values_return_errors_instead_of_exposing_older_records() {
    let bad = table([("a", vec![]), ("b", vec![0, 1]), ("c", vec![2])]);
    let older = table([("a", [1, 4]), ("b", [1, 5]), ("c", [1, 6])]);
    let tree = tree(vec![bad, older]);
    for key in ["a", "b", "c"] {
        assert_eq!(
            tree.get(key).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    tree.insert(b"a".to_vec(), vec![7]);
    assert_eq!(tree.get("a").unwrap(), Some(vec![7]));
    tree.remove(b"a".to_vec());
    assert_eq!(tree.get("a").unwrap(), None);
}
