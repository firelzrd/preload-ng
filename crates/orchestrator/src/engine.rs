#![forbid(unsafe_code)]

use crate::clock::Clock;
use crate::domain::{ExeKey, MapSegment, MemStat};
use crate::error::Error;
use crate::metrics::{AccuracyConfig, AccuracyTracker};
use crate::observation::{AdmissionPolicy, ModelDelta, ModelUpdater, ObservationEvent, Scanner};
use crate::persistence::{
    ExeMapRecord, ExeRecord, MapRecord, SNAPSHOT_SCHEMA_VERSION, SnapshotMeta, StateRepository,
    StateSnapshot, StoresSnapshot,
};
use crate::prediction::{ModelContext, Prediction, PredictionModel};
use crate::prefetch::{PrefetchPlan, PrefetchPlanner, PrefetchReport, Prefetcher, ResidencyCache};
use crate::status::{
    DEFAULT_TOP_N, SnapshotInput, StatusSnapshot, TickTimings, build_snapshot, planned_records,
    resident_paths,
};
use crate::stores::Stores;
use config::Config;
use std::path::Path;
use std::sync::Arc;
use std::time::{Instant, SystemTime};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

pub struct Services {
    pub scanner: Box<dyn Scanner + Send + Sync>,
    pub admission: Box<dyn AdmissionPolicy + Send + Sync>,
    pub updater: Box<dyn ModelUpdater + Send + Sync>,
    pub model: Box<dyn PredictionModel + Send>,
    pub planner: Box<dyn PrefetchPlanner + Send + Sync>,
    pub prefetcher: Box<dyn Prefetcher + Send + Sync>,
    pub repo: Box<dyn StateRepository + Send + Sync>,
    pub clock: Box<dyn Clock + Send + Sync>,
}

pub struct ReloadBundle {
    pub config: Config,
    pub admission: Box<dyn AdmissionPolicy + Send + Sync>,
    pub updater: Box<dyn ModelUpdater + Send + Sync>,
    pub model: Box<dyn PredictionModel + Send>,
    pub planner: Box<dyn PrefetchPlanner + Send + Sync>,
    pub prefetcher: Box<dyn Prefetcher + Send + Sync>,
}

/// Summary of what the startup prune removed. The count, and examples for `info!` (the first
/// 5).
///
/// The full list goes to `debug!`. Only the examples go to journald at info level, and the
/// full paths can be followed with `-v` if needed.
///
/// Exes are not counted. [`PreloadEngine::prune_missing`] only removes maps, so the exes to
/// record would always be 0.
struct StartupPrune {
    maps: usize,
    example_maps: Vec<Arc<Path>>,
}

impl StartupPrune {
    fn is_empty(&self) -> bool {
        self.maps == 0
    }
}

pub enum ControlEvent {
    Reload(Box<ReloadBundle>),
    DumpStatus,
    SaveNow,
}

/// Cumulative transient failures that occurred while running cycles.
///
/// The daemon must not end because one cycle failed. A read failure in one round of
/// observation or one I/O error while saving is more often than not fixed by the next cycle.
/// Above all, prefetch stopping hurts users more. So failures are counted, not fatal.
///
/// Counting alone does not tell "since when it has been broken", so they are logged too. The
/// first of a run of consecutive failures is `error!`, after that one in 100 is `error!`, and
/// the rest drop to `debug!`. Logging `error!` every cycle would bury other errors.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RuntimeFailures {
    /// Cumulative failures partway through a `tick`.
    pub ticks: u64,
    /// Cumulative failures to save the state (autosave, manual save and save on exit
    /// combined).
    pub saves: u64,
    /// Cumulative failures to handle a control request.
    pub controls: u64,
    /// The number of ticks that have kept failing. Reset to 0 on success.
    pub consecutive_ticks: u64,
}

#[derive(Debug, Clone)]
pub struct TickReport {
    pub scan_id: u64,
    pub model_delta: ModelDelta,
    pub prediction: crate::prediction::PredictionSummary,
    pub prefetch: PrefetchReport,
    pub memstat: Option<MemStat>,
}

pub struct PreloadEngine {
    config: Config,
    services: Services,
    stores: Stores,
    scan_id: u64,
    last_save: Instant,
    started_at: Instant,
    /// Distributes the latest snapshot. `watch` is chosen because consumers only need the
    /// latest value and a slow consumer must not stall the engine. Sending succeeds even
    /// with 0 subscribers, so normal operation without the TUI costs nothing.
    status_tx: watch::Sender<StatusSnapshot>,
    accuracy: AccuracyTracker,
    /// Memory of maps known to be "already resident". Saves rechecking them every tick.
    residency: ResidencyCache,
    /// Whether the whole plan failed in the previous tick. So that only state changes are
    /// reported.
    prefetch_all_failed: bool,
    /// Cumulative transient failures that occurred during cycles. See [`RuntimeFailures`].
    failures: RuntimeFailures,
}

impl PreloadEngine {
    /// Create a new engine with empty state. No persistence is read.
    pub async fn new(config: Config, services: Services) -> Result<Self, Error> {
        Ok(Self {
            status_tx: watch::Sender::new(StatusSnapshot::default()),
            accuracy: AccuracyTracker::new(AccuracyConfig::default()),
            residency: ResidencyCache::new(config.system.residency_ttl_cycles),
            config,
            services,
            stores: Stores::default(),
            scan_id: 0,
            last_save: Instant::now(),
            started_at: Instant::now(),
            prefetch_all_failed: false,
            failures: RuntimeFailures::default(),
        })
    }

    /// Load state from the configured repository and build the engine.
    pub async fn load(config: Config, mut services: Services) -> Result<Self, Error> {
        let snapshot = services.repo.load().await?;
        let mut state = snapshot.state;
        // The model state is handled separately from the observation ledger. If the name and
        // version do not match the current model, the model itself discards it.
        let model_state = std::mem::take(&mut state.model);
        let mut stores = Self::stores_from_snapshot(state, config.model.active_window.as_secs())?;

        // Purge maps whose paths are denied by the current admission policy.
        let denied_keys: Vec<_> = stores
            .maps
            .iter()
            .filter(|(_, map)| !services.admission.allow_map(&map.path))
            .map(|(_, map)| map.key())
            .collect();
        if !denied_keys.is_empty() {
            for key in &denied_keys {
                stores.remove_map_by_key(key);
            }
            info!(
                removed = denied_keys.len(),
                "purged maps denied by prefix policy"
            );
        }

        // Prune by existence check. The prefix purge only removes "what the configuration
        // forbids" and never looks at whether things exist on disk, deliberately; this does
        // the opposite.
        let pruned = Self::prune_missing(&mut stores);
        if !pruned.is_empty() {
            info!(
                example_maps = ?pruned.example_maps,
                "startup prune: removed {} maps (ENOENT/ENOTDIR); exes are kept on purpose",
                pruned.maps
            );
        }

        // Restore once the set of exes is settled. Model rows refer to exes by path, so rows
        // that cannot be resolved are dropped here.
        services.model.load_state(model_state, &stores);

        Ok(Self {
            status_tx: watch::Sender::new(StatusSnapshot::default()),
            accuracy: AccuracyTracker::new(AccuracyConfig::default()),
            residency: ResidencyCache::new(config.system.residency_ttl_cycles),
            config,
            services,
            stores,
            scan_id: 0,
            last_save: Instant::now(),
            started_at: Instant::now(),
            prefetch_all_failed: false,
            failures: RuntimeFailures::default(),
        })
    }

    /// True only when `fs::metadata` returns **ENOENT / ENOTDIR**.
    ///
    /// `Path::exists()` also returns false for EACCES, ESTALE and ETIMEDOUT. Dropping from the
    /// ledger a path that exists but merely cannot be stat'ed for lack of permission (`/nas`
    /// on cifs, autofs, external drives mounted later) loses its learned state along with it
    /// on that startup. The error kind is checked, and **only what is known to really be
    /// gone** is removed. The ENOENT purge in `tick` uses `Path::exists()`, but that only
    /// concerns maps in the prefetch plan, so the same implementation is not followed here.
    fn gone_from_disk(path: &Path) -> bool {
        match std::fs::metadata(path) {
            Ok(_) => false,
            // ENOTDIR is when a component along the path was not a directory. Unusable all
            // the same.
            Err(err) => matches!(
                err.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ),
        }
    }

