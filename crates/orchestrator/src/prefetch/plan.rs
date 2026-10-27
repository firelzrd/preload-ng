#![forbid(unsafe_code)]

use crate::domain::MapId;
use crate::domain::MapKey;
use rustc_hash::FxHashMap;
use std::path::Path;
use std::sync::Arc;

#[derive(Debug, Clone, Default)]
pub struct PrefetchPlan {
    pub maps: Vec<MapId>,
    pub total_bytes: u64,
    pub budget_bytes: u64,
    /// 既に常駐していると分かっていて、計画から外したマップ。
    ///
    /// 精度計測が「温め損ねた」と「温める必要が無かった」を取り違えないために
    /// 要る。この区別が無いと、常駐判定という**正しい最適化が自分の recall を
    /// 下げる**。実測では取りこぼし上位が `libc.so.6` や `/etc/ld.so.cache` に
    /// なり、それらは温め損ねたのではなく常駐を確認済みのものだった。
    pub skipped_resident: Vec<MapId>,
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
    /// 実際にディスクから引いたバイト数（**パス別**）。
    ///
    /// `mincore` で飛ばされたページは入らない。1 バイトも引かなかったパスは
    /// 載せない（不在 = 0 バイト）。
    ///
    /// 集計済みの [`fetched_bytes`](Self::fetched_bytes) では「どのパスが実際に
    /// 読まれたか」が分からない。精度計測は外れたパス分の実読みちを切り出す必要が
    /// あり、そのためにパス別の内訳が要る。計画長（`total_bytes`）から無駄を数えると、
    /// 実測の 3 桁過大になる（実測: 名目 wasted 31.16 GB / 実 disk read 7.2 MiB）。
    pub fetched_per_path: FxHashMap<Arc<Path>, u64>,
}
