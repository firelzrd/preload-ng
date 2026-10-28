#![forbid(unsafe_code)]

//! Remembers maps found to be "already resident" so the next tick does not
//! check them again.
//!
//! # Why this is needed
//!
//! The prefetcher skips resident pages with `mincore(2)`, so no I/O happens
//! for maps that are already loaded. But **the check itself is not cheap**.
//! mmap + mincore + munmap takes about 14 microseconds per map.
//!
//! Measured (Linux 6.12, 31 GiB RAM, trained model):
//!
//! ```text
//! candidates (score>0)    6448
//! planned                 6448 maps      0.29 GiB
//! budget                         10.88 GiB     <- budget to spare
//!   fetched                0.00 GiB            <- zero bytes fetched
//!   already cached         0.29 GiB   (100.0% of plan)
//! timings (ms): scan 6.9  update 24.0  predict 1.5  plan 0.64  prefetch 90.2  total 129.6
//! ```
//!
//! The 90.2 ms of the prefetch stage is 70% of the whole 129.6 ms tick, and
//! all of it was re-confirming that things "are already loaded". On a machine
//! with memory to spare, the page cache's own LRU already holds what is
//! needed, so this is the steady state.
//!
//! # How misses are prevented
//!
//! If entries were remembered forever, evicted maps could not be warmed
//! again. Two mechanisms close that gap.
//!
//! 1. **Expiry**: an entry is forgotten after `ttl_ticks`.
//! 2. **Bulk invalidation under memory pressure**: eviction from the page
//!    cache only happens when memory runs short. When available memory drops
//!    noticeably, everything is forgotten without waiting for expiry. This
//!    detects directly the situations where eviction can happen, so the
//!    window is narrower than relying on expiry alone.

use crate::domain::MapId;
use crate::stores::slot;
use rustc_hash::FxHashMap;

/// When available memory drops by this fraction, drop everything remembered.
///
/// 1/8 = 12.5%. Too small, and normal fluctuation invalidates the cache every
/// tick, making it pointless; too large, and eviction is noticed late.
const PRESSURE_FRACTION: u64 = 8;

#[derive(Debug)]
pub struct ResidencyCache {
    /// MapId -> scan_id at which residency was confirmed.
    confirmed: FxHashMap<MapId, u64>,
    ttl_ticks: u64,
    /// Most recently observed available memory (bytes).
    last_available: Option<u64>,
}

impl ResidencyCache {
    pub fn new(ttl_ticks: u64) -> Self {
        Self {
            confirmed: FxHashMap::default(),
            ttl_ticks,
            last_available: None,
        }
    }

    /// Whether remembering is used. With `ttl_ticks == 0`, always check again.
    pub fn is_enabled(&self) -> bool {
        self.ttl_ticks > 0
    }

    /// Observes available memory. If it has dropped, forget what is remembered.
    ///
    /// Returns whether it was dropped (for logging).
    pub fn observe_available(&mut self, available_bytes: u64) -> bool {
        let dropped = match self.last_available {
            // "Dropped" is judged against the previous value. Nothing is dropped while it grows.
            Some(previous) => {
                available_bytes < previous.saturating_sub(previous / PRESSURE_FRACTION)
            }
            None => false,
        };
        self.last_available = Some(available_bytes);
        if dropped && !self.confirmed.is_empty() {
            self.confirmed.clear();
            return true;
        }
        false
    }

    /// Remembers maps the prefetcher reported as "fully resident".
    pub fn record_resident(&mut self, scan_id: u64, maps: impl IntoIterator<Item = MapId>) {
        if !self.is_enabled() {
            return;
        }
        for map_id in maps {
            self.confirmed.insert(map_id, scan_id);
        }
    }

    /// Whether this map can be trusted to still be resident.
    pub fn believed_resident(&self, map_id: MapId, now: u64) -> bool {
        if !self.is_enabled() {
            return false;
        }
        match self.confirmed.get(&map_id) {
            Some(&at) => now.saturating_sub(at) < self.ttl_ticks,
            None => false,
        }
    }

    /// The maps believed resident at `now`, as a bit per map slot, for testing every map of a
    /// plan.
    ///
    /// The planner asks about every map with a score, hundreds of thousands a cycle, while
    /// only a few thousand are remembered. A bit per slot is 37.5 KiB for 300,000 maps and
    /// stays in cache; looking each map up in a table keyed by map, or in an array of
    /// remembered entries by slot (4.8 MiB), missed the cache on almost every map (measured:
    /// 0.56 ms of a 0.69 ms plan). `live` says whether a remembered map still exists, so a
    /// bit never stands for another map that has taken the slot since.
    pub fn resident_slots(&self, now: u64, live: impl Fn(MapId) -> bool) -> ResidentSlots {
        let mut words = Vec::new();
        let mut maps = Vec::new();
        if self.is_enabled() {
            for (&map_id, &at) in &self.confirmed {
                if now.saturating_sub(at) < self.ttl_ticks && live(map_id) {
                    let slot = slot(map_id) as usize;
                    if slot / 64 >= words.len() {
                        words.resize(slot / 64 + 1, 0u64);
                    }
                    words[slot / 64] |= 1 << (slot % 64);
                    maps.push(map_id);
                }
            }
        }
        maps.sort_unstable();
        ResidentSlots { words, maps }
    }

