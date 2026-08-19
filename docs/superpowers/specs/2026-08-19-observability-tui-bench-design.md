# 観測可能性・TUI・drop_caches ベンチハーネス

Date: 2026-08-19
Status: Implemented (2026-08-19)
Related: `docs/superpowers/specs/2026-08-18-fanotify-mount-monitoring-design.md`

## 背景

preload-ng は「予測してページキャッシュを温める」デーモンだが、現状は**自分が役に立っているかを一切測れない**。

- `PreloadEngine::tick()` は `TickReport` を返すが、`main.rs:66` で `--once` のときに 1 度ログへ吐かれるだけで、常駐運転中は捨てられている。
- 常駐中に状態を知る手段は SIGUSR1 の `dump_status()`（`engine.rs:298`）だけで、出力は tracing のログ 2 行。カウント（exe/map/edge/active）と model_time しかない。
- prefetch した結果が実際に使われたかを追う仕組みが存在しない。`PrefetchReport` は「何本・何バイト投げたか」と失敗一覧のみで、**当たったかどうかを知らない**。

つまり、モデルやプランナに手を入れても、良くなったか悪くなったかを判定する根拠がない。この状態で「改良」を続けるのは推測の積み上げにしかならない。

本設計は、まず**物差し**を作り、次にそれを人間が読める形（TUI）と機械が回せる形（ベンチハーネス）で露出させる。

## 検証済みの事実

実装判断の根拠。すべて本リポジトリまたは実機（Linux 6.12.74-cachyos, 16 コア, 31 GiB RAM）で確認済み。

1. `cargo clippy --workspace --all-targets` は**失敗する**。`crates/orchestrator/src/math.rs:22` の `const LOG2E: f32 = 1.442_695_04;` が deny-by-default の `clippy::approx_constant` に触れる。DEVELOPING.md が定めるゲート（`cargo clippy --all-targets -- -D warnings`）は現状通らない。
2. `crates/orchestrator/src/observation/fanotify/marks.rs` の `marker_loop` / `mark_one` / `MarkState` と `mountinfo.rs` の `select_mark_targets` / `NodevSet` / `base_fs_type` は完全に実装されテストもあるが、**どこからも呼ばれていない**。`fanotify/mod.rs:42` は依然として `/` に 1 回 `FAN_MARK_FILESYSTEM` を張るだけ。dead_code 警告 22 件はこれが原因。前回設計の目的（別デバイス上のマウントを監視対象に含める）は**実行時には達成されていない**。
3. `reader.rs:11` の `SKIP_PREFIXES` は前回設計で「ADR 違反なので除去する」と決めたものだが残っている。
4. `reader.rs:69` の `let Some(fd) = event.fd() else { continue };` はキュー溢れを無言で捨てる。カウンタもログもない（前回設計の事実 9 と同じ状態）。
5. `mod.rs:26` の `Fanotify::init` に `InitFlags::FAN_UNLIMITED_QUEUE` がない。キュー長は既定の 16384 に制限されている。
6. `reader_loop(fan: Fanotify, ...)` は `Fanotify` を値で受け取る（`reader.rs:33`）。`marker_loop(fan: Arc<Fanotify>, ...)` は `Arc` を要求する（`marks.rs:176`）。両者を同居させるには `Arc<Fanotify>` への統一が要る。`nix 0.31.1` の `Fanotify` は `OwnedFd` 1 本の構造体で `Send + Sync` を自動導出し、`mark(&self, ..)` と `read_events(&self)` はどちらも `&self` を取るので、`Arc` 共有は追加のロックなしに成立する。
7. `GreedyPrefetchPlanner::plan()`（`planner.rs:57`）は**ページキャッシュの現在の中身を見ずに**予算を割り当てる。すでに常駐しているマップも予算を消費する。実際の I/O 抑止は `prefetcher.rs` の `uncached_ranges()` が prefetch 時に行うため、**予算だけが無駄に食われる**。予算が尽きた時点で、まだ常駐していない有用なマップが計画から漏れうる。
8. `sudo -n true` が通る。`drop_caches` を無人で叩ける。
9. `MemStat`（`domain/memstat.rs`）は `total / available / free / cached / pagein / pageout` を持つ。TUI のメモリ表示に必要な情報は既に揃っている。
10. crates.io に到達可能。`ratatui 0.30.2` / `crossterm 0.29.0` / `serde_json 1.0.151` が利用可能。

