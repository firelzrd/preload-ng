#![forbid(unsafe_code)]

//! A single snapshot type for exposing the engine's internal state.
//!
//! The TUI, the status socket and the bench harness all need "what the engine
//! looks like right now". Giving each of the three its own interface would
//! triplicate the definition of the state and invite fixing only one of them.
//! The [`StatusSnapshot`] defined here is the only representation; only the
//! delivery path (an in-process `watch` channel / NDJSON over a Unix socket)
//! differs.
//!
//! Construction is confined to the free function [`build_snapshot`]. The
//! engine only publishes, so the snapshot's contents can be unit tested as a
//! pure transformation with no I/O.

use crate::domain::{MapId, MemStat};
use crate::metrics::{AccuracyView, PrefetchRecord};
use crate::observation::{AdmissionPolicyStats, SourceStats};
use crate::prediction::Prediction;
use crate::prediction::PredictorStatus;
use crate::prefetch::{PrefetchPlan, PrefetchReport};
use crate::stores::Stores;
use half::f16;
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// Representation version of the snapshot.
///
/// `preload-ng top` may connect to a daemon of a different version. When
/// fields are added or removed, detecting the mismatch and warning is better
/// than silently showing a display with parts missing. Bump this only for
/// breaking changes (removing a field or changing its meaning).
///
/// In 2, `counts.markov_edges` became `counts.model_entries` (`Option<usize>`).
/// This removed a specific model's vocabulary from a generic type, so both the
/// name and the type changed.
pub const STATUS_SCHEMA_VERSION: u32 = 2;

/// Number of top predictions included by default. Sending more than the TUI
/// can show on one screen is wasted.
pub const DEFAULT_TOP_N: usize = 32;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct StatusSnapshot {
    pub schema_version: u32,
    /// Daemon version (`CARGO_PKG_VERSION`).
    pub app_version: String,
    /// Not the time elapsed since the last tick ended, but the sequence number
    /// as of when the tick started.
    pub scan_id: u64,
    /// The model's internal logical time (seconds). Not wall-clock time but accumulated cycles.
    pub model_time: u64,
    pub uptime: Duration,
    pub cycle: Duration,
    /// Name of the prefetch backend actually selected.
    pub backend: String,
    pub counts: Counts,
    pub memory: Option<MemoryView>,
    pub timings: TickTimings,
    pub prefetch: PrefetchView,
    pub accuracy: AccuracyView,
    pub top_exes: Vec<ScoredExe>,
    /// Maps with the highest scores. **Exactly the order in which they enter the plan.**
    ///
    /// Answers "what is it trying to warm". `top_exes` alone does not show how
    /// exe scores propagated to maps. Read side by side with the top misses
    /// ([`AccuracyView::top_uncovered`]), it shows whether a map failed to be
    /// warmed because "it is not among the candidates" or because "it was cut
    /// by the budget".
    pub top_maps: Vec<ScoredMap>,
    pub admission: Option<AdmissionPolicyStats>,
    /// Statistics per source. procfs / fanotify / plugins are listed side by side.
    pub sources: Vec<SourceStats>,
    /// Predictor state. `Some` only when an out-of-process predictor is used.
    ///
    /// Shows when the configured predictor and the implementation actually
    /// running disagree (fallback).
    pub predictor: Option<PredictorStatus>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Counts {
    pub exes: usize,
    pub maps: usize,
    /// Number of entries the prediction model remembers.
    ///
    /// `None` means "not observable". An out-of-process model holds its own
    /// state, so the daemon cannot count it. Reporting 0 would be
    /// indistinguishable from an empty model.
    pub model_entries: Option<usize>,
    pub active_exes: usize,
    /// Number of maps with a positive score = number of prefetch candidates.
    ///
    /// The difference from `maps` is what the predictor fails to pick up, and
    /// the difference from [`PrefetchView::planned_maps`] is what the budget cut.
    /// Both are reported to tell which one is at work. If there are few
    /// candidates while budget is left over, what needs fixing is the
    /// predictor, not the budget allocation.
    pub scored_maps: usize,
    /// Number of exes / maps newly observed in the most recent tick.
    pub new_exes: usize,
    pub new_maps: usize,
    /// Number dropped after the retention period. If this does not grow, the
    /// bookkeeping only ever grows.
    pub gone_exes: usize,
    pub gone_maps: usize,
    /// Number of files opened in the most recent tick but not learned because
    /// they are not executable formats.
    ///
    /// Data files read as input (search targets, documents, logs) show up
    /// here. For the learning rules see `observation::executable`.
    pub unlearned_opens: usize,
}

/// Memory-related values. All units are **bytes**.
///
/// [`MemStat`] is in KB (`ProcfsScanner::read_memstat` divides by 1024), but to
/// avoid consumers mixing up units, it is normalized to bytes here before
/// being exposed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MemoryView {
    pub total_bytes: u64,
    pub available_bytes: u64,
    pub free_bytes: u64,
    pub cached_bytes: u64,
    /// Budget the planner decided it may use.
    pub budget_bytes: u64,
    /// Bytes that actually entered the plan.
    pub planned_bytes: u64,
}

