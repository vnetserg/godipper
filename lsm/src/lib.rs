use std::{
    collections::HashMap,
    io::{self, Write},
    path::Path,
    sync::{Arc, RwLock},
};

use sst::{Decode, Encode, SstHandle};

#[cfg(test)]
mod tests;

enum LsmValue {
    Some(Vec<u8>),
    Tombstone,
}

impl Encode for LsmValue {
    fn encoded_len(&self) -> usize {
        match self {
            Self::Some(value) => 1 + value.len(),
            Self::Tombstone => 1,
        }
    }

    fn encode(&self, mut writer: impl Write) -> io::Result<()> {
        match self {
            Self::Some(value) => {
                writer.write_all(&[1])?;
                writer.write_all(value)
            }
            Self::Tombstone => writer.write_all(&[0]),
        }
    }
}

impl Decode for LsmValue {
    fn decode(bytes: &[u8]) -> Result<Self, ()> {
        match bytes {
            [1, value @ ..] => Ok(Self::Some(value.to_vec())),
            [0] => Ok(Self::Tombstone),
            _ => Err(()),
        }
    }
}

struct LsmIndex {
    // Newest first so a tombstone hides any older versions.
    tables: Vec<SstHandle<Vec<u8>>>,
}

impl LsmIndex {
    fn find_ssts(&self, key: &[u8]) -> impl Iterator<Item = &SstHandle<Vec<u8>>> {
        self.tables.iter().filter(move |table| {
            table
                .range_inclusive()
                .is_some_and(|(first, last)| first <= key && key <= last)
        })
    }
}

struct LsmState {
    index: Arc<LsmIndex>,
    edem: HashMap<Vec<u8>, LsmValue>,
    frozen_edem: HashMap<Vec<u8>, LsmValue>,
}

pub struct LsmTree {
    state: RwLock<LsmState>,
}

impl LsmTree {
    pub fn open(_dir: &Path) -> io::Result<Self> {
        unimplemented!()
    }

    pub fn insert(&self, key: Vec<u8>, value: Vec<u8>) {
        self.state
            .write()
            .unwrap()
            .edem
            .insert(key, LsmValue::Some(value));
    }

    pub fn remove(&self, key: Vec<u8>) {
        self.state
            .write()
            .unwrap()
            .edem
            .insert(key, LsmValue::Tombstone);
    }

    pub fn get(&self, key: impl AsRef<[u8]>) -> io::Result<Option<Vec<u8>>> {
        let key = key.as_ref();
        let index = {
            let state = self.state.read().unwrap();
            for edem in [&state.edem, &state.frozen_edem] {
                match edem.get(key) {
                    Some(LsmValue::Some(value)) => return Ok(Some(value.clone())),
                    Some(LsmValue::Tombstone) => return Ok(None),
                    None => (),
                }
            }
            state.index.clone()
        };

        for sst in index.find_ssts(key) {
            match sst.get::<LsmValue>(key)? {
                Some(LsmValue::Some(value)) => return Ok(Some(value)),
                Some(LsmValue::Tombstone) => return Ok(None),
                None => (),
            }
        }

        Ok(None)
    }
}