## 目的

- エンジンの内部状態を、プロセス内・プロセス外の両方から一様に観測できるようにする。
- prefetch の**的中率**を数値化し、モデル変更の良否を判定できるようにする。
- 人間がリアルタイムに状態を把握できる TUI を提供する。
- `drop_caches` を用いた再現性のある自動ベンチを、通常のテストとは隔離した形で提供する。
- 上記が揃った上で、測定に基づいてモデル／プランナを詰める。

## 非スコープ

- Prometheus / OpenTelemetry などの外部メトリクス系への輸出。まず内製の物差しを固める。`StatusSnapshot` が serde 対応なので後付けは容易。
- TUI からの設定編集。読み取りと既存シグナル相当の操作（保存・リロード・一時停止）に留める。
- GUI アプリの「体感起動時間」の厳密計測。ウィンドウ表示までの計測は X11/Wayland への依存が大きい。本設計は I/O コストの代理指標（wall time と major fault 数）を採る。
- Linux 以外のプラットフォーム対応。

## 設計

### 全体構造

TUI・IPC・ベンチの三者はいずれも「エンジンの内部状態を読む」ことを必要とする。三者それぞれに専用の口を生やすと状態の定義が三重化するので、**単一のスナップショット型を一箇所で作り、供給経路だけを分ける**。

```
                    ┌──────────────────────────────┐
                    │  PreloadEngine::tick()       │
                    │  scan→update→predict→plan→   │
                    │  prefetch  (各段の所要時間)   │
                    └───────────┬──────────────────┘
                                │ publish (毎 tick)
                    ┌───────────▼──────────────────┐
                    │ watch::Sender<StatusSnapshot>│  ← 単一の真実
                    └───┬───────────┬──────────────┘
          ┌─────────────┘           └──────────────┐
   ┌──────▼───────┐            ┌───────────────────▼────┐
   │ 内蔵 TUI     │            │ Unix socket (NDJSON)   │
   │ --tui        │            │ status.sock            │
   └──────────────┘            └───────────┬────────────┘
                                ┌──────────▼───────────┐
                                │ preload-ng top       │
                                │ (別プロセス／同じ描画)│
                                └──────────────────────┘
```

`watch` チャネルを選ぶ理由: 消費者は「最新の状態」だけを必要とし、履歴の取りこぼしを気にしない。`watch` は遅い消費者がエンジンを詰まらせない（送信は常に非ブロッキングで、古い値は上書きされる）。消費者ゼロでも送信は成功するので、TUI を使わない通常運転にペナルティがない。

TUI の描画コードは 1 本だけ書き、供給元が `watch::Receiver<StatusSnapshot>` かソケットからの NDJSON かの違いを `StatusSource` trait で吸収する。

### Phase 0 — 地ならし

以降の自動テストが門番として機能するための前提を整える。

1. `math.rs:22` を `std::f32::consts::LOG2_E` に置き換える（事実 1）。
2. `marker_loop` を結線して fanotify マウント監視を実際に動かす（事実 2）。
   - `reader_loop` の署名を `Arc<Fanotify>` に変更（事実 6）。
   - `FanotifyWatcher::try_new()` で `Arc<Fanotify>` を作り、reader スレッドと marker スレッドの 2 本を spawn する。
   - `/` への初回マークは `marker_loop` 側の「ルート superblock は無条件でマーク」規則に任せ、`try_new` からは除去する。ただし `marker_loop` の初回列挙が完了する前にイベントを取りこぼさないよう、**`try_new` は初回列挙の完了を待ってから返す**（`std::sync::mpsc` の同期チャネルで 1 回だけ通知）。待ち時間には上限を設け、超えたら警告を出して先へ進む。
   - `Drop` で両スレッドを停止・join する。