/// Time taken by each stage of the tick.
///
/// Split by stage so that when things get slow, the cause need not be
/// guessed. The prefetch stage in particular includes I/O waits, so mixing it
/// with the other stages makes CPU cost impossible to assess.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TickTimings {
    pub scan: Duration,
    pub update: Duration,
    /// Model training. Runs every tick regardless of `dopredict`.
    pub learn: Duration,
    pub predict: Duration,
    pub plan: Duration,
    pub prefetch: Duration,
    /// Building this status snapshot itself. Included in `total`.
    ///
    /// This used to be outside the measurement, so the roughly 17 seconds per
    /// cycle it took showed up nowhere (see `top_scored_maps`).
    pub status: Duration,
    pub total: Duration,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PrefetchView {
    /// Number of maps that entered the plan.
    pub planned_maps: usize,
    /// Number of maps actually processed.
    pub issued_maps: usize,
    /// Bytes that entered the plan.
    ///
    /// With `total_bytes` it is unclear "a total of what". The same value is
    /// kept under a deliberate name so the relation
    /// `planned_bytes >= fetched_bytes` is easy to follow.
    pub planned_bytes: u64,
    /// Bytes that entered the plan (the same value as [`planned_bytes`](Self::planned_bytes)).
    ///
    /// Kept with unchanged meaning for compatibility with existing consumers
    /// (the TUI and old status socket clients). New readers should use
    /// `planned_bytes`.
    pub total_bytes: u64,
    /// Bytes that were not in the page cache and were actually fetched.
    pub fetched_bytes: u64,
    /// Bytes skipped because they were already resident.
    ///
    /// If this makes up most of `total_bytes`, the planner is spending most of
    /// the budget on things "already loaded". The budget is finite, so useful
    /// maps that are still cold are left out of the plan by that much.
    pub skipped_cached_bytes: u64,
    /// Number of candidates left out of the plan because they were known to be resident.
    ///
    /// If this is large even when `planned_maps` is 0, it is not that there is
    /// nothing to warm but that **everything is already warm**. Without telling
    /// these two apart, the normal steady state and a state where prediction
    /// is not working look the same.
    pub skipped_resident_maps: usize,
    /// Bytes left out of the plan because they were known to be resident.
    ///
    /// The count alone does not tell "how much of the budget's worth was
    /// skipped". Also used to quantify when the recall numerator comes from the
    /// page cache rather than the plan (the amount not warmed but loaded).
    pub skipped_resident_bytes: u64,
    pub failures: usize,
    /// Maps of the plan left unread because memory ran short while reading.
    pub not_reached: usize,
    /// How many times the budget was checked again while reading (about
    /// `16 ln(budget / read size)` when the budget is drained, none when it never runs low).
    pub memory_checks: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ScoredExe {
    pub path: String,
    pub score: f32,
    pub maps: usize,
    pub bytes: u64,
}

/// One scored map.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ScoredMap {
    pub path: String,
    pub score: f32,
    pub bytes: u64,
    /// Whether it entered this tick's plan.
    ///
    /// If it has a high score but is not in, it was dropped by the budget or the residency check.
    pub planned: bool,
}

/// Input to snapshot construction.
///
/// Ten arguments in a row get mixed up at the call site, so they are grouped
/// in a struct. It holds only references, so nothing is copied.
pub struct SnapshotInput<'a> {
    pub scan_id: u64,
    pub uptime: Duration,
    pub cycle: Duration,
    pub backend: &'a str,
    pub stores: &'a Stores,
    pub prediction: &'a Prediction,
    pub plan: &'a PrefetchPlan,
    pub report: &'a PrefetchReport,
    pub memstat: Option<MemStat>,
    pub timings: TickTimings,
    pub accuracy: AccuracyView,
    pub admission: Option<AdmissionPolicyStats>,
    pub sources: Vec<SourceStats>,
    pub predictor: Option<PredictorStatus>,
    /// Number of entries the prediction model remembers. `None` if it cannot be counted.
    pub model_entries: Option<usize>,
    pub new_exes: usize,
    pub new_maps: usize,
    pub gone_exes: usize,
    pub gone_maps: usize,
    pub unlearned_opens: usize,
    pub top_n: usize,
}

