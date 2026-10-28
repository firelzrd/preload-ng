#![forbid(unsafe_code)]

use crate::domain::{ExeId, MapId};
use rustc_hash::{FxHashMap, FxHashSet};
use slotmap::Key;

/// Which exes use which maps, both ways, and the maps grouped by the set of exes that use
/// them.
///
/// A map's score depends only on the set of exes that use it (see
/// [`crate::prediction::derive_map_scores`]), and very few distinct sets exist: one
/// production state DB had 300,817 maps in 928 classes, 289,820 of them in one (the files
/// read by a recursive grep). Scoring classes instead of maps, and walking the members of a
/// class only when something needs them, takes the per-cycle cost from the number of maps to
/// the number of classes.
///
/// Every change to the relation goes through [`Self::attach`], [`Self::detach_map`] and
/// [`Self::remove_exe`], and each keeps the classes up to date for the maps it touches.
#[derive(Debug, Default)]
pub struct ExeMapIndex {
    exe_to_maps: FxHashMap<ExeId, FxHashSet<MapId>>,
    map_to_exes: FxHashMap<MapId, FxHashSet<ExeId>>,
    /// By class number; `None` is a free number.
    classes: Vec<Option<MapClass>>,
    class_by_exes: FxHashMap<Box<[ExeId]>, u32>,
    /// Class number and position within the class's member arrays.
    class_of_map: FxHashMap<MapId, (u32, u32)>,
    free_classes: Vec<u32>,
}

/// The maps used by exactly one set of exes.
#[derive(Debug)]
pub struct MapClass {
    /// The exes, sorted.
    pub exes: Box<[ExeId]>,
    /// Slot numbers of the exes (the index half of their slotmap keys), for dense lookups.
    /// A class never holds an exe that was removed, so these never point at a reused slot.
    pub exe_slots: Box<[u32]>,
    /// The maps, and beside them their lengths (struct of arrays), so that walking a class
    /// reads two contiguous arrays. The order is the order the maps joined, with a removal
    /// filling its hole from the end: deterministic for a given history, and stable from one
    /// cycle to the next unless members leave.
    pub members: Vec<MapId>,
    pub lengths: Vec<u64>,
}

/// The index half of a slotmap key: dense, below the slotmap's capacity, and reused only
/// after the key is removed.
pub fn slot(id: impl Key) -> u32 {
    (id.data().as_ffi() & u64::from(u32::MAX)) as u32
}

impl ExeMapIndex {
    /// Records that `exe_id` uses `map_id`, whose length is `length` (kept with the map's class
    /// for planning).
    pub fn attach(&mut self, exe_id: ExeId, map_id: MapId, length: u64) {
        self.exe_to_maps.entry(exe_id).or_default().insert(map_id);
        if self.map_to_exes.entry(map_id).or_default().insert(exe_id) {
            self.reclassify(map_id, length);
        }
    }

