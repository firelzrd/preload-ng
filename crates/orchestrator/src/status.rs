#![forbid(unsafe_code)]

//! エンジンの内部状態を外へ出すための単一のスナップショット型。
//!
//! TUI・status ソケット・ベンチハーネスはいずれも「エンジンが今どうなっているか」を
//! 必要とする。三者それぞれに専用の口を生やすと状態の定義が三重化し、片方だけ直す
//! 事故が起きる。ここで定義した [`StatusSnapshot`] が唯一の表現で、供給経路
//! （プロセス内 `watch` チャネル / Unix ソケット越しの NDJSON）だけが分かれる。
//!
//! 生成は [`build_snapshot`] という自由関数に閉じてある。エンジンは publish する
//! だけなので、スナップショットの中身は入出力を持たない純粋な変換として単体
//! テストできる。

use crate::domain::{MapId, MemStat};
use crate::metrics::{AccuracyView, PrefetchRecord};
use crate::observation::{AdmissionPolicyStats, SourceStats};
use crate::prediction::Prediction;
use crate::prediction::PredictorStatus;
use crate::prefetch::{PrefetchPlan, PrefetchReport};
use crate::stores::Stores;
use half::f16;
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// スナップショットの表現バージョン。
///
/// `preload-ng top` は別バージョンのデーモンに接続しうる。フィールドが増減した
/// ときに黙って一部が欠けた表示になるより、不一致を検出して警告できるほうがよい。
/// 互換性を壊す変更（フィールドの削除・意味の変更）のときだけ上げる。
///
/// 2 で `counts.markov_edges` が `counts.model_entries`（`Option<usize>`）に
/// なった。特定のモデルの語彙を汎用の型から外したもので、名前も型も変わる。
pub const STATUS_SCHEMA_VERSION: u32 = 2;

/// 既定で載せる上位予測の件数。TUI が一画面に出せる量を超えて送っても無駄になる。
pub const DEFAULT_TOP_N: usize = 32;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct StatusSnapshot {
    pub schema_version: u32,
    /// デーモンのバージョン（`CARGO_PKG_VERSION`）。
    pub app_version: String,
    pub scan_id: u64,
    /// モデル内部の論理時刻（秒）。実時刻ではなく cycle の積算。
    pub model_time: u64,
    pub uptime: Duration,
    pub cycle: Duration,
    /// 実際に選択された prefetch バックエンド名。
    pub backend: String,
    /// 直近の tick が終わってからの経過時間ではなく、tick を開始した時点の連番。
    pub counts: Counts,
    pub memory: Option<MemoryView>,
    pub timings: TickTimings,
    pub prefetch: PrefetchView,
    pub accuracy: AccuracyView,
    pub top_exes: Vec<ScoredExe>,
    /// スコアの高いマップ。**計画に入る順**そのもの。
    ///
    /// 「何を温めようとしているのか」に答える。`top_exes` だけでは、exe の
    /// スコアが map へどう伝わったかが見えない。取りこぼしの上位
    /// （[`AccuracyView::top_uncovered`]）と並べて読むと、温め損ねているのが
    /// 「候補に入っていない」からなのか「予算で切られた」からなのかが分かる。
    pub top_maps: Vec<ScoredMap>,
    pub admission: Option<AdmissionPolicyStats>,
    /// 情報源ごとの統計。procfs / fanotify / プラグインが同列に並ぶ。
    pub sources: Vec<SourceStats>,
    /// 予測器の状態。プロセス外の予測器を使っているときだけ `Some`。
    ///
    /// 設定した予測器と実際に動いている実装が食い違っていること（退避）を
    /// 見せるためのもの。
    pub predictor: Option<PredictorStatus>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Counts {
    pub exes: usize,
    pub maps: usize,
    /// 予測モデルが覚えている項目の数。
    ///
    /// `None` は「観測できない」。プロセス外のモデルは自分の状態を自分で持って
    /// いるので、デーモンからは数えられない。0 を出すと空のモデルと区別が
    /// つかない。
    pub model_entries: Option<usize>,
    pub active_exes: usize,
    /// 正のスコアが付いた map の数 = prefetch の候補数。
    ///
    /// `maps` との差は予測器が拾えていない分、[`PrefetchView::planned_maps`] との
    /// 差は予算で削られた分。どちらが効いているかを見分けるために両方を出す。
    /// 候補が少ないのに予算が余っているなら、直すべきは予算配分ではなく予測器。
    pub scored_maps: usize,
    /// 直近の tick で新しく観測された exe / map の数。
    pub new_exes: usize,
    pub new_maps: usize,
    /// 保持期間を過ぎて外れた数。増えないなら記帳は伸びる一方になる。
    pub gone_exes: usize,
    pub gone_maps: usize,
    /// 直近の tick で、open されたが実行形式でないので学習しなかったファイルの数。
    ///
    /// 入力として読まれたデータファイル（検索対象、文書、ログ）がここに出る。
    /// 学習の規則は `observation::executable` を参照。
    pub unlearned_opens: usize,
}

/// メモリ関連の値。単位はすべて **バイト**。
///
/// [`MemStat`] は KB 単位（`ProcfsScanner::read_memstat` が `/1024` している）だが、
/// 消費側で単位を取り違える事故を避けるため、ここでバイトに正規化して外へ出す。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MemoryView {
    pub total_bytes: u64,
    pub available_bytes: u64,
    pub free_bytes: u64,
    pub cached_bytes: u64,
    /// プランナが使ってよいと判断した予算。
    pub budget_bytes: u64,
    /// 実際に計画に入ったバイト数。
    pub planned_bytes: u64,
}