/// Builds a [`StatusSnapshot`]. No side effects.
pub fn build_snapshot(input: SnapshotInput<'_>) -> StatusSnapshot {
    let SnapshotInput {
        scan_id,
        uptime,
        cycle,
        backend,
        stores,
        prediction,
        plan,
        report,
        memstat,
        timings,
        accuracy,
        admission,
        sources,
        predictor,
        model_entries,
        new_exes,
        new_maps,
        gone_exes,
        gone_maps,
        unlearned_opens,
        top_n,
    } = input;

    let counts = Counts {
        exes: stores.exes.len(),
        maps: stores.maps.len(),
        model_entries,
        active_exes: stores.active.exes().len(),
        scored_maps: prediction.map_scores.positive(stores),
        new_exes,
        new_maps,
        gone_exes,
        gone_maps,
        unlearned_opens,
    };

    let memory = memstat.map(|mem| MemoryView {
        // MemStat is in KB. Saturating so the u64 multiplication back to bytes does not overflow.
        total_bytes: mem.total.saturating_mul(1024),
        available_bytes: mem.available.saturating_mul(1024),
        free_bytes: mem.free.saturating_mul(1024),
        cached_bytes: mem.cached.saturating_mul(1024),
        budget_bytes: plan.budget_bytes,
        planned_bytes: plan.total_bytes,
    });

    StatusSnapshot {
        schema_version: STATUS_SCHEMA_VERSION,
        app_version: env!("CARGO_PKG_VERSION").to_string(),
        scan_id,
        model_time: stores.model_time,
        uptime,
        cycle,
        backend: backend.to_string(),
        counts,
        memory,
        timings,
        prefetch: PrefetchView {
            planned_maps: plan.maps.len(),
            issued_maps: report.num_maps,
            planned_bytes: plan.total_bytes,
            total_bytes: report.total_bytes,
            fetched_bytes: report.fetched_bytes,
            skipped_cached_bytes: report.skipped_cached_bytes,
            skipped_resident_maps: plan.skipped_resident.len(),
            skipped_resident_bytes: skipped_resident_bytes(plan, stores),
            failures: report.failures.len(),
            not_reached: report.not_reached.len(),
            memory_checks: report.memory_checks,
        },
        accuracy,
        top_exes: top_scored_exes(stores, prediction, top_n),
        top_maps: top_scored_maps(stores, prediction, plan, top_n),
        admission,
        sources,
        predictor,
    }
}

/// Returns the top `top_n` maps by score, together with whether each entered the plan.
///
/// **Nothing per map is sorted.** Maps that share a set of exes share a score,
/// so only their classes are sorted ([`crate::prediction::MapScores::ranked`])
/// and the first `top_n` maps are read off them. Once every map with a
/// positive score was sorted, comparing ties by path: when a recursive grep
/// swelled the maps to 6 million, they all had the same score derived from the
/// same exe, and outside the tick it used up one core for about 17 seconds per
/// cycle (measured: 2.65 seconds for 1 million ties).
///
/// Ties are broken by class, then by `MapId`. If the order of ties varied per
/// tick the TUI rows would flicker, so the order must be deterministic, but it
/// does not have to be the path.
fn top_scored_maps(
    stores: &Stores,
    prediction: &Prediction,
    plan: &PrefetchPlan,
    top_n: usize,
) -> Vec<ScoredMap> {
    let planned: rustc_hash::FxHashSet<MapId> = plan.maps.iter().copied().collect();
    // Already in rank order: descending score, ties by class, then by MapId.
    let scored: Vec<(MapId, f32)> = prediction
        .map_scores
        .ranked(stores)
        .take(top_n)
        .map(|(id, score)| (id, score.to_f32()))
        .collect();
    scored
        .into_iter()
        .filter_map(|(id, score)| {
            let map = stores.maps.get(id)?;
            Some(ScoredMap {
                path: map.path.to_string_lossy().into_owned(),
                score,
                bytes: map.length,
                planned: planned.contains(&id),
            })
        })
        .collect()
}

/// Sorts exes by descending prediction score and returns the top `top_n`.
///
/// Ties in score are broken by path. If the order of ties varied per tick the
/// TUI rows would flicker and become unreadable, so the order must be
/// deterministic. Exes are orders of magnitude fewer than maps, so sorting all
/// of them is fine.
fn top_scored_exes(stores: &Stores, prediction: &Prediction, top_n: usize) -> Vec<ScoredExe> {
    if top_n == 0 {
        return Vec::new();
    }

    let mut scored: Vec<(&crate::domain::ExeKey, f16, usize, u64)> = prediction
        .exe_scores
        .iter()
        .filter(|(_, score)| **score > f16::ZERO)
        .filter_map(|(exe_id, score)| {
            let exe = stores.exes.get(*exe_id)?;
            let (maps, bytes) = exe_map_footprint(stores, *exe_id);
            Some((&exe.key, *score, maps, bytes))
        })
        .collect();

    scored.sort_unstable_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    scored.truncate(top_n);

    scored
        .into_iter()
        .map(|(key, score, maps, bytes)| ScoredExe {
            path: key.path().to_string_lossy().into_owned(),
            score: score.to_f32(),
            maps,
            bytes,
        })
        .collect()
}

fn exe_map_footprint(stores: &Stores, exe_id: crate::domain::ExeId) -> (usize, u64) {
    let mut count = 0usize;
    let mut bytes = 0u64;
    for map_id in stores.exe_maps.maps_for_exe(exe_id) {
        if let Some(map) = stores.maps.get(map_id) {
            count += 1;
            bytes = bytes.saturating_add(map.length);
        }
    }
    (count, bytes)
}

/// The set of paths of the maps in the plan. For passing to accuracy measurement.
pub fn planned_paths(plan: &PrefetchPlan, stores: &Stores) -> Vec<std::sync::Arc<std::path::Path>> {
    let mut paths = Vec::with_capacity(plan.maps.len());
    for map_id in &plan.maps {
        if let Some(map) = stores.maps.get(*map_id) {
            paths.push(map.path.clone());
        }
    }
    paths
}

