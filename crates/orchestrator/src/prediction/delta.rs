#![forbid(unsafe_code)]

//! Built-in delta rule model.
//!
//! Finds, by least squares, the linear map `S` from "the set of programs in use now" to "the
//! set that starts being used in the next cycle".
//!
//! ```text
//! state     k_t     indicator vector of the exes in use at t (running + seen in this tick)
//!                   plus a bias column that is always set
//! target    v_t     exes in use at t+1 that were not in use at t
//! estimate  S k_t   per exe, "the probability that it starts being used in the next cycle"
//! ```
//!
//! `S` minimises `Σ λ^age ‖v_t − S k_t‖²`. The delta rule (LMS) approaches this solution one
//! step at a time, but with columns that are always set together (bias and resident software)
//! the direction that separates "which column gets the credit" barely moves, and even a simple
//! cycle reached only 0.72 after 50 rounds (the right answer is 1). So instead of approaching
//! it, the solution itself is computed every tick.
//!
//! # Sufficient statistics
//!
//! ```text
//! G = Σ λ^age k kᵀ    how much columns were set together (gram)
//! B = Σ λ^age v kᵀ    exes that started being used after a column was set (follow)
//! S = B G⁻¹
//! ```
//!
//! `S` itself is not kept. Prediction needs only `S k = B x` (with `G x = k`) for the current
//! state, so one linear system in the sparse `G` is solved with the conjugate gradient method.
//! It starts from the previous tick's solution, so if the state has hardly changed it settles
//! in a few iterations.
//!
//! The observations themselves are added, not the errors, but the solution is an estimate of a
//! conditional expectation, so it does not saturate toward 1. Two programs that predict the
//! same thing also do not count the same evidence twice (pairwise Markov does).
//!
//! # Forgetting and prior
//!
//! Every tick `G` and `B` are multiplied together by `λ = 1 − cycle/memory`. For the columns of
//! programs not in use, numerator and denominator shrink at the same rate, so the estimate
//! stays the same and only the confidence drops. When a program is used again after a long
//! time, it starts from the old estimate, which new evidence quickly rewrites. Ticks advance
//! only while the daemon is running, so nothing is forgotten while the machine is off.
//!
//! A prior worth one observation ([`RIDGE`]) is added to the diagonal of `G`. Estimates for
//! columns seen only a few times are correspondingly conservative.
//!
//! # Leaving the model
//!
//! An exe whose evidence of use (its diagonal of `G`) has shrunk below the prior's one
//! observation leaves the model: its column, and its place among the targets of every other
//! column. Its estimates are by then held back by the prior more than they are supported by
//! data. Without this the statistics only grow: a build runs hundreds of programs that never
//! run again (cargo's `build-script-build`, under hashed paths; 362 of the 918 exes in one
//! production state DB), and each adds an entry for every program in use at the time, kept
//! until retention drops the exe after 30 days. A program in use for a single tick leaves two
//! ticks later; one in use for n ticks leaves after about `memory × ln n` of running time
//! without use. With `memory = 0` nothing shrinks and nothing leaves.
//!
//! # What it cannot represent
//!
//! Being linear, it cannot express "C follows only when A and B are **both** in use". The
//! contributions of the columns are just added up. It cannot express pairwise Markov either.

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

/// Version of the value layout. Bump it when the layout changes; old rows are then discarded.
///
/// Version 1 was the LMS form with a weight per column.
const SNAPSHOT_VERSION: u32 = 2;

/// Key that stands for the bias column in saved rows. Exe paths are absolute, so it cannot collide.
const BIAS_KEY: &str = "<bias>";

/// Minimum score of an exe that is not running. As in the built-in Markov model, every observed
/// exe stays a candidate, and the budget and the ordering decide which ones are taken.
const FLOOR: f32 = 1e-6;

