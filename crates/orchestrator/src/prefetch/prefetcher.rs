#![forbid(unsafe_code)]

//! prefetch の外側の境界。
//!
//! エンジンはこの trait しか知らない。実装は 2 つで、実際に読む
//! [`ConcurrentPrefetcher`](super::ConcurrentPrefetcher)（戦略で振る舞いが決まる）と、
//! 何もしない [`NoopPrefetcher`]。
//!
//! `FetchStrategy` に一本化しないのは、`NoopPrefetcher` が「計画を受け取るが
//! 何もしない」というレンジ単位の戦略では表現できない振る舞いを持つため。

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
