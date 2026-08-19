#![forbid(unsafe_code)]

use crate::domain::MapId;
use crate::domain::MapKey;

#[derive(Debug, Clone, Default)]
pub struct PrefetchPlan {
    pub maps: Vec<MapId>,
    pub total_bytes: u64,
    pub budget_bytes: u64,
}

impl PrefetchPlan {
    /// 何も prefetch しない計画。
    ///
    /// 予測や memstat が得られなかったときの早期 return 用。3 フィールドの
    /// リテラルを各所に散らすと、フィールドが増えたときの直し漏れが起きる。
    pub fn empty() -> Self {
        Self::default()
    }
}

#[derive(Debug, Default, Clone)]
pub struct PrefetchReport {
    pub num_maps: usize,
    pub total_bytes: u64,
    pub failures: Vec<MapKey>,
}
