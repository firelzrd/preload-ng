#![forbid(unsafe_code)]

mod active_set;
mod exe_map_index;
mod exe_store;
mod map_store;

pub use active_set::ActiveSet;
pub use exe_map_index::{ExeMapIndex, MapClass, slot};
pub use exe_store::ExeStore;
pub use map_store::MapStore;

use crate::domain::{ExeId, ExeKey, MapId, MapSegment};
use rustc_hash::FxHashSet;

/// The number removed by one round of forgetting.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Forgotten {
    pub exes: usize,
    pub maps: usize,
}

impl Forgotten {
    pub fn is_empty(self) -> bool {
        self.exes == 0 && self.maps == 0
    }
}

/// The observation ledger.
///
/// Holds only "what exists, what uses what, and what is running now". **Prediction model
/// state does not go here.** Markov edges used to live here because two parties, the
/// training side and the inference side, shared them, but those two are two faces of one
/// model, and the right owner is the model itself (`prediction::MarkovModel`).
#[derive(Debug, Default)]
pub struct Stores {
    pub exes: ExeStore,
    pub maps: MapStore,
    pub exe_maps: ExeMapIndex,
    pub active: ActiveSet,
    pub model_time: u64,
    pub last_accounting_time: u64,
    /// No exe or map kept by the last full pass of [`Self::forget_stale`] was last seen
    /// before this time. Times only grow and new entries start at the present, so until the
    /// cutoff passes it nothing can have gone stale.
    pub stale_floor: u64,
}

impl Stores {
    pub fn ensure_exe(&mut self, key: ExeKey) -> ExeId {
        self.exes.ensure(key)
    }

    pub fn ensure_map(&mut self, segment: MapSegment) -> MapId {
        self.maps.ensure(segment)
    }

    pub fn ensure_map_with_flag(&mut self, segment: MapSegment) -> (MapId, bool) {
        self.maps.ensure_with_flag(segment)
    }

    pub fn attach_map(&mut self, exe_id: ExeId, map_id: MapId) {
        let length = self.maps.get(map_id).map_or(0, |map| map.length);
        self.exe_maps.attach(exe_id, map_id, length);
    }

    pub fn remove_map_by_key(&mut self, key: &crate::domain::MapKey) {
        if let Some(id) = self.maps.id_by_key(key) {
            self.exe_maps.detach_map(id);
            self.maps.remove(id);
        }
    }

    pub fn active_exes(&self) -> FxHashSet<ExeId> {
        self.active.exes()
    }