3. `InitFlags::FAN_UNLIMITED_QUEUE` を追加（事実 5）。
4. `reader.rs` の `SKIP_PREFIXES` を除去し、フィルタを `AdmissionPolicy` に一本化する（事実 3、ADR-0001 の決定）。
   - 除去に伴い reader が扱うイベント数が増える。`AdmissionPolicy` は `policy_cache_ttl` / `policy_cache_capacity` による棄却キャッシュを持つので、拒否パスは O(1) に落ちる。
   - `(deleted)` サフィックスの除去を reader 側でも行う（ADR の Observation 契約）。
5. キュー溢れカウンタを追加（事実 4）。`FanotifyStats { overflow: u64, marked_mounts: usize, buffered_exes: usize, buffered_maps: usize }` として `StatusSnapshot` に載せる。
6. 残る clippy 警告を潰し、`cargo clippy --workspace --all-targets -- -D warnings` を通す。

**テスト**: 3〜6 は既存の単体テストで担保できない部分が多い。`FanotifyWatcher` の生成は `CAP_SYS_ADMIN` を要するので、結線の検証は Phase 5 の `xtask verify fanotify`（root 実行）に置く。純粋な部分（`(deleted)` 除去）は単体テストにする。

### Phase 1 — 観測可能性

`crates/orchestrator/src/status.rs` を新設する。

```rust
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct StatusSnapshot {
    pub schema_version: u32,
    pub scan_id: u64,
    pub model_time: u64,
    pub uptime_secs: u64,
    pub cycle_secs: u64,

    pub counts: Counts,            // exes, maps, edges, active
    pub memory: Option<MemoryView>, // MemStat + budget_bytes + planned_bytes
    pub timings: TickTimings,      // 各段の所要時間 (マイクロ秒)
    pub prefetch: PrefetchView,    // num_maps, total_bytes, failures, skipped_cached
    pub accuracy: AccuracyView,    // Phase 2
    pub top_exes: Vec<ScoredExe>,  // 上位 N 件 (path, score, map_count, bytes)
    pub admission: Option<AdmissionPolicyStats>,
    pub fanotify: Option<FanotifyStats>,
    pub backend: &'static str,     // 実際に選ばれた prefetch バックエンド
}
```

`schema_version` を持たせるのは、`preload-ng top` が別バージョンのデーモンに接続しうるため。不一致なら TUI 側で明示的に警告する。

`TickTimings` は `tick()` 内で各段を `Instant` で挟んで採取する。既存の `tick()` は 5 段が直列に並んでいるので、計測の挿入は局所的で済む。

`PreloadEngine` に `status_tx: watch::Sender<StatusSnapshot>` を持たせ、`tick()` の末尾で publish する。`pub fn status_rx(&self) -> watch::Receiver<StatusSnapshot>` を公開する。

`top_exes` の N は `StatusConfig { top_n: usize }` で設定可能にし、既定 20。TUI が表示できる件数を超えて送っても無駄なため。

**設計上の注意**: `StatusSnapshot` の生成は `Stores` と `Prediction` からの純粋な変換にする。`fn build_snapshot(...) -> StatusSnapshot` を自由関数として切り出し、単体テストで固定入力から期待出力を検証する。エンジンは publish するだけ。

**テスト**: `build_snapshot` の単体テスト（カウント・上位 N の順序・予算計算）。`engine_pipeline.rs` に「tick 後に status_rx が更新されている」ことの検証を追加。

### Phase 2 — 予測精度メトリクス

**これが本設計の中核**。「prefetch したものが実際に使われたか」を測る。

#### 測り方

