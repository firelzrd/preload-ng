#![forbid(unsafe_code)]

//! 内蔵の Markov モデル。
//!
//! 活動中の exe の**対**ごとに、両方が走っている／片方だけ／どちらも走って
//! いないという 4 状態の遷移を覚え、そこから「次のサイクルでこの exe が要る
//! 確率」を出す。
//!
//! 訓練（[`PredictionModel::learn`]）と推論（[`PredictionModel::predict`]）と
//! 永続化（[`PredictionModel::save_state`] / [`PredictionModel::load_state`]）が
//! ここに揃っている。以前は 3 つが `ModelUpdater` / `Predictor` / エンジンの
//! 固定スキーマに散っており、グラフだけが `Stores` に置かれて両側から触られて
//! いた。

mod edge_key;
mod graph;

pub use edge_key::EdgeKey;
pub use graph::{EdgeRef, EdgeRefMut, MarkovGraph};

use crate::domain::{ExeId, MarkovState};
use crate::math::fast_exp_neg;
use crate::prediction::model::{
    ModelContext, ModelRow, ModelState, PredictionModel, derive_map_scores,
};
use crate::prediction::types::Prediction;
use crate::stores::Stores;
use config::Config;
use half::f16;
use rustc_hash::FxHashMap;
use std::path::PathBuf;
use tracing::debug;

/// 1 行に詰める値の数。`time_to_leave` 4 + `transition_prob` 16 +
/// `both_running_time` 1。
const ROW_VALUES: usize = 21;

/// 値の並びの版。並びを変えたら上げること。上げれば古い行は捨てられる。
const SNAPSHOT_VERSION: u32 = 1;

#[derive(Debug, Default)]
pub struct MarkovModel {
    graph: MarkovGraph,
    use_correlation: bool,
    cycle_secs: f32,
    decay: f32,
}

impl MarkovModel {
    pub fn new(config: &Config) -> Self {
        Self {
            graph: MarkovGraph::default(),
            use_correlation: config.model.use_correlation,
            cycle_secs: config.model.cycle.as_secs_f32(),
            decay: config.model.decay_factor(),
        }
    }

    /// 中のグラフ。テストと診断のため。
    pub fn graph(&self) -> &MarkovGraph {
        &self.graph
    }

    /// 2 つの exe の phi 係数。
    ///
    /// 統計が定まらない（データ不足）ときは `None`。
    fn correlation(&self, stores: &Stores, a: ExeId, b: ExeId, ab_time: u64) -> Option<f32> {
        let t = stores.model_time;
        let a_time = stores
            .exes
            .get(a)
            .map(|e| e.total_running_time)
            .unwrap_or(0);
        let b_time = stores
            .exes
            .get(b)
            .map(|e| e.total_running_time)
            .unwrap_or(0);

        if t == 0 || a_time == 0 || b_time == 0 || a_time >= t || b_time >= t {
            return None;
        }

        let numerator = (t as f32 * ab_time as f32) - (a_time as f32 * b_time as f32);
        let denom =
            (a_time as f32 * b_time as f32 * (t - a_time) as f32 * (t - b_time) as f32).sqrt();
        if denom == 0.0 {
            None
        } else {
            Some(numerator / denom)
        }
    }

    fn p_needed(
        edge: &EdgeRef<'_>,
        state: MarkovState,
        target_state: MarkovState,
        cycle: f32,
    ) -> f32 {
        let state_ix = state.index();
        let tt = edge.time_to_leave[state_ix].to_f32();
        if tt <= 0.0 {
            return 0.0;
        }
        let p_state_change = 1.0 - fast_exp_neg(-cycle / tt);
        let target_ix = target_state.index();
        let both_ix = MarkovState::Both.index();
        let p_runs_next = edge.transition_prob[state_ix][target_ix].to_f32()
            + edge.transition_prob[state_ix][both_ix].to_f32();
        (p_state_change * p_runs_next).clamp(0.0, 1.0)
    }

