# 予測モデルに訓練・推論・永続化を集める

Date: 2026-08-20
Status: Accepted
Related: `docs/superpowers/specs/2026-08-20-predictor-plugin-design.md`

## 経緯

プラグイン API（4 分割）の完了後、「永続化とマップ重みはデータ型に紐付いている
のだから予測モデルの責務ではないか」という指摘を受けた。調べた結果、**指摘が
正しく、それ以前の私の説明は誤りだった**。本書はその是正。

以前私はこう論じた — 「Markov エッジが `Stores` にあるのは `ModelUpdater` と
`Predictor` の 2 者が共有するためで、2 者が共有する状態はどちらの持ち物にも
できない」。しかしその 2 者は **1 つのモデルの訓練側と推論側**である。共有は
分割の結果であって、分割を正当化する理由にはならない。論証が循環していた。

## 検証済みの事実

現行コード（`df40eae`）で確認済み。

1. **マップ重みの置き場が無い。** `ExeMapIndex` は
   `FxHashMap<ExeId, FxHashSet<MapId>>` の双方向集合で、辺に値を持てない
   （`stores/exe_map_index.rs:7-10`）。
2. **にもかかわらずスキーマには重みがある。** `ExeMapRecord.prob: f32`
   （`persistence/snapshot.rs:51`）は SQLite に書かれ（`repo.rs:157,163`）
   読み戻される（`repo.rs:274`）が、エンジンは常に `prob: 1.0` を書き
   （`engine.rs:512`）、読み戻した値は `ExeMapIndex` が保持できないので捨てられる。
   **定数 1.0 を往復するだけで誰も使わない列**。
3. **`derive_map_scores` はモデルの仮定を機械的変換として偽装している。**
   `map_score = 1 - Π(1 - exe_score)`（`prediction/predictor.rs`）は
   `P(map が必要 | exe が必要) = 1.0` を暗黙に仮定する。重みがあれば
   `1 - Π(1 - exe_score × edge_prob)` になり、`edge_prob` は学習される値。
   **プラグイン予測器は map ごとの重みを表現できない。**
4. **`DefaultModelUpdater` は Markov の訓練をしている。**
   `prune_inactive`（`:165`）、活動中 exe 間の辺生成（`:167-184`）、
   `both_running_time` 加算と `edge.update_state(.., self.decay)`（`:198-206`）。
   名前は汎用だが中身はモデル固有。
5. **`ModelDelta.new_edges` は書かれるだけで誰も読まない。** 定義
   （`model_updater.rs:19`）と `push`（`:181`）以外に参照が無い。
6. `stores.markov` の参照は 13 箇所で、内訳は推論 2・訓練 2・status 1・
   dump 1・スナップショット 5・テスト 2。移設は追跡可能な範囲。

## 目的

- 訓練・推論・永続化を 1 つのモデルに集め、モデルを差し替えたときに全部が
  一緒に入れ替わるようにする。
- マップ重みを**表現できる**ようにする（学習させるかは別の判断）。
- 永続化スキーマからモデル固有の形を追い出す。
- 死んだフィールド（`ExeMapRecord.prob`、`ModelDelta.new_edges`）を消す。

## 非スコープ

- **マップ重みを実際に学習させること。** 表現可能にするのは構造の是正だが、
  学習させるのは予測の振る舞いの変更であり、`bench accuracy` で測ってから
  入れるべき別の変更。現行の Markov モデルは重み 1.0 のまま据え置く。
- 予測アルゴリズムそのものの改良。
- プラグインプロトコルの版上げ。exe スコアのみの契約は v1 として据え置き、
  map 重みは後方互換な任意フィールドとして後から足せる。

## 設計

### 責務の再配置

| 種類 | 内容 | 現在地 | 移動先 |
|---|---|---|---|
| 観測の記帳 | どの exe / map が存在するか、exe→map 辺、active set | `Stores` | 変更なし |
| モデルの訓練 | Markov エッジ、（将来の）map 重み | `ModelUpdater` | **モデル** |
| モデルの推論 | スコア付け | `Predictor` | **モデル** |
| モデルの永続化 | `MarkovRecord` | エンジン + 固定スキーマ | **モデル** |

### `PredictionModel`

`Predictor` を置き換える。

```rust
pub trait PredictionModel: Send {
    /// 観測から学ぶ。今 `DefaultModelUpdater` が markov に対してしていること。
    fn learn(&mut self, ctx: LearnContext<'_>);

    /// スコアを出す。
    ///
    /// exe と map の両方を返す。map スコアの導出を trait の外に固定しないのは、
    /// 一様重み（`derive_map_scores`）がモデルの仮定であってアルゴリズム非依存の
    /// 変換ではないから。重みを持つモデルはここで自分の式を使える。
    fn predict(&mut self, ctx: PredictContext<'_>) -> Prediction;

    /// 永続化する状態。行が空なら保存しない。
    fn save_state(&self, stores: &Stores) -> ModelState {
        ModelState::default()
    }

    /// 保存された状態から復元する。名前と版の照合は実装側でする。
    fn load_state(&mut self, state: ModelState, stores: &Stores) {}

    /// 診断用の名前。**永続化の照合キーには使わない。**
    fn name(&self) -> &str;

    /// 保持している要素数。数えられないなら `None`。
    fn size(&self) -> Option<usize>;

    /// プロセス外モデルの状態。内蔵モデルは `None`。
    fn status(&self) -> Option<PredictorStatus> {
        None
    }
}
```

