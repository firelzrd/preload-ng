#![forbid(unsafe_code)]

//! 内蔵の delta rule モデル。
//!
//! 「今使われているプログラムの集合」から「次のサイクルに使われ始める集合」
//! への線形写像 `S` を、最小二乗で求める。
//!
//! ```text
//! 状態   k_t  t に使われている exe（走っている + この tick に見えた）と、
//!             常に立っている bias 列の指示ベクトル
//! 目標   v_t  t+1 に使われていて、t には使われていなかった exe
//! 推定   S k_t   exe ごとの「次のサイクルに使われ始める確率」
//! ```
//!
//! `S` は `Σ λ^age ‖v_t − S k_t‖²` を最小にするもの。delta rule（LMS）は
//! この解へ 1 歩ずつ近づく方法だが、常に同時に立つ列（bias と常駐ソフト）が
//! あると「どの列の手柄か」を分ける方向がほとんど進まず、単純な周期ですら
//! 50 周で 0.72 にしか届かなかった（正解は 1）。だから近づくのをやめ、毎 tick
//! 解そのものを求める。
//!
//! # 十分統計量
//!
//! ```text
//! G = Σ λ^age k kᵀ    列どうしが一緒に立った量（gram）
//! B = Σ λ^age v kᵀ    列が立っていた次に使われ始めた exe（follow）
//! S = B G⁻¹
//! ```
//!
//! `S` は持たない。予測に要るのは今の状態での `S k = B x`（`G x = k`）だけ
//! なので、疎な `G` について連立方程式を 1 本、共役勾配法で解く。前の tick の
//! 解から始めるので、状態がほとんど変わらなければ数回で収まる。
//!
//! 誤差ではなく観測そのものを足すが、解は条件付き期待値の推定なので 1 に
//! 向かって飽和はしない。同じことを予言する 2 つのプログラムが同じ証拠を
//! 二重に数えることもない（対ごとの Markov は数える）。
//!
//! # 忘却と事前分布
//!
//! 毎 tick `G` と `B` をまとめて `λ = 1 − cycle/memory` 倍する。使われて
//! いないプログラムの列では分母と分子が同じ割合で縮むので、推定は変わらず
//! 確信度だけが下がる。久しぶりに使われたときは古い推定から始まり、新しい
//! 証拠ですぐ書き換わる。tick はデーモンが動いている間しか進まないので、
//! マシンを切っている間には何も忘れない。
//!
//! `G` の対角には観測 1 回ぶんの事前分布（[`RIDGE`]）を足す。見たことの
//! 少ない列の推定はそのぶん控えめになり、縮んだ情報がそれを割り込むほど
//! 長く使われなかった列は 0 へ戻っていく。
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
///
/// 1 は列ごとに重みを持つ LMS の形だった。
const SNAPSHOT_VERSION: u32 = 2;

/// 保存行で bias 列を表すキー。exe のパスは絶対パスなので衝突しない。
const BIAS_KEY: &str = "<bias>";

/// 走っていない exe の最低スコア。内蔵の Markov と同じで、観測した exe は
/// 全て候補に残し、どれを取るかは予算と並び順に任せる。
const FLOOR: f32 = 1e-6;

/// `G` の対角に足す正則化。観測 1 回ぶんの事前分布。
///
/// 「どの列もまだ何も予言しない」という事前の見立てを、観測 1 回と同じ重さで
/// 置く（加算平滑化の 1 と同じ）。n 回見た列の推定はおよそ n/(n+1) に縮む。
///
/// 純粋に数値のための小さな値（1e-6）では足りなかった。列（exe）の数に比べて
/// それを見分ける観測が少なく、1〜2 回しか一緒に現れていない列どうしの差が
/// ほぼ補間で決まる。解はその方向に極端に敏感になり、1000 列・400 tick の
/// 模擬で厳密解に 11,272 回の反復を要し、途中で止めた解は推定が 1 万を超えた。
/// 1 にすると厳密解は 221 回で出て、上限で止めても誤差は 1e-6 程度に収まる。
///
/// 使われなくなった列は、`λ` で縮んだ情報が観測 1 回ぶんを割り込むと推定が
/// 0 に寄り始める。n 回ぶんの情報を持つ列なら `memory × ln n` の稼働時間後で、
/// 100 回なら 7 日設定で約 1 か月。retention（既定 30 日）と同じ桁。
const RIDGE: f64 = 1.0;

