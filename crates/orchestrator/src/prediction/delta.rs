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
//! `S` itself is not kept. Prediction needs only `S k = B x` with `(G + RIDGE·I) x = k` for the
//! current state.
//!
//! # Solving
//!
//! `G` is dense in practice (more than half its entries were nonzero in a 1000-program
//! simulation), so `G`, `B` and the factor below are dense matrices.
//!
//! The model keeps the upper Cholesky factor of `G + RIDGE·I`. Each tick's observation is a
//! rank-one change to it and each program that leaves is a rank-two change, `O(n²)` each, all
//! applied in one sweep together with the first triangular solve. What forgetting does to the
//! prior is the only thing the factor does not follow, and that is exactly a multiple of the
//! identity, so the system is solved by a few fixed-point steps with a known error bound
//! ([`DeltaModel::solve`]). The factor is rebuilt (`O(n³/3)`, in cache-sized blocks) when the
//! time those extra steps cost since the last rebuild reaches the time of a rebuild.
//!
//! Every pass reads a whole matrix, so the time is set by memory bandwidth: on the simulation
//! (744 columns, a Ryzen 7840HS) a tick takes about 0.45 ms, learning and predicting, about 2.5
//! passes over the factor and one over `B`. The first version, conjugate gradients on a sparse
//! `G` with a diagonal preconditioner, took 15 ms and did not converge in its 100 iterations,
//! because the columns that are always set together make `G` nearly singular.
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
/// appeared together only once or twice are decided almost entirely by interpolation, and the
/// solution becomes extremely sensitive in those directions.
///
/// It is also the threshold for leaving the model (see the module docs): an exe whose evidence of
/// use has shrunk below one observation's worth is dropped. For an exe in use for 100 ticks that
/// happens after about one month of running time with a 7-day `memory`, the same order as
/// retention (default 30 days).
const RIDGE: f64 = 1.0;

/// Relative error allowed in the solution. The scores leave the model as f16, whose resolution
/// is about 5e-4, so this is far below anything that can change an output. A numerical
/// constant.
const TOLERANCE: f64 = 1e-6;

/// Upper bound on refinement steps in one solve. A numerical constant: the factor is rebuilt
/// long before a solve could need this many (see [`DeltaModel::solve`]).
const MAX_ITERATIONS: usize = 100;

/// When `scale` falls below this, it is multiplied back into the statistics, so stored values
/// (which grow as `1/scale`) stay within the range of f32, the narrower of the two types.
const RENORMALIZE_BELOW: f64 = 1e-30;

/// A column: the bias, or a given exe being in use. Used as a key in saved rows.
type Column = Option<ExeId>;

/// What a column number holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Slot {
    Bias,
    Exe(ExeId),
    /// Left by an exe that left the model; reused by the next new exe. Its row and column of
    /// `G` and `B` are zero, so it contributes nothing to the solve.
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

/// A dense square matrix, row-major, whose rows are `stride` apart so that it can grow without
/// moving every row on every new column.
#[derive(Debug, Default, Clone)]
struct Square<T = f64> {
    n: usize,
    stride: usize,
    data: Vec<T>,
}

impl<T: Copy + Default> Square<T> {
    fn row(&self, i: usize) -> &[T] {
        &self.data[i * self.stride..i * self.stride + self.n]
    }

    fn row_mut(&mut self, i: usize) -> &mut [T] {
        &mut self.data[i * self.stride..i * self.stride + self.n]
    }

    fn at(&self, i: usize, j: usize) -> T {
        self.data[i * self.stride + j]
    }

    fn at_mut(&mut self, i: usize, j: usize) -> &mut T {
        &mut self.data[i * self.stride + j]
    }

    /// Grows to `n` columns; new entries are zero.
    fn resize(&mut self, n: usize) {
        if n > self.stride {
            // Grow by a quarter: the matrices are dense, so doubling would leave up to three
            // quarters of a stride² allocation unused.
            let stride = n.max(self.stride + self.stride / 4).max(64);
            let mut data = vec![T::default(); stride * stride];
            for i in 0..self.n {
                data[i * stride..i * stride + self.n].copy_from_slice(self.row(i));
            }
            self.stride = stride;
            self.data = data;
        }
        self.n = self.n.max(n);
    }
}

