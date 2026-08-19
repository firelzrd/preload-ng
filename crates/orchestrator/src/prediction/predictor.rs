#![forbid(unsafe_code)]

use crate::domain::{ExeId, MapId, MarkovState};
use crate::math::fast_exp_neg;
use crate::observation::ModelDelta;
use crate::stores::Stores;
use config::Config;
use half::f16;
use rustc_hash::FxHashMap;

/// 予測器。
///
/// `Sync` を要求しない。`score_exes` は `&mut self` を取り、エンジンが排他的に
/// 所有するので、参照を複数スレッドで共有する経路がそもそも無い。プロセス外の
/// 予測器はパイプの受信端（`Sync` でない）を持つため、使いもしない境界のために
/// Mutex を挟むことになる。境界は実際に必要なものだけ書く。
pub trait Predictor: Send {
    /// 各 exe が次のサイクルで必要になる確率。
    ///
    /// map のスコアはここでは出さない。exe スコアからの導出は
    /// [`derive_map_scores`] が引き受ける。
    fn score_exes(&mut self, ctx: PredictionContext<'_>) -> FxHashMap<ExeId, f16>;

    /// 診断用の名前。実際に動いている実装を status に出すため。
    fn name(&self) -> &str;

    /// プロセス外の実装だけが意味のある値を返す。
    ///
    /// 退避したことを表に出すための口。設定した予測器と実際に動いている実装が
    /// 食い違っていることに気づけないと、利用者は自分の予測器を評価している
    /// つもりでベンチの数字を読むことになる。
    fn status(&self) -> Option<crate::prediction::PredictorStatus> {
        None
    }
}

/// 1 回の予測に渡す文脈。
///
/// 引数を並べずに構造体にするのは、`Stores` を読める実装と読めない実装で必要な
/// ものが違い、今後も増えうるため。呼び出し側で位置を取り違える余地も消える。
pub struct PredictionContext<'a> {
    /// 累積された全体状態。プロセス外の実装は読めない。
    pub stores: &'a Stores,
    /// この tick で何が変わったか。
    ///
    /// `Stores` を読めない実装（プロセス外の予測器）が自前のモデルを保つための
    /// 唯一の入力。`&Stores` を読める実装は無視してよい。
    pub delta: &'a ModelDelta,
    /// この tick の連番。
    ///
    /// プロセス外の実装が要求と応答を対応づけるのに使う。`model_time` を代用
    /// できないのは、`cycle` が 1 秒未満のとき `as_secs()` が 0 になり
    /// `model_time` が進まないため。
    pub scan_id: u64,
    /// サイクル長。予測器が減衰などの時間換算に使う。
    pub cycle: std::time::Duration,
}

/// exe スコアから map スコアを導く。
///
/// `map_score = 1 - Π(1 - exe_score)` を、その map を使う exe 全体で畳む
/// （「どれか 1 つでも必要になる確率」）。
///
/// これを [`Predictor`] から外に出しているのは、**予測アルゴリズムに一切依存
/// しない機械的な変換**だから。どの予測器でも同じ式になるので、実装ごとに
/// 書き直す理由がない。加えて、プロセス外の予測器に map まで返させると
/// `MapKey`（パス + オフセット + 長さ）を線に載せることになり、契約が跳ね上がる。
/// exe スコアだけ受け取ってここで導けば、線に載るのはパスと数値だけで済む。
///
/// 4 レーンの並列アキュムレータを使うのは、多数の exe に紐づく map で
/// コンパイラが自動ベクトル化できるようにするため。
pub fn derive_map_scores(
    stores: &Stores,
    exe_scores: &FxHashMap<ExeId, f16>,
) -> FxHashMap<MapId, f16> {
    let mut map_scores =
        FxHashMap::with_capacity_and_hasher(stores.maps.iter().count(), Default::default());

    for (map_id, _map) in stores.maps.iter() {
        let mut acc = [1.0f32; 4];
        let mut lane = 0usize;
        for exe_id in stores.exe_maps.exes_for_map(map_id) {
            let exe_score = exe_scores
                .get(&exe_id)
                .copied()
                .unwrap_or(f16::ZERO)
                .to_f32();
            acc[lane] *= 1.0 - exe_score;
            lane = (lane + 1) & 3;
        }
        let not_needed = acc[0] * acc[1] * acc[2] * acc[3];
        let needed = (1.0 - not_needed).clamp(0.0, 1.0);
        map_scores.insert(map_id, f16::from_f32(needed));
    }

    map_scores
}

