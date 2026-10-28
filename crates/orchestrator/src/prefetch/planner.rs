#![forbid(unsafe_code)]

use crate::domain::{MapId, MemStat};
use crate::prediction::{Prediction, RankedGroup};
use crate::prefetch::PrefetchPlan;
use crate::prefetch::residency::{ResidencyCache, ResidentSlots};
use crate::stores::Stores;
use config::{Config, MemoryPolicy, SortStrategy};
use half::f16;
use std::cmp::Ordering;
use tracing::trace;

/// The prefetch budget under `policy` (already clamped), in KiB: a weighted sum of total and
/// available memory, never below zero. The planner sizes the plan with it, and the
/// prefetcher checks it again while reading.
pub fn budget_kb(policy: MemoryPolicy, mem: &MemStat) -> u64 {
    let mut budget = policy.memtotal as i64 * mem.total as i64 / 100;
    budget += policy.memavailable as i64 * mem.available as i64 / 100;
    budget.max(0) as u64
}

/// Maps decided together in the planner's fast path: eight u64 lanes, one AVX-512 register.
const LANES: usize = 8;

/// Default block size for computing block index when metadata is unavailable.
const DEFAULT_BLOCK_SIZE: u64 = 4096;

pub trait PrefetchPlanner: Send + Sync {
    /// Create a prefetch plan from prediction scores and memory stats.
    ///
    /// `resident` carries what the previous cycles found already cached. Maps it
    /// vouches for are left out: warming them is a no-op, and confirming that
    /// costs an mmap/mincore/munmap round trip each (~14us). Measured on a
    /// 31 GiB host with a trained model, every one of 6448 planned maps was
    /// already resident and the prefetch stage spent 90ms of a 130ms tick
    /// fetching nothing.
    fn plan(
        &self,
        prediction: &Prediction,
        stores: &Stores,
        memstat: &MemStat,
        resident: &ResidencyCache,
        now: u64,
    ) -> PrefetchPlan;

    /// How many bytes a plan may take under `memstat`.
    ///
    /// The engine asks before predicting: with no room the plan is empty
    /// whatever the scores are, so deriving them would be wasted work.
    fn budget_bytes(&self, memstat: &MemStat) -> u64;
}

#[derive(Debug)]
pub struct GreedyPrefetchPlanner {
    sort: SortStrategy,
    memtotal: i32,
    memavailable: i32,
}

impl GreedyPrefetchPlanner {
    pub fn new(config: &Config) -> Self {
        let policy = config.model.memory.clamp();
        Self {
            sort: config.system.sortstrategy,
            memtotal: policy.memtotal,
            memavailable: policy.memavailable,
        }
    }

    fn available_kb(&self, mem: &MemStat) -> u64 {
        budget_kb(
            MemoryPolicy {
                memtotal: self.memtotal,
                memavailable: self.memavailable,
            },
            mem,
        )
    }

    fn kb(bytes: u64) -> u64 {
        bytes.div_ceil(1024)
    }
}