/// tick の各段の所要時間。
///
/// 段ごとに分けるのは、遅くなったときにどこが原因かを推測せずに済ませるため。
/// 特に prefetch 段は I/O 待ちを含むので、他の段と混ぜると CPU コストの評価が
/// できなくなる。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TickTimings {
    pub scan: Duration,
    pub update: Duration,
    /// モデルの訓練。`dopredict` に関わらず毎 tick 走る。
    pub learn: Duration,
    pub predict: Duration,
    pub plan: Duration,
    pub prefetch: Duration,
    /// この status スナップショット自身の組み立て。`total` に含む。
    ///
    /// 以前は計測の外にあり、ここで 1 周期あたり約 17 秒かかっていたのが
    /// どこにも出なかった（`top_scored_maps` を参照）。
    pub status: Duration,
    pub total: Duration,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PrefetchView {
    /// 計画に入ったマップ数。
    pub planned_maps: usize,
    /// 実際に処理できたマップ数。
    pub issued_maps: usize,
    /// 計画に入ったバイト数。
    ///
    /// `total_bytes` とは「何の合計か」が分かりにくい。同じ値を意図的な名前で
    /// 持たせ、`planned_bytes >= fetched_bytes` の関係を目で追えるようにする。
    pub planned_bytes: u64,
    /// 計画に入ったバイト数（[`planned_bytes`](Self::planned_bytes) と同じ値）。
    ///
    /// 既存消費者（TUI・status ソケットの旧 client）との互換のため意味を変えずに
    /// 残してある。新規の読み手は `planned_bytes` を使うこと。
    pub total_bytes: u64,
    /// ページキャッシュに無くて実際に取りに行ったバイト数。
    pub fetched_bytes: u64,
    /// 既に常駐していたため省略したバイト数。
    ///
    /// これが `total_bytes` の大半を占めるなら、プランナは予算のほとんどを
    /// 「既に載っているもの」に割り当てている。予算は有限なので、その分だけ
    /// まだ冷たい有用なマップが計画から漏れていることになる。
    pub skipped_cached_bytes: u64,
    /// 既に常駐と分かっていて計画から外した候補の数。
    ///
    /// `planned_maps` が 0 でもここが大きいなら、温めるものが無いのではなく
    /// **もう全部温まっている**。この 2 つを区別できないと、正常な定常状態と
    /// 予測が働いていない状態が同じに見える。
    pub skipped_resident_maps: usize,
    /// 既に常駐と分かって計画から外したバイト数。
    ///
    /// 件数だけでは「予算のどれだけの相当額をスキップしたか」が分からない。
    /// recall の分子が計画ではなくページキャッシュ由来になるときの定量化にも
    /// 使う（温めていないが載っている、の量）。
    pub skipped_resident_bytes: u64,
    pub failures: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ScoredExe {
    pub path: String,
    pub score: f32,
    pub maps: usize,
    pub bytes: u64,
}

/// スコアの付いたマップ 1 件。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ScoredMap {
    pub path: String,
    pub score: f32,
    pub bytes: u64,
    /// この tick の計画に入ったか。
    ///
    /// スコアが高いのに入っていないなら、予算か常駐判定で外れている。
    pub planned: bool,
}

/// スナップショット生成への入力。
///
/// 引数を 10 個並べると呼び出し側で取り違えるので構造体にまとめる。参照だけを
/// 持つのでコピーは発生しない。
pub struct SnapshotInput<'a> {
    pub scan_id: u64,
    pub uptime: Duration,
    pub cycle: Duration,
    pub backend: &'a str,
    pub stores: &'a Stores,
    pub prediction: &'a Prediction,
    pub plan: &'a PrefetchPlan,
    pub report: &'a PrefetchReport,
    pub memstat: Option<MemStat>,
    pub timings: TickTimings,
    pub accuracy: AccuracyView,
    pub admission: Option<AdmissionPolicyStats>,
    pub sources: Vec<SourceStats>,
    pub predictor: Option<PredictorStatus>,
    /// 予測モデルが覚えている項目の数。数えられないなら `None`。
    pub model_entries: Option<usize>,
    pub new_exes: usize,
    pub new_maps: usize,
    pub gone_exes: usize,
    pub gone_maps: usize,
    pub unlearned_opens: usize,
    pub top_n: usize,
}

