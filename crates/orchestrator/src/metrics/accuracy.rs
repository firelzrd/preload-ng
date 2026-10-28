#![forbid(unsafe_code)]

//! Measures the prefetch hit rate.
//!
//! preload-ng exists to "warm the files that will be used next, ahead of
//! time", but until now there was no way to measure whether what was warmed
//! was actually used. Changing the model without being able to say whether it
//! got faster leaves any judgment of better or worse to guesswork.
//!
//! # How it is measured
//!
//! fanotify picks up `FAN_OPEN`, so "files actually opened" are already
//! observed. They are matched against the set of prefetched paths.
//!
//! - **P(t)** is the set of paths prefetched in tick *t*.
//! - **O** is the set of paths opened from tick *t+1* through *t+W* (`W` = [`Config::horizon`]).
//! - **precision** = |P(t) ∩ O| / |P(t)|, the fraction of what was warmed that was used.
//! - **recall** = the fraction of eligible opens that had been warmed within
//!   the preceding `W` ticks.
//!
//! # All aggregates are over a "window", not cumulative
//!
//! [`Config::history`] ticks are kept in a ring, and every number in
//! [`AccuracyView`] is built from **the sum over that window**, not a lifetime
//! total. Restarting the daemon starts the window empty, and values older than
//! the window disappear. The window length in seconds is
//! `window_ticks × cycle` (`cycle` is exposed in [`StatusSnapshot::cycle`]).
//! With the defaults, history = 120 ticks and cycle = 20 s, that is a
//! **40-minute window**.
//!
//! [`StatusSnapshot::cycle`]: crate::status::StatusSnapshot::cycle
//!
//! The recall denominator is narrowed to "eligible opens" because including
//! things that are never prefetch targets in the first place, such as reads of
//! `/proc` and config files, inflates the denominator structurally and keeps
//! the metric from moving. Eligibility is decided by the caller (the layer
//! that holds the `AdmissionPolicy`).
//!
//! # Phase difference between the two numbers
//!
//! Precision is aggregated from "batches that have left the window", so it is
//! settled `W` ticks late. Recall increases immediately when an open is
//! observed. The two values for the same tick do not refer to the same
//! moment. This is fine for watching trends, but single-tick values cannot be
//! compared against each other to argue consistency.

use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::path::Path;
use std::sync::Arc;

/// Configuration of [`AccuracyTracker`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Config {
    /// Grace period (in ticks) within which a prefetch counts as "used".
    ///
    /// Too long, and even "something warmed 10 minutes ago was used now" counts
    /// as a hit, making precision look better than it is. Too short, and
    /// correct read-ahead is missed.
    pub horizon: usize,
    /// Number of ticks used for rolling aggregation.
    pub history: usize,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            horizon: 5,
            history: 120,
        }
    }
}

/// One record passed to accuracy measurement: "how this path was handled in
/// this tick".
///
/// The key point is **separating the planned amount from the amount actually
/// read**. The executor skips pages already in the page cache with `mincore`,
/// so the plan length and the actual reads are usually completely different
/// values. The old version, which passed only the plan length, counted "bytes
/// read but not used" even in ticks that read nothing, over-reporting by
/// 1,860x relative to measurement (nominal wasted 31.16 GB / actual disk read
/// 7.2 MiB).
#[derive(Debug, Clone)]
pub struct PrefetchRecord {
    pub path: Arc<Path>,
    /// Bytes that were in the plan (sum of `map.length`).
    pub planned_bytes: u64,
    /// Bytes actually read from disk. 0 means not a single byte was read.
    pub fetched_bytes: u64,
}