/// (path, planned bytes, actually read bytes) of the maps in the plan. For
/// passing to wasted-byte measurement.
///
/// The actual reads come from [`PrefetchReport::fetched_per_path`]. Filling
/// them from the plan length alone would count what was "planned but skipped
/// by `mincore`" as real I/O, and the wasted bytes would be three orders of
/// magnitude off (measured: nominal wasted 31.16 GB / actual disk read
/// 7.2 MiB).
///
/// Different segments of the same file can enter the plan. The executor's
/// actual reads are summed **per path**, so putting the same value on every
/// segment would double count. The actual reads are attached only to the
/// first entry for each path.
pub fn planned_records(
    plan: &PrefetchPlan,
    stores: &Stores,
    report: &PrefetchReport,
) -> Vec<PrefetchRecord> {
    let mut out = Vec::with_capacity(plan.maps.len());
    let mut claimed: rustc_hash::FxHashSet<std::sync::Arc<std::path::Path>> =
        rustc_hash::FxHashSet::default();
    let not_reached: rustc_hash::FxHashSet<MapId> = report.not_reached.iter().copied().collect();
    for map_id in plan.maps.iter().filter(|id| !not_reached.contains(*id)) {
        let Some(map) = stores.maps.get(*map_id) else {
            continue;
        };
        let fetched_bytes = if claimed.insert(map.path.clone()) {
            report.fetched_per_path.get(&map.path).copied().unwrap_or(0)
        } else {
            0
        };
        out.push(PrefetchRecord {
            path: map.path.clone(),
            planned_bytes: map.length,
            fetched_bytes,
        });
    }
    out
}

/// Total bytes of the maps left out of the plan because they were known to be resident.
///
/// The planner leaves maps confirmed resident out of the plan (a correct
/// optimization). Its scale cannot be measured by count alone. When top-scored
/// maps such as libc all end up here, it means much of the recall numerator is
/// "not warmed but already loaded".
fn skipped_resident_bytes(plan: &PrefetchPlan, stores: &Stores) -> u64 {
    plan.skipped_resident
        .iter()
        .filter_map(|id| stores.maps.get(*id))
        .map(|map| map.length)
        .fold(0u64, |sum, length| sum.saturating_add(length))
}

/// Paths of the maps left out of the plan because they were known to be resident.
///
/// Needed so that accuracy measurement can tell "failed to warm" from "did not need warming".
pub fn resident_paths(
    plan: &PrefetchPlan,
    stores: &Stores,
) -> Vec<std::sync::Arc<std::path::Path>> {
    plan.skipped_resident
        .iter()
        .filter_map(|id| stores.maps.get(*id).map(|map| map.path.clone()))
        .collect()
}