/// [`StatusSnapshot`] を組み立てる。副作用なし。
pub fn build_snapshot(input: SnapshotInput<'_>) -> StatusSnapshot {
    let SnapshotInput {
        scan_id,
        uptime,
        cycle,
        backend,
        stores,
        prediction,
        plan,
        report,
        memstat,
        timings,
        accuracy,
        admission,
        sources,
        predictor,
        model_entries,
        new_exes,
        new_maps,
        gone_exes,
        gone_maps,
        unlearned_opens,
        top_n,
    } = input;

    let counts = Counts {
        exes: stores.exes.iter().count(),
        maps: stores.maps.iter().count(),
        model_entries,
        active_exes: stores.active.exes().len(),
        scored_maps: prediction
            .map_scores
            .values()
            .filter(|score| **score > f16::ZERO)
            .count(),
        new_exes,
        new_maps,
        gone_exes,
        gone_maps,
        unlearned_opens,
    };

    let memory = memstat.map(|mem| MemoryView {
        // MemStat は KB。バイトへ戻す際に u64 の乗算で溢れないよう saturating。
        total_bytes: mem.total.saturating_mul(1024),
        available_bytes: mem.available.saturating_mul(1024),
        free_bytes: mem.free.saturating_mul(1024),
        cached_bytes: mem.cached.saturating_mul(1024),
        budget_bytes: plan.budget_bytes,
        planned_bytes: plan.total_bytes,
    });

    StatusSnapshot {
        schema_version: STATUS_SCHEMA_VERSION,
        app_version: env!("CARGO_PKG_VERSION").to_string(),
        scan_id,
        model_time: stores.model_time,
        uptime,
        cycle,
        backend: backend.to_string(),
        counts,
        memory,
        timings,
        prefetch: PrefetchView {
            planned_maps: plan.maps.len(),
            issued_maps: report.num_maps,
            planned_bytes: plan.total_bytes,
            total_bytes: report.total_bytes,
            fetched_bytes: report.fetched_bytes,
            skipped_cached_bytes: report.skipped_cached_bytes,
            skipped_resident_maps: plan.skipped_resident.len(),
            skipped_resident_bytes: skipped_resident_bytes(plan, stores),
            failures: report.failures.len(),
        },
        accuracy,
        top_exes: top_scored_exes(stores, prediction, top_n),
        top_maps: top_scored_maps(stores, prediction, plan, top_n),
        admission,
        sources,
        predictor,
    }
}

/// スコアの高い map を上位 `top_n` 件、計画に入ったかどうかと一緒に返す。
///
/// **全件は並べない。** 上位 `top_n` 件を選んでから、その中だけを並べる（O(n)）。
/// 以前は正のスコアを持つ map を全件、同点をパスで比べながら並べていた。再帰
/// grep で map が 600 万件に膨らんだとき、それらは同じ exe から導かれた同じ
/// スコアを持つので比較のほとんどがパス比較になり、tick の外で 1 周期あたり
/// 約 17 秒、1 コアを使い切った（実測: 同点 100 万件で 2.65 秒）。
///
/// 同点は `MapId` の順で決める。同点の並びが tick ごとに揺れると TUI の行が
/// ちらつくので順序は決定的でなければならないが、パスである必要はない。
fn top_scored_maps(
    stores: &Stores,
    prediction: &Prediction,
    plan: &PrefetchPlan,
    top_n: usize,
) -> Vec<ScoredMap> {
    let planned: rustc_hash::FxHashSet<MapId> = plan.maps.iter().copied().collect();
    let mut scored: Vec<(MapId, f32)> = prediction
        .map_scores
        .iter()
        .filter(|(_, score)| **score > f16::ZERO)
        .map(|(id, score)| (*id, score.to_f32()))
        .collect();
    // スコアの降順、同点は MapId の昇順。
    let rank = |a: &(MapId, f32), b: &(MapId, f32)| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0));
    if top_n == 0 {
        return Vec::new();
    }
    if scored.len() > top_n {
        scored.select_nth_unstable_by(top_n - 1, rank);
        scored.truncate(top_n);
    }
    scored.sort_unstable_by(rank);
    scored
        .into_iter()
        .filter_map(|(id, score)| {
            let map = stores.maps.get(id)?;
            Some(ScoredMap {
                path: map.path.to_string_lossy().into_owned(),
                score,
                bytes: map.length,
                planned: planned.contains(&id),
            })
        })
        .collect()
}

/// 予測スコアの高い順に exe を並べ、上位 `top_n` 件を返す。
///
/// スコアが同点のときはパスで決める。同点の並びが tick ごとに揺れると TUI の行が
/// ちらついて読めなくなるため、順序は決定的でなければならない。exe は map より
/// 桁違いに少ないので、全件を並べてよい。
fn top_scored_exes(stores: &Stores, prediction: &Prediction, top_n: usize) -> Vec<ScoredExe> {
    if top_n == 0 {
        return Vec::new();
    }

    let mut scored: Vec<(&crate::domain::ExeKey, f16, usize, u64)> = prediction
        .exe_scores
        .iter()
        .filter(|(_, score)| **score > f16::ZERO)
        .filter_map(|(exe_id, score)| {
            let exe = stores.exes.get(*exe_id)?;
            let (maps, bytes) = exe_map_footprint(stores, *exe_id);
            Some((&exe.key, *score, maps, bytes))
        })
        .collect();

    scored.sort_unstable_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    scored.truncate(top_n);

    scored
        .into_iter()
        .map(|(key, score, maps, bytes)| ScoredExe {
            path: key.path().to_string_lossy().into_owned(),
            score: score.to_f32(),
            maps,
            bytes,
        })
        .collect()
}

