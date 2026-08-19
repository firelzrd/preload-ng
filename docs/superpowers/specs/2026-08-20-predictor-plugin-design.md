# プロセス外の予測器プラグイン

Date: 2026-08-20
Status: Accepted
Related: `docs/superpowers/specs/2026-08-20-component-boundaries-design.md`

## 位置づけ

プラグイン API 4 分割の **#4**。最後の 1 つ。

| # | 内容 | 状態 |
|---|---|---|
| 1 | 内部境界の是正 | 完了（`a74872f`, `a814cef`） |
| 2 | 静的プラグイン（prefetch レジストリ） | 完了（`73ca574`） |
| 3 | プロセス外プラグイン（監視） | 完了（`a32d963`） |
| **4** | **プロセス外プラグイン（予測）** | **本書** |

#3 が用意した輸送（子プロセス、NDJSON、プロセスグループごとの停止、指数
バックオフでの再起動）をそのまま使う。#4 が足すのは **双方向**であることと、
**応答が来ないときに内蔵予測器へ退避する**ことの 2 点。

## 検証済みの事実

現行コード（`a32d963`）で確認済み。

1. `Predictor::predict(&self, stores: &Stores) -> Prediction` は `&Stores` を取る
   （`prediction/predictor.rs:12`）。`Stores` は slotmap・`Arc<Path>`・`FxHashMap`・
   f16 の SoA でできており、**プロセス境界を越えられない**。プラグインを作ると
   いうことは trait を公開することではなく、データ契約を設計すること。
2. `MarkovPredictor::predict` は 2 つの別種の仕事をしている
   （`prediction/predictor.rs:79-163`）。
   - exe のスコア付け（Markov 連鎖 + 相関 + 使用頻度）— 予測本体
   - **map スコアの導出** — `map_score = 1 - Π(1 - exe_score)` を
     `exe_maps.exes_for_map()` 上で畳むだけ（`:145-162`）。モデルに一切依存しない。
3. `ModelDelta`（`observation/model_updater.rs:16-24`）は
   `new_exes` / `new_maps` / `new_edges` / `running_now` / `stopped_now` /
   `rejected` / `partial_exes` を持ち、すべて `ExeKey`（= パス）で表現されている。
   **その tick で何が変わったかは既にパス基準で揃っている。**
4. `ModelDelta` は update 段の産物で、predict 段より前に確定する
   （`engine.rs:150-166`）。エンジンは predict の呼び出し時点でこれを持っている。
5. 永続化スキーマ `StateSnapshot`（`persistence/snapshot.rs:23-30`）は
   `markov_edges: Vec<MarkovRecord>` を固定フィールドに持ち、`MarkovRecord` は
   `time_to_leave: [f32; 4]` / `transition_prob: [[f32; 4]; 4]` という
   **4 状態 Markov 連鎖固有の形**をしている。他のモデルを置く場所はない。
6. `PluginSource`（#3）は `Arc<Mutex<Option<Child>>>` で子を共有し、停止時に
   `killpg` でプロセスグループごと殺す。バックオフ付き再起動、stderr のログ転送、
   壊れた行の計数を既に持つ。輸送層として再利用できる。

## 目的

- 予測アルゴリズムを、デーモンを再ビルドせずに差し替えられるようにする。
- 差し替えたものを `xtask bench accuracy` で同一条件で比較できるようにする。
  **これが #4 の主目的**。物差し（#2 で作った学習曲線）は既にあるが、比べる相手を
  用意する手段がなかった。
- プラグインが落ちても prefetch を止めない。

## 非スコープ

- プロセス内の代替予測器。trait は既にあり、入れるものが決まっていない段階で
  さらに階層を足すのは投機的（#1 と同じ判断）。
- **予測器モデルの永続化をデーモンが引き受けること。** 事実 5 のとおりスキーマは
  Markov 専用で、他のモデルを置く場所がない。プロセス外の予測器は自分の状態を
  自分のファイルに保存する。これは妥協ではなく正しい境界で、別プロセスが持つ
  モデルはそのプロセスの持ち物である。プロセス内の 2 つ目の予測器が現れた時点で、
  観測とモデルをスキーマ上で分ける作業（前回の議論の案 C）に着手する。