    /// At startup, remove from the ledger **only the maps** that have disappeared from disk.
    ///
    /// The cleanup while running (the ENOENT purge in `tick`) only covers **maps in the
    /// prefetch plan**, and the plan is limited by the memory budget with the top scores
    /// first. Stale paths cluster at the very bottom of the scores, so they never get into
    /// the plan, never even get a chance to be observed as ENOENT, and retention (30 model
    /// days by default) does not kick in either. Measured: of 74189 rows in maps, 9100
    /// (12.3%) remained as paths with nothing behind them, and in 4.5 hours only 6 of 544
    /// went away. The remaining rows keep forcing every save, with its DELETE-everything +
    /// INSERT-everything (`SqliteRepository::save_snapshot`), to rewrite a 104 MB DB.
    ///
    /// **Removing flatpak namespace paths (`/app/*` and so on) is the purpose of this fix.**
    /// `/app/discord/Discord` does not exist on the host but appears in
    /// `/proc/<pid>/maps` of processes inside the flatpak (procfs excludes `(deleted)` but
    /// not namespace paths). It is the "permanent ENOENT class": the daemon observes it every
    /// tick yet stat gives ENOENT, and 135 were measured to remain (109 under
    /// `~/.var/app/*`, 30 from flatpak runtimes). Removing the map costs nothing in learning.
    /// `exe_maps` only records the fact that an edge exists, with neither weight nor time.
    /// On top of that, `/app/*` cannot be `File::open`ed from the host namespace
    /// (`prefetch::executor::open_for_prefetch` opens on the host side), so even if it stays
    /// a candidate, prefetch cannot read a single byte of it.
    ///
    /// ## Exes are not pruned
    ///
    /// Exes used to be removed too, but that only threw away learning and created ghost
    /// edges.
    ///
    /// - Model state refers to exes by **two paths** (`keys` in `MarkovModel::snapshot`).
    ///   Dropping an exe from the ledger makes the edges referring to it be discarded row
    ///   by row as `unknown_exes` by `MarkovModel::restore` on the next startup.
    /// - Most of the removed exes are in flatpak namespaces and **come straight back on the
    ///   next tick**. Measured: 7 flatpak exes were removed on every startup, and 6 were
    ///   observed again on the first tick. A wasted round trip of delete -> relearn, whose
    ///   lasting contribution was only 3 vertices.
    /// - The active set `Stores::active` is rebuilt from `last_seen_time` by
    ///   `stores_from_snapshot` inside `load`, so it is built before the prune. Dropping exes
    ///   in the prune leaves ExeIds in `active` that can no longer be looked up, and
    ///   `MarkovModel::learn` calls `ensure_edge` on every active pair, so edges with a
    ///   nonexistent exe at one end grow as C(n, 2). Measured: on a startup that removed 9
    ///   exes, status showed model_entries = 117,370 = C(485,2), while what was persisted was
    ///   113,050 = C(476,2) (`snapshot` drops edges it cannot look up). A difference of
    ///   4,320 edges.
    ///
    /// Keeping exes preserves `active ⊆ exes`, and no ghost edges arise. The only path that
    /// removes exes becomes `Stores::forget_stale` (which explicitly avoids exes in the active
    /// set).
    ///
    /// Maps left with zero references are not removed here: `Stores::forget_stale` every
    /// tick removes "maps with no references regardless of time", so that is the right place
    /// for the job.
    ///
    /// "Save once before pruning" was not adopted as a way to err on the safe side. A save
    /// only adds a DELETE-everything + INSERT-everything (104 MB measured) to every startup
    /// and **is not something to roll back to** (the next autosave overwrites the same file).
    /// The prune only happens inside `load`, i.e. before the first save, so if the process
    /// dies partway through startup the DB is left intact. Instead, **what was removed is
    /// logged**: the count and examples at `info!` (shown in the default journald), the full
    /// list at `debug!`. A suspected wrong prune (a mount not yet up at startup, and so on)
    /// can be traced by reading journald.
    fn prune_missing(stores: &mut Stores) -> StartupPrune {
        let dead_maps: Vec<_> = stores
            .maps
            .iter()
            .filter(|(_, map)| Self::gone_from_disk(&map.path))
            .map(|(_, map)| map.key())
            .collect();
        for key in &dead_maps {
            debug!(path = %key.path.display(), "startup prune: map is gone from disk");
            stores.remove_map_by_key(key);
        }

        StartupPrune {
            maps: dead_maps.len(),
            example_maps: dead_maps
                .iter()
                .take(5)
                .map(|key| key.path.clone())
                .collect(),
        }
    }

    /// Execute a single scan/update/predict/prefetch cycle without sleeping.
    pub async fn tick(&mut self) -> Result<TickReport, Error> {
        self.scan_id = self.scan_id.saturating_add(1);
        let now = self.stores.model_time;
        let tick_started = Instant::now();
        let mut timings = TickTimings::default();

        // `doscan` is not checked here. Which sources are used is decided when the Scanner
        // is built, and `doscan = false` means "do not include procfs as a source". Skipping
        // observation altogether here would throw away events even while fanotify is
        // running, and a setup of "no procfs, only open monitoring" would not work. With no
        // sources at all, observation is just the frame and the later stages naturally do
        // nothing.
        let stage = Instant::now();
        let observation = self.services.scanner.scan(now, self.scan_id)?;
        timings.scan = stage.elapsed();

        let memstat = observation.iter().find_map(|event| match event {
            ObservationEvent::MemStat { mem } => Some(*mem),
            _ => None,
        });

        // Only files that were actually opened are passed to accuracy measurement. A
        // procfs-derived MapSeen means "mapped now", not "opened now", so counting it as a
        // hit inflates precision with maps of processes that are already running.
        self.record_observed_opens(&observation);

        // If observation is just the frame, the update is empty too, so `doscan` is not
        // checked here either.
        let stage = Instant::now();
        let model_delta = self.services.updater.apply(
            &mut self.stores,
            &observation,
            self.services.admission.as_ref(),
        )?;
        timings.update = stage.elapsed();

        let model_ctx = ModelContext {
            stores: &self.stores,
            delta: &model_delta,
            scan_id: self.scan_id,
            cycle: self.config.model.cycle,
        };

        // Learning is not stopped by `dopredict`. Letting the model go cold while prefetch is
        // off would leave the model, on resume, with a gap in its observations.
        let stage = Instant::now();
        self.services.model.learn(model_ctx);
        timings.learn = stage.elapsed();

        // With a budget of 0 the plan is empty whatever the scores. Running inference then
        // would only score every map and throw the result away (1.5 s per tick with 6 million
        // maps). Moreover the budget becomes 0 when memory is tight, which is also the worst
        // moment to build a large table. Learning is already done above, so the model loses
        // nothing. A tick where memstat could not be read also has an empty plan, so it is
        // skipped likewise.
        let room = self.config.system.dopredict
            && memstat.is_some_and(|mem| self.services.planner.budget_bytes(&mem) > 0);

        let stage = Instant::now();
        let prediction = if room {
            self.services.model.predict(model_ctx)
        } else {
            Prediction::default()
        };
        timings.predict = stage.elapsed();

        // Eviction only happens under memory pressure. If available memory has visibly
        // dropped, discard the residency memory so as not to miss a chance to rewarm.
        if let Some(mem) = memstat
            && self
                .residency
                .observe_available(mem.available.saturating_mul(1024))
        {
            debug!("available memory fell; dropped cached residency hints");
        }

        let stage = Instant::now();
        let plan = match memstat {
            Some(mem) if room => self.services.planner.plan(
                &prediction,
                &self.stores,
                &mem,
                &self.residency,
                self.scan_id,
            ),
            _ => PrefetchPlan::empty(),
        };
        timings.plan = stage.elapsed();

        let stage = Instant::now();
        let prefetch = self.services.prefetcher.execute(&plan, &self.stores).await;
        timings.prefetch = stage.elapsed();

        // The whole plan failing is a configuration or permission problem, which per-item
        // `debug!` lines do not make noticeable. When `O_NOATIME` rejected every file as
        // non-root, a plan was made every tick yet not a byte was warmed, and that fact
        // appeared nowhere. Say it only when the state changes (every tick would be noise).
        let all_failed = !plan.maps.is_empty() && prefetch.failures.len() == plan.maps.len();
        if all_failed != self.prefetch_all_failed {
            self.prefetch_all_failed = all_failed;
            if all_failed {
                warn!(
                    planned = plan.maps.len(),
                    example = ?prefetch.failures.first().map(|k| k.path.clone()),
                    "every planned map failed to prefetch; nothing is being warmed"
                );
            } else {
                info!("prefetch recovered; maps are being warmed again");
            }
        }

        // Accuracy is recorded after prefetch. The results are needed to exclude failed
        // paths. Leaving files that could not be warmed in the denominator would keep
        // lowering precision just because files without permission sit in the plan, mixing
        // read failures with prediction quality.
        self.residency
            .record_resident(self.scan_id, prefetch.fully_resident.iter().copied());
        self.residency.prune(self.scan_id);

        let failed: rustc_hash::FxHashSet<std::sync::Arc<std::path::Path>> = prefetch
            .failures
            .iter()
            .map(|key| key.path.clone())
            .collect();
        self.accuracy.record_prefetch(
            self.scan_id,
            planned_records(&plan, &self.stores, &prefetch),
            // Also pass what was dropped from the plan as known resident. It was not warmed,
            // but it certainly was in the cache when opened, so it is not a miss.
            resident_paths(&plan, &self.stores),
            &failed,
            self.services.prefetcher.performs_io(),
        );

        // Remove maps whose files no longer exist on disk.
        if !prefetch.failures.is_empty() {
            let mut removed = 0usize;
            for key in &prefetch.failures {
                if !key.path.exists() {
                    self.stores.remove_map_by_key(key);
                    removed += 1;
                }
            }
            if removed > 0 {
                debug!(removed, "purged stale maps for missing files");
            }
        }

        // Advance model time by one cycle.
        self.stores.model_time = self
            .stores
            .model_time
            .saturating_add(self.config.model.cycle.as_secs());

        timings.total = tick_started.elapsed();
        self.publish_status(
            &prediction,
            &plan,
            &prefetch,
            memstat,
            timings,
            &model_delta,
        );

        Ok(TickReport {
            scan_id: self.scan_id,
            model_delta,
            prediction: prediction.summarize(&self.stores),
            prefetch,
            memstat,
        })
    }

    /// Extract "files that were actually opened" from the observation events and pass them
    /// to accuracy measurement.
    fn record_observed_opens(&mut self, observation: &[ObservationEvent]) {
        let mut opens = Vec::new();
        let mut saw_file_open = false;

        for event in observation {
            let ObservationEvent::MapSeen { map, origin, .. } = event else {
                continue;
            };
            if *origin != crate::observation::ObservationOrigin::FileOpen {
                continue;
            }
            saw_file_open = true;
            // Eligibility is left to AdmissionPolicy. The aim is to exclude from the recall
            // denominator paths that are not prefetch targets in the first place (as in
            // ADR-0001, the authority on filtering is AdmissionPolicy, not this code).
            let eligible = self.services.admission.allow_map(&map.path);
            opens.push(crate::metrics::ObservedOpen {
                path: map.path.clone(),
                eligible,
                executable: map.executable,
            });
        }

        // If fanotify is running, some tick normally picks up some open. Once anything has
        // been picked up, measurement is considered possible. Where nothing can be picked up
        // (no CAP_SYS_ADMIN), available stays false, and consumers can show "not measurable"
        // instead of "0% accuracy".
        if saw_file_open {
            self.accuracy.set_available(true);
        }

        self.accuracy.record_opens(opens);
    }

