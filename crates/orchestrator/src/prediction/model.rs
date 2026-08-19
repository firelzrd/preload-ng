#![forbid(unsafe_code)]

//! 予測モデル。訓練・推論・永続化を 1 つの実装が持つ。
//!
//! # なぜ 3 つを 1 つにするのか
//!
//! 以前は訓練が `ModelUpdater`、推論が `Predictor`、永続化が固定スキーマに
//! 散っていた。Markov エッジは `Stores` に置かれ、訓練側と推論側の両方から
//! 触られていた。分けた結果として共有が必要になり、共有しているから分けられ
//! ない、という循環になっていた。
//!
//! モデルを差し替えるとは、**何を覚え、それをどう使い、どう保存するか**を
//! まとめて差し替えることに他ならない。3 つを別々の抽象にすると、差し替えの
//! たびに 3 か所を辻褄が合うように直す必要が出る。
//!
//! # 呼ばれる順番
//!
//! 1 tick につき [`PredictionModel::learn`] が先、[`PredictionModel::predict`]
//! が後。`learn` は `dopredict` の設定によらず必ず呼ばれる — prefetch を止めて
//! いる間もモデルは冷やさない。

use crate::domain::{ExeId, MapId};
use crate::observation::ModelDelta;
use crate::prediction::{Prediction, PredictorStatus};
use crate::stores::Stores;
use half::f16;
use rustc_hash::FxHashMap;
use std::path::PathBuf;

