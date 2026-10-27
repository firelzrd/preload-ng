#![forbid(unsafe_code)]

//! 内蔵の delta rule モデル。
//!
//! 「今使われているプログラムの集合」から「次のサイクルに使われ始める集合」
//! への遷移を、線形の記憶 `S` で学ぶ。
//!
//! ```text
//! 状態   k_t  t に使われている exe（走っている + この tick に見えた）と、
//!             常に立っている bias 列。立っている列は 1/R ずつの重み
//! 目標   v_t  t+1 に使われていて、t には使われていなかった exe
//! 推定   S k_t   exe ごとの「次のサイクルに使われ始める確率」
//! ```
//!
//! t+1 が来たら誤差 `e = v_t − S k_t` を、立っていた列 j がそれぞれ
//! `e × step_j` ずつ受け取る。誤差を足すので値は飽和せず、目標の条件付き
//! 期待値に落ち着く。誤差を列で分け合うので、同じことを予言する 2 つの
//! プログラムが同じ証拠を二重に数えることもない（対ごとの Markov は数える）。
//!
//! # 学習率
//!
//! `step_j = max(1/n_j, 1/N)`。`n_j` は列 j が立った回数、`N` は
//! `memory / cycle`。`n_j < N` の間は 1/n で、全履歴の平均（最小二乗解）に
//! 収束する。毎 tick 立つ列（bias、常駐ソフト）は n が育ちきると学習が
//! 止まり、使い方が変わっても追従しなくなる。下限 1/N はそれを防ぐ。
//! 数えるのは**その列が使われていた tick** なので、使っていない間には何も
//! 忘れない。
//!
//! 記憶全体を毎 tick 縮めるゲート（Gated DeltaNet の α）は持たない。使われ
//! なくなった exe の推定は「使われ始めなかった」という目標 0 で誤差から
//! 下がっていく。一律に縮めると、マシンを使っていない間にも記憶が減る。
//!
//! # 表現できないもの
//!
//! 線形なので「A と B が**両方**使われているときだけ C が続く」は表せない。
//! 各列の寄与は足し合わされるだけ。対ごとの Markov も表せない。

use crate::domain::{ExeId, ExeKey};
use crate::prediction::model::{
    ModelContext, ModelRow, ModelState, PredictionModel, derive_map_scores,
};
use crate::prediction::types::Prediction;
use crate::stores::Stores;
use config::Config;
use half::f16;
use rustc_hash::{FxHashMap, FxHashSet};
use std::path::{Path, PathBuf};
use tracing::debug;

/// 値の並びの版。並びを変えたら上げること。上げれば古い行は捨てられる。
const SNAPSHOT_VERSION: u32 = 1;

/// 保存行で bias 列を表すキー。exe のパスは絶対パスなので衝突しない。
const BIAS_KEY: &str = "<bias>";

/// 走っていない exe の最低スコア。内蔵の Markov と同じで、観測した exe は
/// 全て候補に残し、どれを取るかは予算と並び順に任せる。
const FLOOR: f32 = 1e-6;

/// 列 1 本。ある状態の成分が立ったとき、各 exe の推定にどれだけ足すか。
#[derive(Debug, Default, Clone)]
struct Column {
    /// 立った回数（`n_j`）。
    visits: f64,
    weights: FxHashMap<ExeId, f32>,
}

impl Column {
    fn step(&self, floor: f64) -> f64 {
        (1.0 / self.visits).max(floor)
    }
}

#[derive(Debug, Default)]
pub struct DeltaModel {
    bias: Column,
    columns: FxHashMap<ExeId, Column>,
    /// 学習率の下限 `1/N`。0 なら下限なし。
    floor: f64,
    /// 前の tick に立っていた列（bias を除く）。目標が来るのを待っている。
    pending: Option<Vec<ExeId>>,
    /// 前の tick に使われていた exe。
    previous: FxHashSet<ExeId>,
}

impl DeltaModel {
    pub fn new(config: &Config) -> Self {
        let memory = config.model.delta.memory.as_secs_f64();
        let cycle = config.model.cycle.as_secs_f64();
        Self {
            floor: if memory > 0.0 { cycle / memory } else { 0.0 },
            ..Self::default()
        }
    }

    /// この tick に使われている exe。走っているものと、どれかの情報源が
    /// 見たもの。fanotify でしか見えない短命なプログラムも「使われた」。
    fn in_use(ctx: &ModelContext<'_>) -> FxHashSet<ExeId> {
        let stores = ctx.stores;
        let mut using: FxHashSet<ExeId> = stores
            .exes
            .iter()
            .filter(|(_, exe)| exe.running)
            .map(|(id, _)| id)
            .collect();
        using.extend(
            ctx.delta
                .seen_exes
                .iter()
                .filter_map(|key| stores.exes.id_by_key(key)),
        );
        using
    }