fn exe_map_footprint(stores: &Stores, exe_id: crate::domain::ExeId) -> (usize, u64) {
    let mut count = 0usize;
    let mut bytes = 0u64;
    for map_id in stores.exe_maps.maps_for_exe(exe_id) {
        if let Some(map) = stores.maps.get(map_id) {
            count += 1;
            bytes = bytes.saturating_add(map.length);
        }
    }
    (count, bytes)
}

/// 計画に含まれるマップのパス集合。精度計測へ渡す用。
pub fn planned_paths(plan: &PrefetchPlan, stores: &Stores) -> Vec<std::sync::Arc<std::path::Path>> {
    let mut paths = Vec::with_capacity(plan.maps.len());
    for map_id in &plan.maps {
        if let Some(map) = stores.maps.get(*map_id) {
            paths.push(map.path.clone());
        }
    }
    paths
}

/// 計画に含まれるマップの (パス, 計画バイト, 実読みちバイト)。無駄バイト計測へ渡す用。
///
/// 実読みちは [`PrefetchReport::fetched_per_path`] から取る。計画長さだけで埋めると、
/// 「計画したが `mincore` でスキップされた」分が実 I/O として数えられ、無駄バイトが
/// 実測の 3 桁になる（実測: 名目 wasted 31.16 GB / 実 disk read 7.2 MiB）。
///
/// 同じファイルの別セグメントが複数計画に入ることがある。実行器の実読みちは
/// **パス単位**の合算なので、セグメントごとに同じ値を載せると二重計上になる。
/// パスごとに最初の 1 件へだけ実読みちを付ける。
pub fn planned_records(
    plan: &PrefetchPlan,
    stores: &Stores,
    report: &PrefetchReport,
) -> Vec<PrefetchRecord> {
    let mut out = Vec::with_capacity(plan.maps.len());
    let mut claimed: rustc_hash::FxHashSet<std::sync::Arc<std::path::Path>> =
        rustc_hash::FxHashSet::default();
    for map_id in &plan.maps {
        let Some(map) = stores.maps.get(*map_id) else {
            continue;
        };
        let fetched_bytes = if claimed.insert(map.path.clone()) {
            report.fetched_per_path.get(&map.path).copied().unwrap_or(0)
        } else {
            0
        };
        out.push(PrefetchRecord {
            path: map.path.clone(),
            planned_bytes: map.length,
            fetched_bytes,
        });
    }
    out
}

/// 常駐と分かって計画から外したマップのバイト数の合計。
///
/// プランナは常駐を確認済みのマップを計画から外す（正しい最適化）。その規模は
/// 件数だけでは測れない。スコア上位の libc 等が軒並みここへ回る状態は、
/// recall の分子の多くが「温めていないが既に載っていた」であることを意味する。
fn skipped_resident_bytes(plan: &PrefetchPlan, stores: &Stores) -> u64 {
    plan.skipped_resident
        .iter()
        .filter_map(|id| stores.maps.get(*id))
        .map(|map| map.length)
        .fold(0u64, |sum, length| sum.saturating_add(length))
}

/// 常駐と分かって計画から外したマップのパス。
///
/// 精度計測が「温め損ねた」と「温める必要が無かった」を区別するために要る。
pub fn resident_paths(
    plan: &PrefetchPlan,
    stores: &Stores,
) -> Vec<std::sync::Arc<std::path::Path>> {
    plan.skipped_resident
        .iter()
        .filter_map(|id| stores.maps.get(*id).map(|map| map.path.clone()))
        .collect()
}