impl PrefetchPlanner for GreedyPrefetchPlanner {
    fn plan(
        &self,
        prediction: &Prediction,
        stores: &Stores,
        memstat: &MemStat,
        resident: &ResidencyCache,
        now: u64,
    ) -> PrefetchPlan {
        // Things known to be loaded already are not put in the plan. This not
        // only frees budget but also skips the check syscalls entirely. The
        // memory has an expiry and is dropped wholesale when memory runs low,
        // so anything that was evicted comes back.
        //
        // Remember what was left out. If accuracy measurement cannot tell
        // "failed to warm" from "did not need warming", this optimization
        // lowers its own recall.
        let mut fill = Fill {
            budget_kb: self.available_kb(memstat),
            total_bytes: 0,
            selected: Vec::new(),
            skipped_resident: Vec::new(),
        };

        // Highest score first, a group (a class of maps sharing their exes) at a time. Only the
        // groups are sorted, a few hundred of them, not the maps.
        let resident = resident.resident_slots(now, |map| stores.maps.get(map).is_some());
        // The resident maps that have a score, found from the few thousand remembered maps
        // rather than by testing each of the hundreds of thousands scored ones.
        fill.skipped_resident = resident
            .maps()
            .iter()
            .copied()
            .filter(|map| {
                prediction
                    .map_scores
                    .get(stores, *map)
                    .is_some_and(|score| score > f16::ZERO)
            })
            .collect();
        for group in prediction.map_scores.ranked_groups(stores) {
            let (score, maps, lengths, single_map, single_length);
            match group {
                RankedGroup::Class {
                    score: s,
                    maps: m,
                    lengths: l,
                } => {
                    score = s;
                    maps = m;
                    lengths = l;
                }
                RankedGroup::Pinned {
                    score: s,
                    map,
                    length,
                } => {
                    score = s;
                    single_map = [map];
                    single_length = [length];
                    maps = &single_map;
                    lengths = &single_length;
                }
            }
            // A pinned map is ranked on its own; its class must not plan it again. Classes
            // with pinned members take the one-at-a-time path.
            let skip_pinned = matches!(group, RankedGroup::Class { .. })
                && maps.iter().any(|map| prediction.map_scores.is_pinned(*map));
            if skip_pinned {
                for i in 0..maps.len() {
                    if !prediction.map_scores.is_pinned(maps[i]) {
                        fill.consider(maps[i], lengths[i], resident.contains(maps[i]), score);
                    }
                }
            } else {
                fill.group(maps, lengths, &resident, score);
            }
        }
        let Fill {
            total_bytes,
            mut selected,
            skipped_resident,
            ..
        } = fill;
        // `index` is the position in selection order, which the block path does not fill in.
        for (index, item) in selected.iter_mut().enumerate() {
            item.index = index;
        }

        // Sort selected maps based on strategy for I/O efficiency.
        match self.sort {
            SortStrategy::None => {}
            SortStrategy::Path => {
                let mut keyed: Vec<SelectedWithKey<std::sync::Arc<std::path::Path>>> = selected
                    .into_iter()
                    .map(|item| {
                        let key = stores.maps.get(item.id).map(|m| m.path.clone());
                        SelectedWithKey { item, key }
                    })
                    .collect();
                sort_by_score_and_key(&mut keyed);
                selected = keyed.into_iter().map(|entry| entry.item).collect();
            }
            SortStrategy::Block => {
                let mut keyed: Vec<SelectedWithKey<BlockKey>> = selected
                    .into_iter()
                    .map(|item| {
                        let key = stores.maps.get(item.id).and_then(|map| {
                            if map.device == 0 && map.inode == 0 {
                                return None;
                            }
                            let block = map.offset / DEFAULT_BLOCK_SIZE;
                            Some(BlockKey {
                                device: map.device,
                                block,
                                offset: map.offset,
                            })
                        });
                        SelectedWithKey { item, key }
                    })
                    .collect();
                sort_by_score_and_key(&mut keyed);
                selected = keyed.into_iter().map(|entry| entry.item).collect();
            }
            SortStrategy::Inode => {
                let mut keyed: Vec<SelectedWithKey<InodeKey>> = selected
                    .into_iter()
                    .map(|item| {
                        let key = stores.maps.get(item.id).and_then(|map| {
                            if map.device == 0 && map.inode == 0 {
                                return None;
                            }
                            Some(InodeKey {
                                device: map.device,
                                inode: map.inode,
                                offset: map.offset,
                            })
                        });
                        SelectedWithKey { item, key }
                    })
                    .collect();
                sort_by_score_and_key(&mut keyed);
                selected = keyed.into_iter().map(|entry| entry.item).collect();
            }
        }

        trace!(
            selected = selected.len(),
            total_bytes, "prefetch plan created"
        );

        PrefetchPlan {
            maps: selected.into_iter().map(|item| item.id).collect(),
            total_bytes,
            budget_bytes: self.budget_bytes(memstat),
            memory_policy: Some(MemoryPolicy {
                memtotal: self.memtotal,
                memavailable: self.memavailable,
            }),
            skipped_resident,
        }
    }

    fn budget_bytes(&self, memstat: &MemStat) -> u64 {
        self.available_kb(memstat) * 1024
    }
}

/// The greedy fill's running state.
struct Fill {
    budget_kb: u64,
    total_bytes: u64,
    selected: Vec<SelectedMap>,
    /// Maps with a score left out because they are known to be resident. Accuracy
    /// measurement needs them: if it could not tell "failed to warm" from "did not need
    /// warming", leaving them out would lower its own recall.
    skipped_resident: Vec<MapId>,
}

impl Fill {
    fn consider(&mut self, map_id: MapId, length: u64, is_resident: bool, score: f16) {
        if is_resident {
            return;
        }
        let map_kb = GreedyPrefetchPlanner::kb(length);
        if map_kb > self.budget_kb {
            return;
        }
        self.budget_kb -= map_kb;
        self.total_bytes = self.total_bytes.saturating_add(length);
        self.selected.push(SelectedMap {
            id: map_id,
            score,
            index: 0,
        });
    }

