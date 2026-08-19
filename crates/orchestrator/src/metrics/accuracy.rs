#![forbid(unsafe_code)]

//! prefetch の的中率を測る。
//!
//! preload-ng の存在意義は「次に使われるファイルを先に温める」ことだが、温めた
//! ものが実際に使われたかを測る手段がこれまで無かった。速くなったかどうかを
//! 言えないままモデルを変更しても、良し悪しの判定は推測にしかならない。
//!
//! # 測り方
//!
//! fanotify が `FAN_OPEN` を拾っているので「実際に開かれたファイル」は既に観測
//! できている。これを prefetch 済み集合と突き合わせる。
//!
//! - tick *t* で prefetch したパス集合を **P(t)**。
//! - tick *t+1* から *t+W* までに開かれたパス集合を **O**（`W` = [`Config::horizon`]）。
//! - **precision** = |P(t) ∩ O| / |P(t)| — 温めたもののうち使われた割合。
//! - **recall** = 適格な open のうち、直前 `W` tick 以内に温められていたものの割合。
//!
//! recall の分母を「適格な open」に絞るのは、`/proc` の読み取りや設定ファイルなど
//! そもそも prefetch 対象にならないものを含めると分母が構造的に膨らみ、指標が
//! 動かなくなるため。適格性の判定は呼び出し側（`AdmissionPolicy` を持つ層）が行う。
//!
//! # 二つの数の位相差
//!
//! precision は「窓を抜けたバッチ」から集計するので `W` tick 遅れて確定する。
//! recall は open を観測した時点で即座に増える。同じ tick の両者は同じ瞬間を
//! 指していない。傾向を見る分には支障ないが、単一 tick の値を突き合わせて
//! 整合を論じることはできない。

use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::path::Path;
use std::sync::Arc;

/// [`AccuracyTracker`] の設定。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Config {
    /// prefetch したものが「使われた」と認める猶予（tick 数）。
    ///
    /// 長すぎると「10 分前に温めたものが今使われた」まで的中に数え、精度が実態より
    /// 甘く出る。短すぎると正しい先読みを取りこぼす。
    pub horizon: usize,
    /// ローリング集計に使う tick 数。
    pub history: usize,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            horizon: 5,
            history: 120,
        }
    }
}

/// 外へ出す集計結果。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AccuracyView {
    /// 計測が成立しているか。
    ///
    /// fanotify が使えない環境では open を観測できず、分子が常に 0 になる。これを
    /// 「精度 0%」として表示すると、測れないことと当たっていないことの区別が
    /// つかなくなる。消費側はこのフラグが `false` のとき「測定不能」と出すこと。
    pub available: bool,
    /// 直近 `history` tick の precision。`available` が false のときは 0。
    pub precision: f32,
    /// 直近 `history` tick の recall。
    pub recall: f32,
    pub hits: u64,
    pub prefetched: u64,
    pub covered_opens: u64,
    pub eligible_opens: u64,
    /// 実際にディスクから引いたのに使われなかったバイト数の推定。
    ///
    /// 直前の tick でも計画に入っていたパスは、`mincore` により再読み込みが
    /// 起きないので加算しない。同じファイルを毎 tick 計画に入れ続けても
    /// I/O コストは 1 回分でしかないため。
    pub wasted_bytes: u64,
    /// tick ごとの precision。TUI のスパークライン用に古い順で並ぶ。
    pub precision_history: Vec<f32>,
}