/// Regularization added to the diagonal of `G`: a prior worth one observation.
///
/// It places the prior belief "no column predicts anything yet" with the same weight as one
/// observation (the same as the 1 in additive smoothing). The estimate for a column seen n times
/// shrinks to about n/(n+1).
///
/// A small value purely for numerics (1e-6) was not enough. There are few observations to tell
/// the columns (exes) apart compared with their number, so differences between columns that
/// appeared together only once or twice are decided almost entirely by interpolation. The
/// solution becomes extremely sensitive in those directions: in a simulation with 1000 columns
/// and 400 ticks the exact solution took 11,272 iterations, and solutions stopped midway had
/// estimates above 10,000. With 1 the exact solution takes 221 iterations, and stopping at the
/// cap leaves an error of about 1e-6.
///
/// It is also the threshold for leaving the model (see the module docs): an exe whose evidence of
/// use has shrunk below one observation's worth is dropped. For an exe in use for 100 ticks that
/// happens after about one month of running time with a 7-day `memory`, the same order as
/// retention (default 30 days).
const RIDGE: f64 = 1.0;

/// Cutoff for the conjugate gradient method: stop when the residual has dropped to this fraction.
/// A numerical constant.
const TOLERANCE: f64 = 1e-6;

/// Upper bound on conjugate gradient iterations. The tick is not held up even if it does not
/// converge. A numerical constant.
///
/// In a simulation with 1000 columns and 250,000 nonzeros in G: 73 iterations on average, about
/// 7 ms per tick, and a difference of about 1e-6 from the exact solution (`cost_at_scale`).
const MAX_ITERATIONS: usize = 100;

/// When `scale` falls below this, it is multiplied back into the statistics, so values stay
/// within the range of f64.
const RENORMALIZE_BELOW: f64 = 1e-100;

/// A column: the bias, or a given exe being in use. Used as a key in saved rows.
type Column = Option<ExeId>;

/// What a column number holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Slot {
    Bias,
    Exe(ExeId),
    /// Left by an exe that left the model; reused by the next new exe. Its row of `G` and its
    /// column of `B` are empty, so it contributes nothing to the solve.
    Free,
}

impl Slot {
    fn column(self) -> Option<Column> {
        match self {
            Slot::Bias => Some(None),
            Slot::Exe(id) => Some(Some(id)),
            Slot::Free => None,
        }
    }
}

