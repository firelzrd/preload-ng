#![forbid(unsafe_code)]

//! The outer boundary of prefetch.
//!
//! The engine knows only this trait. There are two implementations: the
//! [`ConcurrentPrefetcher`](super::ConcurrentPrefetcher), which actually
//! reads (its behavior is set by a strategy), and [`NoopPrefetcher`], which
//! does nothing.
//!
//! This is not merged into `FetchStrategy` because `NoopPrefetcher` has a
//! behavior, "accept the plan but do nothing", that a per-range strategy
//! cannot express.

use crate::prefetch::{PrefetchPlan, PrefetchReport};
use crate::stores::Stores;
use async_trait::async_trait;

#[async_trait]
pub trait Prefetcher: Send + Sync {
    /// Execute the prefetch plan (side effects only).
    async fn execute(&self, plan: &PrefetchPlan, stores: &Stores) -> PrefetchReport;

    /// Backend name for status reporting.
    ///
    /// `PrefetchBackend::Auto` picks an implementation at startup, so the
    /// configured value does not tell an operator what is actually running.
    /// Reporting it from the implementation keeps the two from drifting apart.
    fn name(&self) -> &'static str;

    /// Whether this backend actually reads from disk.
    ///
    /// `NoopPrefetcher` plans but never reads, so reporting bytes it "wasted"
    /// would be false. Accuracy metrics use this to keep prediction quality
    /// (still meaningful without I/O) separate from I/O cost (not).
    fn performs_io(&self) -> bool {
        true
    }
}

#[derive(Debug, Default)]
pub struct NoopPrefetcher;

#[async_trait]
impl Prefetcher for NoopPrefetcher {
    async fn execute(&self, _plan: &PrefetchPlan, _stores: &Stores) -> PrefetchReport {
        PrefetchReport::default()
    }

    fn name(&self) -> &'static str {
        "noop"
    }

    fn performs_io(&self) -> bool {
        false
    }
}
