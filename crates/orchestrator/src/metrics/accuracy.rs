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
//! # 集計はすべて「窓」であって累計ではない
//!
//! [`Config::history`] ぶんの tick を环形に保持し、[`AccuracyView`] の数値はすべて
//! **その窓の合計**から作る。生涯累計ではない。デーモンを再起動すれば窓は空から
//! 始まり、窓より長く寝かせた値は消える。窓の秒数は `window_ticks × cycle`
//! （`cycle` は [`StatusSnapshot::cycle`] 側に出る）。既定は history = 120 tick、
//! cycle = 20 s なら **40 分窓**。
//!
//! [`StatusSnapshot::cycle`]: crate::status::StatusSnapshot::cycle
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

/// 精度計測へ渡す「この tick でこのパスをどう扱ったか」1 件。
///
/// **計画した量と実際に読んだ量を分ける**のが要点。実行器は `mincore` で既に
/// ページキャッシュに載っているページを飛ばすので、計画長と実読みちは通常まったく
/// 違う値になる。計画長だけ渡していた旧版は、何も読んでいない tick でも
/// 「読んだのに使わなかったバイト」を計上し、実測比 1,860 倍の過大報告になっていた
/// （名目 wasted 31.16 GB / 実 disk read 7.2 MiB）。
#[derive(Debug, Clone)]
pub struct PrefetchRecord {
    pub path: Arc<Path>,
    /// 計画に入っていたバイト数（`map.length` の合計）。
    pub planned_bytes: u64,
    /// 実際にディスクから引いたバイト数。0 なら 1 バイトも読んでいない。
    pub fetched_bytes: u64,
}

/// 外へ出す集計結果。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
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
    ///
    /// # この分子にはページキャッシュの功績が含まれる
    ///
    /// 「開かれた時点で既に常駐していた」パス（プランナが温める必要なしと判断して
    /// 計画から外したもの）も当たりに数える。実測（40 分窓）では適格 open 18,053 件
    /// のうち covered 6,264 件、その **82%（4,588 件）が常駐救済**で、
    /// **計画由来は 1,676 件（適格 open の 9.3%）** だけだった。
    ///
    /// デーモン自身の働きを知りたいときは
    /// [`recall_plan_attributed`](Self::recall_plan_attributed) を使うこと。
    /// この欄の意味は互換のため変えない。
    pub recall: f32,
    /// [`recall`](Self::recall) と同じ値。**「総当たり」の recall であること**を
    /// 名前で分かるようにするための別名。
    pub recall_total: f32,
    /// 適格 open のうち、**実際に prefetch を発行したパス**が的中した割合。
    ///
    /// 分子は [`plan_attributed_opens`](Self::plan_attributed_opens)、分母は
    /// [`eligible_opens`](Self::eligible_opens)。常駐と分かって計画から外したパスは
    /// 入れない（温めていないものを「温めて当たった」とは数えない）。
    pub recall_plan_attributed: f32,
    /// [`recall_plan_attributed`](Self::recall_plan_attributed) の分子（生件数）。
    pub plan_attributed_opens: u64,
    /// 温めていないのに「開いた時点で既に載っていた」ために当たりに数えた適格 open。
    ///
    /// [`recall`](Self::recall) と
    /// [`recall_plan_attributed`](Self::recall_plan_attributed) の差。これが大きい
    /// ほど、recall の大半はページキャッシュ（＝カーネルの LRU）が既に提供している
    /// 分で、プリフェッチの寄与ではない。
    pub resident_only_opens: u64,
    pub hits: u64,
    pub prefetched: u64,
    pub covered_opens: u64,
    pub eligible_opens: u64,
    /// 適格 open のうち、**実行形式の open に限った** recall。
    ///
    /// open されただけのファイルは実行形式（ELF、PE/DOS、`.jar`、`.asar`）しか
    /// 学習しない（`observation::executable`）ので、[`recall`](Self::recall) の分母
    /// には、学習の対象にならないデータファイルの open が「外れ」として入っている。
    /// こちらはモデルが当てに行く範囲での的中率。マップされて学習された実行形式
    /// 以外の資源（フォントなど）は入らない。
    pub recall_executable: f32,
    /// [`recall_executable`](Self::recall_executable) の分母（適格な実行形式の open）。
    pub executable_opens: u64,
    /// [`recall_executable`](Self::recall_executable) の分子。
    pub executable_covered_opens: u64,
    /// prefetch が実際に I/O を行っているか。
    ///
    /// `--no-prefetch` や `prefetch_concurrency = 0` では [`NoopPrefetcher`] が
    /// 選ばれ、計画は立つが 1 バイトも読まない。このとき precision / recall は
    /// 「もし prefetch していたら当たっていたか」という有用な仮定の値だが、
    /// [`wasted_bytes`] は違う。読んでいないものを「無駄に読んだ」と報告するのは
    /// 端的に誤りなので、この旗が false のとき `wasted_bytes` は 0 に保たれる。
    ///
    /// [`NoopPrefetcher`]: crate::prefetch::NoopPrefetcher
    /// [`wasted_bytes`]: Self::wasted_bytes
    pub io_performed: bool,
    /// **計画長ベース**の、使われなかったバイト数の推定。
    ///
    /// 直前の tick でも計画に入っていたパスは、`mincore` により再読み込みが
    /// 起きないので加算しない。同じファイルを毎 tick 計画に入れ続けても
    /// I/O コストは 1 回分でしかないため。
    ///
    /// [`io_performed`](Self::io_performed) が false の間は常に 0。
    ///
    /// # この数は「読んだ量」ではない（過大に読むこと）
    ///
    /// 計画に入れた長さ（`map.length`）を積んでいるので、**実際に読まれたかどうかが
    /// 反映されない**。プランナは常駐状況を見ずに予算を配るので、計画の大半は
    /// `mincore` でスキップされる。実測（40 分窓）ではこの欄が 31.16 GB、同じ窓の
    /// 実 disk read（[`fetched_bytes`](Self::fetched_bytes)）が 7.2 MiB で、
    /// **約 1,860 倍**の差がついた。
    ///
    /// 実 I/O ベースの無駄が欲しいときは [`wasted_fetched_bytes`](Self::wasted_fetched_bytes)
    /// を使うこと。この欄は既存消費者（TUI・status ソケット）との互換のために
    /// 意味を変えずに残してある。
    pub wasted_bytes: u64,
    /// 窓内で**実際にディスクから引いた**バイト数の合計。
    ///
    /// `mincore` でスキップされた分は入らない。`wasted_fetched_bytes` の分母に
    /// 相当する。「温めた実体量」の唯一の正直な数。
    pub fetched_bytes: u64,
    /// 実際に引いたバイトのうち、猶予窓までに一度も開かれなかったもの。
    ///
    /// [`wasted_bytes`](Self::wasted_bytes) の実測版。計画しただけで 1 バイトも
    /// 読んでいないパスは 0 に寄るので、「無駄に見える量」と「実際に捨てた I/O」が
    /// 切り離される。
    pub wasted_fetched_bytes: u64,
    /// 窓内で計画に入れたバイト数の合計（[`wasted_bytes`](Self::wasted_bytes) の
    /// 分母に相当するが、的中した分も含む）。
    ///
    /// `wasted_bytes / planned_bytes` が「計画のうち捨てられた割合」の概算になる。
    pub planned_bytes: u64,
    /// 数値がカバーしている tick 数（[`Config::history`] の設定値）。
    ///
    /// **生涯累計ではなくこの窓の合計**であることの明示。秒換算は
    /// `window_ticks × cycle`（`cycle` は status スナップショットの側に出る）。
    /// 起動直後など窓が埋まりきっていない期間は、実際の観測 tick 数がこれより少ない。
    pub window_ticks: usize,
    /// tick ごとの precision。TUI のスパークライン用に古い順で並ぶ。
    pub precision_history: Vec<f32>,
    /// 温められなかった open のうち、回数の多いものから数件。
    ///
    /// recall が低いとき、**分母の中身を見ずに改善はできない**。開かれているのが
    /// ログやキャッシュの一時ファイルなら、それは prefetch が取り逃しているので
    /// はなく、そもそも prefetch の対象になりようがない。追いかける価値のある
    /// 取りこぼしと、metric の雑音とを見分けるための欄。
    pub top_uncovered: Vec<(std::path::PathBuf, u64)>,
}

