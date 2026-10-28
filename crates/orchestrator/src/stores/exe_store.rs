#![forbid(unsafe_code)]

use crate::domain::{Exe, ExeId, ExeKey};
use rustc_hash::FxHashMap;
use slotmap::SlotMap;

#[derive(Debug, Default)]
pub struct ExeStore {
    exes: SlotMap<ExeId, Exe>,
    by_key: FxHashMap<ExeKey, ExeId>,
}

impl ExeStore {
    pub fn ensure(&mut self, key: ExeKey) -> ExeId {
        if let Some(id) = self.by_key.get(&key) {
            return *id;
        }
        let exe = Exe::new(key.clone());
        let id = self.exes.insert(exe);
        self.by_key.insert(key, id);
        id
    }

    pub fn get(&self, id: ExeId) -> Option<&Exe> {
        self.exes.get(id)
    }

    pub fn get_mut(&mut self, id: ExeId) -> Option<&mut Exe> {
        self.exes.get_mut(id)
    }

    pub fn id_by_key(&self, key: &ExeKey) -> Option<ExeId> {
        self.by_key.get(key).copied()
    }

    /// Remove an exe from the model.
    ///
    /// `ExeId` is a versioned slotmap key, so looking up a stale id after removal
    /// returns `None`. Even if the slot is reused, it is never mistaken for another exe.
    pub fn remove(&mut self, id: ExeId) -> bool {
        if let Some(exe) = self.exes.remove(id) {
            self.by_key.remove(&exe.key);
            true
        } else {
            false
        }
    }

    /// Number of entries, without walking them.
    pub fn len(&self) -> usize {
        self.exes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.exes.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = (ExeId, &Exe)> {
        self.exes.iter()
    }

    pub fn keys(&self) -> impl Iterator<Item = &ExeKey> {
        self.by_key.keys()
    }
}