/// 計画に含まれる `MapId` をそのまま返す（テスト用の補助）。
pub fn planned_ids(plan: &PrefetchPlan) -> &[MapId] {
    &plan.maps
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{ExeKey, MapSegment};

    fn stores_with(exes: &[(&str, &[(&str, u64)])]) -> Stores {
        let mut stores = Stores::default();
        for (exe_path, maps) in exes {
            let exe_id = stores.ensure_exe(ExeKey::new(*exe_path));
            for (map_path, len) in *maps {
                let map_id = stores.ensure_map(MapSegment::new(*map_path, 0, *len, 0));
                stores.attach_map(exe_id, map_id);
            }
        }
        stores
    }

    fn base_input<'a>(
        stores: &'a Stores,
        prediction: &'a Prediction,
        plan: &'a PrefetchPlan,
        report: &'a PrefetchReport,
    ) -> SnapshotInput<'a> {
        SnapshotInput {
            scan_id: 7,
            uptime: Duration::from_secs(120),
            cycle: Duration::from_secs(20),
            backend: "readahead",
            stores,
            prediction,
            plan,
            report,
            memstat: None,
            timings: TickTimings::default(),
            accuracy: AccuracyView::default(),
            admission: None,
            sources: Vec::new(),
            predictor: None,
            model_entries: Some(0),
            new_exes: 0,
            new_maps: 0,
            gone_exes: 0,
            gone_maps: 0,
            unlearned_opens: 0,
            top_n: DEFAULT_TOP_N,
        }
    }

    #[test]
    fn counts_reflect_stores() {
        let stores = stores_with(&[
            ("/usr/bin/a", &[("/lib/a1.so", 100), ("/lib/a2.so", 200)]),
            ("/usr/bin/b", &[("/lib/b1.so", 300)]),
        ]);
        let prediction = Prediction::default();
        let plan = PrefetchPlan {
            maps: Vec::new(),
            total_bytes: 0,
            budget_bytes: 0,
            skipped_resident: Vec::new(),
        };
        let report = PrefetchReport::default();

        let snap = build_snapshot(base_input(&stores, &prediction, &plan, &report));

        assert_eq!(snap.counts.exes, 2);
        assert_eq!(snap.counts.maps, 3);
        assert_eq!(snap.schema_version, STATUS_SCHEMA_VERSION);
        assert_eq!(snap.scan_id, 7);
    }

    #[test]
    fn memory_view_converts_kb_to_bytes() {
        let stores = Stores::default();
        let prediction = Prediction::default();
        let plan = PrefetchPlan {
            maps: Vec::new(),
            total_bytes: 4096,
            budget_bytes: 8192,
            skipped_resident: Vec::new(),
        };
        let report = PrefetchReport::default();

        let mut input = base_input(&stores, &prediction, &plan, &report);
        input.memstat = Some(MemStat {
            total: 1024,
            available: 512,
            free: 256,
            cached: 128,
            pagein: 0,
            pageout: 0,
        });

        let snap = build_snapshot(input);
        let mem = snap.memory.expect("memstat provided");
        assert_eq!(mem.total_bytes, 1024 * 1024);
        assert_eq!(mem.available_bytes, 512 * 1024);
        assert_eq!(mem.budget_bytes, 8192);
        assert_eq!(mem.planned_bytes, 4096);
    }

    #[test]
    fn top_exes_sorted_by_score_then_path() {
        let stores = stores_with(&[
            ("/usr/bin/low", &[("/lib/l.so", 10)]),
            ("/usr/bin/high", &[("/lib/h1.so", 20), ("/lib/h2.so", 30)]),
            ("/usr/bin/aaa_tie", &[("/lib/t1.so", 40)]),
            ("/usr/bin/zzz_tie", &[("/lib/t2.so", 50)]),
        ]);

        let mut prediction = Prediction::default();
        for (id, exe) in stores.exes.iter() {
            let score = match exe.key.path().to_str().unwrap() {
                "/usr/bin/high" => 0.9,
                "/usr/bin/low" => 0.1,
                _ => 0.5, // 同点の 2 件
            };
            prediction.exe_scores.insert(id, f16::from_f32(score));
        }

        let plan = PrefetchPlan {
            maps: Vec::new(),
            total_bytes: 0,
            budget_bytes: 0,
            skipped_resident: Vec::new(),
        };
        let report = PrefetchReport::default();
        let snap = build_snapshot(base_input(&stores, &prediction, &plan, &report));

        let paths: Vec<&str> = snap.top_exes.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(
            paths,
            vec![
                "/usr/bin/high",
                "/usr/bin/aaa_tie",
                "/usr/bin/zzz_tie",
                "/usr/bin/low",
            ],
            "同点はパス昇順で決定的に並ぶこと"
        );

        let high = &snap.top_exes[0];
        assert_eq!(high.maps, 2);
        assert_eq!(high.bytes, 50);
    }

    #[test]
    fn top_exes_respects_top_n_and_skips_zero_scores() {
        let stores = stores_with(&[
            ("/usr/bin/a", &[("/lib/a.so", 1)]),
            ("/usr/bin/b", &[("/lib/b.so", 1)]),
            ("/usr/bin/zero", &[("/lib/z.so", 1)]),
        ]);

        let mut prediction = Prediction::default();
        for (id, exe) in stores.exes.iter() {
            let score = if exe.key.path().ends_with("zero") {
                0.0
            } else {
                0.5
            };
            prediction.exe_scores.insert(id, f16::from_f32(score));
        }

        let plan = PrefetchPlan {
            maps: Vec::new(),
            total_bytes: 0,
            budget_bytes: 0,
            skipped_resident: Vec::new(),
        };
        let report = PrefetchReport::default();

        let mut input = base_input(&stores, &prediction, &plan, &report);
        input.top_n = 1;
        let snap = build_snapshot(input);
        assert_eq!(snap.top_exes.len(), 1);

        let mut input = base_input(&stores, &prediction, &plan, &report);
        input.top_n = 10;
        let snap = build_snapshot(input);
        assert_eq!(
            snap.top_exes.len(),
            2,
            "score 0 の exe は候補ではないので載せない"
        );

        let mut input = base_input(&stores, &prediction, &plan, &report);
        input.top_n = 0;
        let snap = build_snapshot(input);
        assert!(snap.top_exes.is_empty());
    }

    #[test]
    fn snapshot_roundtrips_through_json() {
        let stores = stores_with(&[("/usr/bin/a", &[("/lib/a.so", 128)])]);
        let prediction = Prediction::default();
        let plan = PrefetchPlan {
            maps: Vec::new(),
            total_bytes: 0,
            budget_bytes: 0,
            skipped_resident: Vec::new(),
        };
        let report = PrefetchReport::default();
        let snap = build_snapshot(base_input(&stores, &prediction, &plan, &report));

        // status ソケットは NDJSON なので、往復して等しくなることが前提。
        let line = serde_json::to_string(&snap).expect("serialize");
        assert!(!line.contains('\n'), "NDJSON の 1 行に改行が混ざらないこと");
        let back: StatusSnapshot = serde_json::from_str(&line).expect("deserialize");
        assert_eq!(snap, back);
    }
}