fanotify が `FAN_OPEN` を拾っているので、「実際に開かれたファイル」は既に観測できている。これを prefetch 済み集合と突き合わせる。

- tick *t* で prefetch したマップのパス集合を **P(t)**。
- tick *t+1* 以降 *t+W* までに fanotify が報告した open のパス集合を **O**。
- **precision** = |P(t) ∩ O| / |P(t)| — 温めたもののうち実際に使われた割合。低いと I/O と予算の無駄。
- **recall** = |P(t) ∩ O| / |O ∩ E| — 使われたもののうち温められていた割合。E は admission policy が受理する（=そもそも prefetch 対象になりうる）パス集合。

`O ∩ E` に絞るのは、`/proc` や設定ファイルなど最初から対象外のものを分母に入れると recall が構造的に頭打ちになり、指標として動かなくなるため。

#### 実装

`crates/orchestrator/src/metrics/accuracy.rs`。

```rust
pub struct AccuracyTracker {
    window: VecDeque<PrefetchedBatch>, // tick ごとの P(t) と発行時刻
    horizon_ticks: usize,              // W。既定 5
    outcomes: VecDeque<TickOutcome>,   // 直近 N tick の (hits, prefetched, used, eligible_used)
    history_len: usize,                // 既定 120
}

impl AccuracyTracker {
    pub fn record_prefetch(&mut self, scan_id: u64, paths: impl Iterator<Item = Arc<Path>>);
    pub fn record_opens(&mut self, scan_id: u64, opened: &[(Arc<Path>, bool /* eligible */)]);
    pub fn view(&self) -> AccuracyView;
}
```

`P(t)` は `Arc<Path>` の集合として保持する。パスは既に interning されているのでコピーは安い。窓を `horizon_ticks` で切るのは、「10 分前に温めたものが今使われた」を的中と数えると精度が実態より甘く出るため。

`AccuracyView` は瞬間値ではなく**ローリング集計**を出す:

```rust
pub struct AccuracyView {
    pub precision: f32,        // 直近 history_len tick の集計
    pub recall: f32,
    pub hits: u64,
    pub prefetched: u64,
    pub wasted_bytes: u64,     // 温めたが使われなかったバイト数
    pub sparkline: Vec<f32>,   // tick ごとの precision（TUI 用）
}
```

`wasted_bytes` を出すのは、precision が同じでも「小さいファイルを外した」のと「巨大なファイルを外した」のではコストが違うため。

#### 突き合わせのキー

prefetch は `MapKey`（path + offset + length）単位、fanotify の open は path 単位。**パスで突き合わせる**。同一ファイルの別セグメントを複数 prefetch した場合、1 回の open で全セグメントが的中扱いになる。これは意図的で、「そのファイルを温めた判断が正しかったか」を測りたいため。

#### fanotify が無い場合

`CAP_SYS_ADMIN` が無いと fanotify が動かず、O が空になる。この場合 `AccuracyView` は `available: false` を立て、TUI とベンチは「測定不能」と表示する。**0% とは表示しない** — 測れないことと精度が 0 であることは違う。

**テスト**: `AccuracyTracker` は時刻とパスを注入する純粋な構造体なので、単体テストで完全に検証できる。窓からの脱落、eligible フィルタ、ローリング集計の境界を押さえる。

### Phase 3 — TUI

`crates/tui` を新設。`ratatui 0.30` + `crossterm 0.29`。

#### 供給元の抽象化

```rust
#[async_trait]
pub trait StatusSource: Send {
    async fn next(&mut self) -> Option<StatusSnapshot>;
    fn control(&self) -> Option<&ControlHandle>; // 内蔵時のみ Some
}
```

- `EmbeddedSource` — `watch::Receiver<StatusSnapshot>` を包む。`ControlHandle` 経由で保存・リロード・一時停止を送れる。
- `SocketSource` — Unix ソケットから NDJSON を 1 行ずつ読む。`control()` は `None`（読み取り専用）。