**訂正 1（実装中に判明）**: 当初は `snapshot() -> Vec<ModelRow>` と
`snapshot_version()` を分け、呼び出し側が `name()` を保存キーに使う想定だった。
これは壊れる。プロセス外モデルは**退避先の状態**を保存するが、その `name()` は
実際に動いている実装の名前（退避すると変わる）なので、走っているプラグインの
名前で内蔵モデルの行を書いてしまう。名前と版は**書いた主体が名乗る**必要が
あり、`ModelState` ごと受け渡す形にした。

**訂正 2（実装中に判明）**: `learn` と `predict` を分ける理由として
「update 段と predict 段のあいだの 18〜24 ms をプラグインが使える」と書いたが、
これは誤り。`learn` は `updater.apply` の結果を必要とするので、その 18〜24 ms
より**後**にしか置けない。実際の間隔はごくわずかで、意味のあるパイプライン化は
起きない。

分ける本当の理由は、**`dopredict = false` の間も学習を続けられること**。
`learn` は設定によらず毎 tick 呼ばれるので、prefetch を止めているあいだも
内蔵モデルは訓練され、プラグインには tick が届き続ける。1 つの
`score_exes` に畳んでいると、prefetch を止めた瞬間にモデルが冷え始める。

### 永続化

モデルは行の**形**を決め、リポジトリは**保管**だけを担う。

```rust
/// モデルが永続化する 1 行。
pub struct ModelRow {
    /// 主キー。単項モデルなら 1 つ、対を扱うモデルなら 2 つ。
    pub keys: Vec<PathBuf>,
    /// 値。並びの意味はモデルが決める。
    pub values: Vec<f32>,
}
```

SQLite 側は 1 テーブル。

```sql
CREATE TABLE model_state (
    model_name TEXT NOT NULL,
    version    INTEGER NOT NULL,
    key_a      TEXT NOT NULL,
    key_b      TEXT,           -- 単項モデルは NULL
    values     TEXT NOT NULL,  -- JSON の数値配列
    PRIMARY KEY (model_name, key_a, key_b)
);
```

決めごと:

- **値は JSON の数値配列**。現行の `markovs` テーブルは `time_to_leave` と
  `transition_prob` を rkyv の BLOB として持っており、`sqlite3` で開いても
  中身が読めない。JSON にするのは現状の維持ではなく**改善**で、値の並びが
  目で確認できるようになる。Markov なら 1 行 21 個の数値（`time_to_leave` 4 +
  `transition_prob` 16 + `both_running_time` 1）で、行数は現行の
  `markovs` テーブルと同じ。
- **数値は f64 で持つ**。`both_running_time` は u64 の秒数で、f32 では
  2^24 秒（約 194 日のモデル時間）を超えたところで刻みが 1 秒より粗くなる。
  JSON のテキスト表現では f64 にしても費用が変わらないので、精度の崖を
  作らない側を選ぶ。
- **`model_name` と `version` が一致しない行は読み込み時に捨てる。** 位置で
  詰めた値の並びは、レイアウトを変えると黙って誤読される。既に
  `PreloadEngine::load` は「今の `mapprefix` が許さない map を起動時に捨てる」
  方針を持っており、それをモデルへ広げる形になる。
- 捨てたときは `info!` で件数を報告する。黙って学習をやり直させない。

`StateSnapshot` から `markov_edges` が消え、`ExeMapRecord.prob` も消える。

```rust
pub struct StateSnapshot {
    pub model_time: u64,
    pub last_accounting_time: u64,
    pub exes: Vec<ExeRecord>,
    pub maps: Vec<MapRecord>,
    pub exe_maps: Vec<ExeMapRecord>,   // prob 削除
    pub model: ModelState,             // 追加
}

pub struct ModelState {
    pub name: String,
    pub version: u32,
    pub rows: Vec<ModelRow>,
}
```

### `MarkovModel`

`MarkovPredictor` と `DefaultModelUpdater` の markov 部分を統合する。
`MarkovGraph` と `EdgeKey` は `stores/` から `prediction/markov/` へ移る。

- `learn` — `prune_inactive`、活動中 exe 間の辺生成、`both_running_time` 加算、
  `update_state`。
- `predict` — 現行の `score_exes` に `derive_map_scores` を続けたもの。
- `snapshot` / `restore` — `keys: [exe_a, exe_b]`、`values` は 21 個。

`ExeId` は slotmap のキーで再起動をまたげないので、`restore` は
`stores.exes.id_by_key()` でパスから引き直す。現行の
`stores_from_snapshot` と同じ扱い。

### 影響の受け止め

- `Counts::markov_edges` → `Counts::model_entries`（`model.size()`）。特定
  モデルの語彙を汎用の型から追い出す。