/// 予測モデル。
///
/// `Sync` を要求しない。`&mut self` を取り、エンジンが排他的に所有するので、
/// 参照を複数スレッドで共有する経路がそもそも無い。プロセス外のモデルはパイプの
/// 受信端（`Sync` でない）を持つため、使いもしない境界のために Mutex を挟む
/// ことになる。境界は実際に必要なものだけ書く。
pub trait PredictionModel: Send {
    /// 観測から学ぶ。1 tick に 1 回、`predict` より先に呼ばれる。
    ///
    /// `dopredict = false` でも呼ばれる。prefetch を止めている間に学習まで
    /// 止めると、再開したときのモデルが観測の空白を挟んだものになる。
    fn learn(&mut self, ctx: ModelContext<'_>);

    /// スコアを出す。
    ///
    /// exe と map の両方を返す。map スコアの導出を trait の外に固定しないのは、
    /// 一様重み（[`derive_map_scores`]）が**モデルの仮定**であって、アルゴリズム
    /// 非依存の変換ではないから。`map = 1 - Π(1 - exe)` は
    /// 「その exe が要るならその map も必ず要る」を意味する。辺に重みを持つ
    /// モデルはここで自分の式を使える。
    ///
    /// 重みを持たないモデルは [`derive_map_scores`] をそのまま使えばよい。
    fn predict(&mut self, ctx: ModelContext<'_>) -> Prediction;

    /// 永続化する状態。行が空なら何も保存されない。
    ///
    /// 名前と版を**自分で名乗る**ところが肝。呼び出し側が [`Self::name`] を
    /// 保存キーに使うと、退避先の状態を保存するプロセス外モデル
    /// （[`crate::prediction::PluginModel`]）が、走っているプラグインの名前で
    /// 内蔵モデルの行を書くことになる。書いた主体が名乗るなら食い違わない。
    ///
    /// `ExeId` は slotmap のキーで再起動をまたげないので、パスで書き出す。
    /// そのために `Stores` を渡す。
    ///
    /// 既定は「何も保存しない」。状態を持たないモデルはこれでよい。
    fn save_state(&self, _stores: &Stores) -> ModelState {
        ModelState::default()
    }

    /// 保存された状態から復元する。
    ///
    /// 名前と版の照合は**実装側**でする（[`ModelState::take_for`]）。呼び出し側が
    /// 判定できないのは、どの名前で書かれているべきかを知っているのが実装だけ
    /// だから。
    ///
    /// 既定は「何もしない」。
    fn load_state(&mut self, _state: ModelState, _stores: &Stores) {}

    /// 診断用の名前。
    ///
    /// プロセス外の実装では、実際にスコアを出した実装の名前になる（退避すると
    /// 変わる）。**永続化の照合キーには使わない** — そちらは
    /// [`Self::save_state`] が名乗る。
    fn name(&self) -> &str;

    /// 覚えている項目の数。status に出す。
    ///
    /// `None` は「観測できない」。プロセス外のモデルは自分の状態を自分で持って
    /// いるので、デーモンからは数えられない。0 を返すと「空のモデル」と区別が
    /// つかなくなるので、分からないことを分からないと言う。
    fn size(&self) -> Option<usize>;

    /// プロセス外の実装だけが意味のある値を返す。
    ///
    /// 退避したことを表に出すための口。設定したモデルと実際に動いている実装が
    /// 食い違っていることに気づけないと、利用者は自分のモデルを評価している
    /// つもりでベンチの数字を読むことになる。
    fn status(&self) -> Option<PredictorStatus> {
        None
    }
}

/// 1 tick 分の文脈。`learn` と `predict` の両方に同じものを渡す。
///
/// 引数を並べずに構造体にするのは、`Stores` を読める実装と読めない実装で必要な
/// ものが違い、今後も増えうるため。呼び出し側で位置を取り違える余地も消える。
///
/// `learn` と `predict` で型を分けていないのは、同じ tick の同じ `Stores` を
/// 見るから。分けても中身が同じものを 2 つ保守することになる。
#[derive(Clone, Copy)]
pub struct ModelContext<'a> {
    /// 累積された全体状態。プロセス外の実装は読めない。
    pub stores: &'a Stores,
    /// この tick で何が変わったか。
    ///
    /// `Stores` を読めない実装（プロセス外のモデル）が自前の状態を保つための
    /// 唯一の入力。`&Stores` を読める実装は無視してよい。
    pub delta: &'a ModelDelta,
    /// この tick の連番。
    ///
    /// プロセス外の実装が要求と応答を対応づけるのに使う。`model_time` を代用
    /// できないのは、`cycle` が 1 秒未満のとき `as_secs()` が 0 になり
    /// `model_time` が進まないため。
    pub scan_id: u64,
    /// サイクル長。モデルが減衰などの時間換算に使う。
    pub cycle: std::time::Duration,
}

/// モデルが永続化する 1 行。
///
/// 形はモデルが決め、保管はリポジトリが担う。SQLite 側は
/// `model_state(model_name, version, key_a, key_b, values_json)` の 1 テーブルで、
/// `keys` が `key_a` / `key_b` に、`values` が JSON の数値配列になる。
///
/// 値を BLOB ではなく JSON にするのは、`sqlite3` で開いて中身が読めるように
/// するため。1 行ごとの並びの意味はモデルの中にしかないが、少なくとも数値は
/// 目で確認できる。
#[derive(Debug, Clone, PartialEq)]
pub struct ModelRow {
    /// 主キー。単項のモデルなら 1 つ、対を扱うモデルなら 2 つ。
    ///
    /// 3 つ以上は保管側が受け付けない。`WHERE key_a = '/usr/bin/vim'` で
    /// 引ける形を優先した結果で、必要になればテーブルの移行が要る。
    pub keys: Vec<PathBuf>,
    /// 値。並びの意味はモデルが決める。
    ///
    /// f32 ではなく f64 なのは、秒数のような大きい整数を通すため。f32 は
    /// 2^24 秒（約 194 日のモデル時間）で刻みが 1 秒より粗くなる。
    pub values: Vec<f64>,
}

/// 永続化されたモデル状態のひとかたまり。
///
/// 既定（空）は「保存するものが無い」を表す。リポジトリは行が空なら何も
/// 書かない。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ModelState {
    /// 書いたモデルの名前。
    pub name: String,
    /// 値の並びの版。並びを変えたら上げること。上げれば古い行は読み込み時に
    /// 捨てられる。上げ忘れると黙って誤読する。
    pub version: u32,
    pub rows: Vec<ModelRow>,
}