将来ソケット越しに制御コマンドを送りたくなったら `SocketSource::control()` を実装するだけで済む。

#### 画面構成

```
┌─ preload-ng ──────────── uptime 02:14:07 ─ cycle 20s ─ backend readahead ─┐
│ Memory  ████████████░░░░░░░░  17.2/31.4 GiB avail   budget 16.3 GiB       │
│ Plan    ██████░░░░░░░░░░░░░░   4.1 GiB planned      cached 3.1 GiB        │
├───────────────────────────────────────────────────────────────────────────┤
│ exes 412   maps 8,331   edges 24,102   active 37   fanotify 6 mounts      │
├─ Tick timings (ms) ───────────────┬─ Accuracy (rolling 120 ticks) ────────┤
│ scan     ██████████ 12.4          │ precision  78.2%  ▁▂▄▆▇▆▅▆▇█▇▆       │
│ update   ███ 3.1                  │ recall     61.4%  ▂▃▃▄▅▅▆▆▅▆▆▇       │
│ predict  ██████ 7.8               │ wasted     412 MiB                    │
│ plan     █ 1.2                    │ hits 3,201 / prefetched 4,094         │
│ prefetch ████████████████ 21.0    │                                       │
├─ Top predictions ─────────────────┴───────────────────────────────────────┤
│ score  exe                                          maps    bytes         │
│ 0.94   /usr/bin/firefox                              184     412 MiB      │
│ 0.87   /usr/lib/firefox/libxul.so                     12     198 MiB      │
│ ...                                                                       │
├─ Log ─────────────────────────────────────────────────────────────────────┤
│ 12:04:31 INFO  prefetch plan created selected=214 total_bytes=1.1GiB       │
└─ q quit  p pause  s save  r reload  1-4 focus  ? help ────────────────────┘
```

キーバインド: `q` 終了 / `p` 一時停止（描画のみ、エンジンは止めない）/ `s` 即保存 / `r` 設定リロード / `?` ヘルプ。`s` と `r` は `ControlHandle` があるときのみ有効で、無いときはキー入力を無視してステータス行に理由を出す。

#### ログ pane

tracing の出力を TUI が奪う必要がある。`tracing_subscriber` の custom `Layer` で直近 N 行をリングバッファに溜め、TUI がそれを読む。TUI モードでは stdout への `fmt` レイヤを外す（端末を ratatui が占有するため）。

#### 端末復帰

パニック時に端末が壊れたまま残るのを避けるため、`std::panic::set_hook` で raw mode 解除と alternate screen 退出を行う。`panic = "abort"` が release プロファイルに設定されているが、hook は abort 前に走る。

**テスト**: 描画関数は `ratatui::backend::TestBackend` に対して固定の `StatusSnapshot` を描き、バッファをスナップショット比較する。数値整形（バイト・パーセント・duration）は純関数として単体テスト。

### Phase 4 — status ソケット

`crates/cli/src/status_server.rs`。

- パス解決: root なら `/run/preload-ng/status.sock`、非 root なら `$XDG_RUNTIME_DIR/preload-ng/status.sock`。どちらも取れなければソケットを開かず警告のみ（デーモン本体は動く）。
- パーミッション: 0600。ディレクトリも 0700 で作る。状態には実行中プロセスのパス一覧が含まれるため、他ユーザに読ませない。
- 起動時に stale なソケットファイルがあれば、接続を試して死んでいれば削除する。生きていればエラーで停止（二重起動の検出）。
- プロトコル: 接続ごとに 1 タスク。`watch::Receiver` を購読し、更新のたびに `serde_json` で 1 行書く（NDJSON）。書き込みが詰まったクライアントは切断する。
- `[system] status_socket = true/false`（既定 true）で無効化可能。

`preload-ng top` はこのソケットに接続し、`SocketSource` として TUI を回す。接続失敗時は理由（ソケット無し／権限無し／バージョン不一致）を明示して終了する。

