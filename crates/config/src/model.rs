#![forbid(unsafe_code)]

use crate::memory_policy::MemoryPolicy;
use serde::{Deserialize, Serialize};
use serde_with::serde_as;
use std::time::Duration;

#[serde_as]
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Model {
    /// Cycle length in seconds.
    #[serde_as(as = "serde_with::DurationSeconds")]
    pub cycle: Duration,

    /// Whether to use correlation in prediction.
    pub use_correlation: bool,

    /// Minimum total map size (bytes) to track an exe.
    pub minsize: u64,

    /// Active-set window for lazy Markov edges.
    #[serde_as(as = "serde_with::DurationSeconds")]
    pub active_window: Duration,

    /// How long an exe or map is kept after it was last observed.
    ///
    /// Measured in **model time**, which advances by one `cycle` per tick, so it
    /// tracks daemon uptime rather than wall clock. A daemon that runs eight
    /// hours a day reaches 30 days of model time after about three months.
    ///
    /// Without this the model only ever grows: nothing is dropped for being
    /// stale, only for being deleted from disk or forbidden by `mapprefix`.
    /// Every exe ever seen keeps scoring above zero, so every map ever seen
    /// stays a prefetch candidate.
    ///
    /// `0` disables forgetting entirely, restoring the older behaviour.
    #[serde_as(as = "serde_with::DurationSeconds")]
    pub retention: Duration,

    /// Half-life for exponentially-fading means.
    #[serde_as(as = "Option<serde_with::DurationSeconds>")]
    pub half_life: Option<Duration>,

    /// Decay factor (1/sec) for exponentially-fading means. Ignored if half_life is set.
    pub decay: f32,

    pub memory: MemoryPolicy,

    /// Which built-in model predicts (and is the fallback of a predictor plugin).
    pub kind: ModelKind,

    /// Settings of the `delta` model.
    pub delta: DeltaPolicy,
}

/// The built-in prediction models.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum ModelKind {
    /// Pairwise Markov chains over the running state of two programs.
    #[default]
    Markov,
    /// The delta rule from the set of programs in use to the set that comes
    /// into use next cycle.
    Delta,
}

#[serde_as]
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct DeltaPolicy {
    /// How much of a program's in-use time its evidence spans once the program
    /// is in common use.
    ///
    /// Each program learns with step `max(1/n, cycle/memory)`, where `n` counts
    /// the cycles it was in use. Until it has been in use for `memory`, that is
    /// the plain average of everything seen; after, older evidence fades with
    /// a half-life of about 0.69 × `memory` of in-use time. Time a program is
    /// not in use does not count, so nothing fades while the machine is idle
    /// or off.
    ///
    /// `0` keeps the plain average forever.
    #[serde_as(as = "serde_with::DurationSeconds")]
    pub memory: Duration,
}

impl Default for DeltaPolicy {
    fn default() -> Self {
        Self {
            memory: Duration::from_secs(7 * 24 * 60 * 60),
        }
    }
}

impl Default for Model {
    fn default() -> Self {
        Self {
            cycle: Duration::from_secs(20),
            use_correlation: true,
            minsize: 100_000,
            active_window: Duration::from_secs(6 * 60 * 60),
            retention: Duration::from_secs(30 * 24 * 60 * 60),
            half_life: None,
            decay: 0.01,
            memory: MemoryPolicy::default(),
            kind: ModelKind::default(),
            delta: DeltaPolicy::default(),
        }
    }
}

impl Model {
    pub fn decay_factor(&self) -> f32 {
        if let Some(half_life) = self.half_life {
            let secs = half_life.as_secs_f32();
            if secs > 0.0 {
                return (2.0_f32.ln()) / secs;
            }
            return 0.0;
        }
        self.decay.max(0.0)
    }
}