impl Default for AccuracyView {
    fn default() -> Self {
        Self {
            available: false,
            precision: 0.0,
            recall: 0.0,
            hits: 0,
            prefetched: 0,
            covered_opens: 0,
            eligible_opens: 0,
            wasted_bytes: 0,
            precision_history: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Entry {
    bytes: u64,
    /// このバッチで初めて計画に入ったか。実 I/O が発生したのはこれだけ。
    fresh: bool,
    hit: bool,
}

#[derive(Debug)]
struct Batch {
    scan_id: u64,
    entries: FxHashMap<Arc<Path>, Entry>,
}

#[derive(Debug, Clone, Copy, Default)]
struct Outcome {
    hits: u64,
    prefetched: u64,
    wasted_bytes: u64,
}

pub struct AccuracyTracker {
    config: Config,
    /// まだ猶予期間内の prefetch バッチ。`scan_id` の昇順。
    live: VecDeque<Batch>,
    /// 窓を抜けたバッチの集計（precision 用）。
    outcomes: VecDeque<Outcome>,
    /// tick ごとの (適格な open 数, そのうち温まっていた数)（recall 用）。
    coverage: VecDeque<(u64, u64)>,
    /// 直前のバッチに含まれていたパス。`fresh` 判定に使う。
    previous_paths: FxHashSet<Arc<Path>>,
    available: bool,
}

impl AccuracyTracker {
    pub fn new(config: Config) -> Self {
        Self {
            config,
            live: VecDeque::new(),
            outcomes: VecDeque::new(),
            coverage: VecDeque::new(),
            previous_paths: FxHashSet::default(),
            available: false,
        }
    }

    /// open を観測できる状態かどうかを設定する。
    ///
    /// fanotify が起動できたときだけ true。呼ばれないうちは false のままで、
    /// [`AccuracyView::available`] も false になる。
    pub fn set_available(&mut self, available: bool) {
        self.available = available;
    }

    /// tick で計画した prefetch を記録する。
    ///
    /// 呼び出しは tick ごとに 1 回。`scan_id` は単調増加でなければならない。
    pub fn record_prefetch<I>(&mut self, scan_id: u64, planned: I)
    where
        I: IntoIterator<Item = (Arc<Path>, u64)>,
    {
        let mut entries: FxHashMap<Arc<Path>, Entry> = FxHashMap::default();
        let mut paths: FxHashSet<Arc<Path>> = FxHashSet::default();

        for (path, bytes) in planned {
            let fresh = !self.previous_paths.contains(&path);
            paths.insert(Arc::clone(&path));
            // 同じファイルの別セグメントが複数入ることがある。バイト数は合算し、
            // 的中判定はファイル単位にする（open はセグメントを区別しないため）。
            entries
                .entry(path)
                .and_modify(|e| e.bytes = e.bytes.saturating_add(bytes))
                .or_insert(Entry {
                    bytes,
                    fresh,
                    hit: false,
                });
        }

        self.previous_paths = paths;
        self.live.push_back(Batch { scan_id, entries });
        self.expire(scan_id);
    }

    /// tick で観測された open を記録する。
    ///
    /// `opens` の各要素は (パス, そのパスが prefetch 対象になりうるか)。
    pub fn record_opens<I>(&mut self, opens: I)
    where
        I: IntoIterator<Item = (Arc<Path>, bool)>,
    {
        let mut eligible = 0u64;
        let mut covered = 0u64;

        for (path, is_eligible) in opens {
            let mut found = false;
            for batch in self.live.iter_mut() {
                if let Some(entry) = batch.entries.get_mut(&path) {
                    entry.hit = true;
                    found = true;
                }
            }
            if is_eligible {
                eligible += 1;
                if found {
                    covered += 1;
                }
            }
        }

        self.coverage.push_back((eligible, covered));
        while self.coverage.len() > self.config.history {
            self.coverage.pop_front();
        }
    }

    /// 猶予を過ぎたバッチを集計へ移す。
    fn expire(&mut self, now: u64) {
        let horizon = self.config.horizon as u64;
        while let Some(front) = self.live.front() {
            // `now - scan_id > horizon` で判定すると horizon=0 のとき当該 tick の
            // バッチが即座に落ちる。それが正しい（猶予なし = その tick 内で
            // 観測されたものだけを的中とする）。
            if now.saturating_sub(front.scan_id) <= horizon {
                break;
            }
            let batch = self.live.pop_front().expect("front checked above");
            let mut outcome = Outcome::default();
            for entry in batch.entries.values() {
                outcome.prefetched += 1;
                if entry.hit {
                    outcome.hits += 1;
                } else if entry.fresh {
                    outcome.wasted_bytes = outcome.wasted_bytes.saturating_add(entry.bytes);
                }
            }
            self.outcomes.push_back(outcome);
            while self.outcomes.len() > self.config.history {
                self.outcomes.pop_front();
            }
        }
    }

    pub fn view(&self) -> AccuracyView {
        let mut hits = 0u64;
        let mut prefetched = 0u64;
        let mut wasted_bytes = 0u64;
        let mut precision_history = Vec::with_capacity(self.outcomes.len());

        for outcome in &self.outcomes {
            hits += outcome.hits;
            prefetched += outcome.prefetched;
            wasted_bytes = wasted_bytes.saturating_add(outcome.wasted_bytes);
            precision_history.push(ratio(outcome.hits, outcome.prefetched));
        }

        let (eligible_opens, covered_opens) = self
            .coverage
            .iter()
            .fold((0u64, 0u64), |(e, c), (ee, cc)| (e + ee, c + cc));

        AccuracyView {
            available: self.available,
            precision: ratio(hits, prefetched),
            recall: ratio(covered_opens, eligible_opens),
            hits,
            prefetched,
            covered_opens,
            eligible_opens,
            wasted_bytes,
            precision_history,
        }
    }
}

/// 0 除算を 0.0 に潰す。分母が 0 は「まだ測っていない」であって精度 0 ではないが、
/// [`AccuracyView::prefetched`] を見れば区別できるので値としては 0.0 でよい。
fn ratio(numerator: u64, denominator: u64) -> f32 {
    if denominator == 0 {
        0.0
    } else {
        numerator as f32 / denominator as f32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> Arc<Path> {
        Arc::from(Path::new(s))
    }

    fn tracker(horizon: usize, history: usize) -> AccuracyTracker {
        let mut t = AccuracyTracker::new(Config { horizon, history });
        t.set_available(true);
        t
    }

    #[test]
    fn view_is_unavailable_until_marked() {
        let t = AccuracyTracker::new(Config::default());
        assert!(!t.view().available, "fanotify なしでは測定不能");
    }

    #[test]
    fn hit_within_horizon_counts() {
        let mut t = tracker(2, 100);
        t.record_prefetch(1, [(p("/lib/a.so"), 100)]);
        t.record_opens([(p("/lib/a.so"), true)]);

        // 窓を抜けさせる: scan_id 1 は now=4 で now-1=3 > horizon=2 となり expire。
        for scan in 2..=4 {
            t.record_prefetch(scan, []);
        }

        let v = t.view();
        assert_eq!(v.hits, 1);
        assert_eq!(v.prefetched, 1);
        assert_eq!(v.precision, 1.0);
        assert_eq!(v.wasted_bytes, 0);
    }

    #[test]
    fn open_after_horizon_does_not_count() {
        let mut t = tracker(2, 100);
        t.record_prefetch(1, [(p("/lib/a.so"), 100)]);
        for scan in 2..=4 {
            t.record_prefetch(scan, []);
        }
        // バッチ 1 は既に窓を抜けている。今さら開かれても的中にはならない。
        t.record_opens([(p("/lib/a.so"), true)]);

        let v = t.view();
        assert_eq!(v.hits, 0);
        assert_eq!(v.prefetched, 1);
        assert_eq!(v.precision, 0.0);
        assert_eq!(v.wasted_bytes, 100, "使われなかった分は無駄バイトに計上");
    }

    #[test]
    fn repeated_plan_entries_count_bytes_once() {
        let mut t = tracker(1, 100);
        // 同じファイルを 3 tick 連続で計画に入れる。mincore により実 I/O は初回だけ。
        t.record_prefetch(1, [(p("/lib/a.so"), 100)]);
        t.record_prefetch(2, [(p("/lib/a.so"), 100)]);
        t.record_prefetch(3, [(p("/lib/a.so"), 100)]);
        for scan in 4..=6 {
            t.record_prefetch(scan, []);
        }

        let v = t.view();
        assert_eq!(v.prefetched, 3, "判断そのものは 3 回行われた");
        assert_eq!(
            v.wasted_bytes, 100,
            "ディスクから引いたのは初回の 1 回分だけ"
        );
    }

    #[test]
    fn multiple_segments_of_same_file_merge() {
        let mut t = tracker(1, 100);
        // 同一ファイルの別セグメント。open はセグメントを区別しないので 1 件に畳む。
        t.record_prefetch(1, [(p("/lib/a.so"), 100), (p("/lib/a.so"), 200)]);
        for scan in 2..=3 {
            t.record_prefetch(scan, []);
        }

        let v = t.view();
        assert_eq!(v.prefetched, 1);
        assert_eq!(v.wasted_bytes, 300, "バイト数は合算する");
    }

    #[test]
    fn recall_only_counts_eligible_opens() {
        let mut t = tracker(3, 100);
        t.record_prefetch(1, [(p("/lib/a.so"), 100)]);
        t.record_opens([
            (p("/lib/a.so"), true),      // 適格・温まっていた
            (p("/lib/b.so"), true),      // 適格・温まっていない
            (p("/proc/meminfo"), false), // 不適格 → 分母に入れない
            (p("/etc/hosts"), false),    // 不適格
        ]);

        let v = t.view();
        assert_eq!(v.eligible_opens, 2);
        assert_eq!(v.covered_opens, 1);
        assert_eq!(v.recall, 0.5);
    }

    #[test]
    fn history_bounds_both_windows() {
        let mut t = tracker(0, 3);
        for scan in 1..=20 {
            t.record_prefetch(scan, [(p("/lib/a.so"), 10)]);
            t.record_opens([(p("/lib/a.so"), true)]);
        }

        let v = t.view();
        assert!(
            v.precision_history.len() <= 3,
            "precision の履歴は history 件に収まる: {}",
            v.precision_history.len()
        );
        assert!(
            v.eligible_opens <= 3,
            "recall の窓も history 件に収まる: {}",
            v.eligible_opens
        );
    }

    #[test]
    fn horizon_zero_expires_immediately_on_next_tick() {
        let mut t = tracker(0, 100);
        t.record_prefetch(1, [(p("/lib/a.so"), 100)]);
        // 同じ tick 内の open は的中。
        t.record_opens([(p("/lib/a.so"), true)]);
        t.record_prefetch(2, []);

        let v = t.view();
        assert_eq!(v.hits, 1);
        assert_eq!(v.prefetched, 1);
    }

    #[test]
    fn empty_plan_produces_zero_denominator_not_nan() {
        let mut t = tracker(1, 100);
        for scan in 1..=5 {
            t.record_prefetch(scan, []);
        }
        let v = t.view();
        assert!(v.precision.is_finite());
        assert!(v.recall.is_finite());
        assert_eq!(v.prefetched, 0);
    }

    #[test]
    fn fresh_flag_resets_when_path_leaves_the_plan() {
        let mut t = tracker(0, 100);
        t.record_prefetch(1, [(p("/lib/a.so"), 100)]);
        t.record_prefetch(2, []); // 計画から外れる
        t.record_prefetch(3, [(p("/lib/a.so"), 100)]); // 再び入る = 再度ディスクから引く
        t.record_prefetch(4, []);

        let v = t.view();
        assert_eq!(
            v.wasted_bytes, 200,
            "一度計画を外れたら次は fresh として再計上する"
        );
    }
}