    /// Remove exes and maps that were not observed for `retention`.
    ///
    /// Without this the ledger only ever grew. The only things dropped were those that
    /// "disappeared from disk" or "were forbidden by `mapprefix`"; **there was no path for
    /// dropping something because it had gone stale**. As a result an observed exe kept a
    /// positive score forever, and an observed map stayed a prefetch candidate forever.
    ///
    /// What the decision is based on:
    ///
    /// - For an exe, `last_seen_time`. It is updated every tick. `None` (no record of ever
    ///   being seen) is removed.
    /// - For a map, `update_time`. **It is updated whenever any one exe maps it**, so files
    ///   someone still uses are kept. They only go stale once nobody uses them.
    /// - Maps that are no longer referenced by any exe after exes are removed are removed
    ///   too. A map with no references always scores 0 and is never predicted again.
    ///
    /// Exes in the active set are exempt. Even if `retention` is set shorter than
    /// `active_window`, a running exe is never removed.
    ///
    /// `retention == 0` does nothing.
    ///
    /// This is forgetting **per entity**, not per edge. Once exe E and map M have been
    /// observed together, the (E, M) edge stays as long as M keeps being used by other exes.
    /// Decaying edge weights is the prediction model's job.
    ///
    /// Most cycles have nothing to forget, and finding that out by walking every exe and map
    /// took 9.4 ms a cycle with 300,000 maps. So the full pass runs only when something can be
    /// due: when the cutoff has passed [`Self::stale_floor`], or when some map is used by no
    /// exe (which only removing exes, or adding a map not yet attached, can cause, and which
    /// shows as fewer used maps than maps).
    pub fn forget_stale(&mut self, now: u64, retention: u64) -> Forgotten {
        if retention == 0 {
            return Forgotten::default();
        }
        let cutoff = now.saturating_sub(retention);
        // Stale means last seen before the cutoff, so a cutoff at or below the floor finds nothing.
        if cutoff <= self.stale_floor && self.exe_maps.used_maps() == self.maps.len() {
            return Forgotten::default();
        }

        let active = self.active.exes();
        let stale_exes: Vec<ExeId> = self
            .exes
            .iter()
            .filter(|(id, exe)| {
                !active.contains(id) && exe.last_seen_time.is_none_or(|seen| seen < cutoff)
            })
            .map(|(id, _)| id)
            .collect();
        for id in &stale_exes {
            self.exe_maps.remove_exe(*id);
            self.exes.remove(*id);
        }

        let stale_maps: Vec<MapId> = {
            let exe_maps = &self.exe_maps;
            self.maps
                .iter()
                .filter(|(id, map)| {
                    map.update_time < cutoff || exe_maps.exes_for_map(*id).next().is_none()
                })
                .map(|(id, _)| id)
                .collect()
        };
        for id in &stale_maps {
            self.exe_maps.detach_map(*id);
            self.maps.remove(*id);
        }

        let exe_floor = self
            .exes
            .iter()
            .map(|(_, exe)| exe.last_seen_time.unwrap_or(0))
            .min();
        let map_floor = self.maps.iter().map(|(_, map)| map.update_time).min();
        self.stale_floor = exe_floor.into_iter().chain(map_floor).min().unwrap_or(now);

        Forgotten {
            exes: stale_exes.len(),
            maps: stale_maps.len(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::MapSegment;
    use proptest::prelude::*;

    #[derive(Debug, Clone)]
    enum Op {
        /// An exe seen now, with a map it uses (either may already exist).
        Seen(u8, u8),
        /// A map added without any exe using it.
        Orphan(u8),
        /// Time passes.
        Wait(u16),
        Forget,
    }

    fn op() -> impl Strategy<Value = Op> {
        prop_oneof![
            (0u8..6, 0u8..12).prop_map(|(e, m)| Op::Seen(e, m)),
            (0u8..12).prop_map(Op::Orphan),
            (1u16..400).prop_map(Op::Wait),
            Just(Op::Forget),
        ]
    }

    fn contents(stores: &Stores) -> (Vec<String>, Vec<String>) {
        let mut exes: Vec<String> = stores
            .exes
            .iter()
            .map(|(_, exe)| exe.key.path().display().to_string())
            .collect();
        let mut maps: Vec<String> = stores
            .maps
            .iter()
            .map(|(_, map)| map.path.display().to_string())
            .collect();
        exes.sort();
        maps.sort();
        (exes, maps)
    }

    proptest! {
        /// Skipping the full pass when nothing can be due forgets exactly what the full pass
        /// would have.
        #[test]
        fn skipping_the_pass_forgets_the_same_things(ops in prop::collection::vec(op(), 0..80)) {
            const RETENTION: u64 = 1000;
            let mut fast = Stores::default();
            let mut full = Stores::default();
            let mut now = 0u64;
            for op in ops {
                match op {
                    Op::Seen(e, m) => {
                        for stores in [&mut fast, &mut full] {
                            let exe = stores.ensure_exe(ExeKey::new(format!("/bin/e{e}")));
                            stores.exes.get_mut(exe).unwrap().last_seen_time = Some(now);
                            let map = stores.ensure_map(MapSegment::new(format!("/lib/m{m}"), 0, 4096, now));
                            stores.attach_map(exe, map);
                        }
                    }
                    Op::Orphan(m) => {
                        for stores in [&mut fast, &mut full] {
                            stores.ensure_map(MapSegment::new(format!("/lib/o{m}"), 0, 4096, now));
                        }
                    }
                    Op::Wait(dt) => now += u64::from(dt),
                    Op::Forget => {
                        full.stale_floor = 0;
                        let a = fast.forget_stale(now, RETENTION);
                        let b = full.forget_stale(now, RETENTION);
                        prop_assert_eq!(a, b);
                        prop_assert_eq!(contents(&fast), contents(&full));
                    }
                }
            }
        }
    }
}