#[cfg(test)]
mod scored_map_tests {
    use super::*;
    use crate::domain::{ExeKey, MapSegment};

    /// スコアの高い map が、計画に入ったかどうかと一緒に出ること。
    ///
    /// これが無いと「温め損ねているのは候補に入っていないからか、予算で
    /// 切られたからか」が区別できない。実際、取りこぼし上位が `libc.so.6` に
    /// なったとき、候補に入っていないのか計画から漏れたのかを判断する手段が
    /// 無かった。
    #[test]
    fn top_maps_show_whether_each_one_made_the_plan() {
        let mut stores = Stores::default();
        let exe = stores.ensure_exe(ExeKey::new("/usr/bin/app"));
        let hot = stores.ensure_map(MapSegment::new("/lib/hot.so", 0, 4096, 0));
        let cold = stores.ensure_map(MapSegment::new("/lib/cold.so", 0, 8192, 0));
        stores.attach_map(exe, hot);
        stores.attach_map(exe, cold);

        let mut prediction = Prediction::default();
        prediction.map_scores.insert(hot, f16::from_f32(0.9));
        prediction.map_scores.insert(cold, f16::from_f32(0.1));

        // 予算で hot だけが計画に入った状況。
        let plan = PrefetchPlan {
            maps: vec![hot],
            total_bytes: 4096,
            budget_bytes: 4096,
            skipped_resident: Vec::new(),
        };

        let top = top_scored_maps(&stores, &prediction, &plan, 10);
        assert_eq!(top.len(), 2, "スコアが正の map はすべて出る");
        assert_eq!(top[0].path, "/lib/hot.so", "スコアの降順");
        assert!(top[0].planned, "計画に入ったものは planned");
        assert_eq!(top[1].path, "/lib/cold.so");
        assert!(!top[1].planned, "計画から漏れたものは planned でない");
        assert_eq!(top[1].bytes, 8192);
    }

    /// スコア 0 の map は出さない。候補ですらないものを並べても読めない。
    #[test]
    fn top_maps_select_the_best_without_sorting_everything_and_break_ties_by_id() {
        // 上位だけを選ぶ。同点（同じ exe から導かれた map はみな同じスコア）は
        // MapId の順で決め、毎回同じ並びになること。
        let mut stores = Stores::default();
        let exe = stores.ensure_exe(ExeKey::new("/usr/bin/grep"));
        let mut prediction = Prediction::default();
        let mut tied = Vec::new();
        for i in 0..1000 {
            let id = stores.ensure_map(MapSegment::new(format!("/data/f{i:04}"), 0, 4096, 0));
            stores.attach_map(exe, id);
            prediction.map_scores.insert(id, f16::from_f32(0.25));
            tied.push(id);
        }
        let best = stores.ensure_map(MapSegment::new("/lib/best.so", 0, 4096, 0));
        stores.attach_map(exe, best);
        prediction.map_scores.insert(best, f16::from_f32(0.9));

        let top = top_scored_maps(&stores, &prediction, &PrefetchPlan::empty(), 3);
        tied.sort();
        let expected: Vec<String> = std::iter::once("/lib/best.so".to_string())
            .chain(
                tied[..2]
                    .iter()
                    .map(|id| stores.maps.get(*id).unwrap().path.display().to_string()),
            )
            .collect();
        let got: Vec<String> = top.iter().map(|m| m.path.clone()).collect();
        assert_eq!(got, expected);
        assert_eq!(
            top_scored_maps(&stores, &prediction, &PrefetchPlan::empty(), 3)
                .iter()
                .map(|m| m.path.clone())
                .collect::<Vec<_>>(),
            got,
            "毎回同じ並び"
        );
        assert!(top_scored_maps(&stores, &prediction, &PrefetchPlan::empty(), 0).is_empty());
    }

    #[test]
    fn maps_scoring_zero_are_left_out() {
        let mut stores = Stores::default();
        let exe = stores.ensure_exe(ExeKey::new("/usr/bin/app"));
        let map = stores.ensure_map(MapSegment::new("/lib/x.so", 0, 4096, 0));
        stores.attach_map(exe, map);

        let mut prediction = Prediction::default();
        prediction.map_scores.insert(map, f16::ZERO);

        assert!(top_scored_maps(&stores, &prediction, &PrefetchPlan::empty(), 10).is_empty());
    }