- 予測器プラグインの言語別 SDK。プロトコルは NDJSON なので標準ライブラリで足りる。

## 設計

### 段階 A — 予測と導出を分ける

事実 2 の 2 つの仕事を分離する。これが無いと、プラグインの契約に `MapKey`
（パス + オフセット + 長さ）を載せる必要が出る。

```rust
pub trait Predictor: Send + Sync {
    /// 各 exe が次のサイクルで必要になる確率。
    ///
    /// `delta` はこの tick で何が変わったか。`Stores` を読めない実装
    /// （プロセス外の予測器）が自前のモデルを保つための唯一の入力なので、
    /// 全体状態とは別に渡す。`&Stores` を読める実装は無視してよい。
    fn score_exes(&mut self, stores: &Stores, delta: &ModelDelta) -> FxHashMap<ExeId, f16>;

    /// 診断用の名前。実際に動いている実装を status に出すため。
    fn name(&self) -> &str;
}

/// exe スコアから map スコアを導く。
///
/// `map_score = 1 - Π(1 - exe_score)` を、その map を使う exe 全体で畳む。
/// 予測アルゴリズムに一切依存しない機械的な変換なので、予測器の実装ごとに
/// 書き直す理由がない。プラグインに map まで返させると `MapKey` を線に載せる
/// ことになり、契約が跳ね上がる。
pub fn derive_map_scores(
    stores: &Stores,
    exe_scores: &FxHashMap<ExeId, f16>,
) -> FxHashMap<MapId, f16>;
```

`&self` から `&mut self` へ変えるのは、プラグイン予測器がパイプと往復状態を持つ
ため。`MarkovPredictor` は状態を持たないままでよい。

エンジン側:

```rust
let exe_scores = self.services.predictor.score_exes(&self.stores, &model_delta);
let prediction = Prediction {
    map_scores: derive_map_scores(&self.stores, &exe_scores),
    exe_scores,
};
```

### 段階 B — プロトコル

輸送は #3 と同じ。役割が違うので `hello` の `role` で区別する。

```
daemon → plugin:  {"type":"hello","protocol":1,"role":"predictor"}
plugin → daemon:  {"type":"ready","name":"recency","protocol":1}
```

以降、tick ごとに 1 往復。

```
daemon → plugin:  {"type":"tick","scan_id":42,"model_time":840,"cycle_secs":20,
                   "running":["/usr/bin/firefox"],
                   "started":["/usr/bin/firefox"],
                   "stopped":["/usr/bin/git"],
                   "new_exes":["/usr/bin/node"]}

plugin → daemon:  {"type":"scores","scan_id":42,
                   "exes":[["/usr/bin/firefox",0.94],["/usr/bin/git",0.11]]}
```

決めごと:

- **`scan_id` を往復で照合する。** 一致しない応答は捨てる。タイムアウトした tick の
  応答が次の tick に届いたとき、古いスコアで prefetch するのを防ぐ。
- **パス基準。** 内部 ID は境界を越えない。応答に含まれる未知のパスは無視し、
  数える（プラグインが存在しない exe を返し続けている状況を数字で見せる）。
- **スコアは 0.0..=1.0。** 範囲外はクランプせず**その要素だけ捨てる**。クランプは
  壊れた予測器を正常に見せてしまう。
- **プラグインは初期同期を受け取らない。** 冷えた状態から `tick` の積み重ねで学ぶ。
  初期スナップショットを送る設計にすると、`Stores` 全体（実測 13693 map）を
  線に載せることになり、しかも自前で永続化するプラグインには 2 回目以降不要。
- 全 exe ではなく `running` / `started` / `stopped` / `new_exes` を送るのは、
  差分が事実 3 のとおり既にパス基準で揃っており、全量を毎 tick 送る必要が
  ないため。プラグインは自分の側に累積を持つ。

### 段階 C — 退避と可視化

```rust
pub struct PluginPredictor {
    plugin: PluginProcess,          // #3 の輸送を再利用
    fallback: Box<dyn Predictor>,   // 既定は MarkovPredictor
    timeout: Duration,
    stats: PredictorStats,
}
```