**テスト**: `tempfile` でソケットパスを差し替え、サーバ起動 → クライアント接続 → スナップショット受信 → JSON パースの往復を統合テストにする。root 不要。

### Phase 5 — ベンチ／テストハーネス

`crates/xtask` を新設し、**ワークスペースの `default-members` からは外す**。`cargo test --workspace` に混ざると root を要求し、システム全体のページキャッシュを破壊するため。

#### drop_caches の扱い

```rust
fn drop_caches() -> Result<()> {
    sync();                                   // dirty page を書き出す
    run("sudo", ["-n", "sysctl", "-w", "vm.drop_caches=3"])?;
    Ok(())
}
```

`sync()` を先に呼ぶのは、dirty page が drop_caches で落ちないため。落ちないと「冷えている」前提が崩れる。

`sudo -n` が失敗したら**明示的にエラーで停止する**。黙って warm 測定にフォールバックすると、意味のない数値が「測定結果」として記録される。

#### `xtask bench startup`

実アプリの起動 I/O コストを測る。

対象アプリは `bench/targets.toml` で指定（既定はシステムに存在するものを自動検出）。各アプリを「素早く終了するモード」で起動する（`--version` が最も広く通る）。これでもバイナリと全共有ライブラリはページフォルトで読み込まれるので、コールドスタートの I/O コストの代理として妥当。

1 アプリ・1 条件あたりの手順:

```
for trial in 1..=N:
    drop_caches()
    [warm 条件のみ] preload-ng の予測集合を prefetch
    t0 = now(); status = spawn(app, ["--version"]).wait(); t1 = now()
    rusage = getrusage(RUSAGE_CHILDREN)   // ru_majflt を採る
    record(t1 - t0, majflt_delta)
```

`ru_majflt`（major page fault 数）を wall time と併せて採るのは、wall time が他プロセスの I/O やスケジューリングに揺さぶられるのに対し、major fault 数は「ディスクまで取りに行った回数」を直接数えるため、指標として安定するから。

出力は中央値と MAD（median absolute deviation）。平均と標準偏差ではなく中央値を使うのは、コールドスタート計測は稀に大きく外れる値を含み、平均が引きずられるため。

#### `xtask verify residency`

prefetch の正当性検証。root 必須、CI では skip。

```
for backend in [readahead, madvise, read, fadvise]:
    drop_caches()
    assert 対象ファイルの常駐率 ≈ 0        // drop_caches が効いたことの確認
    prefetch(backend, 対象ファイル)
    residency = mincore(対象ファイル)
    assert residency >= threshold
```

前段の「常駐率 ≈ 0」アサートが重要。これが無いと、drop_caches が失敗していても「常駐率 100%」で成功と誤判定する。

`fadvise` は `ReadPrefetcher` の別名（`PosixFadvisePrefetcher`）だが、実装は read ループなので実質 3 バックエンド。ここは実装の重複として Phase 6 で整理する。

#### `xtask bench backends`

同一コーパスに対する各バックエンドの充填スループットと CPU 時間を比較する。

```
for backend in backends:
    drop_caches()
    t0, cpu0 = now(), getrusage(SELF)
    prefetch(backend, corpus)
    t1, cpu1 = now(), getrusage(SELF)
    residency = mincore(corpus)
    record(MB/s = corpus_bytes / (t1-t0), cpu = cpu1-cpu0, residency)
```

常駐率を併記するのが要点。`readahead(2)` は非同期ヒントなので「速いが実は埋まっていない」ことがありうる。スループットだけ見ると誤った勝者を選ぶ。`main.rs:build_prefetcher` の `auto` は現在 `readahead` を無条件に第一候補にしているので、この計測でその妥当性を検証する。

#### `xtask bench accuracy`

合成ワークロードで Phase 2 の指標を採る。