    /// 常駐と分かって外した数が出ること。
    ///
    /// `planned_maps` が 0 でもここが大きいなら、温めるものが無いのではなく
    /// もう全部温まっている。区別できないと、正常な定常状態と予測が働いて
    /// いない状態が同じに見える。
    #[test]
    fn the_view_reports_how_many_candidates_were_already_warm() {
        let mut stores = Stores::default();
        let exe = stores.ensure_exe(ExeKey::new("/usr/bin/app"));
        let warm = stores.ensure_map(MapSegment::new("/lib/warm.so", 0, 4096, 0));
        stores.attach_map(exe, warm);

        let prediction = Prediction::default();
        let plan = PrefetchPlan {
            maps: Vec::new(),
            total_bytes: 0,
            budget_bytes: 1024,
            skipped_resident: vec![warm],
        };
        let report = PrefetchReport::default();
        let snap = build_snapshot(SnapshotInput {
            scan_id: 1,
            uptime: std::time::Duration::from_secs(1),
            cycle: std::time::Duration::from_secs(20),
            backend: "readahead",
            stores: &stores,
            prediction: &prediction,
            plan: &plan,
            report: &report,
            memstat: None,
            timings: TickTimings::default(),
            accuracy: AccuracyView::default(),
            admission: None,
            sources: Vec::new(),
            predictor: None,
            model_entries: Some(0),
            new_exes: 0,
            new_maps: 0,
            gone_exes: 0,
            gone_maps: 0,
            unlearned_opens: 0,
            top_n: DEFAULT_TOP_N,
        });

        assert_eq!(snap.prefetch.planned_maps, 0);
        assert_eq!(snap.prefetch.skipped_resident_maps, 1);
    }
}

#[cfg(test)]
mod metric_compat_tests {
    use super::*;
    use crate::domain::{ExeKey, MapSegment};
    use serde_json::Value;

    fn arc_path(path: &str) -> std::sync::Arc<std::path::Path> {
        std::sync::Arc::from(std::path::Path::new(path))
    }

    fn stores_with_maps(maps: &[(&str, u64)]) -> Stores {
        let mut stores = Stores::default();
        let exe = stores.ensure_exe(ExeKey::new("/usr/bin/app"));
        for (path, len) in maps {
            let map_id = stores.ensure_map(MapSegment::new(*path, 0, *len, 0));
            stores.attach_map(exe, map_id);
        }
        stores
    }

    fn ids(stores: &Stores, paths: &[&str]) -> Vec<MapId> {
        paths
            .iter()
            .filter_map(|path| {
                stores
                    .maps
                    .iter()
                    .find(|(_, map)| map.path.as_ref() == std::path::Path::new(*path))
                    .map(|(id, _)| id)
            })
            .collect()
    }

    /// 計画長と実読みちは別物として渡す。
    ///
    /// 実行器は `mincore` で載っているページを飛ばすので、計画 1 GiB に対して
    /// 実読みちは 0 に近い。計画長だけを渡していた旧版は、読んでいない分を
    /// 「読んだのに使わなかった」と数えた（実測: 名目 31.16 GB / 実 read 7.2 MiB）。
    #[test]
    fn planned_records_carry_planned_and_fetched_separately() {
        let stores = stores_with_maps(&[("/lib/cold.so", 4096), ("/lib/warm.so", 8192)]);
        let ids = ids(&stores, &["/lib/cold.so", "/lib/warm.so"]);
        let plan = PrefetchPlan {
            maps: ids.clone(),
            total_bytes: 12288,
            budget_bytes: 1 << 20,
            skipped_resident: Vec::new(),
        };
        let report = PrefetchReport {
            num_maps: 2,
            total_bytes: 12288,
            fetched_bytes: 4096,
            skipped_cached_bytes: 8192,
            fully_resident: Vec::new(),
            failures: Vec::new(),
            fetched_per_path: [(arc_path("/lib/cold.so"), 4096)].into_iter().collect(),
        };

        let records = planned_records(&plan, &stores, &report);
        assert_eq!(records.len(), 2);
        let cold = records
            .iter()
            .find(|r| r.path.to_str() == Some("/lib/cold.so"))
            .expect("cold");
        let warm = records
            .iter()
            .find(|r| r.path.to_str() == Some("/lib/warm.so"))
            .expect("warm");
        assert_eq!((cold.planned_bytes, cold.fetched_bytes), (4096, 4096));
        assert_eq!(
            (warm.planned_bytes, warm.fetched_bytes),
            (8192, 0),
            "常駐スキップ分は実読みちに載らない"
        );
    }

    /// 同じファイルの別セグメントで実読みちを二重計上しない。
    ///
    /// 実行器の実読みちは **パス単位**の合算。セグメントごとに同じ値を載せると、
    /// 精度計測がパス単位で合算したときに 2 倍になる。
    #[test]
    fn two_segments_of_one_file_do_not_double_count_reads() {
        let mut stores = Stores::default();
        let exe = stores.ensure_exe(ExeKey::new("/usr/bin/app"));
        let first = stores.ensure_map(MapSegment::new("/lib/two.so", 0, 1000, 0));
        let second = stores.ensure_map(MapSegment::new("/lib/two.so", 4096, 2000, 0));
        stores.attach_map(exe, first);
        stores.attach_map(exe, second);

        let plan = PrefetchPlan {
            maps: vec![first, second],
            total_bytes: 3000,
            budget_bytes: 1 << 20,
            skipped_resident: Vec::new(),
        };
        let report = PrefetchReport {
            num_maps: 2,
            total_bytes: 3000,
            fetched_bytes: 1500,
            skipped_cached_bytes: 1500,
            fully_resident: Vec::new(),
            failures: Vec::new(),
            fetched_per_path: [(arc_path("/lib/two.so"), 1500)].into_iter().collect(),
        };

        let records = planned_records(&plan, &stores, &report);
        let total_fetched: u64 = records.iter().map(|r| r.fetched_bytes).sum();
        let total_planned: u64 = records.iter().map(|r| r.planned_bytes).sum();
        assert_eq!(total_planned, 3000, "計画長はセグメント分の合計");
        assert_eq!(total_fetched, 1500, "実読みちは 1 回だけ");
    }