/// The aggregate result exposed to the outside.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AccuracyView {
    /// Whether measurement is possible.
    ///
    /// Where fanotify is unavailable, opens cannot be observed and the
    /// numerator is always 0. Showing that as "0% accuracy" makes it impossible
    /// to tell not being able to measure from not hitting. Consumers should
    /// show "not measurable" when this flag is `false`.
    pub available: bool,
    /// Precision over the last `history` ticks. 0 when `available` is false.
    pub precision: f32,
    /// Recall over the last `history` ticks.
    ///
    /// # This numerator includes the page cache's contribution
    ///
    /// Paths that were "already resident when opened" (ones the planner judged
    /// did not need warming and left out of the plan) also count as hits. In
    /// measurements (40-minute window), of 18,053 eligible opens, 6,264 were
    /// covered, **82% of them (4,588) rescued by residency**, and **only 1,676
    /// (9.3% of eligible opens) came from the plan**.
    ///
    /// To see the daemon's own contribution, use
    /// [`recall_plan_attributed`](Self::recall_plan_attributed). The meaning of
    /// this field is kept unchanged for compatibility.
    pub recall: f32,
    /// The same value as [`recall`](Self::recall). An alias whose name makes it
    /// clear that **this is the "all hits" recall**.
    pub recall_total: f32,
    /// Fraction of eligible opens hit by **paths for which a prefetch was actually issued**.
    ///
    /// The numerator is [`plan_attributed_opens`](Self::plan_attributed_opens)
    /// and the denominator is [`eligible_opens`](Self::eligible_opens). Paths
    /// left out of the plan because they were known to be resident are not
    /// included (what was not warmed is not counted as "warmed and hit").
    pub recall_plan_attributed: f32,
    /// Numerator of [`recall_plan_attributed`](Self::recall_plan_attributed) (raw count).
    pub plan_attributed_opens: u64,
    /// Eligible opens counted as hits because, although not warmed, they were
    /// "already loaded when opened".
    ///
    /// The difference between [`recall`](Self::recall) and
    /// [`recall_plan_attributed`](Self::recall_plan_attributed). The larger it
    /// is, the more of recall is what the page cache (= the kernel's LRU)
    /// already provides, not the contribution of prefetching.
    pub resident_only_opens: u64,
    pub hits: u64,
    pub prefetched: u64,
    pub covered_opens: u64,
    pub eligible_opens: u64,
    /// Recall over eligible opens, **restricted to opens of executable formats**.
    ///
    /// Files that are merely opened are learned only if they are executable
    /// formats (ELF, PE/DOS, `.jar`, `.asar`) (`observation::executable`), so
    /// the denominator of [`recall`](Self::recall) includes, as "misses", opens
    /// of data files that are never learned. This is the hit rate within the
    /// range the model tries to hit. Non-executable resources that are mapped
    /// and learned (fonts and the like) are not included.
    pub recall_executable: f32,
    /// Denominator of [`recall_executable`](Self::recall_executable) (eligible
    /// opens of executable formats).
    pub executable_opens: u64,
    /// Numerator of [`recall_executable`](Self::recall_executable).
    pub executable_covered_opens: u64,
    /// Whether prefetch actually performs I/O.
    ///
    /// With `--no-prefetch` or `prefetch_concurrency = 0`, [`NoopPrefetcher`]
    /// is selected, which plans but reads not a single byte. Precision /
    /// recall are then useful hypothetical values, "would it have hit had it
    /// prefetched", but [`wasted_bytes`] is not. Reporting what was not read as
    /// "read in vain" is plainly wrong, so while this flag is false
    /// `wasted_bytes` is kept at 0.
    ///
    /// [`NoopPrefetcher`]: crate::prefetch::NoopPrefetcher
    /// [`wasted_bytes`]: Self::wasted_bytes
    pub io_performed: bool,
    /// Estimate of unused bytes, **based on plan length**.
    ///
    /// Paths that were also in the plan on the previous tick are not added,
    /// since `mincore` prevents them from being read again. Keeping the same
    /// file in the plan every tick costs only one read's worth of I/O.
    ///
    /// Always 0 while [`io_performed`](Self::io_performed) is false.
    ///
    /// # This number is not "the amount read" (it overstates)
    ///
    /// It accumulates the planned length (`map.length`), so **whether the data
    /// was actually read is not reflected**. The planner allocates the budget
    /// without looking at residency, so most of the plan is skipped by
    /// `mincore`. In measurements (40-minute window) this field was 31.16 GB
    /// while the actual disk read in the same window
    /// ([`fetched_bytes`](Self::fetched_bytes)) was 7.2 MiB, a difference of
    /// **about 1,860x**.
    ///
    /// For waste based on real I/O, use
    /// [`wasted_fetched_bytes`](Self::wasted_fetched_bytes). This field is kept
    /// with unchanged meaning for compatibility with existing consumers (the
    /// TUI and the status socket).
    pub wasted_bytes: u64,
    /// Total bytes **actually read from disk** within the window.
    ///
    /// What `mincore` skipped is not included. Corresponds to the denominator
    /// of `wasted_fetched_bytes`. The only honest number for "the real amount
    /// warmed".
    pub fetched_bytes: u64,
    /// Of the bytes actually read, those never opened before the grace window ended.
    ///
    /// The measured version of [`wasted_bytes`](Self::wasted_bytes). Paths that
    /// were only planned and read not a single byte contribute about 0, so "the
    /// amount that looks wasted" is separated from "the I/O actually thrown
    /// away".
    pub wasted_fetched_bytes: u64,
    /// Total bytes put in the plan within the window (corresponds to the
    /// denominator of [`wasted_bytes`](Self::wasted_bytes), but also includes
    /// what hit).
    ///
    /// `wasted_bytes / planned_bytes` approximates "the fraction of the plan thrown away".
    pub planned_bytes: u64,
    /// Number of ticks the numbers cover (the configured [`Config::history`]).
    ///
    /// Makes explicit that this is **the sum over this window, not a lifetime
    /// total**. In seconds it is `window_ticks × cycle` (`cycle` is exposed in
    /// the status snapshot). While the window is not yet full, such as right
    /// after startup, the number of ticks actually observed is smaller than
    /// this.
    pub window_ticks: usize,
    /// Precision per tick. Oldest first, for the TUI sparkline.
    pub precision_history: Vec<f32>,
    /// A few of the most frequent opens that were not warmed.
    ///
    /// When recall is low, **it cannot be improved without looking at what is
    /// in the denominator**. If what is being opened is logs or temporary cache
    /// files, prefetch is not missing them; they could never be prefetch
    /// targets in the first place. This field separates misses worth chasing
    /// from metric noise.
    pub top_uncovered: Vec<(std::path::PathBuf, u64)>,
}

impl Default for AccuracyView {
    fn default() -> Self {
        Self {
            available: false,
            precision: 0.0,
            recall: 0.0,
            recall_total: 0.0,
            recall_plan_attributed: 0.0,
            plan_attributed_opens: 0,
            resident_only_opens: 0,
            hits: 0,
            prefetched: 0,
            covered_opens: 0,
            eligible_opens: 0,
            recall_executable: 0.0,
            executable_opens: 0,
            executable_covered_opens: 0,
            io_performed: false,
            wasted_bytes: 0,
            fetched_bytes: 0,
            wasted_fetched_bytes: 0,
            planned_bytes: 0,
            window_ticks: 0,
            precision_history: Vec::new(),
            top_uncovered: Vec::new(),
        }
    }
}

/// One open observed in a tick.
#[derive(Debug, Clone)]
pub struct ObservedOpen {
    pub path: Arc<Path>,
    /// Whether it can be a prefetch target (`AdmissionPolicy::allow_map`).
    pub eligible: bool,
    /// Whether the opened file is an executable format. Decides the denominator
    /// of [`AccuracyView::recall_executable`].
    pub executable: bool,
}