- 応答が `timeout` 内に来なければ、その tick は `fallback` を使う。
- プラグインが落ちたら #3 と同じバックオフで再起動し、その間 `fallback` を使う。
- **既定のタイムアウトは cycle の 1/4。** cycle 20 秒なら 5 秒。tick 全体の予算を
  予測器が食い潰さないための上限であって、プラグインの応答時間の目安ではない。

**退避したことは必ず見えるようにする。** これが無いと、プラグインが死んで内蔵の
Markov が動いているのに、利用者は自分の予測器を評価しているつもりでベンチの
数字を読むことになる。`StatusSnapshot` に足す:

```rust
pub struct PredictorStatus {
    /// 設定で指定された予測器の名前。
    pub configured: String,
    /// 直近の tick で実際にスコアを出した実装の名前。
    pub active: String,
    /// 退避した回数の累計。
    pub fallbacks: u64,
    /// タイムアウトした回数の累計。
    pub timeouts: u64,
    /// プラグインが返した未知のパスの累計。
    pub unknown_paths: u64,
}
```

TUI のヘッダに `predictor markov` / `predictor lstm→markov (12 fallbacks)` の形で
出す。`configured != active` のときは目立たせる。

`xtask bench accuracy` の結果にもこれを載せ、退避が起きた実行の数値を
「プラグインの精度」として読まないようにする。

### 設定

```toml
[system.predictor]
command = "/usr/libexec/preload-ng/recency.py"
args = []
user = "nobody"
timeout_ms = 5000        # 省略時は cycle/4
```

`[[system.plugin]]`（配列）と違い単数。予測器は 1 つしか選べない。

### 参照実装

`examples/plugins/recency.py` — 「最近使ったものほど次も使う」という LRU 的な
予測器。Markov より単純で、**比較対象として意味のある下限**になる。Markov が
これに勝てないなら、Markov 連鎖を維持する根拠が無いことになる。

## 段階と検証

| 段階 | 完了条件 |
|---|---|
| A | `score_exes` / `derive_map_scores` へ分割。既存 293 テストが通り、`derive_map_scores` の単体テストが入る |
| B | プロトコルの単体テスト（照合・範囲外・未知パス・版不一致） |
| C | 退避の単体テスト（タイムアウト・プラグイン死亡・応答遅延）と status 反映 |
| D | 実機で `recency.py` を動かし、`bench accuracy` で Markov と比較 |

### テスト

新規に必要なもの:

- `derive_map_scores` が分割前の `predict` と同じ map スコアを出すこと（段階 A の
  回帰）。既存の proptest（`predictor_scores_are_bounded`）も引き続き通ること。
- `scan_id` が一致しない応答を捨てること。**タイムアウトした tick の応答が次の
  tick に混ざらないこと。**
- 範囲外のスコアがその要素だけ捨てられ、他は通ること。
- タイムアウト時に fallback のスコアが使われ、`fallbacks` が増えること。
- プラグインが死んでいる間も tick が回り続けること。
- `configured != active` が status に現れること。

## 未解決の懸念

- **同期的な往復が tick を止める。** `predict` は同期なので、プラグインの応答待ちは
  そのまま tick の所要時間になる。cycle 20 秒に対しタイムアウト 5 秒なら許容範囲
  だが、`TickTimings.predict` を見て実測で確かめる必要がある。非同期化
  （前 tick の応答を次 tick で使う）は 1 サイクル分の遅れを持ち込むので、
  実測で問題が出るまでは採らない。
- **プラグインが嘘のスコアを返すことは防げない。** 全 exe に 1.0 を返せば予算を
  食い潰せる。プランナの予算上限が最終的な歯止めになるが、精度メトリクスは
  無意味になる。これは信用の問題で、技術的に防ぐものではない（プラグインを
  入れる判断は運用者がする）。`unknown_paths` と `fallbacks` は誤動作の検出に
  役立つが、悪意には効かない。
- **`recency.py` が Markov に勝った場合。** 参照実装が本命に勝つ可能性はある。
  その場合は Markov 連鎖の維持理由を問い直す材料になる — それも #4 の成果として
  受け入れる。
