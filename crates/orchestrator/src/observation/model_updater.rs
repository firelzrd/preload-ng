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

/// 1 tick の観測が model に加えた変化。
///
/// 予測モデルへの入力でもある。`Stores` を読めない実装（プロセス外のモデル）に
/// とっては、これが自前の状態を保つ唯一の材料。
#[derive(Debug, Default, Clone)]
pub struct ModelDelta {
    pub new_exes: Vec<ExeKey>,
    pub new_maps: Vec<MapKey>,
    pub running_now: Vec<ExeKey>,
    pub stopped_now: Vec<ExeKey>,
    pub rejected: Vec<(ExeKey, super::RejectReason)>,
    pub partial_exes: Vec<ExeKey>,
    /// この tick が記帳したモデル時間の秒数。
    ///
    /// モデルが時間で積分する量（Markov の `both_running_time` など）はこれを
    /// 使う。`Stores::last_accounting_time` から計算し直せないのは、`apply` が
    /// 戻る時点でそれが既に `model_time` まで進んでいるため。
    pub period: u64,
    /// 保持期間を過ぎて外れた exe と map の数。
    pub forgotten: Forgotten,
    /// open されたが実行形式でないので学習しなかったファイルの数
    /// （`observation::executable`）。
    pub unlearned_opens: usize,
    /// この tick にどれかの情報源が観測した exe（モデルに入れたものだけ）。
    ///
    /// `running_now` は procfs が「走り始めた」と言えたものに限られ、fanotify で
    /// しか見えない短命なプログラム（`git --version` は 5ms で終わる）は入らない。
    /// `Stores` を読めない予測器が「何が使われたか」を知る手段はこれしかない。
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
        // 出所を問わず観測された exe。活動集合はこちらを使う。「最近使われたか」
        // には fanotify も答えられる。
        let mut seen_paths: FxHashSet<Arc<Path>> =
            FxHashSet::with_capacity_and_hasher(hint, Default::default());
        let mut now = stores.model_time;
        let mut unlearned_opens = 0usize;

        for event in observation {
            match event {
                ObservationEvent::ObsBegin { time, .. } => {
                    now = *time;
                }
                // **実行中と記帳するのは `ProcMaps` 由来だけ。** fanotify が言えるのは
                // 「観測窓の中でこの exe がファイルを開いた」までで、もう終了して
                // いるかもしれない。それを実行中として扱うと、走っている exe は
                // スコア 0 なので、**短命で頻繁に走るプログラムほど温まらなく
                // なる** — prefetch が最も効くはずの相手がそうなる。
                //
                // どちらの出所でも exe 自体はモデルに入れる。存在を知ることと、
                // 今走っているかの判定は別。
                ObservationEvent::ExeSeen { path, pid, origin } => {
                    if *origin == ObservationOrigin::ProcMaps {
                        running_paths.insert(path.clone());
                    }
                    seen_paths.insert(path.clone());
                    candidates
                        .entry(path.clone())
                        .or_insert_with(|| CandidateExe::new(path.clone(), *pid));
                }
                // **open されただけのファイルは実行形式だけを学習する。** マップされて
                // いるファイルは種類を問わずプログラムが使う資源だが、open されただけの
                // 実行形式でないファイルの大半は入力で、exe からは予測できない
                // （再帰 grep 1 回で 597 万件入った）。理由と判定は `observation::executable`。
                //
                // それ以外は出所を問わない。procfs の「マップされている」も fanotify の
                // 「開かれた実行形式」も、「この exe はこのファイルを使う」という同じ証拠。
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

        // 活動集合を更新する。窓から外れたものを落とすのは観測の記帳の一部で、
        // どのモデルを使っていても同じ。モデル固有の状態（Markov のエッジなど）を
        // それに追随させるのは `PredictionModel::learn` の仕事。
        stores.active.update(active_exe_ids.iter().copied(), now);
        let _removed = stores.active.prune(now, self.active_window);
        let active = stores.active.exes();

        // 走っていた時間の記帳。`period` はモデルにも渡す — 時間で積分する量を
        // 持つモデルは同じ区間を使う必要がある。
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

        // 忘却は最後。この tick で見た exe は `last_seen_time` が `now` なので
        // 対象にならない。
        delta.forgotten = stores.forget_stale(now, self.retention);
        if !delta.forgotten.is_empty() {
            // 黙って捨てない。予測から外れたものがあることは見えるべき。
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