/// From (path, eligible). Whether it is an executable format is unknown, so `false`.
impl From<(Arc<Path>, bool)> for ObservedOpen {
    fn from((path, eligible): (Arc<Path>, bool)) -> Self {
        Self {
            path,
            eligible,
            executable: false,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Entry {
    /// Bytes that were in the plan.
    bytes: u64,
    /// Bytes actually read from disk. 0 if all pages were resident.
    fetched: u64,
    /// Whether it entered the plan for the first time in this batch. Only these caused real I/O.
    fresh: bool,
    /// Whether it counts toward wasted bytes. False when prefetch is a no-op.
    counts_io: bool,
    hit: bool,
}

#[derive(Debug)]
struct Batch {
    scan_id: u64,
    entries: FxHashMap<Arc<Path>, Entry>,
    /// Paths left out of the plan because they were already resident.
    ///
    /// Used for matching recall, but **not included** in the precision
    /// denominator. Counting what was not warmed as "warmed and hit" is wrong,
    /// but counting it as "failed to warm" is just as wrong. It was in the page
    /// cache when opened, so from the user's point of view the result is no
    /// different from a hit.
    resident: FxHashSet<Arc<Path>>,
}

/// Recall aggregates for one tick.
///
/// `covered` is every eligible open that "was warm when opened".
/// `plan_attributed` is only the part of it hit by paths for which **a
/// prefetch was actually issued**; the rest was "not warmed but already
/// loaded" (the page cache's contribution).
#[derive(Debug, Clone, Copy, Default)]
struct Coverage {
    eligible: u64,
    covered: u64,
    plan_attributed: u64,
    /// Opens of executable formats within `eligible`, and those of them that were warm.
    executable: u64,
    executable_covered: u64,
}

#[derive(Debug, Clone, Copy, Default)]
struct Outcome {
    hits: u64,
    prefetched: u64,
    /// Waste based on plan length ([`AccuracyView::wasted_bytes`]).
    wasted_bytes: u64,
    planned_bytes: u64,
    fetched_bytes: u64,
    /// Waste based on actual reads ([`AccuracyView::wasted_fetched_bytes`]).
    wasted_fetched_bytes: u64,
}

pub struct AccuracyTracker {
    config: Config,
    /// Prefetch batches still within the grace period. Ascending `scan_id`.
    live: VecDeque<Batch>,
    /// Aggregates of batches that have left the window (for precision).
    outcomes: VecDeque<Outcome>,
    /// Recall numerator and denominator per tick (kept only for the window).
    coverage: VecDeque<Coverage>,
    /// Paths in the previous batch. Used to decide `fresh`.
    previous_paths: FxHashSet<Arc<Path>>,
    available: bool,
    /// Whether anything has ever been recorded with a prefetcher that performs real I/O.
    io_performed: bool,
    /// Count of eligible opens that were not warm, per path.
    ///
    /// Remembering every path seen would grow without limit with things whose
    /// names change every time, such as browser caches. Once the limit is
    /// reached, new paths are not added, and only those already being counted
    /// keep being counted. The goal is to know the top ones, and frequent ones
    /// get in before the limit is reached.
    uncovered: FxHashMap<Arc<Path>, u64>,
}

/// Upper bound on the paths [`AccuracyTracker::uncovered`] remembers.
const MAX_UNCOVERED_PATHS: usize = 4096;

/// Number of entries reported.
const TOP_UNCOVERED: usize = 12;

impl AccuracyTracker {
    pub fn new(config: Config) -> Self {
        Self {
            config,
            live: VecDeque::new(),
            outcomes: VecDeque::new(),
            coverage: VecDeque::new(),
            previous_paths: FxHashSet::default(),
            available: false,
            io_performed: false,
            uncovered: FxHashMap::default(),
        }
    }

    /// Sets whether opens can be observed.
    ///
    /// True only when fanotify could be started. Until this is called it stays
    /// false, and [`AccuracyView::available`] is false too.
    pub fn set_available(&mut self, available: bool) {
        self.available = available;
    }

    /// Records what was warmed in a tick.
    ///
    /// Called once per tick. `scan_id` must be monotonically increasing.
    ///
    /// `failed` takes the paths whose prefetch failed. A failed file is not
    /// warm, so whether it hits or misses tells nothing. Leaving it in the
    /// denominator would keep lowering precision just because a file without
    /// permission stays in the plan.
    ///
    /// `io_performed` is whether the prefetcher actually reads the disk
    /// ([`Prefetcher::performs_io`](crate::prefetch::Prefetcher::performs_io)).
    /// When false, prediction hits and misses are still recorded, but wasted
    /// bytes are not counted.
    ///
    /// Each record in `planned` holds "bytes planned" and "bytes actually read"
    /// separately ([`PrefetchRecord`]). Filling them from the plan length alone
    /// would count what `mincore` skipped as real I/O.
    pub fn record_prefetch<I, R>(
        &mut self,
        scan_id: u64,
        planned: I,
        skipped_resident: R,
        failed: &FxHashSet<Arc<Path>>,
        io_performed: bool,
    ) where
        I: IntoIterator<Item = PrefetchRecord>,
        R: IntoIterator<Item = Arc<Path>>,
    {
        self.io_performed |= io_performed;

        let mut entries: FxHashMap<Arc<Path>, Entry> = FxHashMap::default();
        let mut paths: FxHashSet<Arc<Path>> = FxHashSet::default();

        for record in planned {
            let path = record.path;
            if failed.contains(&path) {
                continue;
            }
            let fresh = !self.previous_paths.contains(&path);
            paths.insert(Arc::clone(&path));
            // Several segments of the same file can be present. Bytes are summed,
            // and hits are judged per file (opens do not distinguish segments).
            entries
                .entry(path)
                .and_modify(|e| {
                    e.bytes = e.bytes.saturating_add(record.planned_bytes);
                    e.fetched = e.fetched.saturating_add(record.fetched_bytes);
                })
                .or_insert(Entry {
                    bytes: record.planned_bytes,
                    fetched: record.fetched_bytes,
                    fresh,
                    // Without I/O, "read but not used" cannot happen.
                    counts_io: io_performed,
                    hit: false,
                });
        }

        self.previous_paths = paths;
        self.live.push_back(Batch {
            scan_id,
            entries,
            resident: skipped_resident.into_iter().collect(),
        });
        self.expire(scan_id);
    }

    /// Records the opens observed in a tick.
    ///
    /// Each element of `opens` is an [`ObservedOpen`]. A (path, whether that
    /// path can be a prefetch target) pair can also be passed (whether it is
    /// an executable format is treated as unknown).
    pub fn record_opens<I>(&mut self, opens: I)
    where
        I: IntoIterator,
        I::Item: Into<ObservedOpen>,
    {
        let mut eligible = 0u64;
        let mut covered = 0u64;
        let mut plan_attributed = 0u64;
        let mut executable = 0u64;
        let mut executable_covered = 0u64;

        for open in opens {
            let ObservedOpen {
                path,
                eligible: is_eligible,
                executable: is_executable,
            } = open.into();
            // Separate "warmed and hit" from "not warmed but loaded". These two
            // used to be collapsed into a single `found`, so it was impossible
            // to tell whether 82% of the recall numerator was due to prefetching
            // or to the page cache (measured: 1,676 of 6,264 covered came from
            // the plan).
            let mut planned_hit = false;
            let mut resident_hit = false;
            for batch in self.live.iter_mut() {
                if let Some(entry) = batch.entries.get_mut(&path) {
                    entry.hit = true;
                    planned_hit = true;
                }
                // Not warmed, but residency was confirmed. It was in the cache
                // when opened, so from the user's point of view the result is the
                // same as a hit.
                if batch.resident.contains(&path) {
                    resident_hit = true;
                }
            }
            let found = planned_hit || resident_hit;
            if is_eligible {
                eligible += 1;
                if is_executable {
                    executable += 1;
                    if found {
                        executable_covered += 1;
                    }
                }
                if found {
                    covered += 1;
                    if planned_hit {
                        plan_attributed += 1;
                    }
                } else if let Some(count) = self.uncovered.get_mut(&path) {
                    *count += 1;
                } else if self.uncovered.len() < MAX_UNCOVERED_PATHS {
                    self.uncovered.insert(path, 1);
                }
            }
        }

        self.coverage.push_back(Coverage {
            eligible,
            covered,
            plan_attributed,
            executable,
            executable_covered,
        });
        while self.coverage.len() > self.config.history {
            self.coverage.pop_front();
        }
    }

    /// Moves batches past the grace period into the aggregates.
    fn expire(&mut self, now: u64) {
        let horizon = self.config.horizon as u64;
        while let Some(front) = self.live.front() {
            // Judging by `now - scan_id > horizon` would drop that tick's batch
            // immediately when horizon=0. That is correct (no grace = only what
            // was observed within that tick counts as a hit).
            if now.saturating_sub(front.scan_id) <= horizon {
                break;
            }
            let batch = self.live.pop_front().expect("front checked above");
            let mut outcome = Outcome::default();
            for entry in batch.entries.values() {
                outcome.prefetched += 1;
                outcome.planned_bytes = outcome.planned_bytes.saturating_add(entry.bytes);
                if entry.hit {
                    outcome.hits += 1;
                } else if entry.fresh && entry.counts_io {
                    outcome.wasted_bytes = outcome.wasted_bytes.saturating_add(entry.bytes);
                }
                if !entry.counts_io {
                    // While prefetch is a no-op, "read" itself cannot happen.
                    continue;
                }
                outcome.fetched_bytes = outcome.fetched_bytes.saturating_add(entry.fetched);
                if entry.hit {
                    continue;
                }
                // Waste based on actual reads ignores `fresh`. Even for a path that
                // was also in the plan on the previous tick, if its pages were
                // evicted it really is read again. `fresh` is only "the condition
                // for not double counting the plan length".
                outcome.wasted_fetched_bytes =
                    outcome.wasted_fetched_bytes.saturating_add(entry.fetched);
            }
            self.outcomes.push_back(outcome);
            while self.outcomes.len() > self.config.history {
                self.outcomes.pop_front();
            }
        }
    }

    pub fn view(&self) -> AccuracyView {
        let mut hits = 0u64;
        let mut prefetched = 0u64;
        let mut wasted_bytes = 0u64;
        let mut planned_bytes = 0u64;
        let mut fetched_bytes = 0u64;
        let mut wasted_fetched_bytes = 0u64;
        let mut precision_history = Vec::with_capacity(self.outcomes.len());

        for outcome in &self.outcomes {
            hits += outcome.hits;
            prefetched += outcome.prefetched;
            wasted_bytes = wasted_bytes.saturating_add(outcome.wasted_bytes);
            planned_bytes = planned_bytes.saturating_add(outcome.planned_bytes);
            fetched_bytes = fetched_bytes.saturating_add(outcome.fetched_bytes);
            wasted_fetched_bytes =
                wasted_fetched_bytes.saturating_add(outcome.wasted_fetched_bytes);
            precision_history.push(ratio(outcome.hits, outcome.prefetched));
        }

        let (eligible_opens, covered_opens, plan_attributed_opens) = self
            .coverage
            .iter()
            .fold((0u64, 0u64, 0u64), |(e, c, a), row| {
                (e + row.eligible, c + row.covered, a + row.plan_attributed)
            });
        let recall = ratio(covered_opens, eligible_opens);
        let (executable_opens, executable_covered_opens) =
            self.coverage.iter().fold((0u64, 0u64), |(e, c), row| {
                (e + row.executable, c + row.executable_covered)
            });

        let mut top_uncovered: Vec<(std::path::PathBuf, u64)> = self
            .uncovered
            .iter()
            .map(|(path, count)| (path.to_path_buf(), *count))
            .collect();
        // Descending count. Ties go by path so the order does not vary per tick.
        top_uncovered.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        top_uncovered.truncate(TOP_UNCOVERED);

        AccuracyView {
            available: self.available,
            io_performed: self.io_performed,
            precision: ratio(hits, prefetched),
            recall,
            recall_total: recall,
            recall_plan_attributed: ratio(plan_attributed_opens, eligible_opens),
            plan_attributed_opens,
            resident_only_opens: covered_opens.saturating_sub(plan_attributed_opens),
            hits,
            prefetched,
            covered_opens,
            eligible_opens,
            recall_executable: ratio(executable_covered_opens, executable_opens),
            executable_opens,
            executable_covered_opens,
            wasted_bytes,
            fetched_bytes,
            wasted_fetched_bytes,
            planned_bytes,
            window_ticks: self.config.history,
            precision_history,
            top_uncovered,
        }
    }
}

/// For tests: builds a [`PrefetchRecord`] concisely.
#[cfg(test)]
fn rec(path: &str, planned_bytes: u64, fetched_bytes: u64) -> PrefetchRecord {
    PrefetchRecord {
        path: Arc::from(Path::new(path)),
        planned_bytes,
        fetched_bytes,
    }
}

/// Collapses division by 0 to 0.0. A zero denominator means "not measured
/// yet", not 0 accuracy, but [`AccuracyView::prefetched`] tells them apart, so
/// 0.0 is fine as a value.
fn ratio(numerator: u64, denominator: u64) -> f32 {
    if denominator == 0 {
        0.0
    } else {
        numerator as f32 / denominator as f32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> Arc<Path> {
        Arc::from(Path::new(s))
    }

    fn tracker(horizon: usize, history: usize) -> AccuracyTracker {
        let mut t = AccuracyTracker::new(Config { horizon, history });
        t.set_available(true);
        t
    }

    /// The normal path: no failures, real I/O.
    ///
    /// Passes plan length == actual reads (tests using this helper are not
    /// about resident skipping).
    fn record<const N: usize>(
        t: &mut AccuracyTracker,
        scan_id: u64,
        planned: [(Arc<Path>, u64); N],
    ) {
        t.record_prefetch(
            scan_id,
            planned.into_iter().map(|(path, bytes)| PrefetchRecord {
                path,
                planned_bytes: bytes,
                fetched_bytes: bytes,
            }),
            [],
            &FxHashSet::default(),
            true,
        );
    }

    #[test]
    fn view_is_unavailable_until_marked() {
        let t = AccuracyTracker::new(Config::default());
        assert!(!t.view().available, "not measurable without fanotify");
    }

    #[test]
    fn hit_within_horizon_counts() {
        let mut t = tracker(2, 100);
        record(&mut t, 1, [(p("/lib/a.so"), 100)]);
        t.record_opens([(p("/lib/a.so"), true)]);

        // Push it out of the window: scan_id 1 at now=4 gives now-1=3 > horizon=2, so it expires.
        for scan in 2..=4 {
            record(&mut t, scan, []);
        }

        let v = t.view();
        assert_eq!(v.hits, 1);
        assert_eq!(v.prefetched, 1);
        assert_eq!(v.precision, 1.0);
        assert_eq!(v.wasted_bytes, 0);
    }

    #[test]
    fn open_after_horizon_does_not_count() {
        let mut t = tracker(2, 100);
        record(&mut t, 1, [(p("/lib/a.so"), 100)]);
        for scan in 2..=4 {
            record(&mut t, scan, []);
        }
        // Batch 1 has already left the window. Being opened now does not make it a hit.
        t.record_opens([(p("/lib/a.so"), true)]);

        let v = t.view();
        assert_eq!(v.hits, 0);
        assert_eq!(v.prefetched, 1);
        assert_eq!(v.precision, 0.0);
        assert_eq!(
            v.wasted_bytes, 100,
            "what was not used counts as wasted bytes"
        );
    }

    #[test]
    fn repeated_plan_entries_count_bytes_once() {
        let mut t = tracker(1, 100);
        // Put the same file in the plan for 3 consecutive ticks. With mincore,
        // real I/O happens only the first time.
        record(&mut t, 1, [(p("/lib/a.so"), 100)]);
        record(&mut t, 2, [(p("/lib/a.so"), 100)]);
        record(&mut t, 3, [(p("/lib/a.so"), 100)]);
        for scan in 4..=6 {
            record(&mut t, scan, []);
        }

        let v = t.view();
        assert_eq!(v.prefetched, 3, "the decision itself was made 3 times");
        assert_eq!(
            v.wasted_bytes, 100,
            "only the first time was read from disk"
        );
    }

    #[test]
    fn multiple_segments_of_same_file_merge() {
        let mut t = tracker(1, 100);
        // Different segments of the same file. Opens do not distinguish
        // segments, so they fold into one.
        record(&mut t, 1, [(p("/lib/a.so"), 100), (p("/lib/a.so"), 200)]);
        for scan in 2..=3 {
            record(&mut t, scan, []);
        }

        let v = t.view();
        assert_eq!(v.prefetched, 1);
        assert_eq!(v.wasted_bytes, 300, "bytes are summed");
    }

    #[test]
    fn recall_only_counts_eligible_opens() {
        let mut t = tracker(3, 100);
        record(&mut t, 1, [(p("/lib/a.so"), 100)]);
        t.record_opens([
            (p("/lib/a.so"), true),      // eligible, warm
            (p("/lib/b.so"), true),      // eligible, not warm
            (p("/proc/meminfo"), false), // not eligible -> not in the denominator
            (p("/etc/hosts"), false),    // not eligible
        ]);

        let v = t.view();
        assert_eq!(v.eligible_opens, 2);
        assert_eq!(v.covered_opens, 1);
        assert_eq!(v.recall, 0.5);
    }

    #[test]
    fn recall_executable_counts_only_eligible_executable_opens() {
        // Data files that are merely opened are not learned, so in the recall
        // over all opens they enter the denominator as misses. The recall
        // restricted to executable formats leaves them out.
        let open = |path: &str, eligible, executable| ObservedOpen {
            path: p(path),
            eligible,
            executable,
        };
        let mut t = tracker(3, 100);
        record(&mut t, 1, [(p("/lib/a.so"), 100)]);
        t.record_opens([
            open("/lib/a.so", true, true),          // executable, warm
            open("/opt/app/Core.jar", true, true),  // executable, not warm
            open("/home/u/notes.txt", true, false), // data -> excluded from recall_executable
            open("/proc/x.so", false, true),        // not eligible -> in neither denominator
        ]);

        let v = t.view();
        assert_eq!((v.executable_covered_opens, v.executable_opens), (1, 2));
        assert_eq!(v.recall_executable, 0.5);
        assert_eq!(
            v.eligible_opens, 3,
            "the definition of recall over all opens is unchanged"
        );
        assert!((v.recall - 1.0 / 3.0).abs() < 1e-6);
    }

    #[test]
    fn history_bounds_both_windows() {
        let mut t = tracker(0, 3);
        for scan in 1..=20 {
            record(&mut t, scan, [(p("/lib/a.so"), 10)]);
            t.record_opens([(p("/lib/a.so"), true)]);
        }

        let v = t.view();
        assert!(
            v.precision_history.len() <= 3,
            "the precision history fits in history entries: {}",
            v.precision_history.len()
        );
        assert!(
            v.eligible_opens <= 3,
            "the recall window also fits in history entries: {}",
            v.eligible_opens
        );
    }

    #[test]
    fn horizon_zero_expires_immediately_on_next_tick() {
        let mut t = tracker(0, 100);
        record(&mut t, 1, [(p("/lib/a.so"), 100)]);
        // An open within the same tick is a hit.
        t.record_opens([(p("/lib/a.so"), true)]);
        record(&mut t, 2, []);

        let v = t.view();
        assert_eq!(v.hits, 1);
        assert_eq!(v.prefetched, 1);
    }

    #[test]
    fn empty_plan_produces_zero_denominator_not_nan() {
        let mut t = tracker(1, 100);
        for scan in 1..=5 {
            record(&mut t, scan, []);
        }
        let v = t.view();
        assert!(v.precision.is_finite());
        assert!(v.recall.is_finite());
        assert_eq!(v.prefetched, 0);
    }

    #[test]
    fn no_io_backend_reports_zero_wasted_bytes() {
        // With `--no-prefetch` / `prefetch_concurrency = 0` NoopPrefetcher is
        // selected, which plans but reads not a single byte. Reporting what was
        // not read as "read in vain" is wrong. Prediction hits and misses are
        // still useful, so recording continues.
        let mut t = tracker(0, 100);
        t.record_prefetch(
            1,
            [rec("/lib/a.so", 4096, 4096)],
            [],
            &FxHashSet::default(),
            false,
        );
        t.record_prefetch(2, [], [], &FxHashSet::default(), false);

        let v = t.view();
        assert!(!v.io_performed, "shows that no I/O was done");
        assert_eq!(
            v.wasted_bytes, 0,
            "what was not read is not counted as waste"
        );
        assert_eq!(
            v.prefetched, 1,
            "prediction hits and misses are still measured"
        );
    }

    #[test]
    fn io_flag_latches_once_a_real_backend_runs() {
        let mut t = tracker(0, 100);
        t.record_prefetch(
            1,
            [rec("/lib/a.so", 100, 100)],
            [],
            &FxHashSet::default(),
            false,
        );
        assert!(!t.view().io_performed);

        // Prefetch switched on via SIGHUP.
        t.record_prefetch(
            2,
            [rec("/lib/b.so", 200, 200)],
            [],
            &FxHashSet::default(),
            true,
        );
        t.record_prefetch(3, [], [], &FxHashSet::default(), true);

        let v = t.view();
        assert!(v.io_performed);
        assert_eq!(
            v.wasted_bytes, 200,
            "only what had I/O is counted. The 100 from the noop period is not included"
        );
    }

    #[test]
    fn failed_paths_are_excluded_from_the_denominator() {
        // Leaving files that could not be warmed in the denominator keeps
        // lowering precision just because a file without permission stays in
        // the plan, mixing prediction quality with read failures.
        let mut t = tracker(0, 100);
        let failed: FxHashSet<Arc<Path>> = [p("/lib/denied.so")].into_iter().collect();
        t.record_prefetch(
            1,
            [rec("/lib/ok.so", 100, 100), rec("/lib/denied.so", 999, 999)],
            [],
            &failed,
            true,
        );
        t.record_opens([(p("/lib/ok.so"), true)]);
        t.record_prefetch(2, [], [], &FxHashSet::default(), true);

        let v = t.view();
        assert_eq!(v.prefetched, 1, "failed files are not used for judging");
        assert_eq!(v.hits, 1);
        assert_eq!(v.precision, 1.0);
        assert_eq!(
            v.wasted_bytes, 0,
            "the 999 failed bytes are not counted as waste either"
        );
    }

    #[test]
    fn fresh_flag_resets_when_path_leaves_the_plan() {
        let mut t = tracker(0, 100);
        record(&mut t, 1, [(p("/lib/a.so"), 100)]);
        record(&mut t, 2, []); // leaves the plan
        record(&mut t, 3, [(p("/lib/a.so"), 100)]); // enters again = read from disk again
        record(&mut t, 4, []);

        let v = t.view();
        assert_eq!(
            v.wasted_bytes, 200,
            "once it leaves the plan, it is counted again as fresh next time"
        );
    }
}

#[cfg(test)]
mod uncovered_tests {
    use super::*;

    fn path(s: &str) -> Arc<Path> {
        Arc::from(Path::new(s))
    }

    /// Opens that were not warm appear, most frequent first.
    ///
    /// Recall alone does not tell whether a miss is worth chasing or is outside
    /// prefetch's scope, like logs or temporary files. Show what is in the
    /// denominator.
    #[test]
    fn uncovered_opens_are_reported_most_frequent_first() {
        let mut tracker = AccuracyTracker::new(Config::default());
        tracker.set_available(true);

        for _ in 0..5 {
            tracker.record_opens([(path("/var/log/syslog"), true)]);
        }
        for _ in 0..2 {
            tracker.record_opens([(path("/usr/lib/libfoo.so"), true)]);
        }

        let view = tracker.view();
        assert_eq!(view.top_uncovered.len(), 2);
        assert_eq!(
            view.top_uncovered[0],
            (std::path::PathBuf::from("/var/log/syslog"), 5)
        );
        assert_eq!(
            view.top_uncovered[1],
            (std::path::PathBuf::from("/usr/lib/libfoo.so"), 2)
        );
    }

    /// Opens that were warm are not counted as misses.
    #[test]
    fn a_covered_open_is_not_reported_as_uncovered() {
        let mut tracker = AccuracyTracker::new(Config::default());
        tracker.set_available(true);
        tracker.record_prefetch(
            1,
            [rec("/usr/lib/libfoo.so", 1024, 1024)],
            [],
            &Default::default(),
            true,
        );
        tracker.record_opens([(path("/usr/lib/libfoo.so"), true)]);

        assert!(tracker.view().top_uncovered.is_empty());
    }

    /// Ineligible opens are not counted. What is not in the denominator is not a miss either.
    #[test]
    fn an_ineligible_open_is_not_reported() {
        let mut tracker = AccuracyTracker::new(Config::default());
        tracker.set_available(true);
        tracker.record_opens([(path("/proc/self/stat"), false)]);
        assert!(tracker.view().top_uncovered.is_empty());
    }

    /// Paths whose names change every time do not grow it without bound.
    ///
    /// Browser caches get a different name on every open. Without a limit, a
    /// table meant for diagnostics keeps eating memory.
    #[test]
    fn the_table_stops_growing_at_the_cap() {
        let mut tracker = AccuracyTracker::new(Config::default());
        tracker.set_available(true);
        for i in 0..(MAX_UNCOVERED_PATHS + 500) {
            tracker.record_opens([(path(&format!("/tmp/cache/{i}")), true)]);
        }
        assert_eq!(tracker.uncovered.len(), MAX_UNCOVERED_PATHS);
    }

    /// After the limit is reached, paths already being counted keep being counted.
    ///
    /// Stopping completely at the limit would undercount frequent files.
    #[test]
    fn known_paths_keep_counting_after_the_cap() {
        let mut tracker = AccuracyTracker::new(Config::default());
        tracker.set_available(true);
        let hot = path("/usr/lib/hot.so");
        tracker.record_opens([(hot.clone(), true)]);
        for i in 0..(MAX_UNCOVERED_PATHS + 100) {
            tracker.record_opens([(path(&format!("/tmp/cache/{i}")), true)]);
        }
        tracker.record_opens([(hot.clone(), true)]);

        assert_eq!(tracker.uncovered.get(&hot).copied(), Some(2));
    }
}

#[cfg(test)]
mod resident_tests {
    use super::*;

    fn path(s: &str) -> Arc<Path> {
        Arc::from(Path::new(s))
    }

    /// Opens of files left out of the plan because they were known to be resident are not misses.
    ///
    /// Regression test. The planner leaves resident maps out of the plan (a
    /// correct optimization). They were left out of recall matching, so **the
    /// better the optimization worked, the lower its own recall**. In
    /// measurements the top misses became `libc.so.6` and `/etc/ld.so.cache`,
    /// and those had not failed to warm; they were confirmed resident.
    #[test]
    fn an_open_of_a_file_known_resident_counts_as_covered() {
        let mut tracker = AccuracyTracker::new(Config::default());
        tracker.set_available(true);
        tracker.record_prefetch(
            1,
            [],
            [path("/usr/lib/libc.so.6")],
            &FxHashSet::default(),
            true,
        );
        tracker.record_opens([(path("/usr/lib/libc.so.6"), true)]);

        let view = tracker.view();
        assert_eq!(view.covered_opens, 1, "already resident is not a miss");
        assert_eq!(view.recall, 1.0);
        assert!(view.top_uncovered.is_empty());
    }

    /// But it is not included in the precision denominator.
    ///
    /// Counting what was not warmed as "warmed and hit" would make precision
    /// 100% even when prefetch does nothing.
    #[test]
    fn a_resident_skip_does_not_count_towards_precision() {
        let mut tracker = AccuracyTracker::new(Config::default());
        tracker.set_available(true);
        tracker.record_prefetch(
            1,
            [],
            [path("/usr/lib/libc.so.6")],
            &FxHashSet::default(),
            true,
        );
        tracker.record_opens([(path("/usr/lib/libc.so.6"), true)]);
        // Let the grace period pass to send it to the aggregates.
        for scan in 2..10 {
            tracker.record_prefetch(scan, [], [], &FxHashSet::default(), true);
        }

        let view = tracker.view();
        assert_eq!(
            view.prefetched, 0,
            "what was not warmed is not in the denominator"
        );
        assert_eq!(view.hits, 0);
    }
}

#[cfg(test)]
mod fetched_waste_tests {
    use super::*;

    fn tracker(horizon: usize, history: usize) -> AccuracyTracker {
        let mut t = AccuracyTracker::new(Config { horizon, history });
        t.set_available(true);
        t
    }

    /// `wasted_bytes` based on plan length overstates by three orders of
    /// magnitude. The measured version is correct.
    ///
    /// Regression test. On a real machine (40-minute window),
    /// `wasted_bytes = 31.16 GB`, while the actual disk read in the same window
    /// was 7.2 MiB (**about 1,860x**). The planner allocates the budget without
    /// looking at residency, so most of the plan is skipped by `mincore` and
    /// not a single byte is read. A field claiming "read but not used" is then
    /// useless for judgment.
    #[test]
    fn wasted_bytes_follows_real_reads_not_the_plan() {
        let mut t = tracker(0, 100);
        // Planned 1 GiB, could read only 4 KiB, and it was never opened.
        t.record_prefetch(
            1,
            [rec("/lib/big.so", 1 << 30, 4096)],
            [],
            &Default::default(),
            true,
        );
        t.record_prefetch(2, [], [], &Default::default(), true);

        let v = t.view();
        assert_eq!(v.planned_bytes, 1 << 30, "amount planned");
        assert_eq!(v.fetched_bytes, 4096, "amount actually read");
        assert_eq!(
            v.wasted_fetched_bytes, 4096,
            "only the 4 KiB actually read was wasted"
        );
        assert_eq!(
            v.wasted_bytes,
            1 << 30,
            "the existing field stays based on plan length for compatibility \
             (the docs state that it overstates)"
        );
    }

    /// If not a single byte was read, the waste is 0 too.
    ///
    /// This is normal in the steady state (a machine with room in the page
    /// cache): a plan is made every tick, yet the actual reads are close to 0.
    /// The old field reported tens of GB in the same situation.
    #[test]
    fn nothing_read_means_nothing_wasted() {
        let mut t = tracker(0, 100);
        t.record_prefetch(
            1,
            [rec("/lib/warm.so", 1 << 30, 0)],
            [],
            &Default::default(),
            true,
        );
        t.record_prefetch(2, [], [], &Default::default(), true);

        let v = t.view();
        assert_eq!(v.fetched_bytes, 0);
        assert_eq!(
            v.wasted_fetched_bytes, 0,
            "what was not read is not counted as waste"
        );
        assert!(
            v.wasted_bytes > 0,
            "the old field based on plan length is unchanged"
        );
    }

    /// A path that hit is not waste in the actual reads either.
    #[test]
    fn a_hit_path_contributes_nothing_to_wasted_fetched() {
        let mut t = tracker(0, 100);
        t.record_prefetch(
            1,
            [rec("/lib/a.so", 1000, 700)],
            [],
            &Default::default(),
            true,
        );
        t.record_opens([(Arc::from(Path::new("/lib/a.so")), true)]);
        t.record_prefetch(2, [], [], &Default::default(), true);

        let v = t.view();
        assert_eq!(v.hits, 1);
        assert_eq!(
            v.fetched_bytes, 700,
            "the amount read itself stays in the window"
        );
        assert_eq!(v.wasted_fetched_bytes, 0);
    }

    /// Actual reads do not depend on `fresh`.
    ///
    /// Even for a path that was also in the plan on the previous tick, if its
    /// pages were evicted it really is read again. The old field based on plan
    /// length looks at `fresh` "so as not to double count the same plan", and
    /// that reasoning does not apply to the measured value.
    #[test]
    fn real_reads_count_even_when_the_path_was_already_planned() {
        let mut t = tracker(0, 100);
        t.record_prefetch(
            1,
            [rec("/lib/a.so", 100, 60)],
            [],
            &Default::default(),
            true,
        );
        t.record_prefetch(
            2,
            [rec("/lib/a.so", 100, 60)],
            [],
            &Default::default(),
            true,
        );
        t.record_prefetch(3, [], [], &Default::default(), true);

        let v = t.view();
        assert_eq!(v.wasted_fetched_bytes, 120, "both times were actually read");
        assert_eq!(
            v.wasted_bytes, 100,
            "the old field counts only the fresh part (unchanged)"
        );
    }

    /// While prefetch is a no-op, actual reads and waste are 0.
    #[test]
    fn a_no_io_backend_keeps_the_fetched_numbers_at_zero() {
        let mut t = tracker(0, 100);
        t.record_prefetch(
            1,
            [rec("/lib/a.so", 4096, 4096)],
            [],
            &Default::default(),
            false,
        );
        t.record_prefetch(2, [], [], &Default::default(), false);

        let v = t.view();
        assert_eq!(v.fetched_bytes, 0);
        assert_eq!(v.wasted_fetched_bytes, 0);
    }

    /// The numbers are "the sum over the window", not a lifetime total.
    ///
    /// Reading `wasted_bytes` without knowing it is a 40-minute window invites
    /// mistaking it for a lifetime total. Shows that old values drop out as the
    /// window moves.
    #[test]
    fn the_numbers_are_a_rolling_window_not_a_lifetime_total() {
        let mut t = tracker(0, 2);
        t.record_prefetch(
            1,
            [rec("/lib/a.so", 1000, 500)],
            [],
            &Default::default(),
            true,
        );
        for scan in 2..=3 {
            t.record_prefetch(scan, [], [], &Default::default(), true);
        }
        let inside = t.view();
        assert_eq!(inside.fetched_bytes, 500, "still within the window");
        assert_eq!(
            inside.window_ticks, 2,
            "the window length is always reported"
        );

        // The window is 2 ticks, so the first batch drops out of it.
        for scan in 4..=6 {
            t.record_prefetch(scan, [], [], &Default::default(), true);
        }
        let after = t.view();
        assert_eq!(
            after.fetched_bytes, 0,
            "gone once out of the window (not cumulative)"
        );
        assert_eq!(after.wasted_bytes, 0);
        assert_eq!(after.wasted_fetched_bytes, 0);
    }
}

#[cfg(test)]
mod attribution_tests {
    use super::*;

    fn path(s: &str) -> Arc<Path> {
        Arc::from(Path::new(s))
    }

    fn tracker(horizon: usize, history: usize) -> AccuracyTracker {
        let mut t = AccuracyTracker::new(Config { horizon, history });
        t.set_available(true);
        t
    }

    /// Splits the recall numerator into "the plan hit" and "it was loaded already".
    ///
    /// Measured (40-minute window): of 18,053 eligible opens / 6,264 covered
    /// (recall 0.347), **1,676 came from the plan (9.3% of eligible opens)**,
    /// and the remaining 4,588 were "not warmed but already loaded when
    /// opened". Looking only at the all-hits recall misreads this as the result
    /// of prefetching.
    #[test]
    fn plan_hits_and_page_cache_credit_are_separate() {
        let mut t = tracker(2, 100);
        // /lib/planned.so had a prefetch actually issued. /lib/warm.so was left
        // out of the plan by the residency check.
        t.record_prefetch(
            1,
            [rec("/lib/planned.so", 100, 100)],
            [path("/lib/warm.so")],
            &Default::default(),
            true,
        );
        t.record_opens([
            (path("/lib/planned.so"), true),
            (path("/lib/warm.so"), true),
        ]);

        let v = t.view();
        assert_eq!(v.eligible_opens, 2);
        assert_eq!(
            v.covered_opens, 2,
            "the meaning of the existing recall is unchanged"
        );
        assert_eq!(v.recall, 1.0);
        assert_eq!(v.recall_total, v.recall, "recall_total equals recall");
        assert_eq!(
            v.plan_attributed_opens, 1,
            "only what was actually prefetched"
        );
        assert_eq!(
            v.resident_only_opens, 1,
            "the rest is the page cache's contribution"
        );
        assert_eq!(v.recall_plan_attributed, 0.5);
    }

    /// A missed open is attributed to neither.
    #[test]
    fn a_miss_is_attributed_to_neither_side() {
        let mut t = tracker(2, 100);
        t.record_prefetch(
            1,
            [rec("/lib/planned.so", 100, 100)],
            [],
            &Default::default(),
            true,
        );
        t.record_opens([
            (path("/lib/planned.so"), true),
            (path("/lib/cold.so"), true),
            (path("/proc/self/stat"), false),
        ]);

        let v = t.view();
        assert_eq!(
            v.eligible_opens, 2,
            "ineligible opens are not in the denominator"
        );
        assert_eq!(v.plan_attributed_opens, 1);
        assert_eq!(v.resident_only_opens, 0);
        assert_eq!(v.recall, 0.5);
        assert_eq!(v.recall_plan_attributed, 0.5);
    }

    /// With recall from residency rescue alone, the plan-attributed part is 0.
    ///
    /// This is the real machine's steady state: the top 32 scored maps (libc
    /// and others, 0.79-0.99) all `planned=false`, skipped_resident 3,436/tick.
    #[test]
    fn residency_only_coverage_attributes_nothing_to_the_plan() {
        let mut t = tracker(2, 100);
        t.record_prefetch(
            1,
            [],
            [path("/usr/lib/libc.so.6")],
            &Default::default(),
            true,
        );
        t.record_opens([(path("/usr/lib/libc.so.6"), true)]);

        let v = t.view();
        assert_eq!(v.recall, 1.0, "treated as a hit, as before");
        assert_eq!(v.recall_plan_attributed, 0.0, "the plan issued nothing");
        assert_eq!(v.resident_only_opens, 1);
    }

    /// Attribution also rolls with the window (not cumulative).
    #[test]
    fn attribution_rolls_with_the_window() {
        let mut t = tracker(0, 2);
        t.record_prefetch(1, [rec("/lib/a.so", 10, 10)], [], &Default::default(), true);
        t.record_opens([(path("/lib/a.so"), true)]);
        assert_eq!(t.view().plan_attributed_opens, 1);

        for scan in 2..=6 {
            t.record_prefetch(scan, [], [], &Default::default(), true);
            // The engine calls this every tick even with no opens. This moves the window.
            t.record_opens(std::iter::empty::<ObservedOpen>());
        }
        let v = t.view();
        assert_eq!(v.plan_attributed_opens, 0, "gone once out of the window");
        assert_eq!(v.covered_opens, 0);
    }
}
