#![forbid(unsafe_code)]

use crate::domain::{MapId, MapKey, MapSegment};
use rustc_hash::FxHashMap;
use slotmap::SlotMap;

#[derive(Debug, Default)]
pub struct MapStore {
    maps: SlotMap<MapId, MapSegment>,
    by_key: FxHashMap<MapKey, MapId>,
}

impl MapStore {
    pub fn ensure(&mut self, segment: MapSegment) -> MapId {
        self.ensure_with_flag(segment).0
    }

    pub fn ensure_with_flag(&mut self, segment: MapSegment) -> (MapId, bool) {
        let key = segment.key();
        if let Some(id) = self.by_key.get(&key).copied() {
            // Refresh the freshness on re-observation. This used to return early here, so
            // `update_time` stayed frozen at the first-observation time and, despite its
            // name, was not "the last time it was seen". Without freshness a map cannot
            // signal that it has gone stale, and there is nothing to base forgetting on.
            if let Some(existing) = self.maps.get_mut(id) {
                existing.update_time = segment.update_time;
            }
            return (id, false);
        }
        let id = self.maps.insert(segment);
        self.by_key.insert(key, id);
        (id, true)
    }

    pub fn get(&self, id: MapId) -> Option<&MapSegment> {
        self.maps.get(id)
    }

    /// Marks a map as seen at `time` (its `update_time`). False if it is no longer stored.
    /// Only the freshness can change here; the key fields stay as indexed.
    pub fn touch(&mut self, id: MapId, time: u64) -> bool {
        match self.maps.get_mut(id) {
            Some(map) => {
                map.update_time = time;
                true
            }
            None => false,
        }
    }

    pub fn id_by_key(&self, key: &MapKey) -> Option<MapId> {
        self.by_key.get(key).copied()
    }

    pub fn remove(&mut self, id: MapId) -> bool {
        if let Some(segment) = self.maps.remove(id) {
            self.by_key.remove(&segment.key());
            true
        } else {
            false
        }
    }

    /// Number of entries, without walking them.
    pub fn len(&self) -> usize {
        self.maps.len()
    }

    pub fn is_empty(&self) -> bool {
        self.maps.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = (MapId, &MapSegment)> {
        self.maps.iter()
    }
}