    /// One group, in order. The fill is sequential, but almost every block of eight maps is
    /// all one way: early on the budget takes them all, later it takes none of them. Both
    /// cases are decided for the whole block from its sum and its minimum, eight lanes at once,
    /// and only mixed blocks go map by map. The outcome is the same as one at a time.
    ///
    /// Residency only matters for a map the budget could take, so a block too big for what is
    /// left is skipped before it is looked up; late in the walk that is nearly every block.
    fn group(&mut self, maps: &[MapId], lengths: &[u64], resident: &ResidentSlots, score: f16) {
        let blocks = maps.chunks_exact(LANES).zip(lengths.chunks_exact(LANES));
        let mut done = 0;
        for (block_maps, block_lengths) in blocks {
            done += LANES;
            let block_lengths: &[u64; LANES] = block_lengths.try_into().expect("chunks of LANES");
            let kbs: [u64; LANES] =
                std::array::from_fn(|l| GreedyPrefetchPlanner::kb(block_lengths[l]));
            if kbs.iter().copied().fold(u64::MAX, u64::min) > self.budget_kb {
                continue;
            }
            let block_resident: [bool; LANES] =
                std::array::from_fn(|l| resident.contains(block_maps[l]));
            if !block_resident.iter().fold(false, |a, r| a | r) {
                let sum = kbs.iter().copied().fold(0u64, u64::saturating_add);
                if sum <= self.budget_kb {
                    self.budget_kb -= sum;
                    let bytes = block_lengths
                        .iter()
                        .copied()
                        .fold(0u64, u64::saturating_add);
                    self.total_bytes = self.total_bytes.saturating_add(bytes);
                    self.selected
                        .extend(block_maps.iter().map(|&id| SelectedMap {
                            id,
                            score,
                            index: 0,
                        }));
                    continue;
                }
            }
            for l in 0..LANES {
                self.consider(block_maps[l], block_lengths[l], block_resident[l], score);
            }
        }
        for i in done..maps.len() {
            self.consider(maps[i], lengths[i], resident.contains(maps[i]), score);
        }
    }
}

#[derive(Debug, Clone)]
struct SelectedMap {
    id: MapId,
    score: f16,
    index: usize,
}