    fn publish_status(
        &self,
        prediction: &Prediction,
        plan: &PrefetchPlan,
        report: &PrefetchReport,
        memstat: Option<crate::domain::MemStat>,
        timings: TickTimings,
        model_delta: &ModelDelta,
    ) {
        let started = Instant::now();
        let mut snapshot = build_snapshot(SnapshotInput {
            scan_id: self.scan_id,
            uptime: self.started_at.elapsed(),
            cycle: self.config.model.cycle,
            backend: self.services.prefetcher.name(),
            stores: &self.stores,
            prediction,
            plan,
            report,
            memstat,
            timings,
            accuracy: self.accuracy.view(),
            admission: self.services.admission.stats(),
            sources: self.services.scanner.source_stats(),
            predictor: self.services.model.status(),
            model_entries: self.services.model.size(),
            new_exes: model_delta.new_exes.len(),
            new_maps: model_delta.new_maps.len(),
            gone_exes: model_delta.forgotten.exes,
            gone_maps: model_delta.forgotten.maps,
            unlearned_opens: model_delta.unlearned_opens,
            top_n: DEFAULT_TOP_N,
        });
        // Include the time of the assembly itself. Left outside the measurement, it would
        // show up nowhere even if it got heavy (one cycle actually took 17 seconds and it was
        // not visible).
        let status = started.elapsed();
        snapshot.timings.status = status;
        snapshot.timings.total += status;

        // Not an error even with no subscribers. Running without the TUI is the norm.
        let _ = self.status_tx.send(snapshot);
    }

    /// Subscribe to the latest [`StatusSnapshot`].
    ///
    /// Both the TUI and the status socket use this. Both only need "the latest state", so
    /// missing intermediate values does no harm.
    pub fn status_rx(&self) -> watch::Receiver<StatusSnapshot> {
        self.status_tx.subscribe()
    }

    /// Run ticks until the cancellation token is triggered. Handles autosave.
    ///
    /// # Transient failures do not end the daemon
    ///
    /// A tick has many stages that touch the outside world: observation, accounting,
    /// learning, prediction, warming. If any one stage bailed out with `?` and took the
    /// process down, what should be warm would stay cold until the next start. So failures
    /// are **counted** here, and the loop carries on.
    ///
    /// Fatal problems (invalid configuration, a DB that cannot be opened, contradictory
    /// prefix settings) are the kind only found at startup, and the startup paths in
    /// `PreloadEngine::load` and `cli` already fail with an error. Failures that reach this
    /// loop are treated as transient ones that the next cycle will have fixed. Where that
    /// does not hold (the DB is permanently unwritable, etc.), the daemon keeps running with
    /// only saving broken, but prefetch works, so the damage is smaller than stopping the
    /// daemon.
    ///
    /// Even on failure "the cycle was consumed". Without setting `did_tick`, the sleep until
    /// the next tick would be skipped and an unfixable failure would become a hot loop
    /// saturating one CPU core (the same shape that actually happened with
    /// `model.cycle = 0`).
    pub async fn run_until(
        &mut self,
        cancel: CancellationToken,
        mut control_rx: mpsc::UnboundedReceiver<ControlEvent>,
    ) -> Result<(), Error> {
        // The reason for exiting. The value conveys that the place `'daemon` was left is
        // "where it was cancelled" (a `shutdown` flag would get the complaint that its
        // initial value is never read).
        let shutdown = 'daemon: loop {
            let tick_start = self.services.clock.now();
            let mut did_tick = false;
            tokio::select! {
                _ = cancel.cancelled() => {
                    break 'daemon true;
                }
                Some(event) = control_rx.recv() => {
                    self.handle_control_event(event).await;
                }
                result = self.tick() => {
                    match result {
                        Ok(_) => self.failures.consecutive_ticks = 0,
                        Err(err) => {
                            self.failures.ticks += 1;
                            self.failures.consecutive_ticks += 1;
                            Self::log_failure("tick", self.failures.consecutive_ticks, &err);
                        }
                    }
                    // Success or failure, this iteration consumed one cycle.
                    did_tick = true;
                }
            }

            let autosave = self
                .config
                .persistence
                .autosave_interval
                .unwrap_or(self.config.system.autosave);

            if autosave.as_secs() > 0 {
                let elapsed = self.last_save.elapsed();
                if elapsed >= autosave && self.try_save("autosave").await {
                    // On failure `last_save` is not advanced = retry next cycle.
                    // Advancing it would silently stop saving while the failure persists.
                    self.last_save = Instant::now();
                }
            }

            if !did_tick {
                continue;
            }

            // Accept control requests in the time until the next tick too.
            //
            // This used to watch only `sleep`. So neither a reload (SIGHUP) nor a state save
            // (SIGUSR2) got through until the next tick started, up to 1 cycle (20 seconds by
            // default). Running `systemctl reload preload-ng` looked like nothing happened for
            // a while. The sleep is broken down into "time remaining" and the select is redone
            // each time.
            loop {
                let elapsed = tick_start.elapsed();
                if elapsed >= self.config.model.cycle {
                    break;
                }
                let remaining = self.config.model.cycle - elapsed;
                tokio::select! {
                    _ = cancel.cancelled() => {
                        break 'daemon true;
                    }
                    Some(event) = control_rx.recv() => {
                        self.handle_control_event(event).await;
                    }
                    _ = self.services.clock.sleep(remaining) => {}
                }
            }
        };