    /// Drops expired entries.
    ///
    /// `believed_resident` checks the expiry, so leaving them gives no wrong
    /// answers, but without dropping them the cache grows without bound by
    /// the maps that never show up again.
    pub fn prune(&mut self, now: u64) {
        let ttl = self.ttl_ticks;
        self.confirmed.retain(|_, at| now.saturating_sub(*at) < ttl);
    }

    /// Number of maps remembered.
    pub fn len(&self) -> usize {
        self.confirmed.len()
    }

    pub fn is_empty(&self) -> bool {
        self.confirmed.is_empty()
    }
}

/// See [`ResidencyCache::resident_slots`].
#[derive(Debug, Default)]
pub struct ResidentSlots {
    words: Vec<u64>,
    /// The same maps as a list, in `MapId` order.
    maps: Vec<MapId>,
}

impl ResidentSlots {
    /// Whether `map` is believed resident.
    #[inline(always)]
    pub fn contains(&self, map: MapId) -> bool {
        let slot = slot(map) as usize;
        let word = self.words.get(slot / 64).copied().unwrap_or(0);
        (word >> (slot % 64)) & 1 == 1
    }

    /// The maps believed resident, in `MapId` order.
    pub fn maps(&self) -> &[MapId] {
        &self.maps
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use slotmap::KeyData;

    fn map_id(index: u64) -> MapId {
        MapId::from(KeyData::from_ffi(index | (1 << 32)))
    }

    #[test]
    fn a_recorded_map_is_believed_resident_within_the_ttl() {
        let mut cache = ResidencyCache::new(5);
        cache.record_resident(10, [map_id(1)]);

        assert!(cache.believed_resident(map_id(1), 10));
        assert!(
            cache.believed_resident(map_id(1), 14),
            "valid until just before 10 + 5"
        );
        assert!(!cache.believed_resident(map_id(1), 15), "expired");
    }

    #[test]
    fn an_unknown_map_is_never_believed_resident() {
        let cache = ResidencyCache::new(5);
        assert!(!cache.believed_resident(map_id(99), 0));
    }

    #[test]
    fn a_zero_ttl_disables_the_cache_entirely() {
        // An escape hatch for setups that do not want remembering. record is a
        // no-op too, so disabling it does not leave memory use still growing.
        let mut cache = ResidencyCache::new(0);
        assert!(!cache.is_enabled());
        cache.record_resident(1, [map_id(1)]);
        assert!(cache.is_empty());
        assert!(!cache.believed_resident(map_id(1), 1));
    }

    #[test]
    fn falling_available_memory_clears_everything() {
        // Eviction only happens under memory pressure. Dropping without waiting
        // for expiry closes the window in which evicted maps cannot be warmed again.
        let mut cache = ResidencyCache::new(100);
        cache.observe_available(8_000_000_000);
        cache.record_resident(1, [map_id(1), map_id(2)]);
        assert_eq!(cache.len(), 2);

        // Dropped by more than 12.5%.
        let cleared = cache.observe_available(6_000_000_000);
        assert!(cleared);
        assert!(cache.is_empty());
        assert!(!cache.believed_resident(map_id(1), 2));
    }

    #[test]
    fn small_fluctuations_do_not_clear_the_cache() {
        // If normal fluctuation dropped it every tick, remembering would be pointless.
        let mut cache = ResidencyCache::new(100);
        cache.observe_available(8_000_000_000);
        cache.record_resident(1, [map_id(1)]);

        assert!(!cache.observe_available(7_900_000_000), "1.25% drop");
        assert!(
            !cache.observe_available(7_500_000_000),
            "below the threshold even cumulatively"
        );
        assert!(cache.believed_resident(map_id(1), 2));
    }

    #[test]
    fn growing_available_memory_never_clears() {
        let mut cache = ResidencyCache::new(100);
        cache.observe_available(4_000_000_000);
        cache.record_resident(1, [map_id(1)]);
        assert!(!cache.observe_available(12_000_000_000));
        assert!(cache.believed_resident(map_id(1), 2));
    }

    #[test]
    fn the_first_observation_never_clears() {
        // The state with no previous value must not be mistaken for "dropped sharply".
        let mut cache = ResidencyCache::new(100);
        cache.record_resident(1, [map_id(1)]);
        assert!(!cache.observe_available(1));
        assert!(cache.believed_resident(map_id(1), 1));
    }

    #[test]
    fn pruning_drops_expired_entries() {
        // With expiry alone, entries for maps that never show up again pile up without bound.
        let mut cache = ResidencyCache::new(5);
        cache.record_resident(1, [map_id(1)]);
        cache.record_resident(2, [map_id(2)]);

        cache.prune(6);
        assert_eq!(cache.len(), 1, "only the scan 1 entry is dropped");
        assert!(cache.believed_resident(map_id(2), 6));

        cache.prune(100);
        assert!(cache.is_empty());
    }

    #[test]
    fn re_recording_refreshes_the_deadline() {
        let mut cache = ResidencyCache::new(5);
        cache.record_resident(1, [map_id(1)]);
        assert!(!cache.believed_resident(map_id(1), 6));

        cache.record_resident(6, [map_id(1)]);
        assert!(cache.believed_resident(map_id(1), 10));
    }
}