#[derive(Debug)]
pub struct DeltaModel {
    /// From column number to column. Column 0 is always the bias.
    columns: Vec<Slot>,
    index: FxHashMap<ExeId, usize>,
    /// Free column numbers ([`Slot::Free`]).
    free: Vec<usize>,
    /// Rows of `G`. Symmetric, so both sides are stored (including the diagonal). Values are
    /// read multiplied by `scale`.
    gram: Vec<FxHashMap<usize, f64>>,
    /// Columns of `B`: exes that started being used after the column was set. Values are read
    /// multiplied by `scale`.
    follow: Vec<FxHashMap<ExeId, f64>>,
    /// Factor applied to everything. Multiplying by `λ` every tick is done here instead of on
    /// every element.
    scale: f64,
    /// Forgetting factor `λ`. 1 means nothing is forgotten.
    lambda: f64,
    /// Columns set in the previous tick (including the bias), waiting for their target.
    pending: Option<Vec<usize>>,
    /// Exes in use in the previous tick.
    previous: FxHashSet<ExeId>,
    /// Solution of the previous tick, used as the starting point for the next solve.
    warm: Vec<f64>,
    /// Upper bound on conjugate gradient iterations ([`MAX_ITERATIONS`]). Tests change it to
    /// compare with the exact solution.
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
            columns: vec![Slot::Bias],
            free: Vec::new(),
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
        let i = match self.free.pop() {
            Some(i) => {
                self.columns[i] = Slot::Exe(exe);
                i
            }
            None => {
                self.columns.push(Slot::Exe(exe));
                self.gram.push(FxHashMap::default());
                self.follow.push(FxHashMap::default());
                self.columns.len() - 1
            }
        };
        self.index.insert(exe, i);
        i
    }

    /// Takes an exe out of the model: its column, and its place among the targets of every
    /// column.
    fn remove_exe(&mut self, exe: ExeId) {
        if let Some(i) = self.index.remove(&exe) {
            let row = std::mem::take(&mut self.gram[i]);
            for j in row.keys() {
                if *j != i {
                    self.gram[*j].remove(&i);
                }
            }
            self.follow[i].clear();
            self.columns[i] = Slot::Free;
            self.free.push(i);
            if let Some(x) = self.warm.get_mut(i) {
                *x = 0.0;
            }
            if let Some(pending) = &mut self.pending {
                pending.retain(|j| *j != i);
            }
        }
        for column in &mut self.follow {
            column.remove(&exe);
        }
        self.previous.remove(&exe);
    }

    /// Removes the exes whose evidence of use has shrunk below the prior (see the module docs).
    /// Columns in `keep` (in use this tick or the last) stay whatever their weight.
    fn prune(&mut self, keep: &[usize]) {
        if self.lambda >= 1.0 {
            return;
        }
        let threshold = RIDGE / self.scale;
        let faded: Vec<ExeId> = self
            .columns
            .iter()
            .enumerate()
            .filter_map(|(i, slot)| match slot {
                Slot::Exe(id) if !keep.contains(&i) => {
                    let diagonal = self.gram[i].get(&i).copied().unwrap_or(0.0);
                    (diagonal < threshold).then_some(*id)
                }
                _ => None,
            })
            .collect();
        for exe in faded {
            self.remove_exe(exe);
        }
    }

    /// Exes in use in this tick: those running and those seen by any source. Short-lived
    /// programs visible only through fanotify also count as "used".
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

    /// Adds one tick of observations: `G += k kᵀ`, `B += v kᵀ` (both after forgetting).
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

    /// Solves `(G + RIDGE·I) x = k` with the preconditioned conjugate gradient method.
    fn solve(&mut self, active: &[usize]) -> Vec<f64> {
        let d = self.columns.len();
        // Walking the hash maps on every iteration is slow, so the values multiplied by `scale`
        // are copied once into arrays packed per row (CSR).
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

    /// `S k`: the estimate, in the current state, that each exe starts being used next. Exes
    /// whose value is 0 are left out.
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

    /// Drops the exes that are no longer in the observation stores.
    fn retain_known(&mut self, stores: &Stores) {
        let gone: Vec<ExeId> = self
            .index
            .keys()
            .copied()
            .filter(|id| stores.exes.get(*id).is_none())
            .collect();
        for exe in gone {
            self.remove_exe(exe);
        }
        for column in &mut self.follow {
            column.retain(|id, _| stores.exes.get(*id).is_some());
        }
        self.previous.retain(|id| stores.exes.get(*id).is_some());
    }

    fn key(&self, column: Column, stores: &Stores) -> Option<PathBuf> {
        match column {
            None => Some(PathBuf::from(BIAS_KEY)),
            Some(id) => stores.exes.get(id).map(|exe| exe.key.path().to_path_buf()),
        }
    }

    /// One row = an ordered pair (column, other). The values are
    /// `[G(column, other), B(column -> other)]`.
    ///
    /// Rows whose other side is the bias hold only `G` (the bias never starts being used).
    /// `G` is symmetric, so it is written in both orders, and reading either gives the same value.
    fn snapshot(&self, stores: &Stores) -> Vec<ModelRow> {
        let mut rows = Vec::new();
        for (i, slot) in self.columns.iter().enumerate() {
            let Some(column_key) = slot.column().and_then(|column| self.key(column, stores)) else {
                continue;
            };
            let mut pairs: FxHashMap<Column, [f64; 2]> = FxHashMap::default();
            for (&j, &g) in &self.gram[i] {
                if let Some(other) = self.columns[j].column() {
                    pairs.entry(other).or_default()[0] = g * self.scale;
                }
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
            // Model state outlives observations. If the admission settings changed and the exe
            // is gone, the row cannot be restored. Drop it and count it.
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

        let last = self.pending.take();
        if let Some(last) = &last {
            let targets: FxHashSet<ExeId> = using.difference(&self.previous).copied().collect();
            self.add(last, &targets);
        }

        let mut active: Vec<usize> = std::iter::once(0)
            .chain(using.iter().map(|id| self.column_of(*id)))
            .collect();
        active.sort_unstable();
        // Columns in use now are waiting for their target, and those in use last tick have just
        // received theirs; neither has had a chance to shrink yet.
        let keep: Vec<usize> = active
            .iter()
            .chain(last.iter().flatten())
            .copied()
            .collect();
        self.pending = Some(active);
        self.previous = using;
        self.prune(&keep);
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
                // Running exes need no warming.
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

    /// Number of entries in the statistics (nonzeros in `G` and `B`).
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

    /// Builds the model with `memory` set to the given multiple of cycle (0 means no lower bound).
    fn model(memory_cycles: u64) -> DeltaModel {
        let mut config = Config::default();
        config.model.cycle = Duration::from_secs(20);
        config.model.delta.memory = Duration::from_secs(20 * memory_cycles);
        DeltaModel::new(&config)
    }

    /// Runs one tick and returns the scores. `running` are the running exes, `seen` exes that
    /// are not running but were seen in this tick.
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
        // b is always added after a alone. c and d are never used.
        for _ in 0..50 {
            tick(&mut model, &mut stores, &[A, B], &[]);
            scores = tick(&mut model, &mut stores, &[A], &[]);
        }
        assert!(scores[B] > 0.5, "b: {}", scores[B]);
        assert_eq!(
            scores[C],
            f16::from_f32(FLOOR).to_f32(),
            "an exe that has never been used gets the minimum score"
        );
        assert_eq!(scores[A], 0.0, "running exes are not warmed");
    }

    #[test]
    fn a_program_seen_only_briefly_is_still_learned() {
        let mut stores = stores_with(&[A, B, C]);
        let mut model = model(0);
        let mut scores = FxHashMap::default();
        // b is a short-lived program visible only to fanotify. It is never in running.
        for _ in 0..50 {
            tick(&mut model, &mut stores, &[A], &[B]);
            scores = tick(&mut model, &mut stores, &[A], &[]);
        }
        assert!(scores[B] > scores[C], "b: {} c: {}", scores[B], scores[C]);
        assert!(scores[B] > 0.5, "b: {}", scores[B]);
    }

    /// Even with long use the value settles at a probability and does not saturate toward 1.
    #[test]
    fn a_rare_follower_settles_at_its_frequency_instead_of_saturating() {
        let mut stores = stores_with(&[A, B]);
        let mut model = model(0);
        let mut scores = FxHashMap::default();
        // a is always running, and b starts being used only once every 10 ticks.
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

    /// With forgetting the model follows a change of habit; without it the old habit keeps winning.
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
            // The habit changed: what follows a is now c.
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
            "the bias column is saved too"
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
        assert!(model.columns.iter().all(|column| *column != Slot::Exe(b)));
        assert!(model.follow.iter().all(|column| !column.contains_key(&b)));
        let a = id(&stores, A);
        assert_eq!(
            model.columns[model.index[&a]],
            Slot::Exe(a),
            "the index still points at the right column"
        );
        let rows = model.save_state(&stores).rows;
        assert!(
            rows.iter()
                .all(|row| row.keys.iter().all(|k| k != Path::new(B)))
        );
    }

    /// Columns that are always set together (bias and a) do not slow down convergence.
    /// With LMS it was 0.72 after 50 rounds.
    #[test]
    fn co_active_columns_do_not_slow_the_solution() {
        let mut stores = stores_with(&[A, B]);
        let mut model = model(0);
        let mut scores = FxHashMap::default();
        for _ in 0..50 {
            tick(&mut model, &mut stores, &[A, B], &[]);
            scores = tick(&mut model, &mut stores, &[A], &[]);
        }
        // It shrinks by the prior (one observation's worth), so after n rounds about n/(n+1.5).
        assert!(scores[B] > 0.95, "b: {}", scores[B]);
    }

    /// Even for a column set alone only once (a nearly singular direction), values stay finite
    /// and within [0, 1].
    #[test]
    fn a_nearly_singular_state_stays_finite() {
        let mut stores = stores_with(&[A, B, C, D]);
        let mut model = model(0);
        for _ in 0..100 {
            tick(&mut model, &mut stores, &[A, B], &[]);
            tick(&mut model, &mut stores, &[A, B, C], &[]);
        }
        // a is set without b for the first time.
        let scores = tick(&mut model, &mut stores, &[A], &[D]);
        for (path, score) in &scores {
            assert!(
                score.is_finite() && (0.0..=1.0).contains(score),
                "{path}: {score}"
            );
        }
    }

    /// Programs that run once and never again leave the model, so a build does not leave
    /// hundreds of columns behind for 30 days.
    #[test]
    fn programs_that_run_once_leave_the_model() {
        let paths: Vec<String> = (0..300).map(|i| format!("/tmp/build/script-{i}")).collect();
        let mut all: Vec<&str> = vec![A, B];
        all.extend(paths.iter().map(String::as_str));
        let mut stores = stores_with(&all);
        let mut model = model(30240);
        for path in &paths {
            tick(&mut model, &mut stores, &[A, B], &[path.as_str()]);
        }
        tick(&mut model, &mut stores, &[A, B], &[]);
        tick(&mut model, &mut stores, &[A, B], &[]);

        let live = model
            .columns
            .iter()
            .filter(|slot| matches!(slot, Slot::Exe(_)))
            .count();
        assert_eq!(live, 2, "only a and b stay");
        assert!(
            model.columns.len() < 10,
            "freed columns are reused: {}",
            model.columns.len()
        );
        assert!(
            model
                .follow
                .iter()
                .all(|column| column.keys().all(|id| model.index.contains_key(id))),
            "no column still predicts a program that left"
        );
        let size = model.size().unwrap();
        assert!(size < 20, "the statistics stay small: {size}");
    }

    /// A program with real use stays long after it was last used.
    #[test]
    fn a_program_with_some_use_stays_while_unused() {
        let mut stores = stores_with(&[A, B]);
        let mut model = model(1000);
        // b in use for 20 ticks, then not for 1000 (one `memory`): 20 / e is above one
        // observation.
        for _ in 0..20 {
            tick(&mut model, &mut stores, &[A, B], &[]);
        }
        for _ in 0..1000 {
            tick(&mut model, &mut stores, &[A], &[]);
        }
        assert!(model.index.contains_key(&id(&stores, B)));
        // Another 2000 ticks bring it below one observation (20 / e^3 < 1).
        for _ in 0..2000 {
            tick(&mut model, &mut stores, &[A], &[]);
        }
        assert!(!model.index.contains_key(&id(&stores, B)));
    }

    /// Without forgetting nothing shrinks, so nothing leaves.
    #[test]
    fn nothing_leaves_without_forgetting() {
        let mut stores = stores_with(&[A, B]);
        let mut model = model(0);
        tick(&mut model, &mut stores, &[A], &[B]);
        for _ in 0..100 {
            tick(&mut model, &mut stores, &[A], &[]);
        }
        assert!(model.index.contains_key(&id(&stores, B)));
    }

    /// Rough cost at production scale. `cargo test -- --ignored --nocapture cost_at_scale`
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
        // 150 programs stay resident, and a few of the other 850 are swapped in and out each tick.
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
