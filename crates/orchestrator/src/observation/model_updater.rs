#![forbid(unsafe_code)]

use crate::domain::{ExeId, ExeKey, MapId, MapKey, MapSegment};
use crate::error::Error;
use crate::observation::{
    AdmissionDecision, AdmissionPolicy, CandidateExe, Completeness, Observation, ObservationEvent,
    ObservationOrigin,
};
use crate::stores::{Forgotten, Stores};
use config::Config;
use rustc_hash::{FxHashMap, FxHashSet};
use std::path::Path;
use std::sync::Arc;
use tracing::{debug, info, trace};

/// The changes one tick of observation made to the model.
///
/// This is also the input to the prediction model. For implementations that cannot read
/// `Stores` (out-of-process models), it is the only material for keeping their own state.
#[derive(Debug, Default, Clone)]
pub struct ModelDelta {
    pub new_exes: Vec<ExeKey>,
    pub new_maps: Vec<MapKey>,
    pub running_now: Vec<ExeKey>,
    pub stopped_now: Vec<ExeKey>,
    pub rejected: Vec<(ExeKey, super::RejectReason)>,
    pub partial_exes: Vec<ExeKey>,
    /// The seconds of model time this tick accounted for.
    ///
    /// Quantities the model integrates over time (Markov's `both_running_time` and so on)
    /// use this. It cannot be recomputed from `Stores::last_accounting_time` because, by the
    /// time `apply` returns, that has already advanced to `model_time`.
    pub period: u64,
    /// The number of exes and maps removed for exceeding the retention period.
    pub forgotten: Forgotten,
    /// The number of files that were opened but not learned because they are not
    /// executables (`observation::executable`).
    pub unlearned_opens: usize,
    /// Exes some source observed this tick (only those put into the model).
    ///
    /// `running_now` is limited to what procfs could say "started running", and short-lived
    /// programs only fanotify can see (`git --version` finishes in 5ms) are not in it. This
    /// is the only way a predictor that cannot read `Stores` can learn "what was used".
    pub seen_exes: Vec<ExeKey>,
}

pub trait ModelUpdater: Send + Sync {
    fn apply(
        &mut self,
        stores: &mut Stores,
        observation: &Observation,
        policy: &dyn AdmissionPolicy,
    ) -> Result<ModelDelta, Error>;
}

#[derive(Debug, Clone)]
pub struct DefaultModelUpdater {
    active_window: u64,
    retention: u64,
    /// Per process: the mapping list it last reported and the maps that list became.
    processes: FxHashMap<u32, ProcessMemo>,
    /// Per exe: the processes it last had and the admission decision for them.
    exes: FxHashMap<Arc<Path>, ExeMemo>,
}

/// A process and its mapping list, as one `ProcessMaps` reports them.
type ProcessList = (u32, Arc<[MapSegment]>);

/// What one process's mapping list came to the last time it was looked at.
#[derive(Debug, Clone)]
struct ProcessMemo {
    exe_path: Arc<Path>,
    maps: Arc<[MapSegment]>,
    /// Per mapping of `maps`, the map it is in the stores (`None` if the admission policy
    /// left it out).
    ids: Vec<Option<MapId>>,
}

#[derive(Debug, Clone)]
struct ExeMemo {
    /// Sorted.
    pids: Vec<u32>,
    decision: AdmissionDecision,
    exe_id: Option<ExeId>,
}

/// Moves the freshness of every map of `pids` (as remembered in `memos`) to `now`. False if
/// one of them is no longer in the stores, in which case the caller takes the full path.
fn refresh_maps(
    stores: &mut Stores,
    memos: &FxHashMap<u32, ProcessMemo>,
    pids: &[u32],
    now: u64,
) -> bool {
    for pid in pids {
        let Some(memo) = memos.get(pid) else {
            return false;
        };
        for id in memo.ids.iter().flatten() {
            if !stores.maps.touch(*id, now) {
                return false;
            }
        }
    }
    true
}

impl DefaultModelUpdater {
    pub fn new(config: &Config) -> Self {
        Self {
            active_window: config.model.active_window.as_secs(),
            retention: config.model.retention.as_secs(),
            processes: FxHashMap::default(),
            exes: FxHashMap::default(),
        }
    }
}

