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
    /// 計画に入っていたバイト数。
    pub total_bytes: u64,
    /// ページキャッシュに無くて実際に取りに行ったバイト数。
    ///
    /// `total_bytes` との差が、プランナが「既に載っているもの」に割り当てた予算。
    /// この差が大きいほど、まだ冷たい有用なマップが予算切れで計画から漏れている
    /// ことになる。プランナが常駐状況を見ていないことの直接の指標。
    pub fetched_bytes: u64,
    /// 既に常駐していたため省略したバイト数。
    pub skipped_cached_bytes: u64,
    /// 全ページが常駐していたマップ。
    ///
    /// 次の tick でこれらを調べ直さないための手がかり。確認自体が
    /// 1 マップ約 14us かかるので、載っていると分かっているものを毎 tick
    /// 開き直すのは無視できない出費になる。
    pub fully_resident: Vec<MapId>,
    pub failures: Vec<MapKey>,
}
