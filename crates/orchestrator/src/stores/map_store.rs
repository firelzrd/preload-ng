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
            // 観測し直したら鮮度を更新する。ここで早期 return していたため
            // `update_time` は初回観測時刻のまま凍っており、名前に反して
            // 「最後に見た時刻」ではなかった。鮮度が無いと map は
            // 古くなったことを表明できず、忘却の判断材料が存在しない。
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

    pub fn iter(&self) -> impl Iterator<Item = (MapId, &MapSegment)> {
        self.maps.iter()
    }
}