    /// `S k`：立っている列の平均。値が 0 の exe は載らない。
    fn estimate(&self, active: &[ExeId]) -> FxHashMap<ExeId, f32> {
        let weight = 1.0 / (active.len() + 1) as f32;
        let mut out: FxHashMap<ExeId, f32> = FxHashMap::default();
        let columns =
            std::iter::once(&self.bias).chain(active.iter().filter_map(|id| self.columns.get(id)));
        for column in columns {
            for (row, w) in &column.weights {
                *out.entry(*row).or_insert(0.0) += w * weight;
            }
        }
        out
    }

    /// 消えた exe の行と列を落とす。
    fn retain_known(&mut self, stores: &Stores) {
        let known = |id: &ExeId| stores.exes.get(*id).is_some();
        self.columns.retain(|id, _| known(id));
        for column in std::iter::once(&mut self.bias).chain(self.columns.values_mut()) {
            column.weights.retain(|id, _| known(id));
        }
        self.previous.retain(known);
        if let Some(pending) = &mut self.pending {
            pending.retain(known);
        }
    }

    fn snapshot(&self, stores: &Stores) -> Vec<ModelRow> {
        let path = |id: ExeId| stores.exes.get(id).map(|exe| exe.key.path().to_path_buf());
        let columns = std::iter::once((PathBuf::from(BIAS_KEY), &self.bias)).chain(
            self.columns
                .iter()
                .filter_map(|(id, column)| Some((path(*id)?, column))),
        );
        let mut rows = Vec::new();
        for (column_path, column) in columns {
            rows.push(ModelRow {
                keys: vec![column_path.clone()],
                values: vec![column.visits],
            });
            for (row, w) in &column.weights {
                let Some(row_path) = path(*row) else {
                    continue;
                };
                rows.push(ModelRow {
                    keys: vec![column_path.clone(), row_path],
                    values: vec![f64::from(*w)],
                });
            }
        }
        rows
    }

    fn restore(&mut self, rows: Vec<ModelRow>, stores: &Stores) {
        let mut unknown_exes = 0usize;
        let mut malformed = 0usize;
        let id = |path: &Path| stores.exes.id_by_key(&ExeKey::new(path.to_path_buf()));

        for row in rows {
            let [value] = row.values.as_slice() else {
                malformed += 1;
                continue;
            };
            let (column_path, row_path) = match row.keys.as_slice() {
                [column] => (column, None),
                [column, row] => (column, Some(row)),
                _ => {
                    malformed += 1;
                    continue;
                }
            };
            let column = if column_path.as_os_str() == BIAS_KEY {
                &mut self.bias
            } else {
                // モデルの状態は観測より寿命が長い。admission の設定が変わって
                // exe が消えていれば、その行は復元しようがない。捨てて数える。
                let Some(column_id) = id(column_path) else {
                    unknown_exes += 1;
                    continue;
                };
                self.columns.entry(column_id).or_default()
            };
            match row_path {
                None => column.visits = *value,
                Some(row_path) => {
                    let Some(row_id) = id(row_path) else {
                        unknown_exes += 1;
                        continue;
                    };
                    column.weights.insert(row_id, *value as f32);
                }
            }
        }

        if unknown_exes > 0 || malformed > 0 {
            debug!(
                unknown_exes,
                malformed, "skipped delta model rows that could not be restored"
            );
        }
    }
}

impl PredictionModel for DeltaModel {
    fn learn(&mut self, ctx: ModelContext<'_>) {
        if !ctx.delta.forgotten.is_empty() {
            self.retain_known(ctx.stores);
        }
        let using = Self::in_use(&ctx);

        if let Some(active) = self.pending.take() {
            let estimate = self.estimate(&active);
            let targets: FxHashSet<ExeId> = using.difference(&self.previous).copied().collect();

            // 推定が 0 でも目標が立った exe は誤差 1。推定も目標も 0 の exe は
            // 誤差 0 なので触らない。
            let mut error: Vec<(ExeId, f32)> = estimate
                .iter()
                .map(|(id, p)| (*id, f32::from(targets.contains(id)) - p))
                .collect();
            error.extend(
                targets
                    .iter()
                    .filter(|id| !estimate.contains_key(id))
                    .map(|id| (*id, 1.0)),
            );

            let floor = self.floor;
            let learn_column = |column: &mut Column| {
                column.visits += 1.0;
                let step = column.step(floor) as f32;
                for (row, e) in &error {
                    if *e != 0.0 {
                        *column.weights.entry(*row).or_insert(0.0) += e * step;
                    }
                }
            };
            learn_column(&mut self.bias);
            for id in &active {
                learn_column(self.columns.entry(*id).or_default());
            }
        }

        let mut active: Vec<ExeId> = using.iter().copied().collect();
        active.sort_unstable();
        self.pending = Some(active);
        self.previous = using;
    }