    fn score_exes(&self, stores: &Stores) -> FxHashMap<ExeId, f16> {
        // Markov モデルは全体状態から毎回計算し直すので、差分は使わない。
        // 差分が要るのは自前の累積を持つ実装（プロセス外のモデル）。
        //
        // 走っているかを先に集めておく。辺ごとに store を引き直さないため。
        let running: FxHashMap<ExeId, bool> = stores
            .exes
            .iter()
            .map(|(id, exe)| (id, exe.running))
            .collect();

        let mut not_needed: FxHashMap<ExeId, f32> =
            FxHashMap::with_capacity_and_hasher(running.len(), Default::default());

        for (key, edge) in self.graph.iter() {
            let a = key.a();
            let b = key.b();
            let a_running = running.get(&a).copied().unwrap_or(false);
            let b_running = running.get(&b).copied().unwrap_or(false);

            let state = MarkovState::from_running(a_running, b_running);

            let corr = if self.use_correlation {
                self.correlation(stores, a, b, edge.both_running_time)
                    .map(|c| c.abs())
                    .unwrap_or(f32::MIN_POSITIVE)
            } else {
                1.0
            };

            if !a_running {
                let base = Self::p_needed(&edge, state, MarkovState::AOnly, self.cycle_secs);
                let p = (base * corr).clamp(0.0, 1.0);
                let entry = not_needed.entry(a).or_insert(1.0);
                *entry *= 1.0 - p;
            }
            if !b_running {
                let base = Self::p_needed(&edge, state, MarkovState::BOnly, self.cycle_secs);
                let p = (base * corr).clamp(0.0, 1.0);
                let entry = not_needed.entry(b).or_insert(1.0);
                *entry *= 1.0 - p;
            }
        }

        let mut exe_scores = FxHashMap::with_capacity_and_hasher(running.len(), Default::default());

        for (exe_id, exe) in stores.exes.iter() {
            if exe.running {
                exe_scores.insert(exe_id, f16::ZERO);
            } else {
                let markov_needed = not_needed
                    .get(&exe_id)
                    .map(|p| (1.0 - p).clamp(0.0, 1.0))
                    .unwrap_or(0.0);
                // 履歴からの基礎確率。走っていた時間の割合。
                let base_prob = if stores.model_time > 0 {
                    (exe.total_running_time as f32 / stores.model_time as f32).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                // 観測された exe は全て prefetch の候補に残す。どれを実際に
                // 取るかは予算と並び順が決める。
                let needed = markov_needed.max(base_prob).max(1e-6);
                exe_scores.insert(exe_id, f16::from_f32(needed));
            }
        }

        exe_scores
    }
}

impl PredictionModel for MarkovModel {
    fn learn(&mut self, ctx: ModelContext<'_>) {
        let stores = ctx.stores;
        let now = stores.model_time;
        let period = ctx.delta.period;

        // 活動から外れた exe の辺は落とす。活動集合の管理そのものは観測側
        // （`Stores::active`）の仕事で、ここはそれに追随するだけ。
        let active = stores.active.exes();
        self.graph.prune_inactive(&active);

        // 活動中の対に辺を張る。
        let active_vec: Vec<_> = active.iter().copied().collect();
        for i in 0..active_vec.len() {
            for j in (i + 1)..active_vec.len() {
                let a = active_vec[i];
                let b = active_vec[j];
                let a_running = stores.exes.get(a).map(|e| e.running).unwrap_or(false);
                let b_running = stores.exes.get(b).map(|e| e.running).unwrap_or(false);
                let state = MarkovState::from_running(a_running, b_running);
                self.graph.ensure_edge(a, b, now, state);
            }
        }

        for (key, mut edge) in self.graph.iter_mut() {
            let a_running = stores.exes.get(key.a()).map(|e| e.running).unwrap_or(false);
            let b_running = stores.exes.get(key.b()).map(|e| e.running).unwrap_or(false);
            if period > 0 && a_running && b_running {
                *edge.both_running_time = edge.both_running_time.saturating_add(period);
            }
            let new_state = MarkovState::from_running(a_running, b_running);
            edge.update_state(new_state, now, self.decay);
        }
    }

    fn predict(&mut self, ctx: ModelContext<'_>) -> Prediction {
        let exe_scores = self.score_exes(ctx.stores);
        Prediction {
            map_scores: derive_map_scores(ctx.stores, &exe_scores),
            exe_scores,
        }
    }

    fn save_state(&self, stores: &Stores) -> ModelState {
        ModelState {
            name: self.name().to_string(),
            version: SNAPSHOT_VERSION,
            rows: self.snapshot(stores),
        }
    }

    fn load_state(&mut self, state: ModelState, stores: &Stores) {
        let rows = state.take_for(self.name(), SNAPSHOT_VERSION);
        self.restore(rows, stores);
    }

    fn name(&self) -> &str {
        "markov"
    }

