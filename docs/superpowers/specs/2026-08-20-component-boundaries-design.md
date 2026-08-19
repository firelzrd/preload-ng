# 内部境界の是正 — 情報源の合成と取得戦略の分離

Date: 2026-08-20
Status: Accepted
Related: `docs/superpowers/specs/2026-08-19-observability-tui-bench-design.md`

## 位置づけ

プラグイン API（外部プロセスによる監視・予測の差し替え、および静的な prefetch
バックエンド追加）へ向けた 4 分割のうちの **#1**。以降の前提工事にあたる。

| # | 内容 | 依存 |
|---|---|---|
| **1** | **内部境界の是正**（本書） | — |
| 2 | 静的プラグイン（prefetch レジストリ） | 1 |
| 3 | プロセス外プラグイン（監視） | 1 |
| 4 | プロセス外プラグイン（予測） | 1, 3 |

本書は外部 API を一切公開しない。既存の振る舞いを保ったまま、部品の境界を
正しい位置へ動かすことだけを扱う。それ自体で 3 つの具体的な利得がある
（fanotify 単独運転、重複の解消、open 回数の削減）ので、#2 以降へ進まなくても
単独で成立する。

## 検証済みの事実

すべて本リポジトリの現行コード（`dd3deec`）で確認済み。

1. `ProcfsScanner` は `fanotify: Option<Arc<FanotifyWatcher>>` を保持する
   （`procfs_scanner.rs:36`）。名前は procfs だが fanotify を抱えている。構成の
   選択肢は「procfs のみ」と「procfs + fanotify」の 2 つしかなく、fanotify 単独も、
   第 3 の情報源の追加も、この構造体を編集せずにはできない。
2. `Scanner` trait は `fanotify_stats() -> Option<FanotifyStats>` を持つ
   （`observation/mod.rs:28`）。汎用のはずの trait に特定実装の名前が入っている。
   `StatusSnapshot.fanotify` も同様（`status.rs`）。
3. **情報源の読み取り失敗はデーモンを終了させる。** `ProcfsScanner::scan` の
   `procfs::process::all_processes()?` が `Err` を返すと `Scanner::scan` が `Err` を
   返し、`PreloadEngine::tick()` の `?` を経て `run_until` が `Err` で抜け、
   `main` が終了する。一過性の procfs 読み取り失敗で常駐が落ちる。
4. `prefetcher.rs` は 832 行。`execute_concurrent`（672 行〜）と
   `execute_concurrent_whole`（589 行〜）は、クロージャが自前で mincore するか
   どうかだけが違い、タスク展開・並行制御・レポート組み立て・`fully_resident`
   収集は同じものが 2 回書かれている。
5. **同一ファイルを複数回 open している。** `execute_concurrent` は
   `uncached_ranges()` の中で 1 回 open し（`prefetcher.rs:481`）、その後
   未常駐レンジごとに `do_readahead` / `readahead` が再度 open する
   （`prefetcher.rs:186`, `:270`）。レンジ N 本のファイルで N+1 回。
6. `ReadPrefetcher::readahead` は `file.seek()` してから `read()` する
   （`prefetcher.rs:190`）。位置指定読み（`read_at`）を使えば seek は不要。
7. `ObservationSource` という名前は既に enum が使用中
   （`observation/event.rs`、`MapSeen` の出所タグ。値は `ProcMaps` / `FileOpen`）。
8. 現行テストは 226 件。本書の変更はすべて内部構造の移動なので、既存テストが
   そのまま回帰検出器になる。

## 目的

- 情報源（procfs / fanotify / 将来のプラグイン）を対等に並べ、任意の組み合わせで
  運転できるようにする。
- 情報源 1 つの失敗でデーモンが落ちないようにする（事実 3）。
- prefetch の取得戦略（syscall 本体）と実行機構（並行制御・mincore・集計）を分離し、
  重複を解消する（事実 4）。
- 上記の副産物として open 回数を削減する（事実 5）。

## 非スコープ