/// Returns the `MapId`s in the plan as is (a helper for tests).
pub fn planned_ids(plan: &PrefetchPlan) -> &[MapId] {
    &plan.maps
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{ExeKey, MapSegment};

    fn stores_with(exes: &[(&str, &[(&str, u64)])]) -> Stores {
        let mut stores = Stores::default();
        for (exe_path, maps) in exes {
            let exe_id = stores.ensure_exe(ExeKey::new(*exe_path));
            for (map_path, len) in *maps {
                let map_id = stores.ensure_map(MapSegment::new(*map_path, 0, *len, 0));
                stores.attach_map(exe_id, map_id);
            }
        }
        stores
    }

    fn base_input<'a>(
        stores: &'a Stores,
        prediction: &'a Prediction,
        plan: &'a PrefetchPlan,
        report: &'a PrefetchReport,
    ) -> SnapshotInput<'a> {
        SnapshotInput {
            scan_id: 7,
            uptime: Duration::from_secs(120),
            cycle: Duration::from_secs(20),
            backend: "readahead",
            stores,
            prediction,
            plan,
            report,
            memstat: None,
            timings: TickTimings::default(),
            accuracy: AccuracyView::default(),
            admission: None,
            sources: Vec::new(),
            predictor: None,
            model_entries: Some(0),
            new_exes: 0,
            new_maps: 0,
            gone_exes: 0,
            gone_maps: 0,
            unlearned_opens: 0,
            top_n: DEFAULT_TOP_N,
        }
    }

    #[test]
    fn counts_reflect_stores() {
        let stores = stores_with(&[
            ("/usr/bin/a", &[("/lib/a1.so", 100), ("/lib/a2.so", 200)]),
            ("/usr/bin/b", &[("/lib/b1.so", 300)]),
        ]);
        let prediction = Prediction::default();
        let plan = PrefetchPlan {
            maps: Vec::new(),
            total_bytes: 0,
            budget_bytes: 0,
            skipped_resident: Vec::new(),
            memory_policy: None,
            sort: Default::default(),
            segment_cap: 0,
        };
        let report = PrefetchReport::default();

        let snap = build_snapshot(base_input(&stores, &prediction, &plan, &report));

        assert_eq!(snap.counts.exes, 2);
        assert_eq!(snap.counts.maps, 3);
        assert_eq!(snap.schema_version, STATUS_SCHEMA_VERSION);
        assert_eq!(snap.scan_id, 7);
    }

    #[test]
    fn memory_view_converts_kb_to_bytes() {
        let stores = Stores::default();
        let prediction = Prediction::default();
        let plan = PrefetchPlan {
            maps: Vec::new(),
            total_bytes: 4096,
            budget_bytes: 8192,
            skipped_resident: Vec::new(),
            memory_policy: None,
            sort: Default::default(),
            segment_cap: 0,
        };
        let report = PrefetchReport::default();

        let mut input = base_input(&stores, &prediction, &plan, &report);
        input.memstat = Some(MemStat {
            total: 1024,
            available: 512,
            free: 256,
            cached: 128,
            pagein: 0,
            pageout: 0,
        });

        let snap = build_snapshot(input);
        let mem = snap.memory.expect("memstat provided");
        assert_eq!(mem.total_bytes, 1024 * 1024);
        assert_eq!(mem.available_bytes, 512 * 1024);
        assert_eq!(mem.budget_bytes, 8192);
        assert_eq!(mem.planned_bytes, 4096);
    }

    #[test]
    fn top_exes_sorted_by_score_then_path() {
        let stores = stores_with(&[
            ("/usr/bin/low", &[("/lib/l.so", 10)]),
            ("/usr/bin/high", &[("/lib/h1.so", 20), ("/lib/h2.so", 30)]),
            ("/usr/bin/aaa_tie", &[("/lib/t1.so", 40)]),
            ("/usr/bin/zzz_tie", &[("/lib/t2.so", 50)]),
        ]);

        let mut prediction = Prediction::default();
        for (id, exe) in stores.exes.iter() {
            let score = match exe.key.path().to_str().unwrap() {
                "/usr/bin/high" => 0.9,
                "/usr/bin/low" => 0.1,
                _ => 0.5, // the two tied entries
            };
            prediction.exe_scores.insert(id, f16::from_f32(score));
        }

        let plan = PrefetchPlan {
            maps: Vec::new(),
            total_bytes: 0,
            budget_bytes: 0,
            skipped_resident: Vec::new(),
            memory_policy: None,
            sort: Default::default(),
            segment_cap: 0,
        };
        let report = PrefetchReport::default();
        let snap = build_snapshot(base_input(&stores, &prediction, &plan, &report));

        let paths: Vec<&str> = snap.top_exes.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(
            paths,
            vec![
                "/usr/bin/high",
                "/usr/bin/aaa_tie",
                "/usr/bin/zzz_tie",
                "/usr/bin/low",
            ],
            "ties are ordered deterministically by ascending path"
        );

        let high = &snap.top_exes[0];
        assert_eq!(high.maps, 2);
        assert_eq!(high.bytes, 50);
    }

    #[test]
    fn top_exes_respects_top_n_and_skips_zero_scores() {
        let stores = stores_with(&[
            ("/usr/bin/a", &[("/lib/a.so", 1)]),
            ("/usr/bin/b", &[("/lib/b.so", 1)]),
            ("/usr/bin/zero", &[("/lib/z.so", 1)]),
        ]);

        let mut prediction = Prediction::default();
        for (id, exe) in stores.exes.iter() {
            let score = if exe.key.path().ends_with("zero") {
                0.0
            } else {
                0.5
            };
            prediction.exe_scores.insert(id, f16::from_f32(score));
        }

        let plan = PrefetchPlan {
            maps: Vec::new(),
            total_bytes: 0,
            budget_bytes: 0,
            skipped_resident: Vec::new(),
            memory_policy: None,
            sort: Default::default(),
            segment_cap: 0,
        };
        let report = PrefetchReport::default();

        let mut input = base_input(&stores, &prediction, &plan, &report);
        input.top_n = 1;
        let snap = build_snapshot(input);
        assert_eq!(snap.top_exes.len(), 1);

        let mut input = base_input(&stores, &prediction, &plan, &report);
        input.top_n = 10;
        let snap = build_snapshot(input);
        assert_eq!(
            snap.top_exes.len(),
            2,
            "an exe with score 0 is not a candidate, so it is not included"
        );

        let mut input = base_input(&stores, &prediction, &plan, &report);
        input.top_n = 0;
        let snap = build_snapshot(input);
        assert!(snap.top_exes.is_empty());
    }

    #[test]
    fn snapshot_roundtrips_through_json() {
        let stores = stores_with(&[("/usr/bin/a", &[("/lib/a.so", 128)])]);
        let prediction = Prediction::default();
        let plan = PrefetchPlan {
            maps: Vec::new(),
            total_bytes: 0,
            budget_bytes: 0,
            skipped_resident: Vec::new(),
            memory_policy: None,
            sort: Default::default(),
            segment_cap: 0,
        };
        let report = PrefetchReport::default();
        let snap = build_snapshot(base_input(&stores, &prediction, &plan, &report));

        // The status socket is NDJSON, so a round trip must give an equal value.
        let line = serde_json::to_string(&snap).expect("serialize");
        assert!(!line.contains('\n'), "no newline inside one NDJSON line");
        let back: StatusSnapshot = serde_json::from_str(&line).expect("deserialize");
        assert_eq!(snap, back);
    }
}

