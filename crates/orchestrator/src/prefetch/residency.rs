#![forbid(unsafe_code)]

//! 「既に常駐している」と分かったマップを覚えておき、次の tick で調べ直さない。
//!
//! # なぜ要るか
//!
//! prefetcher は `mincore(2)` で常駐ページを飛ばすので、既に載っているマップに対する
//! I/O は発生しない。しかし**確認そのものが安くない**。1 マップあたり
//! mmap + mincore + munmap で約 14 マイクロ秒かかる。
//!
//! 実測（Linux 6.12, 31 GiB RAM, 学習済みモデル）:
//!
//! ```text
//! candidates (score>0)    6448
//! planned                 6448 maps      0.29 GiB
//! budget                         10.88 GiB     ← 予算は余っている
//!   fetched                0.00 GiB            ← 取得バイト数ゼロ
//!   already cached         0.29 GiB   (100.0% of plan)
//! timings (ms): scan 6.9  update 24.0  predict 1.5  plan 0.64  prefetch 90.2  total 129.6
//! ```
//!
//! prefetch 段の 90.2 ms は tick 全体 129.6 ms の 70% にあたり、その全部が
//! 「もう載っている」ことの再確認だった。メモリに余裕のある機械では、ページ
//! キャッシュ自身の LRU が既に必要なものを保持しているので、この状態が定常になる。
//!
//! # 見逃しをどう防ぐか
//!
//! 記憶したままでは、追い出されたマップを温め直せない。2 つの仕掛けで塞ぐ。
//!
//! 1. **期限**: `ttl_ticks` 経過したら忘れる。
//! 2. **メモリ逼迫での一括無効化**: ページキャッシュからの追い出しはメモリが
//!    足りなくなったときにしか起きない。利用可能メモリが目に見えて減ったら、
//!    期限を待たずに全部忘れる。追い出しが起きうる状況を直接検知するので、
//!    期限だけに頼るより窓が狭い。

use crate::domain::MapId;
use rustc_hash::FxHashMap;

/// 利用可能メモリがこの割合だけ減ったら、記憶を全部捨てる。
///
/// 1/8 = 12.5%。小さすぎると通常の変動で毎 tick 無効化されて意味がなくなり、
/// 大きすぎると追い出しに気づくのが遅れる。
const PRESSURE_FRACTION: u64 = 8;

#[derive(Debug)]
pub struct ResidencyCache {
    /// MapId → 常駐を確認した scan_id。
    confirmed: FxHashMap<MapId, u64>,
    ttl_ticks: u64,
    /// 直近に観測した利用可能メモリ（バイト）。
    last_available: Option<u64>,
}

impl ResidencyCache {
    pub fn new(ttl_ticks: u64) -> Self {
        Self {
            confirmed: FxHashMap::default(),
            ttl_ticks,
            last_available: None,
        }
    }

    /// 記憶を使うかどうか。`ttl_ticks == 0` なら常に調べ直す。
    pub fn is_enabled(&self) -> bool {
        self.ttl_ticks > 0
    }

    /// 利用可能メモリを観測する。減っていれば記憶を捨てる。
    ///
    /// 戻り値は捨てたかどうか（ログ用）。
    pub fn observe_available(&mut self, available_bytes: u64) -> bool {
        let dropped = match self.last_available {
            // 「減った」の判定には前回値を使う。増えている間は何も捨てない。
            Some(previous) => {
                available_bytes < previous.saturating_sub(previous / PRESSURE_FRACTION)
            }
            None => false,
        };
        self.last_available = Some(available_bytes);
        if dropped && !self.confirmed.is_empty() {
            self.confirmed.clear();
            return true;
        }
        false
    }

    /// prefetcher が「完全に常駐していた」と報告したマップを記憶する。
    pub fn record_resident(&mut self, scan_id: u64, maps: impl IntoIterator<Item = MapId>) {
        if !self.is_enabled() {
            return;
        }
        for map_id in maps {
            self.confirmed.insert(map_id, scan_id);
        }
    }

    /// このマップは今も常駐していると信じてよいか。
    pub fn believed_resident(&self, map_id: MapId, now: u64) -> bool {
        if !self.is_enabled() {
            return false;
        }
        match self.confirmed.get(&map_id) {
            Some(&at) => now.saturating_sub(at) < self.ttl_ticks,
            None => false,
        }
    }