    fn size(&self) -> Option<usize> {
        Some(self.graph.iter().count())
    }
}

impl MarkovModel {
    fn snapshot(&self, stores: &Stores) -> Vec<ModelRow> {
        let mut rows = Vec::with_capacity(self.graph.iter().count());
        for (key, edge) in self.graph.iter() {
            let (Some(a), Some(b)) = (stores.exes.get(key.a()), stores.exes.get(key.b())) else {
                continue;
            };
            let mut values = Vec::with_capacity(ROW_VALUES);
            values.extend(edge.time_to_leave_f32().iter().map(|v| *v as f64));
            for row in edge.transition_prob_f32() {
                values.extend(row.iter().map(|v| *v as f64));
            }
            values.push(edge.both_running_time as f64);
            debug_assert_eq!(values.len(), ROW_VALUES);
            rows.push(ModelRow {
                keys: vec![a.key.path().to_path_buf(), b.key.path().to_path_buf()],
                values,
            });
        }
        rows
    }

    fn restore(&mut self, rows: Vec<ModelRow>, stores: &Stores) {
        let mut unknown_exes = 0usize;
        let mut malformed = 0usize;

        for row in rows {
            let [a_path, b_path] = row.keys.as_slice() else {
                malformed += 1;
                continue;
            };
            if row.values.len() != ROW_VALUES {
                malformed += 1;
                continue;
            }
            // モデルの状態は観測より寿命が長い。admission の設定が変わって
            // exe が消えていれば、その辺は復元しようがない。捨てて数える。
            let (Some(a), Some(b)) = (
                stores
                    .exes
                    .id_by_key(&crate::domain::ExeKey::new(a_path.clone())),
                stores
                    .exes
                    .id_by_key(&crate::domain::ExeKey::new(b_path.clone())),
            ) else {
                unknown_exes += 1;
                continue;
            };

            // 既にある辺なら値を上書きする。`ensure_edge` の戻り値で分岐すると、
            // 空でないモデルに読み込んだときだけ黙って無視することになる。
            self.graph
                .ensure_edge(a, b, stores.model_time, MarkovState::Neither);
            let Some(mut edge) = self.graph.get_mut(EdgeKey::new(a, b)) else {
                continue;
            };

            let mut ttl = [0.0f32; 4];
            for (dst, src) in ttl.iter_mut().zip(&row.values[0..4]) {
                *dst = *src as f32;
            }
            edge.set_time_to_leave_f32(ttl);

            let mut tp = [[0.0f32; 4]; 4];
            for (i, out_row) in tp.iter_mut().enumerate() {
                let base = 4 + i * 4;
                for (dst, src) in out_row.iter_mut().zip(&row.values[base..base + 4]) {
                    *dst = *src as f32;
                }
            }
            edge.set_transition_prob_f32(tp);

            *edge.both_running_time = row.values[20].max(0.0) as u64;
        }

        // 復元した辺のうち、活動集合から外れたものは落とす。`learn` の最初でも
        // 同じことをするが、最初の tick より前に status へ出る数を正しくする。
        let active = stores.active.exes();
        self.graph.prune_inactive(&active);

        if unknown_exes > 0 || malformed > 0 {
            debug!(
                unknown_exes,
                malformed, "dropped persisted markov edges that could not be restored"
            );
        }
    }

