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
    DEFAULT_TOP_N, SnapshotInput, StatusSnapshot, TickTimings, build_snapshot, planned_path_sizes,
    resident_paths,
};
use crate::stores::Stores;
use config::Config;
use std::time::{Instant, SystemTime};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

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

pub enum ControlEvent {
    Reload(Box<ReloadBundle>),
    DumpStatus,
    SaveNow,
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
    /// 最新のスナップショットを配る。`watch` を選ぶのは、消費者が最新値だけを
    /// 必要とし、遅い消費者がエンジンを詰まらせてはいけないため。購読者が
    /// 0 人でも送信は成功するので、TUI を使わない通常運転に費用がかからない。
    status_tx: watch::Sender<StatusSnapshot>,
    accuracy: AccuracyTracker,
    /// 「もう載っている」と分かったマップの記憶。毎 tick の再確認を省くため。
    residency: ResidencyCache,
    /// 直前の tick で計画が丸ごと失敗していたか。状態の変わり目だけ報告するため。
    prefetch_all_failed: bool,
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
        })
    }

    /// Load state from the configured repository and build the engine.
    pub async fn load(config: Config, mut services: Services) -> Result<Self, Error> {
        let snapshot = services.repo.load().await?;
        let mut state = snapshot.state;
        // モデルの状態は観測の記帳と別に扱う。名前と版が今のモデルと合わなければ
        // モデル自身が捨てる。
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

        // exe の集合が確定してから復元する。モデルの行はパスで exe を指すので、
        // 引き当てられない行はここで落ちる。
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
        })
    }

    /// Execute a single scan/update/predict/prefetch cycle without sleeping.
    pub async fn tick(&mut self) -> Result<TickReport, Error> {
        self.scan_id = self.scan_id.saturating_add(1);
        let now = self.stores.model_time;
        let tick_started = Instant::now();
        let mut timings = TickTimings::default();

        // `doscan` はここでは見ない。どの情報源を使うかは Scanner の組み立て時に
        // 決まっており、`doscan = false` は「procfs を情報源に入れない」を意味する。
        // ここで観測ごと飛ばすと、fanotify が動いていてもイベントが捨てられ、
        // 「procfs は使わず open 監視だけ」という構成が成立しなくなる。
        // 情報源が 1 つも無ければ観測は枠だけになり、以降の段は自然に何もしない。
        let stage = Instant::now();
        let observation = self.services.scanner.scan(now, self.scan_id)?;
        timings.scan = stage.elapsed();

        let memstat = observation.iter().find_map(|event| match event {
            ObservationEvent::MemStat { mem } => Some(*mem),
            _ => None,
        });

        // 実際に open されたファイルだけを精度計測に渡す。procfs 由来の MapSeen は
        // 「今マップされている」であって「今開かれた」ではないので、これを的中に
        // 数えると既に走っているプロセスのマップで precision が水増しされる。
        self.record_observed_opens(&observation);

        // 観測が枠だけなら更新も空になるので、ここでも `doscan` は見ない。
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

        // 学習は `dopredict` で止めない。prefetch を切っている間もモデルを冷やすと、
        // 再開したときのモデルが観測の空白を挟んだものになる。
        let stage = Instant::now();
        self.services.model.learn(model_ctx);
        timings.learn = stage.elapsed();

        let stage = Instant::now();
        let prediction = if self.config.system.dopredict {
            self.services.model.predict(model_ctx)
        } else {
            Prediction::default()
        };
        timings.predict = stage.elapsed();

        // 追い出しはメモリ逼迫でしか起きない。利用可能量が目に見えて減っていたら
        // 常駐の記憶を捨て、温め直しの機会を逃さないようにする。
        if let Some(mem) = memstat
            && self
                .residency
                .observe_available(mem.available.saturating_mul(1024))
        {
            debug!("available memory fell; dropped cached residency hints");
        }

        let stage = Instant::now();
        let plan = if self.config.system.dopredict {
            if let Some(mem) = memstat {
                self.services.planner.plan(
                    &prediction,
                    &self.stores,
                    &mem,
                    &self.residency,
                    self.scan_id,
                )
            } else {
                PrefetchPlan::empty()
            }
        } else {
            PrefetchPlan::empty()
        };
        timings.plan = stage.elapsed();

        let stage = Instant::now();
        let prefetch = self.services.prefetcher.execute(&plan, &self.stores).await;
        timings.prefetch = stage.elapsed();

        // 計画が丸ごと失敗するのは設定や権限の問題で、1 件ずつの `debug!` では
        // 気づけない。`O_NOATIME` が非 root で全ファイルを弾いていたとき、
        // 計画は毎 tick 立つのに 1 バイトも温まらず、その事実がどこにも
        // 出ていなかった。状態が変わったときだけ言う（毎 tick は雑音）。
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

        // 精度の記録は prefetch の後。失敗したパスを除くには結果が要る。温められ
        // なかったファイルを分母に残すと、権限のないファイルが計画に居座るだけで
        // precision が下がり続け、予測の質と読み取りの失敗が混ざる。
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
            planned_path_sizes(&plan, &self.stores),
            // 常駐と分かって計画から外したものも渡す。温めなかったが、開かれた
            // ときキャッシュに載っていたのは確かなので、取りこぼしではない。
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
            prediction: prediction.summarize(),
            prefetch,
            memstat,
        })
    }

    /// 観測イベントから「実際に open されたファイル」を取り出し、精度計測へ渡す。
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
            // 適格性の判定は AdmissionPolicy に委ねる。recall の分母から
            // そもそも prefetch 対象外のパスを除くのが目的（ADR-0001 のとおり、
            // フィルタの権威はここではなく AdmissionPolicy にある）。
            let eligible = self.services.admission.allow_map(&map.path);
            opens.push((map.path.clone(), eligible));
        }

        // fanotify が動いていれば、通常はどこかの tick で必ず何らかの open を拾う。
        // 一度でも拾えたら計測可能とみなす。拾えない環境（CAP_SYS_ADMIN なし）では
        // available が false のままになり、消費側は「精度 0%」ではなく
        // 「測定不能」と表示できる。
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
        let snapshot = build_snapshot(SnapshotInput {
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
            top_n: DEFAULT_TOP_N,
        });

        // 購読者がいなくてもエラーにはしない。TUI を使わない運転が通常。
        let _ = self.status_tx.send(snapshot);
    }

    /// 最新の [`StatusSnapshot`] を購読する。
    ///
    /// TUI と status ソケットの両方がこれを使う。どちらも「最新の状態」だけを
    /// 必要とするので、途中の値を取りこぼしても支障はない。
    pub fn status_rx(&self) -> watch::Receiver<StatusSnapshot> {
        self.status_tx.subscribe()
    }

    /// Run ticks until the cancellation token is triggered. Handles autosave.
    pub async fn run_until(
        &mut self,
        cancel: CancellationToken,
        mut control_rx: mpsc::UnboundedReceiver<ControlEvent>,
    ) -> Result<(), Error> {
        loop {
            let tick_start = self.services.clock.now();
            let mut did_tick = false;
            tokio::select! {
                _ = cancel.cancelled() => {
                    if self.config.persistence.save_on_shutdown {
                        let _ = self.save().await;
                    }
                    info!("shutdown requested");
                    break;
                }
                Some(event) = control_rx.recv() => {
                    self.handle_control(event).await?;
                }
                result = self.tick() => {
                    result?;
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
                if elapsed >= autosave {
                    self.save().await?;
                    self.last_save = Instant::now();
                }
            }

            if did_tick {
                let elapsed = tick_start.elapsed();
                if elapsed < self.config.model.cycle {
                    let sleep_for = self.config.model.cycle - elapsed;
                    tokio::select! {
                        _ = cancel.cancelled() => {
                            if self.config.persistence.save_on_shutdown {
                                let _ = self.save().await;
                            }
                            info!("shutdown requested");
                            break;
                        }
                        _ = self.services.clock.sleep(sleep_for) => {}
                    }
                }
            }
        }

        Ok(())
    }

    /// Persist current state via the configured repository.
    ///
    /// `&mut self` を取るのは、共有参照だと await をまたいだ借用のせいで
    /// `PreloadEngine: Sync` が要求されるため。エンジンは排他所有なので
    /// `&mut` に費用は無く、`Sync` を要求すると、パイプの受信端を持つ
    /// プロセス外の予測器が入らなくなる（`Receiver` は `Sync` でない）。
    pub async fn save(&mut self) -> Result<(), Error> {
        let snapshot = Self::build_snapshot(&self.stores, self.services.model.as_ref());
        self.services.repo.save(&snapshot).await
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
                self.save().await?;
                self.last_save = Instant::now();
                info!("state saved");
            }
        }
        Ok(())
    }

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
            // 期限が変わったら記憶を作り直す。古い期限で入れた項目を新しい期限で
            // 判定すると、意図より長く（または短く）信じることになる。
            self.residency = ResidencyCache::new(bundle.config.system.residency_ttl_cycles);
        }

        self.config = bundle.config;
        self.services.admission = bundle.admission;
        self.services.updater = bundle.updater;
        self.services.model = bundle.model;
        self.services.planner = bundle.planner;
        self.services.prefetcher = bundle.prefetcher;
    }

    fn dump_status(&self) {
        let exe_count = self.stores.exes.iter().count();
        let map_count = self.stores.maps.iter().count();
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
            "state summary"
        );
        if let Some(stats) = self.services.admission.stats() {
            info!(?stats, "admission policy stats");
        }

        // 温め損ねているものを名前で出す。recall の数字だけでは、追う価値の
        // ある取りこぼしなのか、ログや一時ファイルのように prefetch の対象に
        // なりようがないものなのかが分からない。
        let accuracy = self.accuracy.view();
        if accuracy.available && !accuracy.top_uncovered.is_empty() {
            for (path, count) in &accuracy.top_uncovered {
                info!(opens = count, path = %path.display(), "not warmed when opened");
            }
        }
    }

    /// 保存する形を組み立てる。
    ///
    /// 観測の記帳（`stores`）とモデルの状態（`model`）を別々に集める。モデル側の
    /// 形はモデルが決めるので、ここは中身を知らない。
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

    /// 観測の記帳だけを組み立て直す。モデルの状態は
    /// [`PredictionModel::load_state`] が別に受け取る。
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
    use crate::persistence::NoopRepository;
    use crate::prediction::{MarkovModel, ModelRow, ModelState, Prediction};
    use crate::prefetch::{
        PrefetchPlan, PrefetchPlanner, PrefetchReport, Prefetcher, ResidencyCache,
    };
    use async_trait::async_trait;
    use proptest::prelude::*;
    use std::collections::{HashMap, HashSet};
    use std::path::Path;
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
            }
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
        /// 保存と復元が、観測の記帳（exe / map / exe-map）とモデルの状態の
        /// どちらも保つこと。
        ///
        /// モデルの値は f16 に丸められるので、生成した値そのものとではなく
        /// **1 度読み込んだ後の値**と比べる。丸めは 1 回だけ起きるべきで、
        /// 往復のたびに劣化するなら失敗する。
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
                    // モデルの辺は活動中の exe にしか残らない。復元側は
                    // `last_seen_time` から活動集合を組み直すので、こちらも
                    // 同じ状態にしておく。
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

            // 空のモデルに名乗らせて、名前と版を借りる。テストから定数を
            // 触らないので、モデル側で版を上げてもここは壊れない。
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

    /// モデルの行をキーで引ける形にする。行の並びは保存の順に依存するので、
    /// 比べるときは並びを外す。
    fn rows_by_key(state: &ModelState) -> HashMap<Vec<std::path::PathBuf>, Vec<f64>> {
        state
            .rows
            .iter()
            .map(|row| (row.keys.clone(), row.values.clone()))
            .collect()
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

    /// An admission policy that denies maps under `/tmp/`.
    #[derive(Debug)]
    struct DenyTmpPolicy;

    impl AdmissionPolicy for DenyTmpPolicy {
        fn allow_exe(&self, _path: &Path) -> bool {
            true
        }
        fn allow_map(&self, path: &Path) -> bool {
            !path.starts_with("/tmp/")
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
                    path: "/usr/bin/app".into(),
                    total_running_time: 10,
                    last_seen_time: Some(100),
                }],
                maps: vec![
                    MapRecord {
                        path: "/usr/lib/lib.so".into(),
                        offset: 0,
                        length: 4096,
                        update_time: 100,
                    },
                    MapRecord {
                        path: "/tmp/cache.so".into(),
                        offset: 0,
                        length: 4096,
                        update_time: 100,
                    },
                ],
                exe_maps: vec![
                    ExeMapRecord {
                        exe_path: "/usr/bin/app".into(),
                        map_key: MapKey::new("/usr/lib/lib.so", 0, 4096),
                    },
                    ExeMapRecord {
                        exe_path: "/usr/bin/app".into(),
                        map_key: MapKey::new("/tmp/cache.so", 0, 4096),
                    },
                ],
                model: ModelState::default(),
            },
        };

        let hits = Arc::new(AtomicU32::new(0));
        let config = Config::default();
        let services = Services {
            scanner: Box::new(StaticScanner),
            admission: Box::new(DenyTmpPolicy),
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

        let map_paths: HashSet<_> = engine
            .stores
            .maps
            .iter()
            .map(|(_, m)| m.path.clone())
            .collect();

        assert!(
            map_paths.contains(std::path::Path::new("/usr/lib/lib.so")),
            "allowed map should be retained"
        );
        assert!(
            !map_paths.contains(std::path::Path::new("/tmp/cache.so")),
            "denied map should be purged"
        );

        // Verify the exe-map link for the denied map was also cleaned up.
        let exe_key = ExeKey::new("/usr/bin/app");
        let exe_id = engine.stores.exes.id_by_key(&exe_key).unwrap();
        let linked_maps: Vec<_> = engine.stores.exe_maps.maps_for_exe(exe_id).collect();
        assert_eq!(linked_maps.len(), 1, "only allowed map link should remain");
    }
}