impl Square<f64> {
    /// Two distinct rows, the first read-only.
    fn rows_2(&mut self, k: usize, i: usize) -> (&[f64], &mut [f64]) {
        debug_assert!(k < i);
        let (head, tail) = self.data.split_at_mut(i * self.stride);
        (
            &head[k * self.stride..k * self.stride + self.n],
            &mut tail[..self.n],
        )
    }
}

/// `a * b + c`, fused where the target has FMA. Without it `f64::mul_add` falls back to a
/// software routine that is far slower than the two separate operations, so the fused form
/// is chosen at compile time (the repository builds with `target-cpu=native`).
#[inline(always)]
fn fma(a: f64, b: f64, c: f64) -> f64 {
    #[cfg(target_feature = "fma")]
    {
        a.mul_add(b, c)
    }
    #[cfg(not(target_feature = "fma"))]
    {
        a * b + c
    }
}

/// Dot product with eight independent partial sums. A single running sum must be added in
/// order, which keeps the compiler from vectorizing it; eight let it use one vector register
/// (AVX-512) or two (AVX2).
#[inline]
fn dot(a: &[f64], b: &[f64]) -> f64 {
    let n = a.len().min(b.len());
    let (a, b) = (&a[..n], &b[..n]);
    let mut acc = [0.0f64; 8];
    let ca = a.chunks_exact(8);
    let cb = b.chunks_exact(8);
    let (ra, rb) = (ca.remainder(), cb.remainder());
    for (x, y) in ca.zip(cb) {
        // Fixed-size arrays let LLVM see eight consecutive lanes; on plain slices it kept
        // eight scalar FMAs.
        let x: &[f64; 8] = x.try_into().expect("chunks of eight");
        let y: &[f64; 8] = y.try_into().expect("chunks of eight");
        acc = std::array::from_fn(|l| fma(x[l], y[l], acc[l]));
    }
    let mut sum = ((acc[0] + acc[4]) + (acc[1] + acc[5])) + ((acc[2] + acc[6]) + (acc[3] + acc[7]));
    for (x, y) in ra.iter().zip(rb) {
        sum += x * y;
    }
    sum
}

/// One step of a rank-one Cholesky update on the rest of a row: `u ← (u + t·x)/c`, then
/// `x ← c·x − s·u`, with `toward_c = t/c`.
///
/// A function of its own so that the two slices arrive as separate `&mut` parameters, which
/// tells LLVM they do not overlap; inside the sweep it could not prove that and left the loop
/// scalar.
#[inline(never)]
fn rotate(row: &mut [f64], x: &mut [f64], toward_c: f64, inv_c: f64, c: f64, s: f64) {
    for (u, xi) in row.iter_mut().zip(x.iter_mut()) {
        let updated = fma(toward_c, *xi, *u * inv_c);
        *xi = fma(-s, updated, c * *xi);
        *u = updated;
    }
}

/// `y += a[0]·x[0] + a[1]·x[1] + a[2]·x[2] + a[3]·x[3]`.
#[inline]
fn axpy4(a: [f64; 4], x: [&[f64]; 4], y: &mut [f64]) {
    let n = y.len();
    let (x0, x1, x2, x3) = (&x[0][..n], &x[1][..n], &x[2][..n], &x[3][..n]);
    for j in 0..n {
        y[j] = fma(
            a[3],
            x3[j],
            fma(a[2], x2[j], fma(a[1], x1[j], fma(a[0], x0[j], y[j]))),
        );
    }
}

/// [`dot`] with the first operand stored as f32.
#[inline]
fn dot_f32(a: &[f32], b: &[f64]) -> f64 {
    let n = a.len().min(b.len());
    let (a, b) = (&a[..n], &b[..n]);
    let mut acc = [0.0f64; 8];
    let ca = a.chunks_exact(8);
    let cb = b.chunks_exact(8);
    let (ra, rb) = (ca.remainder(), cb.remainder());
    for (x, y) in ca.zip(cb) {
        let x: &[f32; 8] = x.try_into().expect("chunks of eight");
        let y: &[f64; 8] = y.try_into().expect("chunks of eight");
        acc = std::array::from_fn(|l| fma(f64::from(x[l]), y[l], acc[l]));
    }
    let mut sum = ((acc[0] + acc[4]) + (acc[1] + acc[5])) + ((acc[2] + acc[6]) + (acc[3] + acc[7]));
    for (x, y) in ra.iter().zip(rb) {
        sum += f64::from(*x) * y;
    }
    sum
}