#[cfg(test)]
mod scored_map_tests {
    use super::*;
    use crate::domain::{ExeKey, MapSegment};

    /// Maps with high scores appear together with whether they entered the plan.
    ///
    /// Without this, "is it failing to be warmed because it is not among the
    /// candidates, or because the budget cut it" cannot be told apart. In fact,
    /// when `libc.so.6` became the top miss, there was no way to judge whether
    /// it was not a candidate or had been left out of the plan.
    #[test]
    fn top_maps_show_whether_each_one_made_the_plan() {
        let mut stores = Stores::default();
        let exe = stores.ensure_exe(ExeKey::new("/usr/bin/app"));
        let hot = stores.ensure_map(MapSegment::new("/lib/hot.so", 0, 4096, 0));
        let cold = stores.ensure_map(MapSegment::new("/lib/cold.so", 0, 8192, 0));
        stores.attach_map(exe, hot);
        stores.attach_map(exe, cold);

        let mut prediction = Prediction::default();
        prediction.map_scores.pin(hot, f16::from_f32(0.9));
        prediction.map_scores.pin(cold, f16::from_f32(0.1));

        // A situation where the budget let only hot into the plan.
        let plan = PrefetchPlan {
            maps: vec![hot],
            total_bytes: 4096,
            budget_bytes: 4096,
            skipped_resident: Vec::new(),
            memory_policy: None,
            sort: Default::default(),
            segment_cap: 0,
        };

        let top = top_scored_maps(&stores, &prediction, &plan, 10);
        assert_eq!(top.len(), 2, "every map with a positive score appears");
        assert_eq!(top[0].path, "/lib/hot.so", "descending score");
        assert!(top[0].planned, "what entered the plan is planned");
        assert_eq!(top[1].path, "/lib/cold.so");
        assert!(
            !top[1].planned,
            "what was left out of the plan is not planned"
        );
        assert_eq!(top[1].bytes, 8192);
    }

    /// Maps with score 0 are not shown. Listing things that are not even
    /// candidates makes it unreadable.
    #[test]
    fn top_maps_select_the_best_without_sorting_everything_and_break_ties_by_id() {
        // Select only the top. Ties (maps derived from the same exe all have
        // the same score) are broken by MapId order, giving the same order
        // every time.
        let mut stores = Stores::default();
        let exe = stores.ensure_exe(ExeKey::new("/usr/bin/grep"));
        let mut prediction = Prediction::default();
        let mut tied = Vec::new();
        for i in 0..1000 {
            let id = stores.ensure_map(MapSegment::new(format!("/data/f{i:04}"), 0, 4096, 0));
            stores.attach_map(exe, id);
            prediction.map_scores.pin(id, f16::from_f32(0.25));
            tied.push(id);
        }
        let best = stores.ensure_map(MapSegment::new("/lib/best.so", 0, 4096, 0));
        stores.attach_map(exe, best);
        prediction.map_scores.pin(best, f16::from_f32(0.9));

        let top = top_scored_maps(&stores, &prediction, &PrefetchPlan::empty(), 3);
        tied.sort();
        let expected: Vec<String> = std::iter::once("/lib/best.so".to_string())
            .chain(
                tied[..2]
                    .iter()
                    .map(|id| stores.maps.get(*id).unwrap().path.display().to_string()),
            )
            .collect();
        let got: Vec<String> = top.iter().map(|m| m.path.clone()).collect();
        assert_eq!(got, expected);
        assert_eq!(
            top_scored_maps(&stores, &prediction, &PrefetchPlan::empty(), 3)
                .iter()
                .map(|m| m.path.clone())
                .collect::<Vec<_>>(),
            got,
            "the same order every time"
        );
        assert!(top_scored_maps(&stores, &prediction, &PrefetchPlan::empty(), 0).is_empty());
    }

    #[test]
    fn maps_scoring_zero_are_left_out() {
        let mut stores = Stores::default();
        let exe = stores.ensure_exe(ExeKey::new("/usr/bin/app"));
        let map = stores.ensure_map(MapSegment::new("/lib/x.so", 0, 4096, 0));
        stores.attach_map(exe, map);

        let mut prediction = Prediction::default();
        prediction.map_scores.pin(map, f16::ZERO);

        assert!(top_scored_maps(&stores, &prediction, &PrefetchPlan::empty(), 10).is_empty());
    }

