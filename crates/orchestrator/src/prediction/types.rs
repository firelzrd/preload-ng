#![forbid(unsafe_code)]

use crate::domain::{ExeId, MapId};
use crate::stores::Stores;
use half::f16;
use rustc_hash::FxHashMap;
use slotmap::Key;

#[derive(Debug, Default, Clone)]
pub struct Prediction {
    pub exe_scores: FxHashMap<ExeId, f16>,
    pub map_scores: MapScores,
}

/// Map scores, one per class of maps that share the same set of exes
/// ([`crate::stores::ExeMapIndex`]).
///
/// A map's score depends only on that set, so a score per class carries everything a score
/// per map would, in a few hundred entries instead of hundreds of thousands. Reading it needs
/// the stores it was derived from, to find a map's class; the classes do not change between
/// deriving the scores and planning in the same cycle.
#[derive(Debug, Default, Clone)]
pub struct MapScores {
    by_class: Vec<f16>,
    /// Maps whose score was set directly ([`Self::pin`]); they override their class.
    pinned: FxHashMap<MapId, f16>,
}

impl MapScores {
    pub fn from_classes(by_class: Vec<f16>) -> Self {
        Self {
            by_class,
            pinned: FxHashMap::default(),
        }
    }

    /// Sets one map's score directly, overriding the score of its class. For a model that
    /// weighs maps on its own instead of using [`crate::prediction::derive_map_scores`], and for
    /// tests. A map pinned here needs no exe.
    pub fn pin(&mut self, map: MapId, score: f16) {
        self.pinned.insert(map, score);
    }

    /// The score of a class; zero for one that was not scored.
    pub fn class_score(&self, class: u32) -> f16 {
        self.by_class
            .get(class as usize)
            .copied()
            .unwrap_or(f16::ZERO)
    }

    /// The score of a map; `None` if it was not scored (no exe uses it, or nothing was
    /// derived).
    pub fn get(&self, stores: &Stores, map: MapId) -> Option<f16> {
        if let Some(score) = self.pinned.get(&map) {
            return Some(*score);
        }
        let class = stores.exe_maps.class_of_map(map)?;
        self.by_class.get(class as usize).copied()
    }

    pub fn is_empty(&self) -> bool {
        self.by_class.is_empty() && self.pinned.is_empty()
    }

    fn scored_classes<'a>(
        &'a self,
        stores: &'a Stores,
    ) -> impl Iterator<Item = (u32, f16, &'a crate::stores::MapClass)> + 'a {
        stores
            .exe_maps
            .classes()
            .filter_map(|(id, class)| Some((id, *self.by_class.get(id as usize)?, class)))
    }

    /// Number of maps with a score.
    pub fn len(&self, stores: &Stores) -> usize {
        self.count(stores, |_| true)
    }

    /// Number of maps with a score above zero.
    pub fn positive(&self, stores: &Stores) -> usize {
        self.count(stores, |score| score > f16::ZERO)
    }

    fn count(&self, stores: &Stores, keep: impl Fn(f16) -> bool) -> usize {
        let by_class: usize = self
            .scored_classes(stores)
            .filter(|(_, score, _)| keep(*score))
            .map(|(_, _, class)| class.members.len())
            .sum();
        // A pinned map counts under its own score, not its class's.
        let overridden = self
            .pinned
            .keys()
            .filter(|map| {
                stores
                    .exe_maps
                    .class_of_map(**map)
                    .and_then(|class| self.by_class.get(class as usize))
                    .is_some_and(|score| keep(*score))
            })
            .count();
        let pinned = self.pinned.values().filter(|score| keep(**score)).count();
        by_class - overridden + pinned
    }

    /// Whether `map`'s score was set directly, so its class's walk must skip it.
    pub fn is_pinned(&self, map: MapId) -> bool {
        !self.pinned.is_empty() && self.pinned.contains_key(&map)
    }

    /// The groups of maps with a score above zero, highest first: each class as its member
    /// and length arrays, and each pinned map on its own. Ties are broken by class number,
    /// then by the order within the class, so the order is the same from one cycle to the
    /// next. Only the groups are sorted, a few hundred of them, never the maps.
    ///
    /// A class's arrays still hold its pinned members; skip them with [`Self::is_pinned`].
    /// Pinned maps rank after the classes they tie with.
    pub fn ranked_groups<'a>(&'a self, stores: &'a Stores) -> Vec<RankedGroup<'a>> {
        let mut order: Vec<(f16, (u8, u64), RankedGroup<'a>)> = self
            .scored_classes(stores)
            .filter(|(_, score, _)| *score > f16::ZERO)
            .map(|(id, score, class)| {
                let group = RankedGroup::Class {
                    score,
                    maps: &class.members,
                    lengths: &class.lengths,
                };
                (score, (0, u64::from(id)), group)
            })
            .collect();
        order.extend(
            self.pinned
                .iter()
                .filter(|(_, score)| **score > f16::ZERO)
                .map(|(map, score)| {
                    let length = stores.maps.get(*map).map_or(0, |segment| segment.length);
                    let group = RankedGroup::Pinned {
                        score: *score,
                        map: *map,
                        length,
                    };
                    (*score, (1, map.data().as_ffi()), group)
                }),
        );
        order.sort_unstable_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
        order.into_iter().map(|(_, _, group)| group).collect()
    }

    /// Maps with a score above zero, highest first, in the order of [`Self::ranked_groups`].
    pub fn ranked<'a>(&'a self, stores: &'a Stores) -> impl Iterator<Item = (MapId, f16)> + 'a {
        self.ranked_groups(stores).into_iter().flat_map(
            move |group| -> Box<dyn Iterator<Item = (MapId, f16)> + 'a> {
                match group {
                    RankedGroup::Class { score, maps, .. } => Box::new(
                        maps.iter()
                            .copied()
                            .filter(move |map| !self.is_pinned(*map))
                            .map(move |map| (map, score)),
                    ),
                    RankedGroup::Pinned { score, map, .. } => {
                        Box::new(std::iter::once((map, score)))
                    }
                }
            },
        )
    }
}

/// One group of [`MapScores::ranked_groups`].
#[derive(Debug, Clone, Copy)]
pub enum RankedGroup<'a> {
    /// A class: its members and, at the same positions, their lengths.
    Class {
        score: f16,
        maps: &'a [MapId],
        lengths: &'a [u64],
    },
    Pinned {
        score: f16,
        map: MapId,
        length: u64,
    },
}

#[derive(Debug, Default, Clone)]
pub struct PredictionSummary {
    pub num_exes_scored: usize,
    pub num_maps_scored: usize,
}

impl Prediction {
    pub fn summarize(&self, stores: &Stores) -> PredictionSummary {
        PredictionSummary {
            num_exes_scored: self.exe_scores.len(),
            num_maps_scored: self.map_scores.len(stores),
        }
    }
}