/// `y += alpha * x`.
#[inline]
fn axpy(alpha: f64, x: &[f64], y: &mut [f64]) {
    for (y, x) in y.iter_mut().zip(x) {
        *y = fma(alpha, *x, *y);
    }
}

#[derive(Debug)]
pub struct DeltaModel {
    /// From column number to column. Column 0 is always the bias.
    columns: Vec<Slot>,
    index: FxHashMap<ExeId, usize>,
    /// Free column numbers ([`Slot::Free`]).
    free: Vec<usize>,
    /// `G`, symmetric; only the upper triangle (`i <= j`) is stored, which halves the writes
    /// of every observation. Read it with [`Self::g`]. Values are read multiplied by `scale`.
    ///
    /// Dense, because it is: in a 1000-program simulation more than half of its entries were
    /// nonzero, and a sparse layout spent more on indices and hashing than on arithmetic.
    gram: Square,
    /// `B`: row `t` holds, per column `j`, how often exe `t` started being used after column `j`
    /// was set. Every target is in use, so it has a column, and rows and columns share numbers.
    /// Values are read multiplied by `scale`.
    ///
    /// f32, which halves what each prediction reads. An entry only grows when exe `t` starts
    /// being used, so it takes few additions and their rounding stays near f32's 6e-8; `G`,
    /// whose diagonal for a resident program grows every tick, stays f64.
    follow: Square<f32>,
    /// Nonzero entries per row of `follow`. Rows of exes that never started being used (those
    /// running since before the daemon, say) stay zero and are skipped when predicting.
    follow_rows: Vec<u32>,
    /// Nonzero entries of `gram` and `follow`, for [`PredictionModel::size`].
    entries: usize,
    /// Factor applied to `gram` and `follow`. Multiplying by `λ` every tick is done here instead
    /// of on every element.
    scale: f64,
    /// Forgetting factor `λ`. 1 means nothing is forgotten.
    lambda: f64,
    /// Upper Cholesky factor `U` of `M = factor_scale · UᵀU`.
    ///
    /// Right after a rebuild `M = G + RIDGE·I` exactly. After that every tick applies the same
    /// forgetting and the same rank-one observation to it, and an exe that leaves is taken out
    /// of it by a rank-two change, each `O(n²)`. What the forgetting does to the prior is the
    /// only thing it does not follow: `M` holds `factor_scale · RIDGE` of it where the real
    /// matrix holds `RIDGE`. So the real matrix is exactly `M + δI` with
    /// `δ = (1 − factor_scale) · RIDGE`, which [`Self::solve`] handles with a few triangular
    /// solves.
    factor: Square,
    factor_scale: f64,
    /// Changes to `UᵀU` not yet applied: `(downdate, x)` adds (or subtracts) `x xᵀ`.
    ///
    /// They are applied together in one sweep over the factor, fused with the first forward
    /// substitution of the next solve ([`Self::sweep`]). Each change on its own would read and
    /// write the whole factor; the sweep is bound by memory, not arithmetic, so doing them in
    /// one pass costs little more than one of them.
    queued: Vec<(bool, Vec<f64>)>,
    /// The factor no longer reflects `gram` (never built, restored from disk, or a downdate
    /// lost precision).
    refactor_due: bool,
    /// Measured time of the last rebuild, of one pass over the factor (a moving average), and
    /// of the passes a rebuild would have saved since the last one, in seconds. See
    /// [`Self::solve`].
    rebuild_secs: f64,
    pass_secs: f64,
    extra_secs: f64,
    /// Columns set in the previous tick (including the bias), waiting for their target.
    pending: Option<Vec<usize>>,
    /// Exes in use in the previous tick.
    previous: FxHashSet<ExeId>,
    /// Solution of the previous tick, used as the starting point for the next solve.
    warm: Vec<f64>,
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
        let mut model = Self {
            columns: Vec::new(),
            index: FxHashMap::default(),
            free: Vec::new(),
            gram: Square::default(),
            follow: Square::default(),
            follow_rows: Vec::new(),
            entries: 0,
            scale: 1.0,
            lambda: 1.0,
            factor: Square::default(),
            factor_scale: 1.0,
            queued: Vec::new(),
            refactor_due: true,
            rebuild_secs: 0.0,
            pass_secs: 0.0,
            extra_secs: 0.0,
            pending: None,
            previous: FxHashSet::default(),
            warm: Vec::new(),
        };
        model.push_column(Slot::Bias);
        model
    }

    fn n(&self) -> usize {
        self.columns.len()
    }

    /// `G[i][j]` as stored (multiply by `scale` for the value).
    fn g(&self, i: usize, j: usize) -> f64 {
        if i <= j {
            self.gram.at(i, j)
        } else {
            self.gram.at(j, i)
        }
    }

    fn g_mut(&mut self, i: usize, j: usize) -> &mut f64 {
        if i <= j {
            self.gram.at_mut(i, j)
        } else {
            self.gram.at_mut(j, i)
        }
    }

    fn push_column(&mut self, slot: Slot) -> usize {
        let i = self.columns.len();
        self.columns.push(slot);
        let n = self.columns.len();
        self.gram.resize(n);
        self.follow.resize(n);
        self.follow_rows.resize(n, 0);
        self.factor.resize(n);
        // A new column has no observations. Its row of the real matrix is the prior alone, and
        // `M` holds `factor_scale` of that prior, like every other column: `UᵀU` gets `RIDGE`.
        *self.factor.at_mut(i, i) = RIDGE.sqrt();
        for (_, x) in &mut self.queued {
            x.resize(n, 0.0);
        }
        self.warm.resize(n, 0.0);
        i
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
            None => self.push_column(Slot::Exe(exe)),
        };
        self.index.insert(exe, i);
        i
    }

    /// Takes an exe out of the model: its column, and its place among the targets of every
    /// column.
    fn remove_exe(&mut self, exe: ExeId) {
        if let Some(i) = self.index.remove(&exe) {
            let n = self.n();
            if !self.refactor_due {
                self.remove_from_factor(i);
            }
            for j in 0..n {
                let v = self.g_mut(i, j);
                if *v != 0.0 {
                    *v = 0.0;
                    self.entries -= 1;
                }
                for (t, c) in [(i, j), (j, i)] {
                    let v = self.follow.at_mut(t, c);
                    if *v != 0.0 {
                        *v = 0.0;
                        self.entries -= 1;
                        self.follow_rows[t] -= 1;
                    }
                }
            }
            self.columns[i] = Slot::Free;
            self.free.push(i);
            self.warm[i] = 0.0;
            if let Some(pending) = &mut self.pending {
                pending.retain(|j| *j != i);
            }
        }
        self.previous.remove(&exe);
    }

    /// Takes column `i`'s observations out of the factor, before they leave `gram`.
    ///
    /// With `a` the column of `G` (its observations, without the prior), the real matrix loses
    /// `a eᵢᵀ + eᵢ aᵀ − aᵢ eᵢ eᵢᵀ = b eᵢᵀ + eᵢ bᵀ` where `b = a − (aᵢ/2) eᵢ`. That is
    /// `½(t eᵢ + b/t)(t eᵢ + b/t)ᵀ − ½(t eᵢ − b/t)(t eᵢ − b/t)ᵀ` for any `t > 0`: one rank-one
    /// update and one downdate. The update goes first so that the factor stays positive
    /// definite in between.
    fn remove_from_factor(&mut self, i: usize) {
        let n = self.n();
        let mut b: Vec<f64> = (0..n).map(|j| self.scale * self.g(i, j)).collect();
        b[i] *= 0.5;
        let norm = dot(&b, &b).sqrt();
        if norm == 0.0 {
            return;
        }
        let t = norm.sqrt();
        // In terms of `UᵀU`, which is `M / factor_scale`.
        let k = (0.5 / self.factor_scale).sqrt();
        let mut up = vec![0.0; n];
        let mut down = vec![0.0; n];
        for j in 0..n {
            up[j] = -b[j] / t * k;
            down[j] = b[j] / t * k;
        }
        up[i] += t * k;
        down[i] += t * k;
        self.queued.push((false, up));
        self.queued.push((true, down));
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
                Slot::Exe(id) if !keep.contains(&i) && self.gram.at(i, i) < threshold => Some(*id),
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

    /// Adds one tick of observations: `G += k kᵀ`, `B += v kᵀ` (both after forgetting), and the
    /// same forgetting and observation to the factor.
    fn add(&mut self, active: &[usize], targets: &[usize]) {
        self.scale *= self.lambda;
        if self.scale < RENORMALIZE_BELOW {
            self.renormalize();
        }
        let unit = 1.0 / self.scale;
        // `active` is sorted, so `j >= i` below: the upper triangle.
        for (a, &i) in active.iter().enumerate() {
            let row = self.gram.row_mut(i);
            for &j in &active[a..] {
                let v = &mut row[j];
                if *v == 0.0 {
                    self.entries += 1;
                }
                *v += unit;
            }
        }
        for &t in targets {
            let row = self.follow.row_mut(t);
            for &j in active {
                let v = &mut row[j];
                if *v == 0.0 {
                    self.entries += 1;
                    self.follow_rows[t] += 1;
                }
                *v += unit as f32;
            }
        }

        self.factor_scale *= self.lambda;
        if self.factor_scale < RENORMALIZE_BELOW {
            self.refactor_due = true;
        }
        if !self.refactor_due {
            let mut x = vec![0.0; self.n()];
            let value = (1.0 / self.factor_scale).sqrt();
            for &i in active {
                x[i] = value;
            }
            self.queued.push((false, x));
        }
    }

    fn renormalize(&mut self) {
        let scale = self.scale;
        self.gram.data.iter_mut().for_each(|g| *g *= scale);
        self.follow.data.iter_mut().for_each(|b| *b *= scale as f32);
        self.scale = 1.0;
    }

    /// Applies the queued changes to the factor in one sweep, and with `forward` also solves
    /// `Uᵀ y = r` in place, row by row as each row of `U` becomes final.
    ///
    /// Each change is the classic rank-one Cholesky update (or downdate): a rotation of row `k`
    /// against `x[k]`, then the same rotation on the rest of `x`. Applying every change to row
    /// `k` before moving on gives exactly the numbers that applying the changes one after the
    /// other would, because a change only ever reads rows it has already finished.
    ///
    /// Returns false if a downdate leaves the factor not positive definite to working
    /// precision; the factor is then unusable and must be rebuilt.
    fn sweep(&mut self, mut forward: Option<&mut [f64]>) -> bool {
        let n = self.n();
        let mut queued = std::mem::take(&mut self.queued);
        let mut sound = true;
        for k in 0..n {
            let row = self.factor.row_mut(k);
            for (downdate, x) in &mut queued {
                let xk = x[k];
                if xk == 0.0 {
                    continue;
                }
                let ukk = row[k];
                let squared = if *downdate {
                    (ukk - xk) * (ukk + xk)
                } else {
                    ukk * ukk + xk * xk
                };
                if squared <= f64::EPSILON * ukk * ukk {
                    sound = false;
                    break;
                }
                let r = squared.sqrt();
                let c = r / ukk;
                let s = xk / ukk;
                // The row moves towards `x` for an update and away from it for a downdate; `x`
                // itself is rotated the same way in both.
                let toward = if *downdate { -s } else { s };
                let inv_c = 1.0 / c;
                row[k] = r;
                rotate(
                    &mut row[k + 1..],
                    &mut x[k + 1..],
                    toward * inv_c,
                    inv_c,
                    c,
                    s,
                );
            }
            if !sound {
                break;
            }
            if let Some(z) = forward.as_deref_mut() {
                let row = self.factor.row(k);
                z[k] /= row[k];
                let zk = z[k];
                if zk != 0.0 {
                    axpy(-zk, &row[k + 1..], &mut z[k + 1..]);
                }
            }
        }
        queued.clear();
        self.queued = queued;
        sound
    }

    /// Rebuilds the factor from `G + RIDGE·I`: Cholesky, `O(n³/3)`.
    fn refactor(&mut self) {
        let n = self.n();
        for i in 0..n {
            let scale = self.scale;
            let source = self.gram.row(i)[i..].to_vec();
            let row = &mut self.factor.row_mut(i)[i..];
            for (u, g) in row.iter_mut().zip(&source) {
                *u = scale * g;
            }
            row[0] += RIDGE;
        }
        // Right-looking, in blocks of rows. Within a block each row is finished and applied to
        // the block's later rows; then the whole block is applied to every row below it. The
        // block (BLOCK rows, at most a few hundred KiB) stays in L2 while each row below is
        // read and written once per block instead of once per row, which is what bounded the
        // unblocked form (it streamed the trailing rows through L3 for every row).
        const BLOCK: usize = 64;
        for b in (0..n).step_by(BLOCK) {
            let e = (b + BLOCK).min(n);
            for k in b..e {
                let d = self.factor.at(k, k).sqrt();
                let inv = 1.0 / d;
                {
                    let row = self.factor.row_mut(k);
                    row[k] = d;
                    row[k + 1..].iter_mut().for_each(|u| *u *= inv);
                }
                for i in k + 1..e {
                    let (pivot, row) = self.factor.rows_2(k, i);
                    let f = pivot[i];
                    if f != 0.0 {
                        axpy(-f, &pivot[i..], &mut row[i..]);
                    }
                }
            }
            let stride = self.factor.stride;
            for i in e..n {
                // Rows b..e are all above row i, so they sit wholly before it in memory.
                let (head, tail) = self.factor.data.split_at_mut(i * stride);
                let row = &mut tail[i..n];
                let pivot = |k: usize| &head[k * stride + i..k * stride + n];
                let mut k = b;
                // Four pivot rows per pass over the target row: four FMAs per load and store
                // of it instead of one.
                while k + 4 <= e {
                    let (p0, p1, p2, p3) = (pivot(k), pivot(k + 1), pivot(k + 2), pivot(k + 3));
                    axpy4([-p0[0], -p1[0], -p2[0], -p3[0]], [p0, p1, p2, p3], row);
                    k += 4;
                }
                while k < e {
                    let p = pivot(k);
                    axpy(-p[0], p, row);
                    k += 1;
                }
            }
        }
        self.factor_scale = 1.0;
        self.queued.clear();
        self.refactor_due = false;
        self.extra_secs = 0.0;
    }

    /// `z = M⁻¹ r`: two triangular solves with the factor, one pass over it.
    fn precondition(&self, r: &[f64], z: &mut [f64]) {
        z.copy_from_slice(r);
        // Uᵀ y = r, column by column so that each step is an axpy over a contiguous row.
        for k in 0..self.n() {
            let row = self.factor.row(k);
            z[k] /= row[k];
            let zk = z[k];
            if zk != 0.0 {
                axpy(-zk, &row[k + 1..], &mut z[k + 1..]);
            }
        }
        self.backward(z);
    }

    /// The second half of [`Self::precondition`]: `U z = y`, then the factor's scale.
    fn backward(&self, z: &mut [f64]) {
        let n = self.n();
        // U z = y, row by row so that each step is a dot over a contiguous row.
        for i in (0..n).rev() {
            let row = self.factor.row(i);
            let s = dot(&row[i + 1..], &z[i + 1..]);
            z[i] = (z[i] - s) / row[i];
        }
        let inv = 1.0 / self.factor_scale;
        z.iter_mut().for_each(|v| *v *= inv);
    }

    /// Solves `(G + RIDGE·I) x = k`.
    ///
    /// The matrix is exactly `M + δI` (see [`Self::factor`]), so the solution is the fixed point
    /// of `x ← M⁻¹(k − δx)`. Each step is one pass over the factor and shrinks the error by at
    /// least `ρ = δ / (factor_scale · RIDGE)`, because the smallest eigenvalue of `M` is at least
    /// its prior. That gives an exact bound on the remaining error, `ρ/(1 − ρ)` times the last
    /// step, so the solve stops without ever forming a residual (which would need a pass over
    /// `G`). Right after a rebuild `δ = 0` and one step is exact.
    ///
    /// `δ` grows as the prior in `M` fades, and with it the number of steps. Rebuilding resets
    /// it, at a price. This is the ski-rental problem: rebuilding once the time spent on extra
    /// steps since the last rebuild reaches the time of a rebuild never costs more than twice
    /// the best schedule in hindsight. Both times are measured, because their ratio depends on
    /// the machine (the rebuild streams through memory; a pass is a chain of dependent
    /// triangular steps). Every choice gives the same solution; only the time differs.
    fn solve(&mut self, active: &[usize]) -> Vec<f64> {
        let n = self.n();
        if self.refactor_due || self.extra_secs >= self.rebuild_secs || self.factor_scale < 0.5 {
            let started = std::time::Instant::now();
            self.refactor();
            self.rebuild_secs = started.elapsed().as_secs_f64();
        }
        let mut k = vec![0.0; n];
        for &i in active {
            k[i] = 1.0;
        }
        let delta = (1.0 - self.factor_scale) * RIDGE;
        let rho = delta / (self.factor_scale * RIDGE);
        let bound = rho / (1.0 - rho);

        let mut x = std::mem::take(&mut self.warm);
        x.resize(n, 0.0);
        let mut rhs = vec![0.0; n];
        let mut next = vec![0.0; n];
        let mut steps = 0;
        let started = std::time::Instant::now();
        loop {
            for i in 0..n {
                rhs[i] = k[i] - delta * x[i];
            }
            if steps == 0 && !self.queued.is_empty() {
                // The pending changes, fused with this step's forward substitution.
                next.copy_from_slice(&rhs);
                if !self.sweep(Some(&mut next)) {
                    // A downdate lost precision. Start over on a rebuilt factor, which also
                    // changes `δ`.
                    self.refactor_due = true;
                    self.warm = x;
                    return self.solve(active);
                }
                self.backward(&mut next);
            } else {
                self.precondition(&rhs, &mut next);
            }
            steps += 1;
            let mut change = 0.0;
            let mut size = 0.0;
            for i in 0..n {
                let d = next[i] - x[i];
                change += d * d;
                size += next[i] * next[i];
            }
            std::mem::swap(&mut x, &mut next);
            if bound * bound * change <= TOLERANCE * TOLERANCE * size || steps >= MAX_ITERATIONS {
                break;
            }
        }
        let per_pass = started.elapsed().as_secs_f64() / steps as f64;
        self.pass_secs = if self.pass_secs == 0.0 {
            per_pass
        } else {
            0.9 * self.pass_secs + 0.1 * per_pass
        };
        // A fresh factor makes one step exact only on the tick it is built: from the next tick
        // `δ > 0` and the warm start is a tick old, so two steps are the floor. Only steps
        // beyond that are what a rebuild saves.
        self.extra_secs += steps.saturating_sub(2) as f64 * self.pass_secs;
        self.warm.clone_from(&x);
        x
    }

    /// `S k`: the estimate, in the current state, that each exe starts being used next, by
    /// column number.
    fn estimate_columns(&mut self, active: &[usize]) -> Vec<f64> {
        let x = self.solve(active);
        (0..self.n())
            .map(|t| match self.columns[t] {
                Slot::Exe(_) if self.follow_rows[t] > 0 => {
                    self.scale * dot_f32(self.follow.row(t), &x)
                }
                _ => 0.0,
            })
            .collect()
    }

    /// The same, by exe. Exes whose value is 0 are left out.
    #[cfg(test)]
    fn estimate(&mut self, active: &[usize]) -> FxHashMap<ExeId, f64> {
        let values = self.estimate_columns(active);
        self.columns
            .iter()
            .zip(values)
            .filter_map(|(slot, v)| match slot {
                Slot::Exe(id) if v != 0.0 => Some((*id, v)),
                _ => None,
            })
            .collect()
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
        let keys: Vec<Option<PathBuf>> = self
            .columns
            .iter()
            .map(|slot| slot.column().and_then(|column| self.key(column, stores)))
            .collect();
        let mut rows = Vec::new();
        for (i, column_key) in keys.iter().enumerate() {
            let Some(column_key) = column_key else {
                continue;
            };
            for (j, other_key) in keys.iter().enumerate() {
                let Some(other_key) = other_key else {
                    continue;
                };
                let g = self.g(i, j) * self.scale;
                let b = f64::from(self.follow.at(j, i)) * self.scale;
                if g != 0.0 || b != 0.0 {
                    rows.push(ModelRow {
                        keys: vec![column_key.clone(), other_key.clone()],
                        values: vec![g, b],
                    });
                }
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
                let v = self.g_mut(i, j);
                let fresh = *v == 0.0;
                *v = g * unit;
                if fresh {
                    self.entries += 1;
                }
            }
            if *b != 0.0 && other.is_some() {
                let v = self.follow.at_mut(j, i);
                if *v == 0.0 {
                    self.entries += 1;
                    self.follow_rows[j] += 1;
                }
                *v = (b * unit) as f32;
            }
        }
        self.refactor_due = true;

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
        // Changes left over from a tick that did not predict (no prefetch budget).
        if !self.queued.is_empty() && !self.sweep(None) {
            self.refactor_due = true;
        }
        if !ctx.delta.forgotten.is_empty() {
            self.retain_known(ctx.stores);
        }
        let using = Self::in_use(&ctx);

        // Columns first: every target is in use now, and needs a row of `B`.
        let mut active: Vec<usize> = std::iter::once(0)
            .chain(using.iter().map(|id| self.column_of(*id)))
            .collect();
        active.sort_unstable();

        let last = self.pending.take();
        if let Some(last) = &last {
            let targets: Vec<usize> = using
                .difference(&self.previous)
                .map(|id| self.index[id])
                .collect();
            self.add(last, &targets);
        }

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
            Some(active) => self.estimate_columns(&active),
            None => Vec::new(),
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
                    let value = self
                        .index
                        .get(&id)
                        .and_then(|i| estimate.get(*i))
                        .copied()
                        .unwrap_or(0.0);
                    (value as f32).clamp(0.0, 1.0).max(FLOOR)
                };
                (id, f16::from_f32(score))
            })
            .collect();
        let map_scores = derive_map_scores(ctx.stores, &exe_scores);
        Prediction {
            map_scores,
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
        Some(self.entries)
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

    impl DeltaModel {
        /// Row and column `i` of `G` and `B` are all zero.
        fn cleared(&self, i: usize) -> bool {
            (0..self.n()).all(|j| {
                self.g(i, j) == 0.0 && self.follow.at(i, j) == 0.0 && self.follow.at(j, i) == 0.0
            })
        }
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
        let column = model.index[&b];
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
        assert!(
            model.cleared(column),
            "b's row and column of G and B are zero"
        );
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
            (0..model.n())
                .filter(|i| model.columns[*i] == Slot::Free)
                .all(|i| model.cleared(i)),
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

    /// Cost and accuracy at production scale:
    /// `cargo test --release -p orchestrator --lib -- --ignored --nocapture cost_at_scale`
    ///
    /// 1000 programs: 150 always running, up to 30 of the rest swapped in and out, and one
    /// program seen briefly every tick. This is the workload on which conjugate gradients
    /// with a diagonal preconditioner hit their iteration cap every tick.
    #[test]
    #[ignore]
    fn cost_at_scale() {
        let paths: Vec<String> = (0..1000).map(|i| format!("/usr/bin/p{i}")).collect();
        let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
        let mut stores = stores_with(&refs);
        let ids: Vec<ExeId> = refs.iter().map(|p| id(&stores, p)).collect();
        let mut model = model(30240);
        let mut seed = 1u64;
        let mut next = || {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) as usize
        };
        let mut extra: Vec<usize> = Vec::new();
        let (ticks, warmup) = (3000u64, 1000u64);
        let (mut learn, mut predict) = (Duration::ZERO, Duration::ZERO);
        for t in 0..ticks {
            if t == warmup {
                (learn, predict) = (Duration::ZERO, Duration::ZERO);
            }
            if next() % 3 == 0 {
                extra.push(150 + next() % 850);
            }
            if extra.len() > 30 {
                extra.remove(next() % extra.len());
            }
            for (k, exe_id) in ids.iter().enumerate() {
                stores.exes.get_mut(*exe_id).unwrap().running = k < 150 || extra.contains(&k);
            }
            let delta = ModelDelta {
                seen_exes: vec![ExeKey::new(refs[150 + next() % 850])],
                ..Default::default()
            };
            let ctx = ModelContext {
                stores: &stores,
                delta: &delta,
                scan_id: t,
                cycle: Duration::from_secs(20),
            };
            let started = std::time::Instant::now();
            model.learn(ctx);
            learn += started.elapsed();
            let started = std::time::Instant::now();
            std::hint::black_box(model.predict(ctx));
            predict += started.elapsed();
        }
        let n = (ticks - warmup) as u32;
        println!(
            "per tick: learn {:?}, predict {:?}; columns {}, entries {:?}",
            learn / n,
            predict / n,
            model.n(),
            model.size()
        );

        // The solution against the matrix itself, independently of the factor.
        let active = model.pending.clone().unwrap();
        let x = model.warm.clone();
        let residual: f64 = (0..x.len())
            .map(|i| {
                let g: f64 = (0..x.len()).map(|j| model.g(i, j) * x[j]).sum();
                let k = if active.contains(&i) { 1.0 } else { 0.0 };
                (model.scale * g + RIDGE * x[i] - k).powi(2)
            })
            .sum::<f64>()
            .sqrt();
        let norm = (active.len() as f64).sqrt();
        println!("residual |Ax - k| = {residual:e}, |k| = {norm}");
        assert!(residual <= 1e-6 * norm);

        // And against a solve on a freshly built factor (no refinement needed there).
        let incremental = model.estimate(&active);
        model.refactor_due = true;
        model.warm.clear();
        let fresh = model.estimate(&active);
        let worst = fresh
            .iter()
            .map(|(id, p)| (p - incremental.get(id).copied().unwrap_or(0.0)).abs())
            .fold(0.0, f64::max);
        println!("worst |incremental - fresh| = {worst:e}");
        assert!(worst < 1e-6);
    }
}