    /// The number left out because they were known to be resident is reported.
    ///
    /// If this is large even when `planned_maps` is 0, it is not that there is
    /// nothing to warm but that everything is already warm. Without telling
    /// them apart, the normal steady state and a state where prediction is not
    /// working look the same.
    #[test]
    fn the_view_reports_how_many_candidates_were_already_warm() {
        let mut stores = Stores::default();
        let exe = stores.ensure_exe(ExeKey::new("/usr/bin/app"));
        let warm = stores.ensure_map(MapSegment::new("/lib/warm.so", 0, 4096, 0));
        stores.attach_map(exe, warm);

        let prediction = Prediction::default();
        let plan = PrefetchPlan {
            maps: Vec::new(),
            total_bytes: 0,
            budget_bytes: 1024,
            skipped_resident: vec![warm],
            memory_policy: None,
            sort: Default::default(),
            segment_cap: 0,
        };
        let report = PrefetchReport::default();
        let snap = build_snapshot(SnapshotInput {
            scan_id: 1,
            uptime: std::time::Duration::from_secs(1),
            cycle: std::time::Duration::from_secs(20),
            backend: "readahead",
            stores: &stores,
            prediction: &prediction,
            plan: &plan,
            report: &report,
            memstat: None,
            timings: TickTimings::default(),
            accuracy: AccuracyView::default(),
            admission: None,
            sources: Vec::new(),
            predictor: None,
            model_entries: Some(0),
            new_exes: 0,
            new_maps: 0,
            gone_exes: 0,
            gone_maps: 0,
            unlearned_opens: 0,
            top_n: DEFAULT_TOP_N,
        });

        assert_eq!(snap.prefetch.planned_maps, 0);
        assert_eq!(snap.prefetch.skipped_resident_maps, 1);
    }
}

#[cfg(test)]
mod metric_compat_tests {
    use super::*;
    use crate::domain::{ExeKey, MapSegment};
    use serde_json::Value;

    fn arc_path(path: &str) -> std::sync::Arc<std::path::Path> {
        std::sync::Arc::from(std::path::Path::new(path))
    }

    fn stores_with_maps(maps: &[(&str, u64)]) -> Stores {
        let mut stores = Stores::default();
        let exe = stores.ensure_exe(ExeKey::new("/usr/bin/app"));
        for (path, len) in maps {
            let map_id = stores.ensure_map(MapSegment::new(*path, 0, *len, 0));
            stores.attach_map(exe, map_id);
        }
        stores
    }

    fn ids(stores: &Stores, paths: &[&str]) -> Vec<MapId> {
        paths
            .iter()
            .filter_map(|path| {
                stores
                    .maps
                    .iter()
                    .find(|(_, map)| map.path.as_ref() == std::path::Path::new(*path))
                    .map(|(id, _)| id)
            })
            .collect()
    }

    /// The plan length and the actual reads are passed as separate things.
    ///
    /// The executor skips loaded pages with `mincore`, so for a 1 GiB plan the
    /// actual reads are close to 0. The old version, which passed only the plan
    /// length, counted what it did not read as "read but not used" (measured:
    /// nominal 31.16 GB / actual read 7.2 MiB).
    #[test]
    fn planned_records_carry_planned_and_fetched_separately() {
        let stores = stores_with_maps(&[("/lib/cold.so", 4096), ("/lib/warm.so", 8192)]);
        let ids = ids(&stores, &["/lib/cold.so", "/lib/warm.so"]);
        let plan = PrefetchPlan {
            maps: ids.clone(),
            total_bytes: 12288,
            budget_bytes: 1 << 20,
            skipped_resident: Vec::new(),
            memory_policy: None,
            sort: Default::default(),
            segment_cap: 0,
        };
        let report = PrefetchReport {
            num_maps: 2,
            total_bytes: 12288,
            fetched_bytes: 4096,
            skipped_cached_bytes: 8192,
            fully_resident: Vec::new(),
            failures: Vec::new(),
            fetched_per_path: [(arc_path("/lib/cold.so"), 4096)].into_iter().collect(),
            not_reached: Vec::new(),
            memory_checks: 0,
        };

        let records = planned_records(&plan, &stores, &report);
        assert_eq!(records.len(), 2);
        let cold = records
            .iter()
            .find(|r| r.path.to_str() == Some("/lib/cold.so"))
            .expect("cold");
        let warm = records
            .iter()
            .find(|r| r.path.to_str() == Some("/lib/warm.so"))
            .expect("warm");
        assert_eq!((cold.planned_bytes, cold.fetched_bytes), (4096, 4096));
        assert_eq!(
            (warm.planned_bytes, warm.fetched_bytes),
            (8192, 0),
            "the resident-skipped part is not in the actual reads"
        );
    }

    /// Actual reads are not double counted for different segments of the same file.
    ///
    /// The executor's actual reads are summed **per path**. Putting the same
    /// value on every segment would double them when accuracy measurement sums
    /// per path.
    #[test]
    fn two_segments_of_one_file_do_not_double_count_reads() {
        let mut stores = Stores::default();
        let exe = stores.ensure_exe(ExeKey::new("/usr/bin/app"));
        let first = stores.ensure_map(MapSegment::new("/lib/two.so", 0, 1000, 0));
        let second = stores.ensure_map(MapSegment::new("/lib/two.so", 4096, 2000, 0));
        stores.attach_map(exe, first);
        stores.attach_map(exe, second);

        let plan = PrefetchPlan {
            maps: vec![first, second],
            total_bytes: 3000,
            budget_bytes: 1 << 20,
            skipped_resident: Vec::new(),
            memory_policy: None,
            sort: Default::default(),
            segment_cap: 0,
        };
        let report = PrefetchReport {
            num_maps: 2,
            total_bytes: 3000,
            fetched_bytes: 1500,
            skipped_cached_bytes: 1500,
            fully_resident: Vec::new(),
            failures: Vec::new(),
            fetched_per_path: [(arc_path("/lib/two.so"), 1500)].into_iter().collect(),
            not_reached: Vec::new(),
            memory_checks: 0,
        };

        let records = planned_records(&plan, &stores, &report);
        let total_fetched: u64 = records.iter().map(|r| r.fetched_bytes).sum();
        let total_planned: u64 = records.iter().map(|r| r.planned_bytes).sum();
        assert_eq!(
            total_planned, 3000,
            "the plan length is the sum over segments"
        );
        assert_eq!(total_fetched, 1500, "actual reads counted only once");
    }