        if shutdown {
            info!("shutdown requested");
            if self.config.persistence.save_on_shutdown {
                self.try_save("shutdown").await;
            }
        }
        Ok(())
    }

    /// Handle one control request.
    ///
    /// Failures are only counted and logged; they do not end the loop. The daemon dying just
    /// because a request did not take effect would be the most painful outcome.
    async fn handle_control_event(&mut self, event: ControlEvent) {
        if let Err(err) = self.handle_control(event).await {
            self.failures.controls += 1;
            Self::log_failure("control request", self.failures.controls, &err);
        }
    }

    /// Persist current state via the configured repository.
    ///
    /// It takes `&mut self` because with a shared reference, the borrow across the await
    /// would require `PreloadEngine: Sync`. The engine is exclusively owned, so `&mut` costs
    /// nothing, and requiring `Sync` would rule out out-of-process predictors that hold the
    /// receiving end of a pipe (`Receiver` is not `Sync`).
    pub async fn save(&mut self) -> Result<(), Error> {
        let snapshot = Self::build_snapshot(&self.stores, self.services.model.as_ref());
        self.services.repo.save(&snapshot).await
    }

    /// Save, and count and log a failure. [`run_until`](Self::run_until) does not end on a
    /// save failure, so only success or failure is returned.
    async fn try_save(&mut self, reason: &str) -> bool {
        match self.save().await {
            Ok(()) => true,
            Err(err) => {
                self.failures.saves += 1;
                Self::log_failure(reason, self.failures.saves, &err);
                false
            }
        }
    }

    /// Log a transient failure.
    ///
    /// `error!` the first time and every 100th time, `debug!` in between. Logging `error!`
    /// every cycle would flood the log with repeats of the same cause and hide other errors.
    fn log_failure(what: &str, count: u64, err: &Error) {
        if count == 1 || count.is_multiple_of(100) {
            error!(
                what,
                failures = count,
                %err,
                "transient failure; the daemon keeps running and counts it"
            );
        } else {
            debug!(what, failures = count, %err, "transient failure");
        }
    }

    /// Cumulative transient failures. Read by `dump-status` and by tests.
    pub fn failures(&self) -> RuntimeFailures {
        self.failures
    }

    /// Read-only access to in-memory stores (useful for tests).
    pub fn stores(&self) -> &Stores {
        &self.stores
    }

    async fn handle_control(&mut self, event: ControlEvent) -> Result<(), Error> {
        match event {
            ControlEvent::Reload(bundle) => {
                self.apply_reload(*bundle);
                info!("config reloaded");
            }
            ControlEvent::DumpStatus => {
                self.dump_status();
            }
            ControlEvent::SaveNow => {
                // Return the failure up to `run_until`. It is not fatal here, but the fact
                // that it failed is passed to the caller (which counts and logs it).
                self.save().await?;
                self.last_save = Instant::now();
                info!("state saved");
            }
        }
        Ok(())
    }

    /// Swap in the services that came in with a reload.
    ///
    /// Configuration, admission, learning, planning and prefetch hold no state, so they are
    /// swapped as is. Only the model is treated differently: it is swapped **after what it
    /// had learned is carried over**. See below.
    fn apply_reload(&mut self, mut bundle: ReloadBundle) {
        if bundle.config.persistence.state_path != self.config.persistence.state_path {
            warn!(
                current = ?self.config.persistence.state_path,
                requested = ?bundle.config.persistence.state_path,
                "ignoring state_path change during reload"
            );
            bundle.config.persistence.state_path = self.config.persistence.state_path.clone();
        }

        if bundle.config.system.residency_ttl_cycles != self.config.system.residency_ttl_cycles {
            // If the expiry changed, rebuild the memory. Judging entries added under the old
            // expiry by the new one would trust them longer (or shorter) than intended.
            self.residency = ResidencyCache::new(bundle.config.system.residency_ttl_cycles);
        }

        // Carry the learned state over to the new model.
        //
        // The model built by `build_reload_bundle` is always **empty**. So swapping it in
        // naively here would leave `model_state` with 0 rows on the first save after that.
        // The observation ledger is held by `self.stores`, so `exes` / `maps` / `exe_maps`
        // are intact, and only the learned edges quietly disappear. The cause was an
        // asymmetry: the reload did not do the `load_state` that startup
        // (`PreloadEngine::load`) does. One SIGHUP threw away all learning.
        //
        // Order is crucial: loading is done **before the swap**. `load_state` does not report
        // success or failure, so after the swap, even if a failure is detected, the old model
        // cannot be put back. Check while the old model can still be put back.
        let learned = self.services.model.save_state(&self.stores);
        let handed = learned.rows.len();
        let previous_name = self.services.model.name().to_string();
        bundle.model.load_state(learned, &self.stores);

        // Pass the same `Stores`, have it write back, and compare the number of rows
        // received. If what was passed does not come back, this model cannot restore state.
        //
        // A different name is a deliberate switch of models, and fewer rows are expected.
        // The new model has received the same rows as its own stash, so the old model is
        // kept only when "it is the same model yet could not restore".
        let restored = bundle.model.save_state(&self.stores).rows.len();
        let keep_previous = handed > 0 && bundle.model.name() == previous_name && restored < handed;
        if keep_previous {
            error!(
                model = %previous_name,
                handed,
                restored,
                "reload did not restore the model state; keeping the previous model"
            );
        }

        self.config = bundle.config;
        self.services.admission = bundle.admission;
        self.services.updater = bundle.updater;
        if !keep_previous {
            self.services.model = bundle.model;
        }
        self.services.planner = bundle.planner;
        self.services.prefetcher = bundle.prefetcher;
    }

    fn dump_status(&self) {
        let exe_count = self.stores.exes.len();
        let map_count = self.stores.maps.len();
        let model_entries = self.services.model.size();
        let active_count = self.stores.active.exes().len();

        info!(?self.config, "current config");
        info!(
            exe_count,
            map_count,
            model = self.services.model.name(),
            ?model_entries,
            active_count,
            model_time = self.stores.model_time,
            failures = ?self.failures,
            "state summary"
        );
        if let Some(stats) = self.services.admission.stats() {
            info!(?stats, "admission policy stats");
        }

        // Name what is not being warmed. The recall number alone does not tell whether a
        // miss is worth chasing, or something like a log or a temporary file that could never
        // be a prefetch target.
        let accuracy = self.accuracy.view();
        if accuracy.available && !accuracy.top_uncovered.is_empty() {
            for (path, count) in &accuracy.top_uncovered {
                info!(opens = count, path = %path.display(), "not warmed when opened");
            }
        }
    }

    /// Assemble the shape to save.
    ///
    /// The observation ledger (`stores`) and the model state (`model`) are gathered
    /// separately. The model decides the shape of its side, so this code does not know its
    /// contents.
    fn build_snapshot(stores: &Stores, model: &dyn PredictionModel) -> StoresSnapshot {
        let mut exes = Vec::new();
        for (_, exe) in stores.exes.iter() {
            exes.push(ExeRecord {
                path: exe.key.path().to_path_buf(),
                total_running_time: exe.total_running_time,
                last_seen_time: exe.last_seen_time,
            });
        }

        let mut maps = Vec::new();
        for (_, map) in stores.maps.iter() {
            maps.push(MapRecord {
                path: map.path.to_path_buf(),
                offset: map.offset,
                length: map.length,
                update_time: map.update_time,
            });
        }

        let mut exe_maps = Vec::new();
        for (exe_id, exe) in stores.exes.iter() {
            for map_id in stores.exe_maps.maps_for_exe(exe_id) {
                if let Some(map) = stores.maps.get(map_id) {
                    exe_maps.push(ExeMapRecord {
                        exe_path: exe.key.path().to_path_buf(),
                        map_key: map.key(),
                    });
                }
            }
        }

        StoresSnapshot {
            meta: SnapshotMeta {
                schema_version: SNAPSHOT_SCHEMA_VERSION,
                app_version: None,
                created_at: Some(SystemTime::now()),
            },
            state: StateSnapshot {
                model_time: stores.model_time,
                last_accounting_time: stores.last_accounting_time,
                exes,
                maps,
                exe_maps,
                model: model.save_state(stores),
            },
        }
    }

    /// Rebuild only the observation ledger. The model state is received separately by
    /// [`PredictionModel::load_state`].
    fn stores_from_snapshot(state: StateSnapshot, active_window: u64) -> Result<Stores, Error> {
        let mut stores = Stores {
            model_time: state.model_time,
            last_accounting_time: state.last_accounting_time,
            ..Default::default()
        };

        for map in state.maps {
            let segment = MapSegment::new(map.path, map.offset, map.length, map.update_time);
            stores.ensure_map(segment);
        }

        for exe in state.exes {
            let exe_key = ExeKey::new(exe.path);
            let exe_id = stores.ensure_exe(exe_key);
            if let Some(exe_mut) = stores.exes.get_mut(exe_id) {
                exe_mut.total_running_time = exe.total_running_time;
                exe_mut.last_seen_time = exe.last_seen_time;
            }
        }

        // Rebuild active set based on last_seen_time and window.
        for (exe_id, exe) in stores.exes.iter() {
            if let Some(last_seen) = exe.last_seen_time
                && stores.model_time.saturating_sub(last_seen) <= active_window
            {
                stores.active.update([exe_id], stores.model_time);
            }
        }

        for record in state.exe_maps {
            let exe_key = ExeKey::new(record.exe_path);
            let map_key = record.map_key;
            let exe_id = stores
                .exes
                .id_by_key(&exe_key)
                .ok_or_else(|| Error::ExeMissing(exe_key.path().to_path_buf()))?;
            let map_id = stores
                .maps
                .id_by_key(&map_key)
                .ok_or_else(|| Error::MapMissing(map_key.path.to_path_buf()))?;
            stores.attach_map(exe_id, map_id);
        }

        Ok(stores)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{ExeKey, MapKey, MapSegment, MemStat};
    use crate::observation::{AdmissionDecision, AdmissionPolicy, CandidateExe, Completeness};
    use crate::observation::{ModelUpdater, Observation, ObservationEvent, Scanner};
    use crate::persistence::{NoopRepository, SqliteRepository};
    use crate::prediction::{MarkovModel, ModelRow, ModelState, Prediction};
    use crate::prefetch::{
        PrefetchPlan, PrefetchPlanner, PrefetchReport, Prefetcher, ResidencyCache,
    };
    use async_trait::async_trait;
    use proptest::prelude::*;
    use std::collections::{HashMap, HashSet};
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Duration;

    #[derive(Debug, Clone)]
    struct Recording {
        id: u32,
        hits: Arc<AtomicU32>,
    }

    impl Recording {
        fn record(&self) {
            self.hits.store(self.id, Ordering::SeqCst);
        }
    }

    #[derive(Debug, Default)]
    struct StaticScanner;

    impl Scanner for StaticScanner {
        fn scan(&mut self, time: u64, scan_id: u64) -> Result<Observation, Error> {
            Ok(vec![
                ObservationEvent::ObsBegin { time, scan_id },
                ObservationEvent::MemStat {
                    mem: MemStat {
                        total: 1,
                        available: 1,
                        free: 1,
                        cached: 1,
                        pagein: 0,
                        pageout: 0,
                    },
                },
                ObservationEvent::ObsEnd {
                    time,
                    scan_id,
                    warnings: Vec::new(),
                },
            ])
        }
    }

    impl AdmissionPolicy for Recording {
        fn allow_exe(&self, _path: &Path) -> bool {
            self.record();
            true
        }

        fn allow_map(&self, _path: &Path) -> bool {
            self.record();
            true
        }

        fn decide(&self, _candidate: &CandidateExe) -> AdmissionDecision {
            self.record();
            AdmissionDecision::Accept {
                completeness: Completeness::Full,
            }
        }
    }

    impl ModelUpdater for Recording {
        fn apply(
            &mut self,
            _stores: &mut Stores,
            _observation: &Observation,
            policy: &dyn AdmissionPolicy,
        ) -> Result<ModelDelta, Error> {
            self.record();
            let candidate = CandidateExe::new(Arc::from(Path::new("/bin/test")), 0);
            let _ = policy.decide(&candidate);
            Ok(ModelDelta::default())
        }
    }

    impl PredictionModel for Recording {
        fn learn(&mut self, _ctx: ModelContext<'_>) {
            self.record();
        }

        fn predict(&mut self, _ctx: ModelContext<'_>) -> Prediction {
            self.record();
            Prediction::default()
        }

        fn name(&self) -> &str {
            "recording"
        }

        fn size(&self) -> Option<usize> {
            None
        }
    }

    impl PrefetchPlanner for Recording {
        fn plan(
            &self,
            _prediction: &Prediction,
            _stores: &Stores,
            _memstat: &MemStat,
            _resident: &ResidencyCache,
            _now: u64,
        ) -> PrefetchPlan {
            self.record();
            PrefetchPlan {
                maps: Vec::new(),
                total_bytes: 0,
                budget_bytes: 0,
                skipped_resident: Vec::new(),
                memory_policy: None,
                sort: Default::default(),
                segment_cap: 0,
            }
        }

        fn budget_bytes(&self, _memstat: &MemStat) -> u64 {
            1
        }
    }

    #[async_trait]
    impl Prefetcher for Recording {
        async fn execute(&self, _plan: &PrefetchPlan, _stores: &Stores) -> PrefetchReport {
            self.record();
            PrefetchReport::default()
        }

        fn name(&self) -> &'static str {
            "recording"
        }
    }

    proptest! {
        /// Saving and restoring preserve both the observation ledger (exe / map / exe-map)
        /// and the model state.
        ///
        /// Model values are rounded to f16, so they are compared not with the generated
        /// values themselves but with **the values after one load**. Rounding should happen
        /// only once; if it degrades on every round trip, the test fails.
        #[test]
        fn snapshot_roundtrip_preserves_stores_and_model(
            exe_count in 0usize..8,
            map_count in 0usize..8,
            attachments in prop::collection::vec((0u8..16, 0u8..16), 0..30),
            edges in prop::collection::vec(edge_strategy(), 0..20),
            model_time in 0u64..1_000,
        ) {
            let mut stores = Stores {
                model_time,
                last_accounting_time: model_time,
                ..Default::default()
            };

            let exe_ids: Vec<_> = (0..exe_count)
                .map(|i| {
                    let id = stores.ensure_exe(ExeKey::new(format!("/exe/{i}")));
                    if let Some(exe) = stores.exes.get_mut(id) {
                        exe.last_seen_time = Some(model_time);
                        exe.total_running_time = (i as u64) * 10;
                        exe.running = i % 2 == 0;
                    }
                    // Model edges only remain for active exes. The restoring side rebuilds
                    // the active set from `last_seen_time`, so the same state is set up here
                    // too.
                    stores.active.update([id], model_time);
                    id
                })
                .collect();

            let map_ids: Vec<_> = (0..map_count)
                .map(|i| {
                    stores.ensure_map(MapSegment::new(
                        format!("/map/{i}"),
                        (i as u64) * 4096,
                        1024,
                        model_time,
                    ))
                })
                .collect();

            if !exe_ids.is_empty() && !map_ids.is_empty() {
                for (e, m) in attachments {
                    let exe = exe_ids[e as usize % exe_ids.len()];
                    let map = map_ids[m as usize % map_ids.len()];
                    stores.attach_map(exe, map);
                }
            }

            let config = Config::default();

            // Have an empty model state its identity, borrowing the name and version. The
            // test does not touch the constants, so bumping the version on the model side
            // does not break this.
            let mut seed = MarkovModel::new(&config).save_state(&stores);
            if exe_count >= 2 {
                let mut seen = HashSet::new();
                for (a_idx, b_idx, ttl, tp, both_time) in edges {
                    let a = a_idx as usize % exe_count;
                    let b = b_idx as usize % exe_count;
                    if a == b || !seen.insert((a.min(b), a.max(b))) {
                        continue;
                    }
                    let mut values: Vec<f64> = ttl.iter().map(|v| *v as f64).collect();
                    for row in tp {
                        values.extend(row.iter().map(|v| *v as f64));
                    }
                    values.push(both_time as f64);
                    seed.rows.push(ModelRow {
                        keys: vec![
                            std::path::PathBuf::from(format!("/exe/{}", a.min(b))),
                            std::path::PathBuf::from(format!("/exe/{}", a.max(b))),
                        ],
                        values,
                    });
                }
            }

            let mut model = MarkovModel::new(&config);
            model.load_state(seed, &stores);
            let expected_rows = rows_by_key(&model.save_state(&stores));

            let snapshot = PreloadEngine::build_snapshot(&stores, &model);
            let restored = PreloadEngine::stores_from_snapshot(snapshot.state.clone(), 1_000_000)
                .expect("rehydrate failed");
            let mut restored_model = MarkovModel::new(&config);
            restored_model.load_state(snapshot.state.model.clone(), &restored);

            let exe_set: HashSet<_> = snapshot
                .state
                .exes
                .iter()
                .map(|exe| exe.path.clone())
                .collect();
            let map_set: HashSet<_> = snapshot
                .state
                .maps
                .iter()
                .map(|map| MapKey::new(map.path.clone(), map.offset, map.length))
                .collect();
            let exe_map_set: HashSet<_> = snapshot
                .state
                .exe_maps
                .iter()
                .map(|record| (record.exe_path.clone(), record.map_key.clone()))
                .collect();

            let restored_exes: HashSet<_> = restored
                .exes
                .iter()
                .map(|(_, exe)| exe.key.path().to_path_buf())
                .collect();
            let restored_maps: HashSet<_> = restored
                .maps
                .iter()
                .map(|(_, map)| map.key())
                .collect();

            prop_assert_eq!(restored_exes, exe_set);
            prop_assert_eq!(restored_maps, map_set);

            let restored_exe_maps: HashSet<_> = restored
                .exes
                .iter()
                .flat_map(|(exe_id, exe)| {
                    restored
                        .exe_maps
                        .maps_for_exe(exe_id)
                        .filter_map(|map_id| restored.maps.get(map_id))
                        .map(move |map| (exe.key.path().to_path_buf(), map.key()))
                })
                .collect();

            prop_assert_eq!(restored_exe_maps, exe_map_set);

            let restored_rows = rows_by_key(&restored_model.save_state(&restored));
            prop_assert_eq!(
                restored_rows.keys().cloned().collect::<HashSet<_>>(),
                expected_rows.keys().cloned().collect::<HashSet<_>>()
            );
            for (key, values) in expected_rows {
                prop_assert_eq!(restored_rows.get(&key), Some(&values), "row {:?}", key);
            }
        }
    }

    /// Make model rows addressable by key. Row order depends on the save order, so order is
    /// removed when comparing.
    fn rows_by_key(state: &ModelState) -> HashMap<Vec<std::path::PathBuf>, Vec<f64>> {
        state
            .rows
            .iter()
            .map(|row| (row.keys.clone(), row.values.clone()))
            .collect()
    }

    /// A model that counts learning and inference separately.
    #[derive(Debug, Clone, Default)]
    struct Counting {
        learned: Arc<AtomicU32>,
        predicted: Arc<AtomicU32>,
    }

    impl PredictionModel for Counting {
        fn learn(&mut self, _ctx: ModelContext<'_>) {
            self.learned.fetch_add(1, Ordering::SeqCst);
        }

        fn predict(&mut self, _ctx: ModelContext<'_>) -> Prediction {
            self.predicted.fetch_add(1, Ordering::SeqCst);
            Prediction::default()
        }

        fn name(&self) -> &str {
            "counting"
        }

        fn size(&self) -> Option<usize> {
            None
        }
    }

    /// A planner whose budget is always 0. Counts when asked to plan.
    #[derive(Debug, Clone, Default)]
    struct NoRoom {
        planned: Arc<AtomicU32>,
    }

    impl PrefetchPlanner for NoRoom {
        fn plan(
            &self,
            _prediction: &Prediction,
            _stores: &Stores,
            _memstat: &MemStat,
            _resident: &ResidencyCache,
            _now: u64,
        ) -> PrefetchPlan {
            self.planned.fetch_add(1, Ordering::SeqCst);
            PrefetchPlan::empty()
        }

        fn budget_bytes(&self, _memstat: &MemStat) -> u64 {
            0
        }
    }

    /// With a budget of 0, neither inference nor planning runs. Learning does.
    #[tokio::test]
    async fn no_budget_skips_prediction_but_keeps_learning() {
        let mut config = Config::default();
        config.system.dopredict = true;
        config.model.cycle = Duration::from_secs(1);

        let model = Counting::default();
        let planner = NoRoom::default();
        let hits = Arc::new(AtomicU32::new(0));
        let services = Services {
            scanner: Box::new(StaticScanner),
            admission: Box::new(Recording {
                id: 1,
                hits: hits.clone(),
            }),
            updater: Box::new(Recording {
                id: 1,
                hits: hits.clone(),
            }),
            model: Box::new(model.clone()),
            planner: Box::new(planner.clone()),
            prefetcher: Box::new(Recording {
                id: 1,
                hits: hits.clone(),
            }),
            repo: Box::new(NoopRepository),
            clock: Box::new(crate::clock::SystemClock),
        };

        let mut engine = PreloadEngine::new(config, services).await.expect("engine");
        engine.tick().await.expect("tick");
        engine.tick().await.expect("tick");

        assert_eq!(
            model.learned.load(Ordering::SeqCst),
            2,
            "learning every tick"
        );
        assert_eq!(model.predicted.load(Ordering::SeqCst), 0);
        assert_eq!(planner.planned.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn reload_swaps_runtime_services() {
        let mut config = Config::default();
        config.system.doscan = true;
        config.system.dopredict = true;
        config.model.cycle = Duration::from_secs(1);

        let admission_hits = Arc::new(AtomicU32::new(0));
        let updater_hits = Arc::new(AtomicU32::new(0));
        let predictor_hits = Arc::new(AtomicU32::new(0));
        let planner_hits = Arc::new(AtomicU32::new(0));
        let prefetcher_hits = Arc::new(AtomicU32::new(0));

        let services = Services {
            scanner: Box::new(StaticScanner),
            admission: Box::new(Recording {
                id: 1,
                hits: admission_hits.clone(),
            }),
            updater: Box::new(Recording {
                id: 1,
                hits: updater_hits.clone(),
            }),
            model: Box::new(Recording {
                id: 1,
                hits: predictor_hits.clone(),
            }),
            planner: Box::new(Recording {
                id: 1,
                hits: planner_hits.clone(),
            }),
            prefetcher: Box::new(Recording {
                id: 1,
                hits: prefetcher_hits.clone(),
            }),
            repo: Box::new(NoopRepository),
            clock: Box::new(crate::clock::SystemClock),
        };

        let mut engine = PreloadEngine::new(config.clone(), services)
            .await
            .expect("engine");
        engine.tick().await.expect("tick");

        assert_eq!(admission_hits.load(Ordering::SeqCst), 1);
        assert_eq!(updater_hits.load(Ordering::SeqCst), 1);
        assert_eq!(predictor_hits.load(Ordering::SeqCst), 1);
        assert_eq!(planner_hits.load(Ordering::SeqCst), 1);
        assert_eq!(prefetcher_hits.load(Ordering::SeqCst), 1);

        let bundle = ReloadBundle {
            config: config.clone(),
            admission: Box::new(Recording {
                id: 2,
                hits: admission_hits.clone(),
            }),
            updater: Box::new(Recording {
                id: 2,
                hits: updater_hits.clone(),
            }),
            model: Box::new(Recording {
                id: 2,
                hits: predictor_hits.clone(),
            }),
            planner: Box::new(Recording {
                id: 2,
                hits: planner_hits.clone(),
            }),
            prefetcher: Box::new(Recording {
                id: 2,
                hits: prefetcher_hits.clone(),
            }),
        };

        engine.apply_reload(bundle);
        engine.tick().await.expect("tick");

        assert_eq!(admission_hits.load(Ordering::SeqCst), 2);
        assert_eq!(updater_hits.load(Ordering::SeqCst), 2);
        assert_eq!(predictor_hits.load(Ordering::SeqCst), 2);
        assert_eq!(planner_hits.load(Ordering::SeqCst), 2);
        assert_eq!(prefetcher_hits.load(Ordering::SeqCst), 2);
    }

    fn edge_strategy() -> impl Strategy<Value = (u8, u8, [f32; 4], [[f32; 4]; 4], u64)> {
        (
            0u8..16,
            0u8..16,
            prop::array::uniform4(0f32..100f32),
            prop::array::uniform4(prop::array::uniform4(0f32..1f32)),
            0u64..10_000,
        )
    }

    /// An admission policy that rejects maps under a given directory.
    ///
    /// It used to be "reject under `/tmp/`". The startup prune
    /// (`PreloadEngine::prune_missing`) removes nonexistent paths from the ledger, so the
    /// test's exes / maps must exist. tempdir is under `/tmp`, so with `/tmp` rejection one
    /// could not tell whether something "was removed by the policy" or "removed by the prune".
    #[derive(Debug)]
    struct DenyUnder {
        denied: std::path::PathBuf,
    }

    impl AdmissionPolicy for DenyUnder {
        fn allow_exe(&self, _path: &Path) -> bool {
            true
        }
        fn allow_map(&self, path: &Path) -> bool {
            !path.starts_with(&self.denied)
        }
        fn decide(&self, _candidate: &CandidateExe) -> AdmissionDecision {
            AdmissionDecision::Accept {
                completeness: Completeness::Full,
            }
        }
    }

    /// A repository that returns a fixed snapshot.
    struct FixedRepo(StoresSnapshot);

    #[async_trait]
    impl StateRepository for FixedRepo {
        async fn load(&self) -> Result<StoresSnapshot, Error> {
            Ok(self.0.clone())
        }
        async fn save(&self, _snapshot: &StoresSnapshot) -> Result<(), Error> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn load_purges_maps_denied_by_policy() {
        use crate::domain::MapKey;
        use crate::persistence::{
            ExeMapRecord, ExeRecord, MapRecord, SNAPSHOT_SCHEMA_VERSION, SnapshotMeta,
            StateSnapshot, StoresSnapshot,
        };

        // The startup prune keeps only paths that exist, so this test's exes / maps exist
        // too. Nonexistent paths are the prune's targets, not the policy's doing.
        let dir = tempfile::tempdir().expect("tempdir");
        let denied_dir = dir.path().join("denied");
        std::fs::create_dir_all(&denied_dir).expect("denied dir");
        let exe_path = dir.path().join("app");
        let allowed_path = dir.path().join("lib.so");
        let denied_path = denied_dir.join("cache.so");
        for path in [&exe_path, &allowed_path, &denied_path] {
            std::fs::write(path, b"not really an executable").expect("seed file");
        }

        let snapshot = StoresSnapshot {
            meta: SnapshotMeta {
                schema_version: SNAPSHOT_SCHEMA_VERSION,
                app_version: None,
                created_at: None,
            },
            state: StateSnapshot {
                model_time: 100,
                last_accounting_time: 100,
                exes: vec![ExeRecord {
                    path: exe_path.clone(),
                    total_running_time: 10,
                    last_seen_time: Some(100),
                }],
                maps: vec![
                    MapRecord {
                        path: allowed_path.clone(),
                        offset: 0,
                        length: 4096,
                        update_time: 100,
                    },
                    MapRecord {
                        path: denied_path.clone(),
                        offset: 0,
                        length: 4096,
                        update_time: 100,
                    },
                ],
                exe_maps: vec![
                    ExeMapRecord {
                        exe_path: exe_path.clone(),
                        map_key: MapKey::new(allowed_path.clone(), 0, 4096),
                    },
                    ExeMapRecord {
                        exe_path: exe_path.clone(),
                        map_key: MapKey::new(denied_path.clone(), 0, 4096),
                    },
                ],
                model: ModelState::default(),
            },
        };

        let hits = Arc::new(AtomicU32::new(0));
        let config = Config::default();
        let services = Services {
            scanner: Box::new(StaticScanner),
            admission: Box::new(DenyUnder {
                denied: denied_dir.clone(),
            }),
            updater: Box::new(Recording {
                id: 1,
                hits: hits.clone(),
            }),
            model: Box::new(Recording {
                id: 1,
                hits: hits.clone(),
            }),
            planner: Box::new(Recording {
                id: 1,
                hits: hits.clone(),
            }),
            prefetcher: Box::new(Recording {
                id: 1,
                hits: hits.clone(),
            }),
            repo: Box::new(FixedRepo(snapshot)),
            clock: Box::new(crate::clock::SystemClock),
        };

        let engine = PreloadEngine::load(config, services)
            .await
            .expect("load should succeed");

        let map_paths: HashSet<PathBuf> = engine
            .stores
            .maps
            .iter()
            .map(|(_, m)| PathBuf::from(m.path.as_ref()))
            .collect();

        assert!(
            map_paths.contains(&allowed_path),
            "allowed map should be retained"
        );
        assert!(
            !map_paths.contains(&denied_path),
            "denied map should be purged"
        );

        // Verify the exe-map link for the denied map was also cleaned up.
        let exe_key = ExeKey::new(exe_path.clone());
        let exe_id = engine.stores.exes.id_by_key(&exe_key).unwrap();
        let linked_maps: Vec<_> = engine.stores.exe_maps.maps_for_exe(exe_id).collect();
        assert_eq!(linked_maps.len(), 1, "only allowed map link should remain");
    }

    /// A source whose first N scans fail.
    ///
    /// A tool for producing "transient failures". The observation stage is the first place in
    /// a tick that touches the outside, so failing it makes the whole tick `Err`.
    struct FlakyScanner {
        calls: Arc<AtomicU32>,
        fail_first: u32,
    }

    impl Scanner for FlakyScanner {
        fn scan(&mut self, _time: u64, _scan_id: u64) -> Result<Observation, Error> {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            if call < self.fail_first {
                return Err(Error::Io(std::io::Error::other("transient scan failure")));
            }
            Ok(vec![])
        }
    }

    /// A repository that always refuses to save. Imitates a DB that cannot be written.
    struct FailingRepo;

    #[async_trait]
    impl StateRepository for FailingRepo {
        async fn load(&self) -> Result<StoresSnapshot, Error> {
            Ok(StoresSnapshot {
                meta: SnapshotMeta {
                    schema_version: SNAPSHOT_SCHEMA_VERSION,
                    app_version: None,
                    created_at: None,
                },
                state: StateSnapshot::default(),
            })
        }
        async fn save(&self, _snapshot: &StoresSnapshot) -> Result<(), Error> {
            Err(Error::Io(std::io::Error::other("disk is full")))
        }
    }

    fn recording_services(
        scanner: Box<dyn Scanner + Send + Sync>,
        repo: Box<dyn StateRepository + Send + Sync>,
    ) -> Services {
        let hits = Arc::new(AtomicU32::new(0));
        Services {
            scanner,
            admission: Box::new(Recording {
                id: 1,
                hits: hits.clone(),
            }),
            updater: Box::new(Recording {
                id: 1,
                hits: hits.clone(),
            }),
            model: Box::new(Recording {
                id: 1,
                hits: hits.clone(),
            }),
            planner: Box::new(Recording {
                id: 1,
                hits: hits.clone(),
            }),
            prefetcher: Box::new(Recording {
                id: 1,
                hits: hits.clone(),
            }),
            repo,
            clock: Box::new(crate::clock::SystemClock),
        }
    }

    /// Run a set number of times and then stop. `run_until` takes `&mut self`, so the engine
    /// is not moved to another task; only the stopping side is a separate task.
    async fn run_until_scans(
        engine: &mut PreloadEngine,
        control_rx: mpsc::UnboundedReceiver<ControlEvent>,
        cancel: CancellationToken,
        calls: &Arc<AtomicU32>,
        want: u32,
    ) {
        let watcher = {
            let calls = calls.clone();
            let cancel = cancel.clone();
            tokio::spawn(async move {
                for _ in 0..5_000 {
                    if calls.load(Ordering::SeqCst) >= want {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
                cancel.cancel();
            })
        };
        engine
            .run_until(cancel, control_rx)
            .await
            .expect("run_until");
        watcher.await.expect("watcher");
    }

    #[tokio::test]
    async fn a_transient_tick_failure_keeps_the_daemon_running() {
        // Regression test: a transient observation failure ended the whole daemon.
        // Failures must be counted and the loop must carry on, with the process staying alive.
        let mut config = Config::default();
        config.model.cycle = Duration::from_millis(5);

        let calls = Arc::new(AtomicU32::new(0));
        let services = recording_services(
            Box::new(FlakyScanner {
                calls: calls.clone(),
                fail_first: 3,
            }),
            Box::new(NoopRepository),
        );
        let mut engine = PreloadEngine::new(config, services).await.expect("engine");

        let (_control_tx, control_rx) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        run_until_scans(&mut engine, control_rx, cancel.clone(), &calls, 8).await;

        assert!(
            calls.load(Ordering::SeqCst) >= 8,
            "ticks keep running after failures (calls={})",
            calls.load(Ordering::SeqCst)
        );
        let failures = engine.failures();
        assert_eq!(
            failures.ticks, 3,
            "the number of failures is counted {failures:?}"
        );
        assert_eq!(failures.consecutive_ticks, 0, "reset to 0 on success");
    }

    #[tokio::test]
    async fn a_failing_save_keeps_the_daemon_running() {
        // Regression test: failures of autosave and `SaveNow` ended the daemon.
        // Saving not working hurts, but it is no reason to stop the daemon.
        let mut config = Config::default();
        config.model.cycle = Duration::from_millis(5);
        config.persistence.autosave_interval = Some(Duration::from_secs(1));

        let calls = Arc::new(AtomicU32::new(0));
        let services = recording_services(
            Box::new(FlakyScanner {
                calls: calls.clone(),
                fail_first: 0,
            }),
            Box::new(FailingRepo),
        );
        let mut engine = PreloadEngine::new(config, services).await.expect("engine");
        // Start from a state past the autosave deadline.
        engine.last_save = Instant::now() - Duration::from_secs(60);

        let (control_tx, control_rx) = mpsc::unbounded_channel();
        // select! picks a ready branch at random, so the same request is sent several times.
        for _ in 0..3 {
            control_tx
                .send(ControlEvent::SaveNow)
                .expect("control channel");
        }
        let cancel = CancellationToken::new();
        run_until_scans(&mut engine, control_rx, cancel.clone(), &calls, 12).await;

        let failures = engine.failures();
        assert!(failures.saves >= 1, "autosave failure {failures:?}");
        assert!(
            failures.controls >= 1,
            "manual save (control request) failure {failures:?}"
        );
        assert_eq!(
            failures.ticks, 0,
            "the ticks themselves succeed {failures:?}"
        );
    }

    /// A repository that only counts saves.
    #[derive(Default)]
    struct CountingRepo {
        saves: Arc<AtomicU32>,
    }

    #[async_trait]
    impl StateRepository for CountingRepo {
        async fn load(&self) -> Result<StoresSnapshot, Error> {
            Ok(StoresSnapshot {
                meta: SnapshotMeta {
                    schema_version: SNAPSHOT_SCHEMA_VERSION,
                    app_version: None,
                    created_at: None,
                },
                state: StateSnapshot::default(),
            })
        }
        async fn save(&self, _snapshot: &StoresSnapshot) -> Result<(), Error> {
            self.saves.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    #[tokio::test]
    async fn a_control_event_is_handled_during_the_inter_tick_sleep() {
        // Regression test: control requests were not accepted between ticks.
        // Neither a reload nor a save got through until the next tick, up to 1 cycle (20
        // seconds by default).
        let mut config = Config::default();
        config.model.cycle = Duration::from_secs(30);
        config.persistence.save_on_shutdown = false;
        config.system.autosave = Duration::from_secs(3600);

        let saves = Arc::new(AtomicU32::new(0));
        let services = recording_services(
            Box::new(StaticScanner),
            Box::new(CountingRepo {
                saves: saves.clone(),
            }),
        );
        let mut engine = PreloadEngine::new(config, services).await.expect("engine");

        let (control_tx, control_rx) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();

        // Send a save request around when the first tick has gone to sleep.
        let sender = {
            let tx = control_tx.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(300)).await;
                let _ = tx.send(ControlEvent::SaveNow);
            })
        };
        let stopper = {
            let cancel = cancel.clone();
            let saves = saves.clone();
            tokio::spawn(async move {
                for _ in 0..1_000 {
                    if saves.load(Ordering::SeqCst) >= 1 {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                cancel.cancel();
            })
        };

        let started = Instant::now();
        engine
            .run_until(cancel, control_rx)
            .await
            .expect("run_until");
        let elapsed = started.elapsed();
        sender.await.expect("sender");
        stopper.await.expect("stopper");

        assert!(
            saves.load(Ordering::SeqCst) >= 1,
            "a save request during the sleep did not take effect"
        );
        assert!(
            elapsed < Duration::from_secs(5),
            "handled without waiting for the cycle (30 seconds) (elapsed={elapsed:?})"
        );
    }

    #[tokio::test]
    async fn a_permanently_failing_tick_does_not_spin_the_cpu() {
        // When failures persist, the sleep until the next tick must not be skipped, turning
        // into a hot loop. It must wait for `model.cycle`.
        let mut config = Config::default();
        config.model.cycle = Duration::from_millis(120);

        let calls = Arc::new(AtomicU32::new(0));
        let services = recording_services(
            Box::new(FlakyScanner {
                calls: calls.clone(),
                fail_first: u32::MAX,
            }),
            Box::new(NoopRepository),
        );
        let mut engine = PreloadEngine::new(config, services).await.expect("engine");

        let (_control_tx, control_rx) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let started = Instant::now();
        run_until_scans(&mut engine, control_rx, cancel.clone(), &calls, 3).await;
        let elapsed = started.elapsed();

        assert_eq!(engine.failures().consecutive_ticks, 3);
        assert!(
            elapsed >= Duration::from_millis(200),
            "sleeps for the cycle even on failure (elapsed={elapsed:?})"
        );
    }

    /// Regression test for learning being lost on SIGHUP (`ControlEvent::Reload`).
    ///
    /// The model built by a reload is always **empty**. It used to be swapped in as is, so
    /// the first save after one SIGHUP left `model_state` with 0 rows. The observation ledger
    /// (`exes` / `maps` / `exe_maps`) is held by `Stores` and stays intact, and only the
    /// learned edges silently disappear. Nothing is logged either.
    ///
    /// A real DB is used because what breaks is "the number of rows saved". Looking only at
    /// the in-memory model does not reveal this bug; the damage shows up on the next startup
    /// as "learning starts from zero".
    #[tokio::test]
    async fn a_reload_does_not_wipe_the_learned_model_state() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = dir.path().join("state.db");
        let mut config = Config::default();
        config.persistence.state_path = Some(db.clone());

        // Build a DB with learned state. 3 edges, and the 4 exes they refer to exist.
        // The restoring side resolves model rows to exes by path, so rows that cannot be
        // resolved are discarded.
        let seeded = 3usize;
        // Make the exes paths that exist. The startup prune (`PreloadEngine::prune_missing`)
        // only removes maps, but model rows refer to exes by path, so with the exes existing
        // there is no path for resolution to fail at all. What this test measures is loss on
        // reload.
        let exe_paths: Vec<PathBuf> = (0..4).map(|i| dir.path().join(format!("exe{i}"))).collect();
        for path in &exe_paths {
            std::fs::write(path, "#!/bin/sh\n").expect("seed exe file");
        }
        let seed = {
            // Have an empty model state its identity, borrowing the name and version (the
            // test does not touch the constants).
            let probe = MarkovModel::new(&config).save_state(&Stores::default());
            let exes = exe_paths
                .iter()
                .enumerate()
                .map(|(i, path)| ExeRecord {
                    path: path.clone(),
                    total_running_time: 10 * i as u64,
                    last_seen_time: Some(1_000),
                })
                .collect();
            // A Markov row has 21 values (time_to_leave 4 + transition probabilities 4x4 +
            // both_running_time 1). If the shape were wrong the model would discard the
            // rows, which the `before` check below would catch.
            let rows = (0..seeded)
                .map(|i| ModelRow {
                    keys: vec![exe_paths[i].clone(), exe_paths[i + 1].clone()],
                    values: vec![0.5; 21],
                })
                .collect();
            StoresSnapshot {
                meta: SnapshotMeta {
                    schema_version: SNAPSHOT_SCHEMA_VERSION,
                    app_version: None,
                    created_at: None,
                },
                state: StateSnapshot {
                    model_time: 1_000,
                    last_accounting_time: 1_000,
                    exes,
                    maps: Vec::new(),
                    exe_maps: Vec::new(),
                    model: ModelState {
                        name: probe.name,
                        version: probe.version,
                        rows,
                    },
                },
            }
        };
        {
            let repo = SqliteRepository::new(db.clone()).await.expect("seed repo");
            repo.save(&seed).await.expect("seed save");
        }

        let mut services = recording_services(
            Box::new(StaticScanner),
            Box::new(SqliteRepository::new(db.clone()).await.expect("repo")),
        );
        services.model = Box::new(MarkovModel::new(&config));
        let mut engine = PreloadEngine::load(config.clone(), services)
            .await
            .expect("load");

        engine.save().await.expect("save before reload");
        let before = model_rows(&db).await;
        assert_eq!(
            before, seeded,
            "the seeded learned state was not restored from the DB (rows obtained={before})"
        );

        // The same path as SIGHUP. `build_reload_bundle` always builds an empty model, so an
        // empty model is passed here too (instead of `build_model`).
        let mut fresh = recording_services(Box::new(StaticScanner), Box::new(NoopRepository));
        fresh.model = Box::new(MarkovModel::new(&config));
        let bundle = ReloadBundle {
            config: config.clone(),
            admission: fresh.admission,
            updater: fresh.updater,
            model: fresh.model,
            planner: fresh.planner,
            prefetcher: fresh.prefetcher,
        };
        engine
            .handle_control(ControlEvent::Reload(Box::new(bundle)))
            .await
            .expect("reload");
        engine.save().await.expect("save after reload");

        let after = model_rows(&db).await;
        assert!(
            after >= before,
            "model_state shrank on reload ({before} -> {after}). \
             It is being saved with the empty model swapped in"
        );
    }

    /// Count the rows of model state saved in the DB.
    async fn model_rows(db: &Path) -> usize {
        let repo = SqliteRepository::new(db.to_path_buf())
            .await
            .expect("count repo");
        repo.load()
            .await
            .expect("count load")
            .state
            .model
            .rows
            .len()
    }

    /// Cost of turning exe scores into a prefetch plan on a real state DB.
    ///
    /// `PRELOAD_BENCH_DB=/path/to/state.db cargo test --release -p orchestrator --lib \
    ///   -- --ignored --nocapture plan_cost_on_a_real_db`
    ///
    /// The DB is copied first (opening it runs migrations). Exe scores are synthetic: about a
    /// sixth of the exes running (score 0), the rest spread over (1e-6, 0.5), and every 70th
    /// scored map remembered as resident. Timings move with whatever else the machine is doing;
    /// compare runs pinned to one core (`taskset -c N`) on a quiet machine.
    ///
    /// On a production DB after the grep cleanup (300,817 maps in 928 classes) deriving took
    /// 37.5 ms and planning 5.5 ms when scores were kept per map in hash tables; per class,
    /// about 7 us and 0.2 ms.
    #[tokio::test]
    #[ignore]
    async fn plan_cost_on_a_real_db() {
        let Ok(source) = std::env::var("PRELOAD_BENCH_DB") else {
            eprintln!("set PRELOAD_BENCH_DB");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("state.db");
        std::fs::copy(&source, &db).unwrap();
        let repo = SqliteRepository::new(db).await.unwrap();
        let started = std::time::Instant::now();
        let snapshot = repo.load().await.unwrap();
        let stores = PreloadEngine::stores_from_snapshot(snapshot.state, u64::MAX).expect("stores");
        println!(
            "loaded in {:?}: exes {}, maps {}",
            started.elapsed(),
            stores.exes.len(),
            stores.maps.len()
        );

        let mut seed = 7u64;
        let mut next = || {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 11) as f64 / (1u64 << 53) as f64
        };
        let exe_scores: rustc_hash::FxHashMap<crate::domain::ExeId, half::f16> = stores
            .exes
            .iter()
            .map(|(id, _)| {
                let r = next();
                let score = if r < 1.0 / 6.0 {
                    0.0
                } else {
                    (r * 0.5).max(1e-6)
                };
                (id, half::f16::from_f32(score as f32))
            })
            .collect();

        let time = |label: &str, runs: u32, f: &mut dyn FnMut()| {
            let mut best = Duration::MAX;
            for _ in 0..runs {
                let started = std::time::Instant::now();
                f();
                best = best.min(started.elapsed());
            }
            println!("  {label:24} {best:?} (best of {runs})");
        };

        let mut prediction = Prediction::default();
        time("derive_map_scores", 20, &mut || {
            prediction = Prediction {
                map_scores: crate::prediction::derive_map_scores(&stores, &exe_scores),
                exe_scores: exe_scores.clone(),
            };
        });
        let planner = crate::prefetch::GreedyPrefetchPlanner::new(&Config::default());
        let mem = MemStat {
            total: 30 * 1024 * 1024,
            available: 16 * 1024 * 1024,
            free: 4 * 1024 * 1024,
            cached: 12 * 1024 * 1024,
            pagein: 0,
            pageout: 0,
        };
        // About what production holds: a few thousand maps confirmed resident.
        let mut residency = ResidencyCache::new(5);
        let sample: Vec<crate::domain::MapId> =
            crate::prediction::derive_map_scores(&stores, &exe_scores)
                .ranked(&stores)
                .step_by(70)
                .map(|(id, _)| id)
                .collect();
        residency.record_resident(1, sample);
        println!("  resident entries {}", residency.len());
        let mut planned = 0;
        time("plan", 20, &mut || {
            planned = planner
                .plan(&prediction, &stores, &mem, &residency, 2)
                .maps
                .len();
        });
        println!(
            "  planned {planned} maps, scored {}",
            prediction.map_scores.len(&stores)
        );
        {
            let mut stores =
                PreloadEngine::stores_from_snapshot(repo.load().await.unwrap().state, u64::MAX)
                    .expect("stores");
            let now = stores.model_time;
            let retention = Config::default().model.retention.as_secs();
            let mut forgotten = crate::stores::Forgotten::default();
            time("forget_stale (nothing due)", 5, &mut || {
                forgotten = stores.forget_stale(now, retention);
            });
            println!(
                "  forgot {forgotten:?}; cutoff {} floor {} used {} maps {}",
                now.saturating_sub(retention),
                stores.stale_floor,
                stores.exe_maps.used_maps(),
                stores.maps.len()
            );
        }
        let mut unsorted = Config::default();
        unsorted.system.sortstrategy = config::SortStrategy::None;
        let unsorted = crate::prefetch::GreedyPrefetchPlanner::new(&unsorted);
        time("plan, no sort", 20, &mut || {
            planned = unsorted
                .plan(&prediction, &stores, &mem, &residency, 2)
                .maps
                .len();
        });
    }

    /// Cost of one cycle's observation bookkeeping on this machine's real `/proc`, applied to
    /// stores loaded from a real state DB. Run as root to see every process:
    ///
    /// `sudo PRELOAD_BENCH_DB=... target/release/deps/orchestrator-* --ignored --nocapture \
    ///   --exact engine::tests::update_cost_on_this_machine`
    #[tokio::test]
    #[ignore]
    async fn update_cost_on_this_machine() {
        let Ok(source) = std::env::var("PRELOAD_BENCH_DB") else {
            eprintln!("set PRELOAD_BENCH_DB");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("state.db");
        std::fs::copy(&source, &db).unwrap();
        let repo = SqliteRepository::new(db).await.unwrap();
        let mut stores =
            PreloadEngine::stores_from_snapshot(repo.load().await.unwrap().state, u64::MAX)
                .expect("stores");
        let config = Config::default();
        let admission = crate::observation::DefaultAdmissionPolicy::new(&config);
        let mut updater = crate::observation::DefaultModelUpdater::new(&config);
        let mut scanner = crate::observation::CompositeScanner::procfs_only();

        let mut now = stores.model_time;
        for round in 0..6 {
            now += 20;
            let started = std::time::Instant::now();
            let observation = scanner.scan(now, round).expect("scan");
            let scanned = started.elapsed();
            let (mut exes, mut maps) = (0usize, 0usize);
            for event in &observation {
                match event {
                    ObservationEvent::ExeSeen { .. } => exes += 1,
                    ObservationEvent::MapSeen { .. } => maps += 1,
                    _ => {}
                }
            }
            let started = std::time::Instant::now();
            let delta = updater
                .apply(&mut stores, &observation, &admission)
                .expect("apply");
            let applied = started.elapsed();
            println!(
                "  round {round}: scan {scanned:?}, apply {applied:?}; events: {exes} exe, {maps} map; new maps {}",
                delta.new_maps.len()
            );
        }
    }

    /// Cost of executing a plan whose files are already resident, on a real state DB.
    #[tokio::test]
    #[ignore]
    async fn prefetch_cost_on_a_real_db() {
        let Ok(source) = std::env::var("PRELOAD_BENCH_DB") else {
            eprintln!("set PRELOAD_BENCH_DB");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("state.db");
        std::fs::copy(&source, &db).unwrap();
        let repo = SqliteRepository::new(db).await.unwrap();
        let stores =
            PreloadEngine::stores_from_snapshot(repo.load().await.unwrap().state, u64::MAX)
                .expect("stores");
        let mut seed = 7u64;
        let mut next = || {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 11) as f64 / (1u64 << 53) as f64
        };
        let exe_scores: rustc_hash::FxHashMap<crate::domain::ExeId, half::f16> = stores
            .exes
            .iter()
            .map(|(id, _)| {
                let r = next();
                let score = if r < 1.0 / 6.0 {
                    0.0
                } else {
                    (r * 0.5).max(1e-6)
                };
                (id, half::f16::from_f32(score as f32))
            })
            .collect();
        let prediction = Prediction {
            map_scores: crate::prediction::derive_map_scores(&stores, &exe_scores),
            exe_scores,
        };
        // A budget of about 1.2 GiB: 2.7 GiB available minus 5% of 30 GiB.
        let mem = MemStat {
            total: 30 * 1024 * 1024,
            available: 2_700 * 1024,
            free: 2_000 * 1024,
            cached: 12 * 1024 * 1024,
            pagein: 0,
            pageout: 0,
        };
        let planner = crate::prefetch::GreedyPrefetchPlanner::new(&Config::default());
        let plan = planner.plan(&prediction, &stores, &mem, &ResidencyCache::new(0), 1);
        println!(
            "  plan: {} maps, {} bytes",
            plan.maps.len(),
            plan.total_bytes
        );
        let prefetcher =
            crate::prefetch::ConcurrentPrefetcher::new(crate::prefetch::ReadaheadStrategy, 4);
        let started = std::time::Instant::now();
        let first = prefetcher.execute(&plan, &stores).await;
        println!(
            "  first run {:?}: fetched {} bytes, failures {}",
            started.elapsed(),
            first.fetched_bytes,
            first.failures.len()
        );
        let mut best = Duration::MAX;
        let mut last = PrefetchReport::default();
        for _ in 0..5 {
            let started = std::time::Instant::now();
            last = prefetcher.execute(&plan, &stores).await;
            best = best.min(started.elapsed());
        }
        println!(
            "  resident run {best:?} (best of 5): fetched {} bytes, resident maps {}",
            last.fetched_bytes,
            last.fully_resident.len()
        );
    }
}