1. 一時ディレクトリに state DB を作り、`--no-persist` ではなく専用パスでデーモンを起動。
2. アプリ列（例: `A B C A B C ...`）を決まった順で繰り返し起動する。Markov モデルが学習できるだけの周回数を回す。
3. status ソケットから `AccuracyView` を採取し、周回ごとの precision / recall の推移を記録する。

学習曲線が出るので、「モデル変更で立ち上がりが速くなったか」「最終的な精度が上がったか」を分離して見られる。

#### 結果の保存と比較

- `bench/results/<ISO8601>-<git-describe>.json` に保存。
- ホスト情報（カーネル、CPU、メモリ量、ルートの fs 種別、ストレージが回転体か否か）を併記する。異なるマシンの結果を誤って比較しないため。
- `xtask bench compare <A> <B>` で差分を出す。回帰判定の閾値は指標ごとに設定し、ノイズ幅（MAD）を超えた変化のみ「有意」と表示する。

#### `xtask gate`

`cargo fmt --check` → `cargo clippy -D warnings` → `cargo test --workspace` を順に回す。Phase 0 で通した状態を維持するための門番。root 不要なのでいつでも回せる。

### Phase 6 — 測定に基づく改良

Phase 1〜5 が揃って初めて着手する。着手時点で候補として見えているもの:

1. **プランナが常駐済みマップに予算を食われる**（事実 7）。`GreedyPrefetchPlanner` が mincore を参照して「まだ常駐していないバイト数」で予算を消費するようにすれば、同じ予算でより多くの未常駐マップを拾える。ただし plan 段で mincore を叩くと計画コストが上がるので、Phase 1 の `TickTimings` で plan 段の所要時間を見ながら判断する。
2. **`auto` バックエンド選択の妥当性**。`xtask bench backends` の結果次第。
3. **`ReadPrefetcher` と `PosixFadvisePrefetcher` の重複**。後者は前者の型エイリアスで、名前が実装を偽っている。
4. **予測精度そのもの**。`xtask bench accuracy` で計測しながら詰める。

改良の各項目は「変更前後で `xtask bench` の数値がどう動いたか」を根拠として提示する。数値が動かない変更は入れない。

## 依存の追加

| クレート | 版 | 用途 | 追加先 |
|---|---|---|---|
| `ratatui` | 0.30 | TUI 描画 | `crates/tui` |
| `crossterm` | 0.29 | 端末制御・入力 | `crates/tui` |
| `serde_json` | 1.0 | NDJSON | `crates/cli`, `crates/tui`, `crates/xtask` |

`ratatui` / `crossterm` は `crates/tui` にのみ入れ、`orchestrator` は依存しない。オーケストレータが端末ライブラリに依存すると、デーモンとしての依存が不必要に重くなる。

## 段階と検証

各フェーズの完了条件:

| Phase | 完了条件 |
|---|---|
| 0 | `cargo clippy --workspace --all-targets -- -D warnings` が通り、dead_code 警告 0、fanotify が実際に複数マウントをマークする |
| 1 | `build_snapshot` の単体テストが通り、`engine_pipeline.rs` で tick 後に status が更新されることを検証 |
| 2 | `AccuracyTracker` の単体テストが通る（窓の脱落・eligible フィルタ・集計境界） |
| 3 | `TestBackend` に対する描画スナップショットテストが通る |
| 4 | ソケット往復の統合テストが通る（root 不要） |
| 5 | `xtask gate` が通り、`xtask verify residency` が実機で通る |
| 6 | 変更ごとに `xtask bench compare` で有意な改善を示せる |

## 実装後の記録

すべてのフェーズを実装した。設計時の想定と実測が食い違った点を残す。

### 前提が誤っていたもの

**事実 7（プランナが常駐済みマップに予算を食われる）は、想定した形では問題に
ならなかった。** 実測では候補 6448 に対し計画も 6448、予算は 10.88 GiB 中
0.29 GiB しか使われていない。予算は制約になっておらず、計画の大きさを決めて
いたのは予測器のほうだった。residency を予算配分に反映するだけの修正では何も
変わらなかったことになる。