/// 共役勾配法の打ち切り。残差がこの割合まで減ったら止める。数値の定数。
const TOLERANCE: f64 = 1e-6;

/// 共役勾配法の反復の上限。収束しなくても tick を止めない。数値の定数。
///
/// 1000 列・G の非零 25 万の模擬で、平均 73 回・1 tick 約 7 ms、厳密解との
/// 差は 1e-6 程度（`cost_at_scale`）。
const MAX_ITERATIONS: usize = 100;

/// `scale` がこれを下回ったら統計量に掛け戻す。f64 の範囲を外れないため。
const RENORMALIZE_BELOW: f64 = 1e-100;

/// 列。bias か、ある exe が使われていること。
type Column = Option<ExeId>;

#[derive(Debug)]
pub struct DeltaModel {
    /// 列の通し番号から列へ。0 番は常に bias。
    columns: Vec<Column>,
    index: FxHashMap<ExeId, usize>,
    /// `G` の行。対称なので両側に持つ（対角を含む）。値は `scale` 倍して読む。
    gram: Vec<FxHashMap<usize, f64>>,
    /// `B` の列。列が立っていた次に使われ始めた exe。値は `scale` 倍して読む。
    follow: Vec<FxHashMap<ExeId, f64>>,
    /// 全体に掛かる係数。毎 tick `λ` 倍するのを、全要素ではなくここで済ませる。
    scale: f64,
    /// 忘却率 `λ`。1 なら忘れない。
    lambda: f64,
    /// 前の tick に立っていた列（bias を含む）。目標が来るのを待っている。
    pending: Option<Vec<usize>>,
    /// 前の tick に使われていた exe。
    previous: FxHashSet<ExeId>,
    /// 前の tick の解。次の解の初期値にする。
    warm: Vec<f64>,
    /// 共役勾配法の反復の上限（[`MAX_ITERATIONS`]）。テストが厳密解と比べる
    /// ために変える。
    max_iterations: usize,
}

impl DeltaModel {
    pub fn new(config: &Config) -> Self {
        let memory = config.model.delta.memory.as_secs_f64();
        let cycle = config.model.cycle.as_secs_f64();
        let mut model = Self::empty();
        if memory > 0.0 {
            model.lambda = (1.0 - cycle / memory).max(0.0);
        }
        model
    }

    fn empty() -> Self {
        Self {
            columns: vec![None],
            gram: vec![FxHashMap::default()],
            follow: vec![FxHashMap::default()],
            index: FxHashMap::default(),
            scale: 1.0,
            lambda: 1.0,
            pending: None,
            previous: FxHashSet::default(),
            warm: Vec::new(),
            max_iterations: MAX_ITERATIONS,
        }
    }