    /// 旧 client が新フィールド追加で壊れないこと。
    ///
    /// status ソケットは版違いの `preload-ng top` からも見える。フィールドを
    /// **追加しただけ**で旧 JSON が読めなくなると、デーモンだけ先に更新した瞬間に
    /// 古い TUI が沈む。`#[serde(default)]` が効いていることを実データで確かめる。
    #[test]
    fn a_snapshot_without_the_new_fields_still_parses() {
        let stores = stores_with_maps(&[("/lib/a.so", 4096)]);
        let prediction = Prediction::default();
        let plan = PrefetchPlan::empty();
        let report = PrefetchReport::default();
        let snapshot = build_snapshot(SnapshotInput {
            scan_id: 3,
            uptime: Duration::from_secs(60),
            cycle: Duration::from_secs(20),
            backend: "readahead",
            stores: &stores,
            prediction: &prediction,
            plan: &plan,
            report: &report,
            memstat: None,
            timings: TickTimings::default(),
            // 旧デーモンが実際に送っていた値（計画長ベースの無駄 31.16 GB）。
            accuracy: AccuracyView {
                available: true,
                recall: 0.347,
                wasted_bytes: 31_157_369_595,
                ..AccuracyView::default()
            },
            admission: None,
            sources: Vec::new(),
            predictor: None,
            model_entries: Some(0),
            new_exes: 0,
            new_maps: 0,
            gone_exes: 0,
            gone_maps: 0,
            unlearned_opens: 0,
            top_n: DEFAULT_TOP_N,
        });

        let mut wire = serde_json::to_value(&snapshot).expect("serialize");
        // 追加したフィールドを JSON から消す = 旧デーモンの出す JSON。
        for key in [
            "fetched_bytes",
            "wasted_fetched_bytes",
            "planned_bytes",
            "window_ticks",
        ] {
            wire["accuracy"]
                .as_object_mut()
                .expect("accuracy object")
                .remove(key);
        }
        wire["prefetch"]
            .as_object_mut()
            .expect("prefetch object")
            .remove("planned_bytes");
        // 将来足される未知フィールドも無視されること。
        wire["accuracy"]["a_field_from_the_future"] = Value::from(7);

        let back: StatusSnapshot = serde_json::from_value(wire).expect("旧 JSON が読めること");
        assert_eq!(back.accuracy.recall, 0.347, "旧フィールドはそのまま残る");
        assert_eq!(back.accuracy.wasted_bytes, 31_157_369_595);
        assert_eq!(back.accuracy.fetched_bytes, 0, "無いフィールドは既定値");
        assert_eq!(back.accuracy.wasted_fetched_bytes, 0);
        assert_eq!(back.accuracy.window_ticks, 0);
        assert_eq!(back.prefetch.planned_bytes, 0);
        assert_eq!(back.schema_version, STATUS_SCHEMA_VERSION);
    }

    /// `planned_bytes` は `total_bytes` と同じ値（命名のための別名）。
    #[test]
    fn prefetch_view_names_the_planned_bytes() {
        let stores = Stores::default();
        let prediction = Prediction::default();
        let plan = PrefetchPlan {
            maps: Vec::new(),
            total_bytes: 9000,
            budget_bytes: 10000,
            skipped_resident: Vec::new(),
        };
        let report = PrefetchReport {
            num_maps: 0,
            total_bytes: 9000,
            fetched_bytes: 1000,
            skipped_cached_bytes: 8000,
            fully_resident: Vec::new(),
            failures: Vec::new(),
            fetched_per_path: Default::default(),
        };
        let snapshot = build_snapshot(SnapshotInput {
            scan_id: 1,
            uptime: Duration::from_secs(1),
            cycle: Duration::from_secs(20),
            backend: "readahead",
            stores: &stores,
            prediction: &prediction,
            plan: &plan,
            report: &report,
            memstat: None,
            timings: TickTimings::default(),
            accuracy: AccuracyView::default(),
            admission: None,
            sources: Vec::new(),
            predictor: None,
            model_entries: Some(0),
            new_exes: 0,
            new_maps: 0,
            gone_exes: 0,
            gone_maps: 0,
            unlearned_opens: 0,
            top_n: DEFAULT_TOP_N,
        });
        assert_eq!(snapshot.prefetch.planned_bytes, 9000);
        assert_eq!(
            snapshot.prefetch.planned_bytes, snapshot.prefetch.total_bytes,
            "同じ値を別名で持つ"
        );
    }
}