一方、同じ観測から別の問題が見えた。計画の 100% が既に常駐しており、prefetch 段
は 129.6 ms の tick のうち 90.2 ms を「もう載っている」の再確認だけに使っていた
（1 マップあたり mmap+mincore+munmap で約 14 us）。実際に直したのはこちらで、
常駐の記憶（`ResidencyCache`）を入れて tick を 29.2 ms に落とした。

判別のために `Counts::scored_maps`（正のスコアが付いた map 数）を追加した。
候補数と計画数を並べないと、制約が予測器か予算かが区別できない。

### 設計時に把握していなかった問題

**`readahead(2)` と `madvise(MADV_WILLNEED)` がページキャッシュをほぼ埋めて
いなかった。** `verify residency` が最初の実行で検出した。カーネルは要求範囲を
`max(bdi->io_pages, ra->ra_pages)` にクランプする（`mm/readahead.c` の
`force_page_cache_ra`）ため、1 回の呼び出しでは先頭の窓しか読まない。本機の
実測で 128 KiB。`auto` が readahead を第一候補にしているので、既定設定では
prefetch がほぼ機能していなかった。呼び出し側で窓サイズに刻む形に修正し、
3 バックエンドとも常駐率 100% に到達した。

**`fanotify_mark(2)` は O_PATH の fd を拒否する。** 前回設計の前提 I4 が誤り
だった。検査は fanotify のコードではなく `fdget()` の内部にある（`fs/file.c:1123,
1135`）。前回設計書に訂正を追記した。

### 方法論上の限界

`bench startup` は当初、`drop_caches` 後も 85% が常駐していたため計測を拒否した。
`drop_caches` は正しく動いており、libc や ld-linux を計測機構自身（sudo・sysctl・
xtask）が即座に再フォルトしていたのが原因。これは計測の不備ではなく現実の記述
なので、失敗にせず「どこまで冷えたか」を測って結果に併記する形にした。冷えきら
なかった対象の速度向上は下限値として表示する。

### 実測値

| 指標 | 修正前 | 修正後 |
|---|---|---|
| fanotify マーク済みマウント | 1 | 10 |
| readahead 常駐率（30 ファイル） | 9.3% | 100.0% |
| readahead スループット | — | 1463 MiB/s（read は 333） |
| prefetch 段の所要時間 | 90.2 ms | 0.0 ms |
| tick 全体 | 129.6 ms | 29.2 ms |
| clang のコールドスタート | 1315 ms | 25 ms（52 倍） |
| node のコールドスタート | 375 ms | 19 ms（20 倍） |

## 未解決の懸念

- ~~**fanotify の負荷**~~: 解消。疑似ファイルシステムは `/proc/filesystems` で
  nodev に分類されるため `select_mark_targets` がそもそもマークせず、`/proc` や
  `/sys` への open はイベントとして届かない。`SKIP_PREFIXES` は marker_loop の
  結線後は大部分が冗長だった。実測の scan 段は 6.9〜10.0 ms で、除去前と比べて
  問題になる増加は見られない。
- **`bench startup` の `--version` 依存**: 残る制約。持たないものは対象から外し、
  外したことをレポートに明記している。また `sudo` の `secure_path` に無い
  バイナリ（`~/.cargo/bin` の cargo / rustc など）も見つからない。
- **精度の絶対値**: `bench accuracy` の値は合成ワークロード上のもので、実利用の
  精度ではない。前後比較の相対指標としてのみ使うこと。
- **recall の定義**: 「開かれた適格ファイルのうち温めていた割合」であって、
  「ページキャッシュに無くて温める価値があったもののうち温めた割合」ではない。
  余裕のあるマシンでは分母の多くが元から常駐しており、recall は構造的に低く出る。
  より正確な指標には open 時点の常駐判定が要り、その計測コストは正当化しにくい。
