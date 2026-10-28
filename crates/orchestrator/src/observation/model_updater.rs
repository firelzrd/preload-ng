#![forbid(unsafe_code)]

use crate::domain::{ExeKey, MapKey};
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
}

impl DefaultModelUpdater {
    pub fn new(config: &Config) -> Self {
        Self {
            active_window: config.model.active_window.as_secs(),
            retention: config.model.retention.as_secs(),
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
                ObservationEvent::MapSeen {
                    exe_path,
                    map,
                    origin: _,
                } => {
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

        for (_, candidate) in candidates.into_iter() {
            match policy.decide(&candidate) {
                AdmissionDecision::Reject { reason } => {
                    delta
                        .rejected
                        .push((ExeKey::from_arc(candidate.path.clone()), reason));
                }
                AdmissionDecision::Defer => {}
                AdmissionDecision::Accept { completeness } => {
                    let exe_key = ExeKey::from_arc(candidate.path.clone());
                    let is_new_exe = stores.exes.id_by_key(&exe_key).is_none();
                    let exe_id = stores.ensure_exe(exe_key.clone());
                    if is_new_exe {
                        delta.new_exes.push(exe_key.clone());
                    }

                    if let Some(exe) = stores.exes.get_mut(exe_id) {
                        exe.last_seen_time = Some(now);
                    }

                    if completeness == Completeness::Partial {
                        delta.partial_exes.push(exe_key.clone());
                    }

                    for map in candidate.maps {
                        let map_key = map.key();
                        let (map_id, is_new) = stores.ensure_map_with_flag(map);
                        if is_new {
                            delta.new_maps.push(map_key);
                        }
                        stores.attach_map(exe_id, map_id);
                    }

                    if seen_paths.contains(&candidate.path) {
                        active_exe_ids.insert(exe_id);
                        delta.seen_exes.push(exe_key.clone());
                    }
                }
            }
        }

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