- 外部プロセスとの通信、プラグインの起動・監督。#3 と #4 で扱う。
- 静的プラグインのレジストリと設定からの名前解決。#2 で扱う。
- 新しい情報源・新しい取得戦略の追加。本書は既存の 2 情報源・3 戦略を移すだけ。
- 予測器とプランナの分解。現時点で実装が 1 つずつしかなく、入れるものが決まって
  いない段階で継ぎ目を増やすのは投機的な一般化になる。

## 設計

### 命名

事実 7 の衝突を解く。

| 対象 | 変更前 | 変更後 | 理由 |
|---|---|---|---|
| 出所を表す enum | `ObservationSource` | `ObservationOrigin` | イベントが「どこから来たか」を表す標識 |
| `MapSeen` のフィールド | `source` | `origin` | 同上 |
| 情報源の trait | （なし） | `ObservationSource` | イベントを生む**部品** |

部品は source、標識は origin と役割で語を分ける。enum は前日に追加したもので
利用箇所が少なく、移行の負担は小さい。

### 情報源の合成

```rust
pub trait ObservationSource: Send + Sync {
    /// この情報源が観測したイベントを返す。
    ///
    /// `ObsBegin` / `ObsEnd` / `MemStat` は含めない。枠は合成側が付ける。
    fn collect(&mut self, time: u64, scan_id: u64) -> Result<Vec<ObservationEvent>, Error>;

    /// 診断用の名前。ログと `StatusSnapshot` に出る。
    fn name(&self) -> &str;

    /// 取りこぼしなどの統計。
    fn stats(&self) -> Option<SourceStats> {
        None
    }
}
```

実装は 2 つ。

- `ProcfsSource` — `/proc` を走査し `ExeSeen` と `MapSeen{origin: ProcMaps}` を出す。
  現行 `ProcfsScanner` から fanotify と枠付けと memstat を取り除いた残り。
  差分走査のキャッシュ（`CachedProcess` / `map_rescan_interval`）はここに残る。
- `FanotifySource` — `FanotifyWatcher` を包み、`drain()` の結果を返す。

合成は `CompositeScanner`。

```rust
pub struct CompositeScanner {
    sources: Vec<Box<dyn ObservationSource>>,
}

impl Scanner for CompositeScanner {
    fn scan(&mut self, time: u64, scan_id: u64) -> Result<Observation, Error> {
        // ObsBegin → 各 source を登録順に → MemStat → ObsEnd
    }
}
```

イベントの順序は登録順で決定的にする。順序が揺れるとモデル更新の結果が
再現しなくなり、テストが書けない。

#### MemStat は差し替え対象にしない

`CompositeScanner` が自身で `/proc/meminfo` から読み、常に 1 回だけ出す。

情報源として扱わない理由は 2 つある。第一に、これは「プロセスが何をしたか」では
なく「今どれだけメモリがあるか」という別種の問い。第二に、これが無いと
`GreedyPrefetchPlanner` が予算を算出できず計画が空になる（`engine.rs` の
`memstat` が `None` のとき `PrefetchPlan::empty()`）。情報源にすると、
fanotify 単独構成にした瞬間に prefetch が停止する。前提条件は差し替え可能な
部品ではない。

#### 失敗の隔離

`collect` が `Err` を返しても他の情報源は動かす。失敗は
`ScanWarning::SourceFailed { source, reason }` として `ObsEnd` に載せ、tick 自体は
成功させる。

これは事実 3 の修正でもある。現状は一過性の procfs 読み取り失敗でデーモンが
終了する。1 つの情報源が落ちても観測が縮むだけで、prefetch を止める理由には
ならない。

同じ警告が毎 tick 出てログを埋めないよう、`CompositeScanner` は情報源ごとに
連続失敗回数を持ち、1 回目は `warn!`、以降は `debug!` に落とす。復帰したら
`info!` で 1 回報告する（`fanotify/marks.rs` の `enumerate_failures` と同じ方式）。