    /// Old clients do not break when new fields are added.
    ///
    /// The status socket is also visible to `preload-ng top` of other versions.
    /// If **merely adding** a field made old JSON unreadable, the old TUI would
    /// go down the moment only the daemon was updated first. This checks with
    /// real data that `#[serde(default)]` is in effect.
    #[test]
    fn a_snapshot_without_the_new_fields_still_parses() {
        let stores = stores_with_maps(&[("/lib/a.so", 4096)]);
        let prediction = Prediction::default();
        let plan = PrefetchPlan::empty();
        let report = PrefetchReport::default();
        let snapshot = build_snapshot(SnapshotInput {
            scan_id: 3,
            uptime: Duration::from_secs(60),
            cycle: Duration::from_secs(20),
            backend: "readahead",
            stores: &stores,
            prediction: &prediction,
            plan: &plan,
            report: &report,
            memstat: None,
            timings: TickTimings::default(),
            // Values an old daemon actually sent (wasted 31.16 GB based on plan length).
            accuracy: AccuracyView {
                available: true,
                recall: 0.347,
                wasted_bytes: 31_157_369_595,
                ..AccuracyView::default()
            },
            admission: None,
            sources: Vec::new(),
            predictor: None,
            model_entries: Some(0),
            new_exes: 0,
            new_maps: 0,
            gone_exes: 0,
            gone_maps: 0,
            unlearned_opens: 0,
            top_n: DEFAULT_TOP_N,
        });

        let mut wire = serde_json::to_value(&snapshot).expect("serialize");
        // Remove the added fields from the JSON = the JSON an old daemon sends.
        for key in [
            "fetched_bytes",
            "wasted_fetched_bytes",
            "planned_bytes",
            "window_ticks",
        ] {
            wire["accuracy"]
                .as_object_mut()
                .expect("accuracy object")
                .remove(key);
        }
        wire["prefetch"]
            .as_object_mut()
            .expect("prefetch object")
            .remove("planned_bytes");
        // Unknown fields added in the future are ignored too.
        wire["accuracy"]["a_field_from_the_future"] = Value::from(7);

        let back: StatusSnapshot = serde_json::from_value(wire).expect("old JSON is readable");
        assert_eq!(back.accuracy.recall, 0.347, "old fields remain as is");
        assert_eq!(back.accuracy.wasted_bytes, 31_157_369_595);
        assert_eq!(
            back.accuracy.fetched_bytes, 0,
            "missing fields take the default"
        );
        assert_eq!(back.accuracy.wasted_fetched_bytes, 0);
        assert_eq!(back.accuracy.window_ticks, 0);
        assert_eq!(back.prefetch.planned_bytes, 0);
        assert_eq!(back.schema_version, STATUS_SCHEMA_VERSION);
    }

    /// `planned_bytes` is the same value as `total_bytes` (an alias for naming).
    #[test]
    fn prefetch_view_names_the_planned_bytes() {
        let stores = Stores::default();
        let prediction = Prediction::default();
        let plan = PrefetchPlan {
            maps: Vec::new(),
            total_bytes: 9000,
            budget_bytes: 10000,
            skipped_resident: Vec::new(),
            memory_policy: None,
            sort: Default::default(),
            segment_cap: 0,
        };
        let report = PrefetchReport {
            num_maps: 0,
            total_bytes: 9000,
            fetched_bytes: 1000,
            skipped_cached_bytes: 8000,
            fully_resident: Vec::new(),
            failures: Vec::new(),
            fetched_per_path: Default::default(),
            not_reached: Vec::new(),
            memory_checks: 0,
        };
        let snapshot = build_snapshot(SnapshotInput {
            scan_id: 1,
            uptime: Duration::from_secs(1),
            cycle: Duration::from_secs(20),
            backend: "readahead",
            stores: &stores,
            prediction: &prediction,
            plan: &plan,
            report: &report,
            memstat: None,
            timings: TickTimings::default(),
            accuracy: AccuracyView::default(),
            admission: None,
            sources: Vec::new(),
            predictor: None,
            model_entries: Some(0),
            new_exes: 0,
            new_maps: 0,
            gone_exes: 0,
            gone_maps: 0,
            unlearned_opens: 0,
            top_n: DEFAULT_TOP_N,
        });
        assert_eq!(snapshot.prefetch.planned_bytes, 9000);
        assert_eq!(
            snapshot.prefetch.planned_bytes, snapshot.prefetch.total_bytes,
            "the same value under another name"
        );
    }
}