impl ModelState {
    /// 今のモデルが読んでよい行だけを取り出す。
    ///
    /// 名前か版が食い違ったら**捨てる**。値は位置で意味が決まるので、別の
    /// モデルが書いた行や古い並びの行を読むと、失敗せずに間違った値になる。
    /// 静かに壊れるより、学習をやり直すほうがよい。
    pub fn take_for(self, name: &str, version: u32) -> Vec<ModelRow> {
        if self.name == name && self.version == version {
            return self.rows;
        }
        if !self.rows.is_empty() {
            tracing::info!(
                stored_model = %self.name,
                stored_version = self.version,
                current_model = %name,
                current_version = version,
                rows = self.rows.len(),
                "discarding persisted model state: it was written by a different model or layout"
            );
        }
        Vec::new()
    }
}

/// exe スコアから map スコアを導く既定の式。
///
/// `map_score = 1 - Π(1 - exe_score)` を、その map を使う exe 全体で畳む
/// （「どれか 1 つでも必要になる確率」）。
///
/// **これはモデル非依存の変換ではない。** `P(map が要る | その map を使う exe が
/// 要る) = 1` を仮定している。辺に重み `w` を持つモデルなら
/// `1 - Π(1 - exe_score × w)` になる。今の [`crate::stores::ExeMapIndex`] は
/// 辺に値を持てないので重みは常に 1 で、その仮定の下ではこの式が正しい。
///
/// 4 レーンの並列アキュムレータを使うのは、多数の exe に紐づく map で
/// コンパイラが自動ベクトル化できるようにするため。
pub fn derive_map_scores(
    stores: &Stores,
    exe_scores: &FxHashMap<ExeId, f16>,
) -> FxHashMap<MapId, f16> {
    let mut map_scores =
        FxHashMap::with_capacity_and_hasher(stores.maps.iter().count(), Default::default());

    for (map_id, _map) in stores.maps.iter() {
        let mut acc = [1.0f32; 4];
        let mut lane = 0usize;
        for exe_id in stores.exe_maps.exes_for_map(map_id) {
            let exe_score = exe_scores
                .get(&exe_id)
                .copied()
                .unwrap_or(f16::ZERO)
                .to_f32();
            acc[lane] *= 1.0 - exe_score;
            lane = (lane + 1) & 3;
        }
        let not_needed = acc[0] * acc[1] * acc[2] * acc[3];
        let needed = (1.0 - not_needed).clamp(0.0, 1.0);
        map_scores.insert(map_id, f16::from_f32(needed));
    }

    map_scores
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(a: &str, values: &[f64]) -> ModelRow {
        ModelRow {
            keys: vec![PathBuf::from(a)],
            values: values.to_vec(),
        }
    }

    #[test]
    fn matching_name_and_version_keeps_the_rows() {
        let state = ModelState {
            name: "markov".into(),
            version: 1,
            rows: vec![row("/usr/bin/vim", &[1.0])],
        };
        assert_eq!(state.take_for("markov", 1).len(), 1);
    }

    #[test]
    fn a_different_model_name_discards_the_rows() {
        // 別のモデルが書いた値を今のモデルの並びとして読むと、失敗せずに
        // 間違った値になる。捨てるのが正しい。
        let state = ModelState {
            name: "recency".into(),
            version: 1,
            rows: vec![row("/usr/bin/vim", &[1.0])],
        };
        assert!(state.take_for("markov", 1).is_empty());
    }

    #[test]
    fn a_different_version_discards_the_rows() {
        let state = ModelState {
            name: "markov".into(),
            version: 1,
            rows: vec![row("/usr/bin/vim", &[1.0])],
        };
        assert!(state.take_for("markov", 2).is_empty());
    }
}
