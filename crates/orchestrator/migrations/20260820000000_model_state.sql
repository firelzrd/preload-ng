-- 予測モデルの状態を、モデル非依存の 1 テーブルにまとめる。
--
-- 以前は Markov 専用の `markovs` テーブルがあり、別のモデルを持ち込むと状態の
-- 置き場が無かった。行の形はモデルが決め、ここは保管だけをする。
--
-- `values_json` は数値の JSON 配列。BLOB にしないのは `sqlite3` で開いて中身が
-- 読めるようにするため（`markovs` は rkyv の BLOB で、開いても読めなかった）。
-- 並びの意味はモデルの中にしかないので、`version` で照合する。版が違えば
-- 読み込み時に捨てられる。
--
-- `key_b` は単項のモデルでは空文字。NULL にしないのは、SQLite の UNIQUE 索引が
-- NULL を互いに異なるものとして扱い、主キーの重複を防げなくなるため。
CREATE TABLE IF NOT EXISTS model_state (
    model_name  TEXT NOT NULL,
    version     INTEGER NOT NULL,
    key_a       TEXT NOT NULL,
    key_b       TEXT NOT NULL,
    values_json TEXT NOT NULL,
    PRIMARY KEY (model_name, key_a, key_b)
);

DROP TABLE IF EXISTS markovs;

-- `prob` は常に 1.0 が書かれ、読み戻しても `ExeMapIndex` が保持できずに
-- 捨てられていた。重みはモデルの持ち物なので `model_state` 側で表現する。
ALTER TABLE exe_maps DROP COLUMN prob;