- `ModelDelta.new_edges` を削除（事実 5）。
- `Services.predictor: Box<dyn Predictor + Send>` →
  `Services.model: Box<dyn PredictionModel + Send>`。
- `PluginPredictor` → `PluginModel`。`learn` で退避先を訓練してから tick を
  送り、`predict` で応答を待つ。**永続化は退避先へ委譲する** — プラグインの
  モデルは別プロセスの持ち物で中身が見えないが、退避先の状態は保存する価値が
  ある（プラグインを外したときに冷えたモデルにならない）。
- `ModelDelta` に `period`（この tick が記帳したモデル時間の秒数）を足す。
  `learn` が `updater.apply` の後に走るので、`last_accounting_time` からは
  もう計算し直せない。
- `TickTimings` に `learn` を足す。学習と推論は別の段として測る。
- `STATUS_SCHEMA_VERSION` を 2 へ。`counts.markov_edges` が
  `counts.model_entries: Option<usize>` になり、名前も型も変わる。
- rkyv への依存が消える。`markovs` テーブルの BLOB 以外に使い道が無かった。

### 移行

**訂正 3（実装後に検証）**: 当初「版が違うスナップショットは捨てて空から
始める」と書いたが、実際に v1 の DB を作って試したところ**そうする必要が
無かった**。SQL のマイグレーションが `markovs` を落とし `exe_maps.prob` を
外すので、exe / map / exe-map 辺はそのまま意味を保って移行する。失われるのは
学習済みの Markov 状態だけで、それは運転し直せば再構築される。

つまり `SNAPSHOT_SCHEMA_VERSION` は 2 へ上げるが、**v1 の DB は読める**。
観測の記帳まで捨てるのは、移行できるものを捨てるだけ損だった。

## 結果

全段階を一括で実施した（利用者の選択）。

- テスト 316 → 327（全て通過）、`xtask gate` 通過。
- 実機（非 root、`--no-prefetch`）で確認したこと:
  - 保存後の DB に `markovs` が無く、`exe_maps.prob` も無く、`model_state` が
    4095 行（`markov` / version 1）。
  - 1 行が `sqlite3` で読める:
    `[0.0,...,0.0,11.0]`（末尾が `both_running_time`）。
  - 再起動で復元して学習が継続する（同じ辺の `both_running_time` が 11 → 19）。
  - `model_name` を書き換えた DB、`version` を書き換えた DB のどちらも、
    行数付きの `info!` を出して捨てる。
  - プラグイン（`recency.py`）を設定して起動すると、退避 0 回でプラグインが
    答えつつ、保存される状態は `markov` 名義。プラグインを外して再起動すると
    その状態を引き継ぐ（7 → 15、破棄なし）。

## 段階と検証

| 段階 | 内容 | 完了条件 |
|---|---|---|
| A | `PredictionModel` trait と `ModelRow` を定義。`MarkovModel` に markov を集約（`Stores` から移設） | 既存 316 テストが通る |
| B | 永続化を `model_state` テーブルへ。`prob` と `markov_edges` を削除 | 往復テスト。名前・版の不一致で捨てることのテスト |
| C | `PluginPredictor` → `PluginModel`。`learn`/`predict` へ分割 | 既存のプラグインテストが通る |
| D | `Counts::model_entries`、TUI 反映、死んだフィールド削除 | 描画テスト |
| E | 実機確認 | `xtask gate`、デーモンが状態を保存・復元できること |

### テスト

新規に必要なもの:

- `MarkovModel` の `snapshot` → `restore` 往復で、エッジの値が保たれること。
- `restore` が別の `model_name` の行を捨てること。
- `restore` が別の `version` の行を捨てること。
- `restore` が `Stores` に無い exe の行を捨てること（パスから ID を引けない）。
- `learn` が現行の `DefaultModelUpdater` と同じエッジ状態を作ること（段階 A の
  回帰）。
- `predict` が分割前と同じスコアを出すこと。

## 未解決の懸念

- **値の位置依存。** 21 個の並びの意味はモデルの中にしかない。`version`
  で誤読は防げるが、`sqlite3` で覗いたときに何番目が何かは分からない。行数を
  保つこととの引き換えとして受け入れる（EAV にすると 21 倍の行数になる）。
  現行の rkyv BLOB も同じ位置依存を持ちつつ版の照合が無いので、後退では
  なく前進。
- **キーは 2 本まで。** `key_a` / `key_b` の 2 列に固定する。3 つ以上のキーを
  要求するモデルはテーブルの移行が要る。今のところ単項（exe ごと）と対
  （exe ペア）以外の形が必要になる見込みが無いので、汎用性より
  `WHERE key_a = '/usr/bin/vim'` で引ける形を採る。
- **マップ重みは表現可能になるだけで、学習はしない。** 構造の是正と振る舞いの
  変更を混ぜないため。学習を入れるかは `bench accuracy` で測ってから決める。
- **既存の状態 DB を捨てる。** マイグレーションを書く価値より、明示的に
  捨てて再学習させるほうが単純で安全と判断した。