impl Default for AccuracyView {
    fn default() -> Self {
        Self {
            available: false,
            precision: 0.0,
            recall: 0.0,
            recall_total: 0.0,
            recall_plan_attributed: 0.0,
            plan_attributed_opens: 0,
            resident_only_opens: 0,
            hits: 0,
            prefetched: 0,
            covered_opens: 0,
            eligible_opens: 0,
            recall_executable: 0.0,
            executable_opens: 0,
            executable_covered_opens: 0,
            io_performed: false,
            wasted_bytes: 0,
            fetched_bytes: 0,
            wasted_fetched_bytes: 0,
            planned_bytes: 0,
            window_ticks: 0,
            precision_history: Vec::new(),
            top_uncovered: Vec::new(),
        }
    }
}

/// tick で観測された 1 件の open。
#[derive(Debug, Clone)]
pub struct ObservedOpen {
    pub path: Arc<Path>,
    /// prefetch 対象になりうるか（`AdmissionPolicy::allow_map`）。
    pub eligible: bool,
    /// 開かれたファイルが実行形式か。[`AccuracyView::recall_executable`] の分母を決める。
    pub executable: bool,
}

/// (パス, 適格か) から。実行形式かどうかは分からないので `false`。
impl From<(Arc<Path>, bool)> for ObservedOpen {
    fn from((path, eligible): (Arc<Path>, bool)) -> Self {
        Self {
            path,
            eligible,
            executable: false,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Entry {
    /// 計画に入っていたバイト数。
    bytes: u64,
    /// 実際にディスクから引いたバイト数。全ページ常駐なら 0。
    fetched: u64,
    /// このバッチで初めて計画に入ったか。実 I/O が発生したのはこれだけ。
    fresh: bool,
    /// 無駄バイトの計上対象か。prefetch が no-op のときは false。
    counts_io: bool,
    hit: bool,
}

#[derive(Debug)]
struct Batch {
    scan_id: u64,
    entries: FxHashMap<Arc<Path>, Entry>,
    /// 既に常駐していたので計画から外したパス。
    ///
    /// recall の照合には使うが、precision の分母には**入れない**。温めていない
    /// ものを「温めて当たった」と数えるのは誤りだが、「温め損ねた」と数えるのも
    /// 同じくらい誤り。開かれた時点でページキャッシュに載っていたのだから、
    /// 利用者から見た結果は当たりと変わらない。
    resident: FxHashSet<Arc<Path>>,
}

/// 1 tick ぶんの recall 集計。
///
/// `covered` は「開かれた時点で温かかった」適格 open 全部。`plan_attributed` は
/// そのうち **実際に prefetch を発行した**パスが当たった分だけで、残りは
/// 「温めていないが既に載っていた」（ページキャッシュの功績）。
#[derive(Debug, Clone, Copy, Default)]
struct Coverage {
    eligible: u64,
    covered: u64,
    plan_attributed: u64,
    /// `eligible` のうち実行形式の open と、そのうち温かかったもの。
    executable: u64,
    executable_covered: u64,
}

#[derive(Debug, Clone, Copy, Default)]
struct Outcome {
    hits: u64,
    prefetched: u64,
    /// 計画長ベースの無駄（[`AccuracyView::wasted_bytes`]）。
    wasted_bytes: u64,
    planned_bytes: u64,
    fetched_bytes: u64,
    /// 実読みちベースの無駄（[`AccuracyView::wasted_fetched_bytes`]）。
    wasted_fetched_bytes: u64,
}

pub struct AccuracyTracker {
    config: Config,
    /// まだ猶予期間内の prefetch バッチ。`scan_id` の昇順。
    live: VecDeque<Batch>,
    /// 窓を抜けたバッチの集計（precision 用）。
    outcomes: VecDeque<Outcome>,
    /// tick ごとの recall の分子・分母（窓ぶんだけ保持）。
    coverage: VecDeque<Coverage>,
    /// 直前のバッチに含まれていたパス。`fresh` 判定に使う。
    previous_paths: FxHashSet<Arc<Path>>,
    available: bool,
    /// 一度でも実 I/O を行う prefetcher で記録したか。
    io_performed: bool,
    /// 温まっていなかった適格 open の回数。パスごと。
    ///
    /// 見かけたパスをすべて覚えると、ブラウザのキャッシュのように毎回名前が
    /// 変わるものでいくらでも増える。上限に達したら新しいパスは足さず、既に
    /// 数えているものだけ数え続ける。上位を知るのが目的なので、頻出するものは
    /// 上限に達する前に入っている。
    uncovered: FxHashMap<Arc<Path>, u64>,
}

/// [`AccuracyTracker::uncovered`] が覚えるパスの上限。
const MAX_UNCOVERED_PATHS: usize = 4096;

/// 報告する件数。
const TOP_UNCOVERED: usize = 12;

impl AccuracyTracker {
    pub fn new(config: Config) -> Self {
        Self {
            config,
            live: VecDeque::new(),
            outcomes: VecDeque::new(),
            coverage: VecDeque::new(),
            previous_paths: FxHashSet::default(),
            available: false,
            io_performed: false,
            uncovered: FxHashMap::default(),
        }
    }

    /// open を観測できる状態かどうかを設定する。
    ///
    /// fanotify が起動できたときだけ true。呼ばれないうちは false のままで、
    /// [`AccuracyView::available`] も false になる。
    pub fn set_available(&mut self, available: bool) {
        self.available = available;
    }

    /// tick で温めたものを記録する。
    ///
    /// 呼び出しは tick ごとに 1 回。`scan_id` は単調増加でなければならない。
    ///
    /// `failed` には prefetch が失敗したパスを渡す。失敗したファイルは温まって
    /// いないので、当たっても外れても判断材料にならない。分母に残すと、権限が
    /// ないファイルが計画に居座るだけで precision が下がり続ける。
    ///
    /// `io_performed` は prefetcher が実際にディスクを読むかどうか
    /// （[`Prefetcher::performs_io`](crate::prefetch::Prefetcher::performs_io)）。
    /// false の場合も予測の当否は記録するが、無駄バイトは計上しない。
    ///
    /// `planned` の 1 件は「計画したバイト数」と「実際に読んだバイト数」を別に持つ
    /// （[`PrefetchRecord`]）。計画長だけで埋めると、`mincore` でスキップされた分が
    /// 実 I/O として数えられてしまう。
    pub fn record_prefetch<I, R>(
        &mut self,
        scan_id: u64,
        planned: I,
        skipped_resident: R,
        failed: &FxHashSet<Arc<Path>>,
        io_performed: bool,
    ) where
        I: IntoIterator<Item = PrefetchRecord>,
        R: IntoIterator<Item = Arc<Path>>,
    {
        self.io_performed |= io_performed;

        let mut entries: FxHashMap<Arc<Path>, Entry> = FxHashMap::default();
        let mut paths: FxHashSet<Arc<Path>> = FxHashSet::default();

        for record in planned {
            let path = record.path;
            if failed.contains(&path) {
                continue;
            }
            let fresh = !self.previous_paths.contains(&path);
            paths.insert(Arc::clone(&path));
            // 同じファイルの別セグメントが複数入ることがある。バイト数は合算し、
            // 的中判定はファイル単位にする（open はセグメントを区別しないため）。
            entries
                .entry(path)
                .and_modify(|e| {
                    e.bytes = e.bytes.saturating_add(record.planned_bytes);
                    e.fetched = e.fetched.saturating_add(record.fetched_bytes);
                })
                .or_insert(Entry {
                    bytes: record.planned_bytes,
                    fetched: record.fetched_bytes,
                    fresh,
                    // I/O をしていないなら「引いたのに使わなかった」は成立しない。
                    counts_io: io_performed,
                    hit: false,
                });
        }

        self.previous_paths = paths;
        self.live.push_back(Batch {
            scan_id,
            entries,
            resident: skipped_resident.into_iter().collect(),
        });
        self.expire(scan_id);
    }

    /// tick で観測された open を記録する。
    ///
    /// `opens` の各要素は [`ObservedOpen`]。(パス, そのパスが prefetch 対象になりうるか)
    /// も渡せる（実行形式かどうかは不明として扱う）。
    pub fn record_opens<I>(&mut self, opens: I)
    where
        I: IntoIterator,
        I::Item: Into<ObservedOpen>,
    {
        let mut eligible = 0u64;
        let mut covered = 0u64;
        let mut plan_attributed = 0u64;
        let mut executable = 0u64;
        let mut executable_covered = 0u64;

        for open in opens {
            let ObservedOpen {
                path,
                eligible: is_eligible,
                executable: is_executable,
            } = open.into();
            // 「温めて当たった」と「温めていないが載っていた」を分ける。従来は
            // この 2 つを `found` 1 つに潰していたため、recall の分子の 82% が
            // プリフェッチの功績なのかページキャッシュの功績なのかを区別できなかった
            // （実測: covered 6,264 のうち計画由来 1,676）。
            let mut planned_hit = false;
            let mut resident_hit = false;
            for batch in self.live.iter_mut() {
                if let Some(entry) = batch.entries.get_mut(&path) {
                    entry.hit = true;
                    planned_hit = true;
                }
                // 温めなかったが常駐は確認済み。開かれたときキャッシュに載って
                // いたので、利用者から見た結果は当たりと同じ。
                if batch.resident.contains(&path) {
                    resident_hit = true;
                }
            }
            let found = planned_hit || resident_hit;
            if is_eligible {
                eligible += 1;
                if is_executable {
                    executable += 1;
                    if found {
                        executable_covered += 1;
                    }
                }
                if found {
                    covered += 1;
                    if planned_hit {
                        plan_attributed += 1;
                    }
                } else if let Some(count) = self.uncovered.get_mut(&path) {
                    *count += 1;
                } else if self.uncovered.len() < MAX_UNCOVERED_PATHS {
                    self.uncovered.insert(path, 1);
                }
            }
        }

        self.coverage.push_back(Coverage {
            eligible,
            covered,
            plan_attributed,
            executable,
            executable_covered,
        });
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
                outcome.planned_bytes = outcome.planned_bytes.saturating_add(entry.bytes);
                if entry.hit {
                    outcome.hits += 1;
                } else if entry.fresh && entry.counts_io {
                    outcome.wasted_bytes = outcome.wasted_bytes.saturating_add(entry.bytes);
                }
                if !entry.counts_io {
                    // prefetch が no-op のあいだは「読んだ」こと自体が成立しない。
                    continue;
                }
                outcome.fetched_bytes = outcome.fetched_bytes.saturating_add(entry.fetched);
                if entry.hit {
                    continue;
                }
                // 実読みちベースの無駄は `fresh` を見ない。前 tick も計画に
                // 入っていたパスでも、ページが追い出されていれば本当に再読して
                // いる。`fresh` は「計画長を二重計上しないための条件」でしかない。
                outcome.wasted_fetched_bytes =
                    outcome.wasted_fetched_bytes.saturating_add(entry.fetched);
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
        let mut planned_bytes = 0u64;
        let mut fetched_bytes = 0u64;
        let mut wasted_fetched_bytes = 0u64;
        let mut precision_history = Vec::with_capacity(self.outcomes.len());

        for outcome in &self.outcomes {
            hits += outcome.hits;
            prefetched += outcome.prefetched;
            wasted_bytes = wasted_bytes.saturating_add(outcome.wasted_bytes);
            planned_bytes = planned_bytes.saturating_add(outcome.planned_bytes);
            fetched_bytes = fetched_bytes.saturating_add(outcome.fetched_bytes);
            wasted_fetched_bytes =
                wasted_fetched_bytes.saturating_add(outcome.wasted_fetched_bytes);
            precision_history.push(ratio(outcome.hits, outcome.prefetched));
        }

        let (eligible_opens, covered_opens, plan_attributed_opens) = self
            .coverage
            .iter()
            .fold((0u64, 0u64, 0u64), |(e, c, a), row| {
                (e + row.eligible, c + row.covered, a + row.plan_attributed)
            });
        let recall = ratio(covered_opens, eligible_opens);
        let (executable_opens, executable_covered_opens) =
            self.coverage.iter().fold((0u64, 0u64), |(e, c), row| {
                (e + row.executable, c + row.executable_covered)
            });

        let mut top_uncovered: Vec<(std::path::PathBuf, u64)> = self
            .uncovered
            .iter()
            .map(|(path, count)| (path.to_path_buf(), *count))
            .collect();
        // 回数の降順。同数はパス順にして、tick ごとに並びが揺れないようにする。
        top_uncovered.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        top_uncovered.truncate(TOP_UNCOVERED);

        AccuracyView {
            available: self.available,
            io_performed: self.io_performed,
            precision: ratio(hits, prefetched),
            recall,
            recall_total: recall,
            recall_plan_attributed: ratio(plan_attributed_opens, eligible_opens),
            plan_attributed_opens,
            resident_only_opens: covered_opens.saturating_sub(plan_attributed_opens),
            hits,
            prefetched,
            covered_opens,
            eligible_opens,
            recall_executable: ratio(executable_covered_opens, executable_opens),
            executable_opens,
            executable_covered_opens,
            wasted_bytes,
            fetched_bytes,
            wasted_fetched_bytes,
            planned_bytes,
            window_ticks: self.config.history,
            precision_history,
            top_uncovered,
        }
    }
}

/// テスト用: [`PrefetchRecord`] を短く作る。
#[cfg(test)]
fn rec(path: &str, planned_bytes: u64, fetched_bytes: u64) -> PrefetchRecord {
    PrefetchRecord {
        path: Arc::from(Path::new(path)),
        planned_bytes,
        fetched_bytes,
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

    /// 失敗なし・実 I/O ありの通常経路。
    ///
    /// 計画長 == 実読みちとして渡す（この helper を使うテストは常駐スキップが
    /// 主題ではないため）。
    fn record<const N: usize>(
        t: &mut AccuracyTracker,
        scan_id: u64,
        planned: [(Arc<Path>, u64); N],
    ) {
        t.record_prefetch(
            scan_id,
            planned.into_iter().map(|(path, bytes)| PrefetchRecord {
                path,
                planned_bytes: bytes,
                fetched_bytes: bytes,
            }),
            [],
            &FxHashSet::default(),
            true,
        );
    }

    #[test]
    fn view_is_unavailable_until_marked() {
        let t = AccuracyTracker::new(Config::default());
        assert!(!t.view().available, "fanotify なしでは測定不能");
    }

    #[test]
    fn hit_within_horizon_counts() {
        let mut t = tracker(2, 100);
        record(&mut t, 1, [(p("/lib/a.so"), 100)]);
        t.record_opens([(p("/lib/a.so"), true)]);

        // 窓を抜けさせる: scan_id 1 は now=4 で now-1=3 > horizon=2 となり expire。
        for scan in 2..=4 {
            record(&mut t, scan, []);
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
        record(&mut t, 1, [(p("/lib/a.so"), 100)]);
        for scan in 2..=4 {
            record(&mut t, scan, []);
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
        record(&mut t, 1, [(p("/lib/a.so"), 100)]);
        record(&mut t, 2, [(p("/lib/a.so"), 100)]);
        record(&mut t, 3, [(p("/lib/a.so"), 100)]);
        for scan in 4..=6 {
            record(&mut t, scan, []);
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
        record(&mut t, 1, [(p("/lib/a.so"), 100), (p("/lib/a.so"), 200)]);
        for scan in 2..=3 {
            record(&mut t, scan, []);
        }

        let v = t.view();
        assert_eq!(v.prefetched, 1);
        assert_eq!(v.wasted_bytes, 300, "バイト数は合算する");
    }

    #[test]
    fn recall_only_counts_eligible_opens() {
        let mut t = tracker(3, 100);
        record(&mut t, 1, [(p("/lib/a.so"), 100)]);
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
    fn recall_executable_counts_only_eligible_executable_opens() {
        // open されただけのデータファイルは学習しないので、全 open の recall では
        // 外れとして分母に入る。実行形式に限った recall はそれを除いて並べる。
        let open = |path: &str, eligible, executable| ObservedOpen {
            path: p(path),
            eligible,
            executable,
        };
        let mut t = tracker(3, 100);
        record(&mut t, 1, [(p("/lib/a.so"), 100)]);
        t.record_opens([
            open("/lib/a.so", true, true),          // 実行形式・温まっていた
            open("/opt/app/Core.jar", true, true),  // 実行形式・温まっていない
            open("/home/u/notes.txt", true, false), // データ → recall_executable の分母に入れない
            open("/proc/x.so", false, true),        // 不適格 → どちらの分母にも入れない
        ]);

        let v = t.view();
        assert_eq!((v.executable_covered_opens, v.executable_opens), (1, 2));
        assert_eq!(v.recall_executable, 0.5);
        assert_eq!(v.eligible_opens, 3, "全 open の recall の定義は変えない");
        assert!((v.recall - 1.0 / 3.0).abs() < 1e-6);
    }

    #[test]
    fn history_bounds_both_windows() {
        let mut t = tracker(0, 3);
        for scan in 1..=20 {
            record(&mut t, scan, [(p("/lib/a.so"), 10)]);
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
        record(&mut t, 1, [(p("/lib/a.so"), 100)]);
        // 同じ tick 内の open は的中。
        t.record_opens([(p("/lib/a.so"), true)]);
        record(&mut t, 2, []);

        let v = t.view();
        assert_eq!(v.hits, 1);
        assert_eq!(v.prefetched, 1);
    }

    #[test]
    fn empty_plan_produces_zero_denominator_not_nan() {
        let mut t = tracker(1, 100);
        for scan in 1..=5 {
            record(&mut t, scan, []);
        }
        let v = t.view();
        assert!(v.precision.is_finite());
        assert!(v.recall.is_finite());
        assert_eq!(v.prefetched, 0);
    }

    #[test]
    fn no_io_backend_reports_zero_wasted_bytes() {
        // `--no-prefetch` / `prefetch_concurrency = 0` では NoopPrefetcher が選ばれ、
        // 計画は立つが 1 バイトも読まない。読んでいないものを「無駄に読んだ」と
        // 報告するのは誤り。予測の当否は依然として有用なので記録は続ける。
        let mut t = tracker(0, 100);
        t.record_prefetch(
            1,
            [rec("/lib/a.so", 4096, 4096)],
            [],
            &FxHashSet::default(),
            false,
        );
        t.record_prefetch(2, [], [], &FxHashSet::default(), false);

        let v = t.view();
        assert!(!v.io_performed, "I/O をしていないことが分かる");
        assert_eq!(v.wasted_bytes, 0, "読んでいない分を無駄として数えない");
        assert_eq!(v.prefetched, 1, "予測の当否は引き続き測る");
    }

    #[test]
    fn io_flag_latches_once_a_real_backend_runs() {
        let mut t = tracker(0, 100);
        t.record_prefetch(
            1,
            [rec("/lib/a.so", 100, 100)],
            [],
            &FxHashSet::default(),
            false,
        );
        assert!(!t.view().io_performed);

        // SIGHUP で prefetch を有効に切り替えた場合。
        t.record_prefetch(
            2,
            [rec("/lib/b.so", 200, 200)],
            [],
            &FxHashSet::default(),
            true,
        );
        t.record_prefetch(3, [], [], &FxHashSet::default(), true);

        let v = t.view();
        assert!(v.io_performed);
        assert_eq!(
            v.wasted_bytes, 200,
            "I/O があった分だけを計上する。noop 期間の 100 は含めない"
        );
    }

    #[test]
    fn failed_paths_are_excluded_from_the_denominator() {
        // 温められなかったファイルを分母に残すと、権限のないファイルが計画に
        // 居座るだけで precision が下がり続け、予測の質と読み取りの失敗が混ざる。
        let mut t = tracker(0, 100);
        let failed: FxHashSet<Arc<Path>> = [p("/lib/denied.so")].into_iter().collect();
        t.record_prefetch(
            1,
            [rec("/lib/ok.so", 100, 100), rec("/lib/denied.so", 999, 999)],
            [],
            &failed,
            true,
        );
        t.record_opens([(p("/lib/ok.so"), true)]);
        t.record_prefetch(2, [], [], &FxHashSet::default(), true);

        let v = t.view();
        assert_eq!(v.prefetched, 1, "失敗したファイルは判断材料にしない");
        assert_eq!(v.hits, 1);
        assert_eq!(v.precision, 1.0);
        assert_eq!(v.wasted_bytes, 0, "失敗した 999 バイトは無駄にも数えない");
    }

    #[test]
    fn fresh_flag_resets_when_path_leaves_the_plan() {
        let mut t = tracker(0, 100);
        record(&mut t, 1, [(p("/lib/a.so"), 100)]);
        record(&mut t, 2, []); // 計画から外れる
        record(&mut t, 3, [(p("/lib/a.so"), 100)]); // 再び入る = 再度ディスクから引く
        record(&mut t, 4, []);

        let v = t.view();
        assert_eq!(
            v.wasted_bytes, 200,
            "一度計画を外れたら次は fresh として再計上する"
        );
    }
}

#[cfg(test)]
mod uncovered_tests {
    use super::*;

    fn path(s: &str) -> Arc<Path> {
        Arc::from(Path::new(s))
    }

    /// 温まらなかった open が、回数の多い順に出ること。
    ///
    /// recall だけ見ても、取りこぼしが追う価値のあるものか、ログや一時ファイルの
    /// ような prefetch の対象外かが分からない。分母の中身を見せる。
    #[test]
    fn uncovered_opens_are_reported_most_frequent_first() {
        let mut tracker = AccuracyTracker::new(Config::default());
        tracker.set_available(true);

        for _ in 0..5 {
            tracker.record_opens([(path("/var/log/syslog"), true)]);
        }
        for _ in 0..2 {
            tracker.record_opens([(path("/usr/lib/libfoo.so"), true)]);
        }

        let view = tracker.view();
        assert_eq!(view.top_uncovered.len(), 2);
        assert_eq!(
            view.top_uncovered[0],
            (std::path::PathBuf::from("/var/log/syslog"), 5)
        );
        assert_eq!(
            view.top_uncovered[1],
            (std::path::PathBuf::from("/usr/lib/libfoo.so"), 2)
        );
    }

    /// 温まっていた open は取りこぼしに数えない。
    #[test]
    fn a_covered_open_is_not_reported_as_uncovered() {
        let mut tracker = AccuracyTracker::new(Config::default());
        tracker.set_available(true);
        tracker.record_prefetch(
            1,
            [rec("/usr/lib/libfoo.so", 1024, 1024)],
            [],
            &Default::default(),
            true,
        );
        tracker.record_opens([(path("/usr/lib/libfoo.so"), true)]);

        assert!(tracker.view().top_uncovered.is_empty());
    }

    /// 対象外の open は数えない。分母に入らないものは取りこぼしでもない。
    #[test]
    fn an_ineligible_open_is_not_reported() {
        let mut tracker = AccuracyTracker::new(Config::default());
        tracker.set_available(true);
        tracker.record_opens([(path("/proc/self/stat"), false)]);
        assert!(tracker.view().top_uncovered.is_empty());
    }

    /// 名前が毎回変わるパスで無限に増えないこと。
    ///
    /// ブラウザのキャッシュは開くたびに別名になる。上限を置かないと、
    /// 診断のための表がメモリを食い続ける。
    #[test]
    fn the_table_stops_growing_at_the_cap() {
        let mut tracker = AccuracyTracker::new(Config::default());
        tracker.set_available(true);
        for i in 0..(MAX_UNCOVERED_PATHS + 500) {
            tracker.record_opens([(path(&format!("/tmp/cache/{i}")), true)]);
        }
        assert_eq!(tracker.uncovered.len(), MAX_UNCOVERED_PATHS);
    }

    /// 上限に達した後も、既に数えているパスは数え続けること。
    ///
    /// 上限で完全に止めると、頻出するファイルの回数が過小に出る。
    #[test]
    fn known_paths_keep_counting_after_the_cap() {
        let mut tracker = AccuracyTracker::new(Config::default());
        tracker.set_available(true);
        let hot = path("/usr/lib/hot.so");
        tracker.record_opens([(hot.clone(), true)]);
        for i in 0..(MAX_UNCOVERED_PATHS + 100) {
            tracker.record_opens([(path(&format!("/tmp/cache/{i}")), true)]);
        }
        tracker.record_opens([(hot.clone(), true)]);

        assert_eq!(tracker.uncovered.get(&hot).copied(), Some(2));
    }
}

#[cfg(test)]
mod resident_tests {
    use super::*;

    fn path(s: &str) -> Arc<Path> {
        Arc::from(Path::new(s))
    }

    /// 常駐と分かって計画から外したファイルの open は取りこぼしではない。
    ///
    /// 回帰テスト。プランナは常駐済みのマップを計画から外す（正しい最適化）。
    /// それを recall の照合対象から漏らしていたため、**最適化が効くほど自分の
    /// recall が下がった**。実測では取りこぼし上位が `libc.so.6` や
    /// `/etc/ld.so.cache` になり、それらは温め損ねたのではなく常駐を確認済みの
    /// ものだった。
    #[test]
    fn an_open_of_a_file_known_resident_counts_as_covered() {
        let mut tracker = AccuracyTracker::new(Config::default());
        tracker.set_available(true);
        tracker.record_prefetch(
            1,
            [],
            [path("/usr/lib/libc.so.6")],
            &FxHashSet::default(),
            true,
        );
        tracker.record_opens([(path("/usr/lib/libc.so.6"), true)]);

        let view = tracker.view();
        assert_eq!(view.covered_opens, 1, "常駐済みは取りこぼしではない");
        assert_eq!(view.recall, 1.0);
        assert!(view.top_uncovered.is_empty());
    }

    /// ただし precision の分母には入れない。
    ///
    /// 温めていないものを「温めて当たった」と数えると、prefetch が何もして
    /// いなくても precision が 100% になる。
    #[test]
    fn a_resident_skip_does_not_count_towards_precision() {
        let mut tracker = AccuracyTracker::new(Config::default());
        tracker.set_available(true);
        tracker.record_prefetch(
            1,
            [],
            [path("/usr/lib/libc.so.6")],
            &FxHashSet::default(),
            true,
        );
        tracker.record_opens([(path("/usr/lib/libc.so.6"), true)]);
        // 猶予を過ぎさせて集計へ送る。
        for scan in 2..10 {
            tracker.record_prefetch(scan, [], [], &FxHashSet::default(), true);
        }

        let view = tracker.view();
        assert_eq!(view.prefetched, 0, "温めていないものを分母に入れない");
        assert_eq!(view.hits, 0);
    }
}

#[cfg(test)]
mod fetched_waste_tests {
    use super::*;

    fn tracker(horizon: usize, history: usize) -> AccuracyTracker {
        let mut t = AccuracyTracker::new(Config { horizon, history });
        t.set_available(true);
        t
    }

    /// 計画長ベースの `wasted_bytes` は実測の 3 桁になる。実測版が正しい。
    ///
    /// 回帰テスト。実機（40 分窓）で `wasted_bytes = 31.16 GB`、同じ窓の
    /// 実 disk read = 7.2 MiB（**約 1,860 倍**）。プランナは常駐状況を見ずに予算を
    /// 配るので、計画の大半は `mincore` でスキップされ、1 バイトも読んでいない。
    /// 「読んだのに使わなかった」を名乗る欄がそれでは判断材料にならない。
    #[test]
    fn wasted_bytes_follows_real_reads_not_the_plan() {
        let mut t = tracker(0, 100);
        // 1 GiB を計画して 4 KiB しか読めず、一度も開かれなかった。
        t.record_prefetch(
            1,
            [rec("/lib/big.so", 1 << 30, 4096)],
            [],
            &Default::default(),
            true,
        );
        t.record_prefetch(2, [], [], &Default::default(), true);

        let v = t.view();
        assert_eq!(v.planned_bytes, 1 << 30, "計画した量");
        assert_eq!(v.fetched_bytes, 4096, "実際に読んだ量");
        assert_eq!(
            v.wasted_fetched_bytes, 4096,
            "無駄になったのは実際に読んだ 4 KiB だけ"
        );
        assert_eq!(
            v.wasted_bytes,
            1 << 30,
            "既存欄は互換のため計画長ベースのまま（過大であることは docs に明記）"
        );
    }

    /// 1 バイトも読んでいなければ無駄も 0。
    ///
    /// 定常状態（ページキャッシュに余裕がある機械）ではこれが普通で、計画は毎 tick
    /// 立つのに実読みちは 0 に近い。旧欄は同じ状況で数十 GB を報告していた。
    #[test]
    fn nothing_read_means_nothing_wasted() {
        let mut t = tracker(0, 100);
        t.record_prefetch(
            1,
            [rec("/lib/warm.so", 1 << 30, 0)],
            [],
            &Default::default(),
            true,
        );
        t.record_prefetch(2, [], [], &Default::default(), true);

        let v = t.view();
        assert_eq!(v.fetched_bytes, 0);
        assert_eq!(
            v.wasted_fetched_bytes, 0,
            "読んでいないものを無駄に数えない"
        );
        assert!(v.wasted_bytes > 0, "計画長ベースの旧欄は従来どおり");
    }

    /// 的中したパスは実読みちでも無駄にしない。
    #[test]
    fn a_hit_path_contributes_nothing_to_wasted_fetched() {
        let mut t = tracker(0, 100);
        t.record_prefetch(
            1,
            [rec("/lib/a.so", 1000, 700)],
            [],
            &Default::default(),
            true,
        );
        t.record_opens([(Arc::from(Path::new("/lib/a.so")), true)]);
        t.record_prefetch(2, [], [], &Default::default(), true);

        let v = t.view();
        assert_eq!(v.hits, 1);
        assert_eq!(v.fetched_bytes, 700, "読んだ量自体は窓に残る");
        assert_eq!(v.wasted_fetched_bytes, 0);
    }

    /// 実読みちは `fresh` を条件にしない。
    ///
    /// 前 tick も計画に入っていたパスでも、ページが追い出されていれば本当に再読して
    /// いる。計画長ベースの旧欄が `fresh` を見るのは「同じ計画を二重計上しないため」
    /// で、実測にはその理屈が当てはまらない。
    #[test]
    fn real_reads_count_even_when_the_path_was_already_planned() {
        let mut t = tracker(0, 100);
        t.record_prefetch(
            1,
            [rec("/lib/a.so", 100, 60)],
            [],
            &Default::default(),
            true,
        );
        t.record_prefetch(
            2,
            [rec("/lib/a.so", 100, 60)],
            [],
            &Default::default(),
            true,
        );
        t.record_prefetch(3, [], [], &Default::default(), true);

        let v = t.view();
        assert_eq!(v.wasted_fetched_bytes, 120, "2 回とも実際に読んでいる");
        assert_eq!(v.wasted_bytes, 100, "旧欄は fresh な分だけ（従来どおり）");
    }

    /// prefetch が no-op のあいだは実読みちも無駄も 0。
    #[test]
    fn a_no_io_backend_keeps_the_fetched_numbers_at_zero() {
        let mut t = tracker(0, 100);
        t.record_prefetch(
            1,
            [rec("/lib/a.so", 4096, 4096)],
            [],
            &Default::default(),
            false,
        );
        t.record_prefetch(2, [], [], &Default::default(), false);

        let v = t.view();
        assert_eq!(v.fetched_bytes, 0);
        assert_eq!(v.wasted_fetched_bytes, 0);
    }

    /// 数値は「窓の合計」であって生涯累計ではない。
    ///
    /// `wasted_bytes` を 40 分窓と分からないまま読むと累計と誤解される。窓が
    /// 回れば古い分は落ちることを示す。
    #[test]
    fn the_numbers_are_a_rolling_window_not_a_lifetime_total() {
        let mut t = tracker(0, 2);
        t.record_prefetch(
            1,
            [rec("/lib/a.so", 1000, 500)],
            [],
            &Default::default(),
            true,
        );
        for scan in 2..=3 {
            t.record_prefetch(scan, [], [], &Default::default(), true);
        }
        let inside = t.view();
        assert_eq!(inside.fetched_bytes, 500, "窓のうちに残っている");
        assert_eq!(inside.window_ticks, 2, "窓の長さを必ず出す");

        // 窓が 2 tick なので、1 回目のバッチは窓から落ちる。
        for scan in 4..=6 {
            t.record_prefetch(scan, [], [], &Default::default(), true);
        }
        let after = t.view();
        assert_eq!(after.fetched_bytes, 0, "窓を抜けたら消える（累計ではない）");
        assert_eq!(after.wasted_bytes, 0);
        assert_eq!(after.wasted_fetched_bytes, 0);
    }
}

#[cfg(test)]
mod attribution_tests {
    use super::*;

    fn path(s: &str) -> Arc<Path> {
        Arc::from(Path::new(s))
    }

    fn tracker(horizon: usize, history: usize) -> AccuracyTracker {
        let mut t = AccuracyTracker::new(Config { horizon, history });
        t.set_available(true);
        t
    }

    /// recall の分子を「計画が的中した分」と「元から載っていた分」に分ける。
    ///
    /// 実測（40 分窓）: 適格 open 18,053 / covered 6,264（recall 0.347）のうち
    /// **計画由来は 1,676（適格 open の 9.3%）**、残り 4,588 は「温めていないが
    /// 開いた時点で既に載っていた」。総当たりの recall だけを見ると、これを
    /// プリフェッチの成果と読み違える。
    #[test]
    fn plan_hits_and_page_cache_credit_are_separate() {
        let mut t = tracker(2, 100);
        // /lib/planned.so は実際に prefetch を発行。/lib/warm.so は常駐判定で計画外。
        t.record_prefetch(
            1,
            [rec("/lib/planned.so", 100, 100)],
            [path("/lib/warm.so")],
            &Default::default(),
            true,
        );
        t.record_opens([
            (path("/lib/planned.so"), true),
            (path("/lib/warm.so"), true),
        ]);

        let v = t.view();
        assert_eq!(v.eligible_opens, 2);
        assert_eq!(v.covered_opens, 2, "既存の recall の意味は変えない");
        assert_eq!(v.recall, 1.0);
        assert_eq!(v.recall_total, v.recall, "recall_total は recall と同値");
        assert_eq!(v.plan_attributed_opens, 1, "実際に prefetch した分だけ");
        assert_eq!(v.resident_only_opens, 1, "残りはページキャッシュの功績");
        assert_eq!(v.recall_plan_attributed, 0.5);
    }

    /// 外れた open はどちらにも帰属しない。
    #[test]
    fn a_miss_is_attributed_to_neither_side() {
        let mut t = tracker(2, 100);
        t.record_prefetch(
            1,
            [rec("/lib/planned.so", 100, 100)],
            [],
            &Default::default(),
            true,
        );
        t.record_opens([
            (path("/lib/planned.so"), true),
            (path("/lib/cold.so"), true),
            (path("/proc/self/stat"), false),
        ]);

        let v = t.view();
        assert_eq!(v.eligible_opens, 2, "適格でない open は分母に入らない");
        assert_eq!(v.plan_attributed_opens, 1);
        assert_eq!(v.resident_only_opens, 0);
        assert_eq!(v.recall, 0.5);
        assert_eq!(v.recall_plan_attributed, 0.5);
    }

    /// 常駐救済だけの recall では計画由来が 0 になる。
    ///
    /// スコア上位 32 マップ（libc 等 0.79-0.99）が全て `planned=false`、
    /// skipped_resident 3,436/tick という実機の定常状態がこれ。
    #[test]
    fn residency_only_coverage_attributes_nothing_to_the_plan() {
        let mut t = tracker(2, 100);
        t.record_prefetch(
            1,
            [],
            [path("/usr/lib/libc.so.6")],
            &Default::default(),
            true,
        );
        t.record_opens([(path("/usr/lib/libc.so.6"), true)]);

        let v = t.view();
        assert_eq!(v.recall, 1.0, "従来どおり当たり扱い");
        assert_eq!(v.recall_plan_attributed, 0.0, "計画は何も発行していない");
        assert_eq!(v.resident_only_opens, 1);
    }

    /// 帰属も窓で回る（累計ではない）。
    #[test]
    fn attribution_rolls_with_the_window() {
        let mut t = tracker(0, 2);
        t.record_prefetch(1, [rec("/lib/a.so", 10, 10)], [], &Default::default(), true);
        t.record_opens([(path("/lib/a.so"), true)]);
        assert_eq!(t.view().plan_attributed_opens, 1);

        for scan in 2..=6 {
            t.record_prefetch(scan, [], [], &Default::default(), true);
            // エンジンは open が無くても毎 tick 呼ぶ。これで窓が回る。
            t.record_opens(std::iter::empty::<ObservedOpen>());
        }
        let v = t.view();
        assert_eq!(v.plan_attributed_opens, 0, "窓を抜けたら消える");
        assert_eq!(v.covered_opens, 0);
    }
}