#### 統計の一般化

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceStats {
    pub name: String,
    /// 直近の tick で出したイベント数。
    pub events_emitted: u64,
    /// 取りこぼした数。fanotify のキュー溢れ、将来はプラグインの切断など。
    pub events_dropped: u64,
    /// 情報源固有の値。fanotify なら marked_mounts など。
    pub detail: BTreeMap<String, u64>,
}
```

`Scanner::fanotify_stats()` を `Scanner::source_stats() -> Vec<SourceStats>` に、
`StatusSnapshot.fanotify: Option<FanotifyStats>` を
`StatusSnapshot.sources: Vec<SourceStats>` に置き換える。

`events_dropped` を第一級のフィールドにするのは、取りこぼしが観測の穴であり、
精度メトリクスの分母が欠けていることを意味するため。情報源が何であれ同じ意味を
持つ。一方 `marked_mounts` のような固有の値は `detail` に置き、汎用の型に特定
実装の語彙を持ち込まない。

TUI の model 行はこれを反復して出す（例:
`procfs 1247  fanotify 3183 (drop 5, mounts 10)`）。**#3 でプラグイン情報源を
足したとき、TUI 側の変更なしに現れる。**

### 取得戦略の分離

```rust
pub trait FetchStrategy: Send + Sync + 'static {
    /// `file` の `[offset, offset+length)` をページキャッシュへ載せ、
    /// 実際に取りに行ったバイト数を返す。
    fn fetch(&self, file: &File, offset: i64, length: i64) -> io::Result<u64>;

    fn name(&self) -> &'static str;

    /// mincore による未常駐レンジの絞り込みを実行器に任せるか。
    ///
    /// `madvise` は自前の mmap の中で mincore を済ませられるので `false` を返す。
    /// `true` にすると mmap が二重になる。
    fn wants_uncached_ranges(&self) -> bool {
        true
    }
}
```

実行器は 1 つ。

```rust
pub struct ConcurrentPrefetcher<S: FetchStrategy> {
    strategy: S,
    concurrency: usize,
}
```

`ConcurrentPrefetcher` が持つ責務:

1. 計画から `(MapId, MapKey, path, offset, length)` を展開する
2. ファイルを **1 回だけ** open する（事実 5 の修正）
3. `wants_uncached_ranges()` が真なら `uncached_ranges` で絞り、レンジごとに
   `fetch` を呼ぶ。偽なら範囲全体で 1 回呼び、戻り値のバイト数を信じる
4. `spawn_blocking` + `buffer_unordered(concurrency)` で回す
5. `PrefetchReport` を組み立てる（`fetched_bytes` / `skipped_cached_bytes` /
   `fully_resident` / `failures`）

戦略側に残るのは syscall 本体だけになる。

- `ReadaheadStrategy` — `libc::readahead` を readahead 窓で刻む
- `MadviseStrategy` — mmap + mincore + `madvise(WILLNEED)`（融合版）
- `ReadStrategy` — `posix_fadvise(SEQUENTIAL)` + 位置指定読み

`uncached_ranges` も `&File` を受け取る形に変え、自前の open をやめる。

#### open 回数

事実 5 のとおり、現状は未常駐レンジ N 本のファイルに対し N+1 回 open している。
`&File` を渡す形にすると 1 回になる。`O_NOATIME` 付きの open は約 2 マイクロ秒
なので、6448 マップ・大半が 1 レンジの実測条件では 1 tick あたり十数ミリ秒の
削減にあたる。大きくはないが、重複解消に伴って無料で付いてくる。

#### `read_at` への変更

`ReadStrategy` は `seek` + `read` をやめ、`FileExt::read_at` を使う（事実 6）。
seek の syscall が消えるだけでなく、`&File` を複数タスクで共有しても
ファイル位置の競合が起きない。共有 `&File` に移る以上、位置を持つ API は使えない。

### `Prefetcher` trait は残す

エンジンから見た境界は `Prefetcher` のまま。`ConcurrentPrefetcher<S>` がそれを
実装し、`name()` と `performs_io()` を戦略へ委譲する。`NoopPrefetcher` は
独立した実装として残す（`performs_io()` が `false` を返す唯一の実装）。

`Prefetcher` を消して `FetchStrategy` に一本化しないのは、`NoopPrefetcher` が
「計画を受け取るが何もしない」という、レンジ単位の戦略では表現できない振る舞いを
持つため。また #2 のレジストリは `Prefetcher` を返す形になる。

### 構成の組み立て

`crates/cli/src/main.rs` が情報源を組み立てる。

```rust
let mut sources: Vec<Box<dyn ObservationSource>> = Vec::new();
if config.system.doscan {
    sources.push(Box::new(ProcfsSource::new()));
}
if config.system.fanotify && let Some(watcher) = FanotifyWatcher::try_new() {
    sources.push(Box::new(FanotifySource::new(watcher)));
}
```

これで `doscan = false` + `fanotify = true` が意味を持つ構成になる。現状は
`doscan = false` にすると `tick()` が観測そのものを飛ばすので、fanotify が
動いていてもイベントが捨てられる。

情報源が 0 個のときは警告を出す。観測なしでも tick は回るが、モデルは永遠に
空のままで prefetch も起きない。黙って動き続けるより気づけたほうがよい。

## 段階と検証

| 段階 | 内容 | 完了条件 |
|---|---|---|
| A | enum を `ObservationOrigin` へ改名 | 既存 226 テストが通る |
| B | `ObservationSource` trait と `ProcfsSource` / `FanotifySource` / `CompositeScanner` | 合成・順序・失敗隔離の単体テスト |
| C | `SourceStats` への一般化と TUI 反映 | 描画テストが情報源ごとの行を検証 |
| D | `FetchStrategy` と `ConcurrentPrefetcher` | 両経路が同じレポートを出す単体テスト |
| E | 実機確認 | `xtask verify-residency` が 3 戦略とも 100%、`xtask gate` が通る |

各段階でコミットする。B と D は独立なので順序を入れ替えてもよい。

### テスト

新規に必要なもの:

- `CompositeScanner` が `ObsBegin` → 各情報源（登録順） → `MemStat` → `ObsEnd`
  の順で出すこと
- 情報源の 1 つが `Err` を返しても、他の情報源のイベントが残り、tick 自体は
  成功し、`ObsEnd` に `SourceFailed` が載ること
- 情報源が 0 個でも `ObsBegin` / `MemStat` / `ObsEnd` の枠は出ること
- 連続失敗のログが 1 回目だけ `warn` に上がること
- `ConcurrentPrefetcher` が `wants_uncached_ranges` の真偽どちらでも、同じ入力に
  対して同じ `PrefetchReport`（`fetched_bytes` / `skipped_cached_bytes` /
  `fully_resident`）を出すこと
- 完全に常駐しているファイルが `fully_resident` に入り、`fetched_bytes` が 0 に
  なること

既存で回帰検出器になるもの: 226 件全部。特に `engine_pipeline.rs`、
`status_snapshot.rs`、`prefetcher_integration.rs`、`procfs_integration.rs`。

実機での確認は `xtask verify-residency`（3 戦略とも常駐率 100%）と
`xtask bench backends`（readahead が read より速いままであること）。

## 未解決の懸念

- **`FanotifySource` の `Arc<FanotifyWatcher>`**: `FanotifyWatcher` は `Drop` で
  スレッドを join する。`CompositeScanner` が `Box<dyn ObservationSource>` を
  所有するので、所有権は素直に 1 本になる。現状 `Arc` である必要は無くなるが、
  `try_new` が `Option<Arc<Self>>` を返す署名の変更は B の範囲外として残す。
- **`doscan` / `fanotify` 設定キーの意味**: 情報源の有無を表すようになるので、
  「走査するか」より「この情報源を使うか」に意味が寄る。キー名の変更は互換性を
  壊すので本書では行わず、GUIDE.md の説明を更新するに留める。#3 でプラグイン
  情報源を足すとき、`[[system.source]]` のような配列形式へ移行する余地を残す。
- **`SourceStats.detail` の自由形式**: 型で縛らないぶん、TUI 側は未知のキーも
  そのまま表示するしかない。汎用の型に特定実装の語彙を入れないための代償として
  受け入れる。