    /// 期限切れの記憶を捨てる。
    ///
    /// `believed_resident` は期限を見るので放置しても誤答はしないが、捨てないと
    /// 二度と現れないマップの分だけ無限に増える。
    pub fn prune(&mut self, now: u64) {
        let ttl = self.ttl_ticks;
        self.confirmed.retain(|_, at| now.saturating_sub(*at) < ttl);
    }

    /// 記憶しているマップ数。
    pub fn len(&self) -> usize {
        self.confirmed.len()
    }

    pub fn is_empty(&self) -> bool {
        self.confirmed.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use slotmap::KeyData;

    fn map_id(index: u64) -> MapId {
        MapId::from(KeyData::from_ffi(index | (1 << 32)))
    }

    #[test]
    fn a_recorded_map_is_believed_resident_within_the_ttl() {
        let mut cache = ResidencyCache::new(5);
        cache.record_resident(10, [map_id(1)]);

        assert!(cache.believed_resident(map_id(1), 10));
        assert!(
            cache.believed_resident(map_id(1), 14),
            "10 + 5 の直前まで有効"
        );
        assert!(!cache.believed_resident(map_id(1), 15), "期限切れ");
    }

    #[test]
    fn an_unknown_map_is_never_believed_resident() {
        let cache = ResidencyCache::new(5);
        assert!(!cache.believed_resident(map_id(99), 0));
    }

    #[test]
    fn a_zero_ttl_disables_the_cache_entirely() {
        // 記憶を使いたくない運用のための逃げ道。record も no-op にして、
        // 無効化したのにメモリだけ増える状態にしない。
        let mut cache = ResidencyCache::new(0);
        assert!(!cache.is_enabled());
        cache.record_resident(1, [map_id(1)]);
        assert!(cache.is_empty());
        assert!(!cache.believed_resident(map_id(1), 1));
    }

    #[test]
    fn falling_available_memory_clears_everything() {
        // 追い出しはメモリ逼迫でしか起きない。期限を待たずに捨てることで、
        // 追い出されたマップを温め直せない窓を塞ぐ。
        let mut cache = ResidencyCache::new(100);
        cache.observe_available(8_000_000_000);
        cache.record_resident(1, [map_id(1), map_id(2)]);
        assert_eq!(cache.len(), 2);

        // 12.5% を超えて減った。
        let cleared = cache.observe_available(6_000_000_000);
        assert!(cleared);
        assert!(cache.is_empty());
        assert!(!cache.believed_resident(map_id(1), 2));
    }

    #[test]
    fn small_fluctuations_do_not_clear_the_cache() {
        // 通常の変動で毎 tick 捨てていたら、記憶する意味がなくなる。
        let mut cache = ResidencyCache::new(100);
        cache.observe_available(8_000_000_000);
        cache.record_resident(1, [map_id(1)]);

        assert!(!cache.observe_available(7_900_000_000), "1.25% 減");
        assert!(!cache.observe_available(7_500_000_000), "累積でも閾値未満");
        assert!(cache.believed_resident(map_id(1), 2));
    }

    #[test]
    fn growing_available_memory_never_clears() {
        let mut cache = ResidencyCache::new(100);
        cache.observe_available(4_000_000_000);
        cache.record_resident(1, [map_id(1)]);
        assert!(!cache.observe_available(12_000_000_000));
        assert!(cache.believed_resident(map_id(1), 2));
    }

    #[test]
    fn the_first_observation_never_clears() {
        // 前回値が無い状態を「大幅に減った」と誤判定しないこと。
        let mut cache = ResidencyCache::new(100);
        cache.record_resident(1, [map_id(1)]);
        assert!(!cache.observe_available(1));
        assert!(cache.believed_resident(map_id(1), 1));
    }

    #[test]
    fn pruning_drops_expired_entries() {
        // 期限だけで済ませると、二度と現れないマップの記憶が無限に溜まる。
        let mut cache = ResidencyCache::new(5);
        cache.record_resident(1, [map_id(1)]);
        cache.record_resident(2, [map_id(2)]);

        cache.prune(6);
        assert_eq!(cache.len(), 1, "scan 1 の記憶だけ落ちる");
        assert!(cache.believed_resident(map_id(2), 6));

        cache.prune(100);
        assert!(cache.is_empty());
    }

    #[test]
    fn re_recording_refreshes_the_deadline() {
        let mut cache = ResidencyCache::new(5);
        cache.record_resident(1, [map_id(1)]);
        assert!(!cache.believed_resident(map_id(1), 6));

        cache.record_resident(6, [map_id(1)]);
        assert!(cache.believed_resident(map_id(1), 10));
    }
}