    fn predict(&mut self, ctx: ModelContext<'_>) -> Prediction {
        let estimate = match &self.pending {
            Some(active) => self.estimate(active),
            None => FxHashMap::default(),
        };
        let exe_scores: FxHashMap<ExeId, f16> = ctx
            .stores
            .exes
            .iter()
            .map(|(id, exe)| {
                // 走っているものは温める必要が無い。
                let score = if exe.running {
                    0.0
                } else {
                    estimate
                        .get(&id)
                        .copied()
                        .unwrap_or(0.0)
                        .clamp(0.0, 1.0)
                        .max(FLOOR)
                };
                (id, f16::from_f32(score))
            })
            .collect();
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
        "delta"
    }

    /// 記憶している重みの数。
    fn size(&self) -> Option<usize> {
        Some(
            std::iter::once(&self.bias)
                .chain(self.columns.values())
                .map(|column| column.weights.len())
                .sum(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::MapSegment;
    use crate::observation::ModelDelta;
    use std::time::Duration;

    const A: &str = "/usr/bin/a";
    const B: &str = "/usr/bin/b";
    const C: &str = "/usr/bin/c";
    const D: &str = "/usr/bin/d";

    fn stores_with(exes: &[&str]) -> Stores {
        let mut stores = Stores::default();
        for path in exes {
            let id = stores.ensure_exe(ExeKey::new(*path));
            let map = stores.ensure_map(MapSegment::new(format!("{path}.so"), 0, 4096, 0));
            stores.attach_map(id, map);
        }
        stores
    }

    fn id(stores: &Stores, path: &str) -> ExeId {
        stores
            .exes
            .id_by_key(&ExeKey::new(path))
            .expect("known exe")
    }

    /// `memory` を cycle の何倍にするか（0 なら下限なし）で組み立てる。
    fn model(memory_cycles: u64) -> DeltaModel {
        let mut config = Config::default();
        config.model.cycle = Duration::from_secs(20);
        config.model.delta.memory = Duration::from_secs(20 * memory_cycles);
        DeltaModel::new(&config)
    }

    /// 1 tick 回してスコアを返す。`running` が走っている exe、`seen` は走って
    /// いないがこの tick に見えた exe。
    fn tick(
        model: &mut DeltaModel,
        stores: &mut Stores,
        running: &[&str],
        seen: &[&str],
    ) -> FxHashMap<String, f32> {
        let ids: Vec<ExeId> = stores.exes.iter().map(|(id, _)| id).collect();
        for exe_id in ids {
            let exe = stores.exes.get_mut(exe_id).expect("exe");
            exe.running = running.contains(&exe.key.path().to_str().expect("utf-8"));
        }
        let delta = ModelDelta {
            seen_exes: seen.iter().map(|path| ExeKey::new(*path)).collect(),
            ..Default::default()
        };
        let ctx = ModelContext {
            stores,
            delta: &delta,
            scan_id: 1,
            cycle: Duration::from_secs(20),
        };
        model.learn(ctx);
        model
            .predict(ctx)
            .exe_scores
            .iter()
            .map(|(exe_id, score)| {
                let path = stores.exes.get(*exe_id).expect("exe").key.path();
                (path.display().to_string(), score.to_f32())
            })
            .collect()
    }

    #[test]
    fn learns_what_follows_the_programs_in_use() {
        let mut stores = stores_with(&[A, B, C, D]);
        let mut model = model(0);
        let mut scores = FxHashMap::default();
        // a だけの次には必ず b が加わる。c と d は一度も使われない。
        for _ in 0..50 {
            tick(&mut model, &mut stores, &[A, B], &[]);
            scores = tick(&mut model, &mut stores, &[A], &[]);
        }
        assert!(scores[B] > 0.5, "b: {}", scores[B]);
        assert_eq!(
            scores[C],
            f16::from_f32(FLOOR).to_f32(),
            "使われたことのない exe は最低スコア"
        );
        assert_eq!(scores[A], 0.0, "走っているものは温めない");
    }

    #[test]
    fn a_program_seen_only_briefly_is_still_learned() {
        let mut stores = stores_with(&[A, B, C]);
        let mut model = model(0);
        let mut scores = FxHashMap::default();
        // b は fanotify にだけ見える短命なプログラム。running には一度も入らない。
        for _ in 0..50 {
            tick(&mut model, &mut stores, &[A], &[B]);
            scores = tick(&mut model, &mut stores, &[A], &[]);
        }
        assert!(scores[B] > scores[C], "b: {} c: {}", scores[B], scores[C]);
        assert!(scores[B] > 0.5, "b: {}", scores[B]);
    }

    /// 誤差を足すので、長く使っても値は確率に落ち着き、1 に向かって飽和しない。
    #[test]
    fn a_rare_follower_settles_at_its_frequency_instead_of_saturating() {
        let mut stores = stores_with(&[A, B]);
        let mut model = model(0);
        let mut scores = FxHashMap::default();
        // a は常に走っていて、b は 10 tick に 1 回だけ使われ始める。
        for round in 0..400 {
            for step in 0..10 {
                let seen: &[&str] = if step == 9 { &[B] } else { &[] };
                let next = tick(&mut model, &mut stores, &[A], seen);
                if round == 399 && step == 8 {
                    scores = next;
                }
            }
        }
        let b = scores[B];
        assert!((0.05..0.2).contains(&b), "b settled at {b}, not near 1/9");
    }

    /// 下限があれば習慣の変化に追従し、無ければ古い習慣が勝ち続ける。
    #[test]
    fn the_step_floor_follows_a_change_of_habit() {
        let run = |memory_cycles: u64| {
            let mut stores = stores_with(&[A, B, C]);
            let mut model = model(memory_cycles);
            let mut scores = FxHashMap::default();
            for _ in 0..1000 {
                tick(&mut model, &mut stores, &[A, B], &[]);
                tick(&mut model, &mut stores, &[A], &[]);
            }
            // 習慣が変わり、a の次に来るのは c になった。
            for _ in 0..250 {
                tick(&mut model, &mut stores, &[A, C], &[]);
                scores = tick(&mut model, &mut stores, &[A], &[]);
            }
            (scores[B], scores[C])
        };

        let (b, c) = run(200);
        assert!(c > b, "with a floor: b {b} c {c}");
        let (b, c) = run(0);
        assert!(
            b > c,
            "without a floor the old habit still leads: b {b} c {c}"
        );
    }

    #[test]
    fn a_round_trip_through_the_snapshot_keeps_the_weights() {
        let mut stores = stores_with(&[A, B, C]);
        let mut model = model(0);
        for _ in 0..5 {
            tick(&mut model, &mut stores, &[A, B], &[]);
            tick(&mut model, &mut stores, &[A], &[C]);
        }
        let mut rows = model.save_state(&stores).rows;

        let mut restored = super::DeltaModel::default();
        restored.load_state(model.save_state(&stores), &stores);
        assert_eq!(restored.size(), model.size());
        let mut after = restored.save_state(&stores).rows;

        let key = |row: &ModelRow| row.keys.clone();
        rows.sort_by_key(key);
        after.sort_by_key(key);
        assert_eq!(rows, after);
        assert!(
            rows.iter().any(|row| row.keys == [PathBuf::from(BIAS_KEY)]),
            "bias の列も保存される"
        );
    }

    #[test]
    fn forgotten_exes_leave_the_model() {
        let mut stores = stores_with(&[A, B, C]);
        let mut model = model(0);
        for _ in 0..5 {
            tick(&mut model, &mut stores, &[A, B], &[]);
            tick(&mut model, &mut stores, &[A], &[]);
        }
        let b = id(&stores, B);
        stores.exes.remove(b);

        let delta = ModelDelta {
            forgotten: crate::stores::Forgotten { exes: 1, maps: 0 },
            ..Default::default()
        };
        model.learn(ModelContext {
            stores: &stores,
            delta: &delta,
            scan_id: 1,
            cycle: Duration::from_secs(20),
        });

        assert!(!model.columns.contains_key(&b));
        assert!(
            std::iter::once(&model.bias)
                .chain(model.columns.values())
                .all(|column| !column.weights.contains_key(&b))
        );
        let rows = model.save_state(&stores).rows;
        assert!(
            rows.iter()
                .all(|row| row.keys.iter().all(|k| k != Path::new(B)))
        );
    }
}
