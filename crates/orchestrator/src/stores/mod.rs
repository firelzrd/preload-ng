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
    pub fn forget_stale(&mut self, now: u64, retention: u64) -> Forgotten {
        if retention == 0 {
            return Forgotten::default();
        }
        let cutoff = now.saturating_sub(retention);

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

        Forgotten {
            exes: stale_exes.len(),
            maps: stale_maps.len(),
        }
    }
}