    fn column_of(&mut self, exe: ExeId) -> usize {
        if let Some(&i) = self.index.get(&exe) {
            return i;
        }
        let i = self.columns.len();
        self.columns.push(Some(exe));
        self.index.insert(exe, i);
        self.gram.push(FxHashMap::default());
        self.follow.push(FxHashMap::default());
        i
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

    /// 1 tick ぶんの観測を足す：`G += k kᵀ`、`B += v kᵀ`（どちらも忘却の後）。
    fn add(&mut self, active: &[usize], targets: &FxHashSet<ExeId>) {
        self.scale *= self.lambda;
        if self.scale < RENORMALIZE_BELOW {
            self.renormalize();
        }
        let unit = 1.0 / self.scale;
        for &i in active {
            for &j in active {
                *self.gram[i].entry(j).or_insert(0.0) += unit;
            }
            for &target in targets {
                *self.follow[i].entry(target).or_insert(0.0) += unit;
            }
        }
    }

    fn renormalize(&mut self) {
        let scale = self.scale;
        for row in &mut self.gram {
            row.values_mut().for_each(|g| *g *= scale);
        }
        for column in &mut self.follow {
            column.values_mut().for_each(|b| *b *= scale);
        }
        self.scale = 1.0;
    }

    /// `(G + RIDGE·I) x = k` を前処理つき共役勾配法で解く。
    fn solve(&mut self, active: &[usize]) -> Vec<f64> {
        let d = self.columns.len();
        // 反復のたびにハッシュ表をたどると遅いので、`scale` を掛けた値を
        // 行ごとに詰めた配列（CSR）へ一度だけ写す。
        let mut starts = Vec::with_capacity(d + 1);
        let mut entries: Vec<(usize, f64)> = Vec::new();
        for row in &self.gram {
            starts.push(entries.len());
            entries.extend(row.iter().map(|(&j, &g)| (j, self.scale * g)));
        }
        starts.push(entries.len());
        let apply = |x: &[f64], out: &mut [f64]| {
            for i in 0..d {
                let mut acc = RIDGE * x[i];
                for &(j, g) in &entries[starts[i]..starts[i + 1]] {
                    acc += g * x[j];
                }
                out[i] = acc;
            }
        };
        let diagonal: Vec<f64> = (0..d)
            .map(|i| self.scale * self.gram[i].get(&i).copied().unwrap_or(0.0) + RIDGE)
            .collect();
        let dot = |a: &[f64], b: &[f64]| a.iter().zip(b).map(|(x, y)| x * y).sum::<f64>();

        let mut rhs = vec![0.0; d];
        for &i in active {
            rhs[i] = 1.0;
        }
        let mut x = std::mem::take(&mut self.warm);
        x.resize(d, 0.0);

        let mut ax = vec![0.0; d];
        apply(&x, &mut ax);
        let mut r: Vec<f64> = rhs.iter().zip(&ax).map(|(b, a)| b - a).collect();
        let mut z: Vec<f64> = r.iter().zip(&diagonal).map(|(r, m)| r / m).collect();
        let mut p = z.clone();
        let mut rz = dot(&r, &z);
        let goal = TOLERANCE * TOLERANCE * dot(&rhs, &rhs);
        let mut ap = vec![0.0; d];

        let mut iterations = 0;
        while iterations < self.max_iterations && dot(&r, &r) > goal {
            apply(&p, &mut ap);
            let pap = dot(&p, &ap);
            if pap <= 0.0 {
                break;
            }
            let alpha = rz / pap;
            for i in 0..d {
                x[i] += alpha * p[i];
                r[i] -= alpha * ap[i];
                z[i] = r[i] / diagonal[i];
            }
            let rz_next = dot(&r, &z);
            let beta = rz_next / rz;
            rz = rz_next;
            for i in 0..d {
                p[i] = z[i] + beta * p[i];
            }
            iterations += 1;
        }
        if iterations == self.max_iterations {
            debug!(
                columns = d,
                "delta model: the solve stopped at the iteration cap"
            );
        }

        self.warm = x.clone();
        x
    }

    /// `S k`：今の状態で各 exe が次に使われ始める推定。値が 0 の exe は載らない。
    fn estimate(&mut self, active: &[usize]) -> FxHashMap<ExeId, f64> {
        let x = self.solve(active);
        let mut out: FxHashMap<ExeId, f64> = FxHashMap::default();
        for (j, column) in self.follow.iter().enumerate() {
            let weight = self.scale * x[j];
            if weight == 0.0 {
                continue;
            }
            for (&target, &b) in column {
                *out.entry(target).or_insert(0.0) += b * weight;
            }
        }
        out
    }

    /// 消えた exe の列と行を落とし、通し番号を詰め直す。
    fn retain_known(&mut self, stores: &Stores) {
        let known = |id: &ExeId| stores.exes.get(*id).is_some();
        let keep: Vec<usize> = (0..self.columns.len())
            .filter(|&i| self.columns[i].is_none_or(|id| known(&id)))
            .collect();
        if keep.len() < self.columns.len() {
            let renumber: FxHashMap<usize, usize> = keep
                .iter()
                .enumerate()
                .map(|(new, &old)| (old, new))
                .collect();
            let gram = std::mem::take(&mut self.gram);
            let follow = std::mem::take(&mut self.follow);
            let columns = std::mem::take(&mut self.columns);
            for &old in &keep {
                self.columns.push(columns[old]);
                self.gram.push(
                    gram[old]
                        .iter()
                        .filter_map(|(j, g)| Some((*renumber.get(j)?, *g)))
                        .collect(),
                );
                self.follow.push(follow[old].clone());
            }
            self.index = self
                .columns
                .iter()
                .enumerate()
                .filter_map(|(i, column)| Some(((*column)?, i)))
                .collect();
            self.pending = self.pending.take().map(|active| {
                active
                    .iter()
                    .filter_map(|i| renumber.get(i).copied())
                    .collect()
            });
            self.warm.clear();
        }
        for column in &mut self.follow {
            column.retain(|id, _| known(id));
        }
        self.previous.retain(known);
    }

    fn key(&self, column: Column, stores: &Stores) -> Option<PathBuf> {
        match column {
            None => Some(PathBuf::from(BIAS_KEY)),
            Some(id) => stores.exes.get(id).map(|exe| exe.key.path().to_path_buf()),
        }
    }

    /// 1 行 = 順序つきの対 (列, 相手)。値は `[G(列, 相手), B(列 → 相手)]`。
    ///
    /// 相手が bias の行は `G` だけを持つ（bias が使われ始めることはない）。
    /// `G` は対称なので両方の順で書かれ、読むときはどちらでも同じ値になる。
    fn snapshot(&self, stores: &Stores) -> Vec<ModelRow> {
        let mut rows = Vec::new();
        for (i, column) in self.columns.iter().enumerate() {
            let Some(column_key) = self.key(*column, stores) else {
                continue;
            };
            let mut pairs: FxHashMap<Column, [f64; 2]> = FxHashMap::default();
            for (&j, &g) in &self.gram[i] {
                pairs.entry(self.columns[j]).or_default()[0] = g * self.scale;
            }
            for (&target, &b) in &self.follow[i] {
                pairs.entry(Some(target)).or_default()[1] = b * self.scale;
            }
            for (other, values) in pairs {
                let Some(other_key) = self.key(other, stores) else {
                    continue;
                };
                rows.push(ModelRow {
                    keys: vec![column_key.clone(), other_key],
                    values: values.to_vec(),
                });
            }
        }
        rows
    }

    fn restore(&mut self, rows: Vec<ModelRow>, stores: &Stores) {
        let mut unknown_exes = 0usize;
        let mut malformed = 0usize;
        let lookup = |path: &Path| -> Option<Column> {
            if path.as_os_str() == BIAS_KEY {
                return Some(None);
            }
            stores
                .exes
                .id_by_key(&ExeKey::new(path.to_path_buf()))
                .map(Some)
        };

        for row in rows {
            let ([column_path, other_path], [g, b]) = (row.keys.as_slice(), row.values.as_slice())
            else {
                malformed += 1;
                continue;
            };
            // モデルの状態は観測より寿命が長い。admission の設定が変わって
            // exe が消えていれば、その行は復元しようがない。捨てて数える。
            let (Some(column), Some(other)) = (lookup(column_path), lookup(other_path)) else {
                unknown_exes += 1;
                continue;
            };
            let i = column.map_or(0, |id| self.column_of(id));
            let j = other.map_or(0, |id| self.column_of(id));
            let unit = 1.0 / self.scale;
            if *g != 0.0 {
                self.gram[i].insert(j, g * unit);
            }
            if let Some(target) = other
                && *b != 0.0
            {
                self.follow[i].insert(target, b * unit);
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
            let targets: FxHashSet<ExeId> = using.difference(&self.previous).copied().collect();
            self.add(&active, &targets);
        }

        let mut active: Vec<usize> = std::iter::once(0)
            .chain(using.iter().map(|id| self.column_of(*id)))
            .collect();
        active.sort_unstable();
        self.pending = Some(active);
        self.previous = using;
    }

    fn predict(&mut self, ctx: ModelContext<'_>) -> Prediction {
        let estimate = match self.pending.clone() {
            Some(active) => self.estimate(&active),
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
                    (estimate.get(&id).copied().unwrap_or(0.0) as f32)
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

    /// 統計量の要素数（`G` と `B` の非零の数）。
    fn size(&self) -> Option<usize> {
        let gram: usize = self.gram.iter().map(FxHashMap::len).sum();
        let follow: usize = self.follow.iter().map(FxHashMap::len).sum();
        Some(gram + follow)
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

    /// 長く使っても値は確率に落ち着き、1 に向かって飽和しない。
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

    /// 忘却があれば習慣の変化に追従し、無ければ古い習慣が勝ち続ける。
    #[test]
    fn forgetting_follows_a_change_of_habit() {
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
        assert!(c > b, "with forgetting: b {b} c {c}");
        let (b, c) = run(0);
        assert!(
            b > c,
            "without forgetting the old habit still leads: b {b} c {c}"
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

        let mut restored = DeltaModel::empty();
        restored.load_state(model.save_state(&stores), &stores);
        assert_eq!(restored.size(), model.size());
        let mut after = restored.save_state(&stores).rows;

        let key = |row: &ModelRow| row.keys.clone();
        rows.sort_by_key(key);
        after.sort_by_key(key);
        assert_eq!(rows, after);
        assert!(
            rows.iter().any(|row| row.keys[0] == Path::new(BIAS_KEY)),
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

        assert!(!model.index.contains_key(&b));
        assert!(model.columns.iter().all(|column| *column != Some(b)));
        assert!(model.follow.iter().all(|column| !column.contains_key(&b)));
        let a = id(&stores, A);
        assert_eq!(
            model.columns[model.index[&a]],
            Some(a),
            "詰め直した番号が合っている"
        );
        let rows = model.save_state(&stores).rows;
        assert!(
            rows.iter()
                .all(|row| row.keys.iter().all(|k| k != Path::new(B)))
        );
    }

    /// 常に一緒に立つ列（bias と a）があっても収束は遅くならない。
    /// LMS のときは 50 周で 0.72 だった。
    #[test]
    fn co_active_columns_do_not_slow_the_solution() {
        let mut stores = stores_with(&[A, B]);
        let mut model = model(0);
        let mut scores = FxHashMap::default();
        for _ in 0..50 {
            tick(&mut model, &mut stores, &[A, B], &[]);
            scores = tick(&mut model, &mut stores, &[A], &[]);
        }
        // 事前分布（観測 1 回ぶん）の分だけ縮むので、n 回で約 n/(n+1.5)。
        assert!(scores[B] > 0.95, "b: {}", scores[B]);
    }

    /// 1 度しか単独で立っていない列（特異に近い方向）でも、値は有限で
    /// [0, 1] に収まる。
    #[test]
    fn a_nearly_singular_state_stays_finite() {
        let mut stores = stores_with(&[A, B, C, D]);
        let mut model = model(0);
        for _ in 0..100 {
            tick(&mut model, &mut stores, &[A, B], &[]);
            tick(&mut model, &mut stores, &[A, B, C], &[]);
        }
        // a が b なしで立つのは初めて。
        let scores = tick(&mut model, &mut stores, &[A], &[D]);
        for (path, score) in &scores {
            assert!(
                score.is_finite() && (0.0..=1.0).contains(score),
                "{path}: {score}"
            );
        }
    }

    /// 本番規模の目安。`cargo test -- --ignored --nocapture cost_at_scale`
    #[test]
    #[ignore]
    fn cost_at_scale() {
        let paths: Vec<String> = (0..1000).map(|i| format!("/usr/bin/p{i}")).collect();
        let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
        let mut stores = stores_with(&refs);
        let mut model = model(30240);
        let mut seed = 1u64;
        let mut next = || {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) as usize
        };
        // 150 本が常駐し、残りの 850 本から毎 tick 数本が入れ替わる。
        let mut extra: Vec<&str> = Vec::new();
        let start = std::time::Instant::now();
        let ticks = 400;
        let mut slowest = std::time::Duration::ZERO;
        for _ in 0..ticks {
            if next() % 3 == 0 {
                extra.push(refs[150 + next() % 850]);
            }
            if extra.len() > 30 {
                extra.remove(next() % extra.len());
            }
            let running: Vec<&str> = refs[..150]
                .iter()
                .copied()
                .chain(extra.iter().copied())
                .collect();
            let seen = [refs[150 + next() % 850]];
            let t = std::time::Instant::now();
            tick(&mut model, &mut stores, &running, &seen);
            slowest = slowest.max(t.elapsed());
        }
        let active = model.pending.clone().unwrap();
        let capped = model.estimate(&active);
        model.max_iterations = 100_000;
        model.warm.clear();
        let exact = model.estimate(&active);
        let worst = exact
            .iter()
            .map(|(id, p)| {
                (p.clamp(0.0, 1.0) - capped.get(id).copied().unwrap_or(0.0).clamp(0.0, 1.0)).abs()
            })
            .fold(0.0, f64::max);
        let top = exact.values().copied().fold(0.0, f64::max);
        println!("worst |capped - exact| {worst:e}, largest estimate {top}");
        assert!(
            worst < 1e-3,
            "the capped solve drifted from the exact one: {worst}"
        );
        println!(
            "per tick {:?}, slowest {:?}, size {:?}",
            start.elapsed() / ticks,
            slowest,
            model.size()
        );
    }
}