impl ModelUpdater for DefaultModelUpdater {
    fn apply(
        &mut self,
        stores: &mut Stores,
        observation: &Observation,
        policy: &dyn AdmissionPolicy,
    ) -> Result<ModelDelta, Error> {
        let hint = observation.len() / 2;
        let mut candidates: FxHashMap<Arc<Path>, CandidateExe> =
            FxHashMap::with_capacity_and_hasher(hint, Default::default());
        let mut running_paths: FxHashSet<Arc<Path>> =
            FxHashSet::with_capacity_and_hasher(hint, Default::default());
        // Exes observed from any origin. The active set uses these. fanotify can also answer
        // "was it used recently".
        let mut seen_paths: FxHashSet<Arc<Path>> =
            FxHashSet::with_capacity_and_hasher(hint, Default::default());
        let mut now = stores.model_time;
        let mut unlearned_opens = 0usize;
        // Mapping lists per exe, one per process, from `ProcessMaps`.
        let mut processes: FxHashMap<Arc<Path>, Vec<ProcessList>> = FxHashMap::default();
        // Exes that also had mappings reported one at a time (`MapSeen`) this cycle.
        let mut singles: FxHashSet<Arc<Path>> = FxHashSet::default();

        for event in observation {
            match event {
                ObservationEvent::ObsBegin { time, .. } => {
                    now = *time;
                }
                // **Only `ProcMaps` origin is accounted as running.** All fanotify can say is
                // "this exe opened a file within the observation window", and it may already
                // have exited. Treating that as running means, since running exes score 0,
                // **the shorter-lived and more frequently run a program is, the less it gets
                // warmed**, which hits exactly the programs prefetch should help most.
                //
                // The exe itself goes into the model from either origin. Knowing it exists
                // and judging whether it is running now are separate things.
                ObservationEvent::ExeSeen { path, pid, origin } => {
                    if *origin == ObservationOrigin::ProcMaps {
                        running_paths.insert(path.clone());
                    }
                    seen_paths.insert(path.clone());
                    candidates
                        .entry(path.clone())
                        .or_insert_with(|| CandidateExe::new(path.clone(), *pid));
                }
                // **For files that were only opened, only executables are learned.** Mapped
                // files are resources the program uses whatever their type, but most
                // non-executable files that were merely opened are inputs and cannot be
                // predicted from the exe (one recursive grep added 5.97 million entries). The
                // reasons and the check are in `observation::executable`.
                //
                // Otherwise the origin does not matter. procfs's "is mapped" and fanotify's
                // "an executable was opened" are the same evidence: "this exe uses this file".
                ObservationEvent::MapSeen { origin, map, .. }
                    if *origin == ObservationOrigin::FileOpen && !map.executable =>
                {
                    unlearned_opens += 1;
                }
                ObservationEvent::ProcessMaps {
                    exe_path,
                    pid,
                    maps,
                } => {
                    candidates
                        .entry(exe_path.clone())
                        .or_insert_with(|| CandidateExe::new(exe_path.clone(), *pid));
                    processes
                        .entry(exe_path.clone())
                        .or_default()
                        .push((*pid, maps.clone()));
                }
                ObservationEvent::MapSeen {
                    exe_path,
                    map,
                    origin: _,
                } => {
                    singles.insert(exe_path.clone());
                    let candidate = candidates
                        .entry(exe_path.clone())
                        .or_insert_with(|| CandidateExe::new(exe_path.clone(), 0));
                    if policy.allow_map(&map.path) {
                        candidate.total_size = candidate.total_size.saturating_add(map.length);
                        candidate.maps.push(map.clone());
                    } else {
                        candidate.rejected_maps.push(map.path.clone());
                    }
                }
                ObservationEvent::MemStat { .. } => {}
                ObservationEvent::ObsEnd { .. } => {}
            }
        }

        let mut delta = ModelDelta {
            unlearned_opens,
            ..Default::default()
        };
        let mut active_exe_ids = FxHashSet::default();

        let mut live_pids: FxHashSet<u32> = FxHashSet::default();
        for (path, mut candidate) in candidates.into_iter() {
            let processes = processes.remove(&path).unwrap_or_default();
            let mut pids: Vec<u32> = processes.iter().map(|(pid, _)| *pid).collect();
            pids.sort_unstable();
            live_pids.extend(pids.iter().copied());

            // **Unchanged since last cycle: skip the mappings as a whole.** A cycle reports
            // about 100,000 mappings and nearly all of them were reported, identically, the
            // cycle before; looking each one up again in the map table and the exe-map index
            // was 27 ms of every cycle. The procfs source hands out the same list while a
            // process's mappings do not change, so an unchanged process is recognised by
            // pointer, and an exe whose processes are all unchanged gets the decision and the
            // maps it got then. Only the maps' freshness has to move forward.
            if !singles.contains(&path)
                && !processes.is_empty()
                && let Some(memo) = self.exes.get(&path)
                && memo.pids == pids
                && processes.iter().all(|(pid, maps)| {
                    self.processes
                        .get(pid)
                        .is_some_and(|p| Arc::ptr_eq(&p.maps, maps) && p.exe_path == path)
                })
            {
                match &memo.decision {
                    AdmissionDecision::Reject { reason } => {
                        delta
                            .rejected
                            .push((ExeKey::from_arc(path.clone()), reason.clone()));
                        continue;
                    }
                    AdmissionDecision::Defer => continue,
                    AdmissionDecision::Accept { completeness } => {
                        if let Some(exe_id) = memo.exe_id
                            && stores.exes.get(exe_id).is_some()
                            && refresh_maps(stores, &self.processes, &pids, now)
                        {
                            if let Some(exe) = stores.exes.get_mut(exe_id) {
                                exe.last_seen_time = Some(now);
                            }
                            let exe_key = ExeKey::from_arc(path.clone());
                            if *completeness == Completeness::Partial {
                                delta.partial_exes.push(exe_key.clone());
                            }
                            if seen_paths.contains(&path) {
                                active_exe_ids.insert(exe_id);
                                delta.seen_exes.push(exe_key);
                            }
                            continue;
                        }
                        // A map or the exe was removed since; take the full path.
                    }
                }
            }

            // The full path: every mapping through the admission policy and the stores.
            // Per process, where each mapping went in `candidate.maps` (`None`: left out).
            let mut layout: Vec<(ProcessList, Vec<Option<usize>>)> =
                Vec::with_capacity(processes.len());
            for (pid, maps) in processes {
                let mut positions = Vec::with_capacity(maps.len());
                for segment in maps.iter() {
                    if policy.allow_map(&segment.path) {
                        let mut segment = segment.clone();
                        segment.update_time = now;
                        candidate.total_size = candidate.total_size.saturating_add(segment.length);
                        positions.push(Some(candidate.maps.len()));
                        candidate.maps.push(segment);
                    } else {
                        candidate.rejected_maps.push(segment.path.clone());
                        positions.push(None);
                    }
                }
                layout.push(((pid, maps), positions));
            }

            let decision = policy.decide(&candidate);
            let mut exe_id_memo = None;
            let mut ids: Vec<MapId> = Vec::new();
            match &decision {
                AdmissionDecision::Reject { reason } => {
                    delta
                        .rejected
                        .push((ExeKey::from_arc(candidate.path.clone()), reason.clone()));
                }
                AdmissionDecision::Defer => {}
                AdmissionDecision::Accept { completeness } => {
                    let exe_key = ExeKey::from_arc(candidate.path.clone());
                    let is_new_exe = stores.exes.id_by_key(&exe_key).is_none();
                    let exe_id = stores.ensure_exe(exe_key.clone());
                    exe_id_memo = Some(exe_id);
                    if is_new_exe {
                        delta.new_exes.push(exe_key.clone());
                    }

                    if let Some(exe) = stores.exes.get_mut(exe_id) {
                        exe.last_seen_time = Some(now);
                    }

                    if *completeness == Completeness::Partial {
                        delta.partial_exes.push(exe_key.clone());
                    }

                    ids.reserve(candidate.maps.len());
                    for map in candidate.maps {
                        let map_key = map.key();
                        let (map_id, is_new) = stores.ensure_map_with_flag(map);
                        if is_new {
                            delta.new_maps.push(map_key);
                        }
                        stores.attach_map(exe_id, map_id);
                        ids.push(map_id);
                    }

                    if seen_paths.contains(&candidate.path) {
                        active_exe_ids.insert(exe_id);
                        delta.seen_exes.push(exe_key.clone());
                    }
                }
            }

            if !layout.is_empty() {
                for ((pid, maps), positions) in layout {
                    let ids = positions
                        .iter()
                        .map(|position| position.and_then(|i| ids.get(i).copied()))
                        .collect();
                    self.processes.insert(
                        pid,
                        ProcessMemo {
                            exe_path: path.clone(),
                            maps,
                            ids,
                        },
                    );
                }
                self.exes.insert(
                    path.clone(),
                    ExeMemo {
                        pids,
                        decision,
                        exe_id: exe_id_memo,
                    },
                );
            }
        }
        // Forget processes that are gone, and exes none of whose processes reported.
        self.processes.retain(|pid, _| live_pids.contains(pid));
        let processes = &self.processes;
        self.exes
            .retain(|_, memo| memo.pids.iter().all(|pid| processes.contains_key(pid)));

        // Update running flags and transitions.
        let exe_ids: Vec<_> = stores.exes.iter().map(|(id, _)| id).collect();
        for exe_id in exe_ids {
            if let Some(exe_mut) = stores.exes.get_mut(exe_id) {
                let is_running = running_paths.contains(exe_mut.key.path());
                if exe_mut.running != is_running {
                    exe_mut.change_time = now;
                    if is_running {
                        delta.running_now.push(exe_mut.key.clone());
                    } else {
                        delta.stopped_now.push(exe_mut.key.clone());
                    }
                }
                exe_mut.running = is_running;
                if is_running {
                    active_exe_ids.insert(exe_id);
                }
            }
        }

        // Update the active set. Dropping what has left the window is part of the
        // observation ledger and is the same whichever model is in use. Making
        // model-specific state (Markov edges and so on) follow it is the job of
        // `PredictionModel::learn`.
        stores.active.update(active_exe_ids.iter().copied(), now);
        let _removed = stores.active.prune(now, self.active_window);
        let active = stores.active.exes();

        // Account the time spent running. `period` is also passed to the model: a model with
        // quantities integrated over time must use the same interval.
        let period = now.saturating_sub(stores.last_accounting_time);
        if period > 0 {
            let exe_ids: Vec<_> = stores.exes.iter().map(|(id, _)| id).collect();
            for exe_id in exe_ids {
                if let Some(exe_mut) = stores.exes.get_mut(exe_id)
                    && exe_mut.running
                {
                    exe_mut.total_running_time = exe_mut.total_running_time.saturating_add(period);
                }
            }
        }
        stores.last_accounting_time = now;
        delta.period = period;

        stores.model_time = now;

        // Forgetting comes last. Exes seen this tick have `last_seen_time` equal to `now`, so
        // they are not candidates.
        delta.forgotten = stores.forget_stale(now, self.retention);
        if !delta.forgotten.is_empty() {
            // Do not discard silently. It should be visible that things dropped out of
            // prediction.
            info!(
                exes = delta.forgotten.exes,
                maps = delta.forgotten.maps,
                retention = self.retention,
                "forgot entries not observed within the retention window"
            );
        }

        trace!(?delta, "model delta computed");
        debug!(active_count = active.len(), "active set updated");

        Ok(delta)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observation::{DefaultAdmissionPolicy, ObservationOrigin};

    fn segment(path: &str) -> MapSegment {
        MapSegment::new(path, 0, 1 << 20, 0)
    }

    /// Two processes of one exe, one of another, and a mapping the default policy leaves out
    /// (`/tmp/`), which makes the first exe a partial admission.
    fn observation(time: u64, lists: &[(u32, &str, Arc<[MapSegment]>)]) -> Observation {
        let mut events = vec![ObservationEvent::ObsBegin {
            time,
            scan_id: time,
        }];
        for (pid, exe, maps) in lists {
            let exe_path: Arc<Path> = Arc::from(Path::new(exe));
            events.push(ObservationEvent::ExeSeen {
                path: exe_path.clone(),
                pid: *pid,
                origin: ObservationOrigin::ProcMaps,
            });
            events.push(ObservationEvent::ProcessMaps {
                exe_path,
                pid: *pid,
                maps: maps.clone(),
            });
        }
        events.push(ObservationEvent::ObsEnd {
            time,
            scan_id: time,
            warnings: Vec::new(),
        });
        events
    }

    fn lists() -> Vec<(u32, &'static str, Arc<[MapSegment]>)> {
        vec![
            (
                10,
                "/usr/bin/browser",
                vec![segment("/usr/lib/libc.so"), segment("/tmp/scratch")].into(),
            ),
            (
                11,
                "/usr/bin/browser",
                vec![segment("/usr/lib/libc.so"), segment("/usr/lib/libgl.so")].into(),
            ),
            (
                20,
                "/usr/bin/editor",
                vec![segment("/usr/lib/libc.so")].into(),
            ),
        ]
    }

    /// Everything the stores say, in a comparable form.
    fn contents(stores: &Stores) -> Vec<String> {
        let mut out: Vec<String> = stores
            .exes
            .iter()
            .map(|(_, exe)| {
                format!(
                    "exe {} seen {:?} running {}",
                    exe.key.path().display(),
                    exe.last_seen_time,
                    exe.running
                )
            })
            .collect();
        for (id, map) in stores.maps.iter() {
            let mut users: Vec<String> = stores
                .exe_maps
                .exes_for_map(id)
                .filter_map(|exe| stores.exes.get(exe))
                .map(|exe| exe.key.path().display().to_string())
                .collect();
            users.sort();
            out.push(format!(
                "map {} at {} used by {users:?}",
                map.path.display(),
                map.update_time
            ));
        }
        out.sort();
        out
    }

    fn summary(delta: &ModelDelta) -> Vec<String> {
        let mut out: Vec<String> = delta
            .rejected
            .iter()
            .map(|(exe, reason)| format!("rejected {exe:?} {reason:?}"))
            .chain(
                delta
                    .partial_exes
                    .iter()
                    .map(|exe| format!("partial {exe:?}")),
            )
            .chain(delta.seen_exes.iter().map(|exe| format!("seen {exe:?}")))
            .chain(delta.new_maps.iter().map(|map| format!("new map {map:?}")))
            .chain(delta.new_exes.iter().map(|exe| format!("new exe {exe:?}")))
            .collect();
        out.sort();
        out
    }

    /// The second cycle, where every process is unchanged and the mappings are skipped,
    /// leaves the stores and reports the delta exactly as working through every mapping does.
    #[test]
    fn skipping_unchanged_processes_changes_nothing() {
        let config = Config::default();
        let policy = DefaultAdmissionPolicy::new(&config);
        let lists = lists();

        let mut remembering = DefaultModelUpdater::new(&config);
        let mut fast = Stores::default();
        let mut full = Stores::default();
        for time in [100, 120, 140] {
            let observation = observation(time, &lists);
            let a = remembering.apply(&mut fast, &observation, &policy).unwrap();
            // A fresh updater remembers nothing, so it takes the full path every cycle.
            let b = DefaultModelUpdater::new(&config)
                .apply(&mut full, &observation, &policy)
                .unwrap();
            assert_eq!(summary(&a), summary(&b), "delta at {time}");
            assert_eq!(contents(&fast), contents(&full), "stores at {time}");
        }
        assert!(!remembering.exes.is_empty(), "the exes were remembered");
    }

    /// A map removed between cycles sends the exe back through the full path, which adds the
    /// map again.
    #[test]
    fn a_removed_map_is_noticed() {
        let config = Config::default();
        let policy = DefaultAdmissionPolicy::new(&config);
        let lists = lists();
        let mut updater = DefaultModelUpdater::new(&config);
        let mut stores = Stores::default();
        updater
            .apply(&mut stores, &observation(100, &lists), &policy)
            .unwrap();

        let key = segment("/usr/lib/libgl.so").key();
        stores.remove_map_by_key(&key);
        assert!(stores.maps.id_by_key(&key).is_none());

        let delta = updater
            .apply(&mut stores, &observation(120, &lists), &policy)
            .unwrap();
        assert!(stores.maps.id_by_key(&key).is_some(), "added back");
        assert!(delta.new_maps.contains(&key));
    }
}