#[derive(Debug, Clone)]
struct SelectedWithKey<K> {
    item: SelectedMap,
    key: Option<K>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct BlockKey {
    device: u64,
    block: u64,
    offset: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct InodeKey {
    device: u64,
    inode: u64,
    offset: u64,
}

fn sort_by_score_and_key<K: Ord>(items: &mut [SelectedWithKey<K>]) {
    items.sort_unstable_by(|a, b| {
        let score_cmp = b.item.score.total_cmp(&a.item.score);
        if score_cmp != Ordering::Equal {
            return score_cmp;
        }
        match (&a.key, &b.key) {
            (Some(a_key), Some(b_key)) => a_key
                .cmp(b_key)
                .then_with(|| a.item.index.cmp(&b.item.index)),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => a.item.index.cmp(&b.item.index),
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::MapSegment;
    use crate::prediction::Prediction;
    use crate::prefetch::residency::ResidencyCache;
    use crate::stores::Stores;
    use config::{Config, MemoryPolicy, SortStrategy};
    use proptest::prelude::*;
    use std::collections::HashSet;

    #[test]
    fn maps_believed_resident_are_left_out_of_the_plan() {
        // Putting an already loaded map in the plan causes no I/O, since the
        // prefetcher skips it with mincore. But the check itself takes about
        // 14us per map, and in measurements it took 70% of the tick. Leave
        // such maps out at the planning stage.
        let config = Config::default();
        let planner = GreedyPrefetchPlanner::new(&config);

        let mut stores = Stores::default();
        let mut prediction = Prediction::default();
        let cold = stores.ensure_map(MapSegment::new("/map/cold", 0, 4096, 0));
        let warm = stores.ensure_map(MapSegment::new("/map/warm", 0, 4096, 0));
        prediction.map_scores.pin(cold, f16::from_f32(0.5));
        prediction.map_scores.pin(warm, f16::from_f32(0.9));

        let mem = MemStat {
            total: 1_000_000,
            available: 1_000_000,
            free: 0,
            cached: 0,
            pagein: 0,
            pageout: 0,
        };

        let mut resident = ResidencyCache::new(5);
        resident.record_resident(1, [warm]);

        let plan = planner.plan(&prediction, &stores, &mem, &resident, 2);
        assert_eq!(
            plan.maps,
            vec![cold],
            "even with a high score, what is known to be loaded is not put in the plan"
        );
        assert_eq!(plan.total_bytes, 4096);
    }

    #[test]
    fn an_expired_residency_hint_lets_the_map_back_in() {
        let config = Config::default();
        let planner = GreedyPrefetchPlanner::new(&config);

        let mut stores = Stores::default();
        let mut prediction = Prediction::default();
        let warm = stores.ensure_map(MapSegment::new("/map/warm", 0, 4096, 0));
        prediction.map_scores.pin(warm, f16::from_f32(0.9));

        let mem = MemStat {
            total: 1_000_000,
            available: 1_000_000,
            free: 0,
            cached: 0,
            pagein: 0,
            pageout: 0,
        };

        let mut resident = ResidencyCache::new(5);
        resident.record_resident(1, [warm]);

        assert!(
            planner
                .plan(&prediction, &stores, &mem, &resident, 3)
                .maps
                .is_empty()
        );
        assert_eq!(
            planner.plan(&prediction, &stores, &mem, &resident, 6).maps,
            vec![warm],
            "re-check once the entry expires"
        );
    }

    proptest! {
        /// Deciding blocks of eight at once picks exactly what deciding one at a time picks.
        #[test]
        fn the_block_fill_matches_the_one_at_a_time_fill(
            items in prop::collection::vec((0u64..20_000, prop::bool::weighted(0.1)), 0..200),
            budget_kb in 0u64..400,
        ) {
            let mut ids = slotmap::SlotMap::<MapId, ()>::with_key();
            let maps: Vec<MapId> = items.iter().map(|_| ids.insert(())).collect();
            let lengths: Vec<u64> = items.iter().map(|(length, _)| *length).collect();
            let resident: Vec<bool> = items.iter().map(|(_, r)| *r).collect();
            let fresh = || Fill {
                budget_kb,
                total_bytes: 0,
                selected: Vec::new(),
                skipped_resident: Vec::new(),
            };
            let score = f16::from_f32(0.5);

            let mut cache = ResidencyCache::new(5);
            cache.record_resident(
                1,
                maps.iter().zip(&resident).filter(|(_, r)| **r).map(|(m, _)| *m),
            );
            let slots = cache.resident_slots(2, |_| true);
            prop_assert!(maps.iter().zip(&resident).all(|(m, r)| slots.contains(*m) == *r));
            let mut blocks = fresh();
            blocks.group(&maps, &lengths, &slots, score);
            let mut single = fresh();
            for i in 0..maps.len() {
                single.consider(maps[i], lengths[i], resident[i], score);
            }

            let ids_of = |fill: &Fill| fill.selected.iter().map(|m| m.id).collect::<Vec<_>>();
            prop_assert_eq!(ids_of(&blocks), ids_of(&single));
            prop_assert_eq!(blocks.budget_kb, single.budget_kb);
            prop_assert_eq!(blocks.total_bytes, single.total_bytes);
        }

        #[test]
        fn planner_respects_budget_and_uniqueness(
            maps in prop::collection::vec((1u64..8192, 0f32..1f32), 0..20),
            memtotal in -100i32..100,
            memavailable in -100i32..100,
            total in 0u64..1024,
            available in 0u64..1024,
        ) {
            let mut config = Config::default();
            config.model.memory = MemoryPolicy { memtotal, memavailable };
            config.system.sortstrategy = SortStrategy::None;

            let planner = GreedyPrefetchPlanner::new(&config);
            let mut stores = Stores::default();
            let mut prediction = Prediction::default();

            for (idx, (size, score)) in maps.iter().enumerate() {
                let map_id = stores.ensure_map(MapSegment::new(
                    format!("/map/{idx}"),
                    0,
                    *size,
                    0,
                ));
                prediction.map_scores.pin(map_id, f16::from_f32(*score));
            }

            let mem = MemStat {
                total,
                available,
                free: 0,
                cached: 0,
                pagein: 0,
                pageout: 0,
            };

            // The residency memory is empty = nothing is skipped. Check only the budget's behavior.
            let resident = ResidencyCache::new(0);
            let plan = planner.plan(&prediction, &stores, &mem, &resident, 0);
            let budget_bytes = planner.available_kb(&mem) * 1024;

            prop_assert!(plan.total_bytes <= budget_bytes);

            let unique: HashSet<_> = plan.maps.iter().copied().collect();
            prop_assert_eq!(unique.len(), plan.maps.len());

            if budget_bytes == 0 {
                prop_assert!(plan.maps.is_empty());
                prop_assert_eq!(plan.total_bytes, 0);
            }
        }
    }
}