    /// 辺を対のパスで列挙する。テストと診断のため。
    pub fn edge_paths(&self, stores: &Stores) -> Vec<(PathBuf, PathBuf)> {
        self.graph
            .iter()
            .filter_map(|(key, _)| {
                let a = stores.exes.get(key.a())?;
                let b = stores.exes.get(key.b())?;
                Some((a.key.path().to_path_buf(), b.key.path().to_path_buf()))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{ExeKey, MapSegment};
    use crate::observation::ModelDelta;

    fn stores_with(exes: &[&str]) -> Stores {
        let mut stores = Stores::default();
        for path in exes {
            let id = stores.ensure_exe(ExeKey::new(*path));
            let map = stores.ensure_map(MapSegment::new(format!("{path}.so"), 0, 4096, 0));
            stores.attach_map(id, map);
            stores.active.update([id], 0);
        }
        stores
    }

    fn ctx<'a>(stores: &'a Stores, delta: &'a ModelDelta) -> ModelContext<'a> {
        ModelContext {
            stores,
            delta,
            scan_id: 1,
            cycle: std::time::Duration::from_secs(20),
        }
    }

    #[test]
    fn learning_creates_edges_between_active_exes() {
        let stores = stores_with(&["/usr/bin/a", "/usr/bin/b", "/usr/bin/c"]);
        let mut model = MarkovModel::new(&Config::default());
        model.learn(ctx(&stores, &ModelDelta::default()));
        // 3 つの活動中 exe から 3 対。
        assert_eq!(model.size(), Some(3));
    }

    #[test]
    fn a_round_trip_through_the_snapshot_keeps_the_edge_values() {
        let mut stores = stores_with(&["/usr/bin/a", "/usr/bin/b"]);
        stores.model_time = 100;
        let a = stores.exes.id_by_key(&ExeKey::new("/usr/bin/a")).unwrap();
        stores.exes.get_mut(a).unwrap().running = true;

        let mut model = MarkovModel::new(&Config::default());
        let delta = ModelDelta {
            period: 40,
            ..Default::default()
        };
        model.learn(ctx(&stores, &delta));

        let rows = model.snapshot(&stores);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].values.len(), ROW_VALUES);

        let mut restored = MarkovModel::new(&Config::default());
        restored.restore(rows.clone(), &stores);
        assert_eq!(restored.size(), Some(1));

        let after = restored.snapshot(&stores);
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].keys, rows[0].keys);
        for (before, after) in rows[0].values.iter().zip(&after[0].values) {
            // f16 を経由するので厳密一致ではなく、f16 の刻みの範囲で一致すること。
            let tolerance = (before.abs() * 1e-2).max(1e-3);
            assert!(
                (before - after).abs() <= tolerance,
                "{before} != {after} (tolerance {tolerance})"
            );
        }
    }

    #[test]
    fn rows_naming_unknown_exes_are_dropped_not_fatal() {
        // モデルの状態は観測より寿命が長い。admission の設定が変わって exe が
        // 消えることは普通に起きる。読み込みが失敗してはいけない。
        let stores = stores_with(&["/usr/bin/a", "/usr/bin/b"]);
        let rows = vec![ModelRow {
            keys: vec![PathBuf::from("/usr/bin/a"), PathBuf::from("/gone/binary")],
            values: vec![0.0; ROW_VALUES],
        }];
        let mut model = MarkovModel::new(&Config::default());
        model.restore(rows, &stores);
        assert_eq!(model.size(), Some(0));
    }

    #[test]
    fn rows_with_the_wrong_value_count_are_dropped() {
        let stores = stores_with(&["/usr/bin/a", "/usr/bin/b"]);
        let rows = vec![ModelRow {
            keys: vec![PathBuf::from("/usr/bin/a"), PathBuf::from("/usr/bin/b")],
            values: vec![0.0; ROW_VALUES - 1],
        }];
        let mut model = MarkovModel::new(&Config::default());
        model.restore(rows, &stores);
        assert_eq!(model.size(), Some(0));
    }

    #[test]
    fn a_running_exe_scores_zero() {
        // 既にメモリに載っているので prefetch するものがない。
        let mut stores = stores_with(&["/usr/bin/a", "/usr/bin/b"]);
        stores.model_time = 100;
        let a = stores.exes.id_by_key(&ExeKey::new("/usr/bin/a")).unwrap();
        stores.exes.get_mut(a).unwrap().running = true;

        let mut model = MarkovModel::new(&Config::default());
        let prediction = model.predict(ctx(&stores, &ModelDelta::default()));
        assert_eq!(prediction.exe_scores.get(&a).map(|s| s.to_f32()), Some(0.0));
    }

    #[test]
    fn both_running_time_accumulates_only_while_both_run() {
        let mut stores = stores_with(&["/usr/bin/a", "/usr/bin/b"]);
        stores.model_time = 20;
        for path in ["/usr/bin/a", "/usr/bin/b"] {
            let id = stores.exes.id_by_key(&ExeKey::new(path)).unwrap();
            stores.exes.get_mut(id).unwrap().running = true;
        }

        let mut model = MarkovModel::new(&Config::default());
        let delta = ModelDelta {
            period: 20,
            ..Default::default()
        };
        model.learn(ctx(&stores, &delta));
        assert_eq!(model.snapshot(&stores)[0].values[20], 20.0);

        // 片方が止まればもう増えない。
        let b = stores.exes.id_by_key(&ExeKey::new("/usr/bin/b")).unwrap();
        stores.exes.get_mut(b).unwrap().running = false;
        stores.model_time = 40;
        model.learn(ctx(&stores, &delta));
        assert_eq!(model.snapshot(&stores)[0].values[20], 20.0);
    }
}