#[derive(Debug, Clone)]
pub struct MarkovPredictor {
    use_correlation: bool,
    cycle_secs: f32,
}

impl MarkovPredictor {
    pub fn new(config: &Config) -> Self {
        Self {
            use_correlation: config.model.use_correlation,
            cycle_secs: config.model.cycle.as_secs_f32(),
        }
    }

    /// Compute the phi coefficient between two exes.
    /// Returns `None` when the statistic is indeterminate (insufficient data).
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
        edge: &crate::stores::EdgeRef<'_>,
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
}

impl Predictor for MarkovPredictor {
    fn score_exes(&mut self, ctx: PredictionContext<'_>) -> FxHashMap<ExeId, f16> {
        // Markov 予測器は全体状態から毎回計算し直すので、差分は使わない。
        // 差分が要るのは自前の累積を持つ実装（プロセス外の予測器）。
        let stores = ctx.stores;
        // Pre-cache running state to avoid repeated store lookups per edge.
        let running: FxHashMap<ExeId, bool> = stores
            .exes
            .iter()
            .map(|(id, exe)| (id, exe.running))
            .collect();

        let mut not_needed: FxHashMap<ExeId, f32> =
            FxHashMap::with_capacity_and_hasher(running.len(), Default::default());

        for (key, edge) in stores.markov.iter() {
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
                // Base probability from historical usage frequency.
                let base_prob = if stores.model_time > 0 {
                    (exe.total_running_time as f32 / stores.model_time as f32).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                // Minimum score ensures all observed exes are prefetch candidates.
                // Budget and sort order ensure high-confidence predictions come first.
                let needed = markov_needed.max(base_prob).max(1e-6);
                exe_scores.insert(exe_id, f16::from_f32(needed));
            }
        }

        exe_scores
    }

    fn name(&self) -> &str {
        "markov"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{ExeKey, MapSegment, MarkovState};
    use crate::observation::ModelDelta;
    use crate::stores::{EdgeKey, Stores};
    use config::Config;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn predictor_scores_are_bounded(
            exe_count in 0usize..8,
            map_count in 0usize..8,
            model_time in 0u64..1_000,
            use_correlation in any::<bool>(),
            edges in prop::collection::vec(edge_strategy(), 0..20),
            attachments in prop::collection::vec((0u8..16, 0u8..16), 0..30),
        ) {
            let mut stores = Stores {
                model_time,
                ..Default::default()
            };

            let exe_ids: Vec<_> = (0..exe_count)
                .map(|i| {
                    let id = stores.ensure_exe(ExeKey::new(format!("/exe/{i}")));
                    if let Some(exe) = stores.exes.get_mut(id) {
                        exe.running = i % 2 == 0;
                        exe.total_running_time = (i as u64) * 10;
                        exe.last_seen_time = Some(model_time);
                    }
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

            if exe_ids.len() >= 2 {
                for (a_idx, b_idx, ttl, tp, both_time) in edges {
                    let a = exe_ids[a_idx as usize % exe_ids.len()];
                    let b = exe_ids[b_idx as usize % exe_ids.len()];
                    if a == b {
                        continue;
                    }
                    let state = MarkovState::Neither;
                    stores.ensure_markov_edge(a, b, model_time, state);
                    if let Some(mut edge) = stores.markov.get_mut(EdgeKey::new(a, b)) {
                        edge.set_time_to_leave_f32(ttl);
                        edge.set_transition_prob_f32(tp);
                        *edge.both_running_time = both_time;
                    }
                }
            }

            let mut config = Config::default();
            config.model.use_correlation = use_correlation;
            let mut predictor = MarkovPredictor::new(&config);
            let delta = ModelDelta::default();
            let exe_scores = predictor.score_exes(PredictionContext {
                stores: &stores,
                delta: &delta,
                scan_id: 1,
                cycle: config.model.cycle,
            });
            let map_scores = derive_map_scores(&stores, &exe_scores);

            for score in exe_scores.values() {
                let s = score.to_f32();
                prop_assert!(!s.is_nan());
                prop_assert!((0.0..=1.0).contains(&s));
            }

            for score in map_scores.values() {
                let s = score.to_f32();
                prop_assert!(!s.is_nan());
                prop_assert!((0.0..=1.0).contains(&s));
            }
        }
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
}