    pub fn maps_for_exe(&self, exe_id: ExeId) -> impl Iterator<Item = MapId> + '_ {
        self.exe_to_maps
            .get(&exe_id)
            .into_iter()
            .flat_map(|set| set.iter().copied())
    }

    pub fn exes_for_map(&self, map_id: MapId) -> impl Iterator<Item = ExeId> + '_ {
        self.map_to_exes
            .get(&map_id)
            .into_iter()
            .flat_map(|set| set.iter().copied())
    }

    pub fn detach_map(&mut self, map_id: MapId) {
        if let Some(exes) = self.map_to_exes.remove(&map_id) {
            for exe_id in exes {
                if let Some(maps) = self.exe_to_maps.get_mut(&exe_id) {
                    maps.remove(&map_id);
                    if maps.is_empty() {
                        self.exe_to_maps.remove(&exe_id);
                    }
                }
            }
            self.reclassify(map_id, 0);
        }
    }

    pub fn remove_exe(&mut self, exe_id: ExeId) {
        if let Some(maps) = self.exe_to_maps.remove(&exe_id) {
            for map_id in maps {
                if let Some(exes) = self.map_to_exes.get_mut(&map_id) {
                    exes.remove(&exe_id);
                    if exes.is_empty() {
                        self.map_to_exes.remove(&map_id);
                    }
                }
                let length = self.length_of(map_id);
                self.reclassify(map_id, length);
            }
        }
    }

    /// Number of maps used by at least one exe.
    pub fn used_maps(&self) -> usize {
        self.map_to_exes.len()
    }

    /// The live classes with their numbers.
    pub fn classes(&self) -> impl Iterator<Item = (u32, &MapClass)> {
        self.classes
            .iter()
            .enumerate()
            .filter_map(|(i, class)| Some((i as u32, class.as_ref()?)))
    }

    /// One past the highest class number in use; scores by class can be sized by it.
    pub fn class_capacity(&self) -> usize {
        self.classes.len()
    }

    pub fn class(&self, id: u32) -> Option<&MapClass> {
        self.classes.get(id as usize)?.as_ref()
    }

    pub fn class_of_map(&self, map_id: MapId) -> Option<u32> {
        self.class_of_map.get(&map_id).map(|(class, _)| *class)
    }

    fn length_of(&self, map_id: MapId) -> u64 {
        self.class_of_map
            .get(&map_id)
            .and_then(|(class, at)| Some(self.class(*class)?.lengths[*at as usize]))
            .unwrap_or(0)
    }

    /// Moves `map_id` to the class of its current set of exes (none if it has none).
    fn reclassify(&mut self, map_id: MapId, length: u64) {
        let mut length = length;
        if let Some((old, at)) = self.class_of_map.remove(&map_id) {
            let slot = &mut self.classes[old as usize];
            let class = slot.as_mut().expect("a map points at a live class");
            let at = at as usize;
            if length == 0 {
                length = class.lengths[at];
            }
            class.members.swap_remove(at);
            class.lengths.swap_remove(at);
            if let Some(moved) = class.members.get(at) {
                self.class_of_map
                    .get_mut(moved)
                    .expect("a member has a place")
                    .1 = at as u32;
            }
            if class.members.is_empty() {
                let class = slot.take().expect("checked above");
                self.class_by_exes.remove(&class.exes);
                self.free_classes.push(old);
            }
        }
        let Some(exes) = self.map_to_exes.get(&map_id) else {
            return;
        };
        let mut key: Vec<ExeId> = exes.iter().copied().collect();
        key.sort_unstable();
        let key = key.into_boxed_slice();
        let id = match self.class_by_exes.get(&key) {
            Some(&id) => id,
            None => {
                let class = MapClass {
                    exe_slots: key.iter().map(|id| slot(*id)).collect(),
                    exes: key.clone(),
                    members: Vec::new(),
                    lengths: Vec::new(),
                };
                let id = match self.free_classes.pop() {
                    Some(id) => {
                        self.classes[id as usize] = Some(class);
                        id
                    }
                    None => {
                        self.classes.push(Some(class));
                        (self.classes.len() - 1) as u32
                    }
                };
                self.class_by_exes.insert(key, id);
                id
            }
        };
        let class = self.classes[id as usize]
            .as_mut()
            .expect("just found or made");
        let at = class.members.len() as u32;
        class.members.push(map_id);
        class.lengths.push(length);
        self.class_of_map.insert(map_id, (id, at));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use slotmap::SlotMap;

    proptest! {
        #[test]
        fn index_relationships_remain_consistent(
            exe_count in 0usize..10,
            map_count in 0usize..10,
            attachments in prop::collection::vec((0u8..20, 0u8..20), 0..50),
            removals in prop::collection::vec(0u8..20, 0..10),
            detaches in prop::collection::vec(0u8..20, 0..10),
        ) {
            let mut index = ExeMapIndex::default();
            let mut exe_ids = SlotMap::<ExeId, ()>::with_key();
            let mut map_ids = SlotMap::<MapId, ()>::with_key();

            let exes: Vec<_> = (0..exe_count).map(|_| exe_ids.insert(())).collect();
            let maps: Vec<_> = (0..map_count).map(|_| map_ids.insert(())).collect();

            if !exes.is_empty() && !maps.is_empty() {
                for (e, m) in attachments {
                    let exe = exes[e as usize % exes.len()];
                    let map = maps[m as usize % maps.len()];
                    index.attach(exe, map, 4096);
                }

                for e in removals {
                    let exe = exes[e as usize % exes.len()];
                    index.remove_exe(exe);
                }

                for m in detaches {
                    index.detach_map(maps[m as usize % maps.len()]);
                }
            }

            for (exe, maps) in index.exe_to_maps.iter() {
                for map in maps {
                    let back = index
                        .map_to_exes
                        .get(map)
                        .map(|set| set.contains(exe))
                        .unwrap_or(false);
                    prop_assert!(back);
                }
            }

            // Every map with exes is in exactly the class of its exe set, and nothing else is.
            let mut classified = 0usize;
            for (id, class) in index.classes() {
                prop_assert!(!class.members.is_empty());
                for map in &class.members {
                    let mut exes: Vec<_> = index.map_to_exes[map].iter().copied().collect();
                    exes.sort_unstable();
                    prop_assert_eq!(&exes[..], &class.exes[..]);
                    prop_assert_eq!(index.class_of_map(*map), Some(id));
                    prop_assert_eq!(index.length_of(*map), 4096);
                    classified += 1;
                }
            }
            prop_assert_eq!(classified, index.map_to_exes.len());

            for (map, exes) in index.map_to_exes.iter() {
                prop_assert!(!exes.is_empty());
                for exe in exes {
                    let back = index
                        .exe_to_maps
                        .get(exe)
                        .map(|set| set.contains(map))
                        .unwrap_or(false);
                    prop_assert!(back);
                }
            }
        }
    }
}
