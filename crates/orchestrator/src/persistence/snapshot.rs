#![forbid(unsafe_code)]

use crate::domain::MapKey;
use crate::prediction::ModelState;
use std::path::PathBuf;
use std::time::SystemTime;

/// 保存する形の版。
///
/// 2 で、モデル固有の列（`markovs` テーブル、`exe_maps.prob`）が
/// [`ModelState`] に置き換わった。1 の DB は読めない。
pub const SNAPSHOT_SCHEMA_VERSION: u32 = 2;

#[derive(Debug, Clone)]
pub struct StoresSnapshot {
    pub meta: SnapshotMeta,
    pub state: StateSnapshot,
}

#[derive(Debug, Clone)]
pub struct SnapshotMeta {
    pub schema_version: u32,
    pub app_version: Option<String>,
    pub created_at: Option<SystemTime>,
}

/// 保存されている全体。
///
/// **観測の記帳とモデルの状態を分けている。** 前者はどのモデルを使っていても
/// 同じ形で、後者はモデルが形を決める。以前は Markov 専用の列がここに直接
/// 生えており、別のモデルを持ち込むと置き場が無かった。
#[derive(Debug, Clone, Default)]
pub struct StateSnapshot {
    pub model_time: u64,
    pub last_accounting_time: u64,
    pub exes: Vec<ExeRecord>,
    pub maps: Vec<MapRecord>,
    pub exe_maps: Vec<ExeMapRecord>,
    /// 予測モデルが自分で形を決めた状態。空なら保存するものが無い。
    pub model: ModelState,
}

#[derive(Debug, Clone)]
pub struct ExeRecord {
    pub path: PathBuf,
    pub total_running_time: u64,
    pub last_seen_time: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct MapRecord {
    pub path: PathBuf,
    pub offset: u64,
    pub length: u64,
    pub update_time: u64,
}

/// exe がこの map を使う、という辺。
///
/// 重みは持たない。以前は `prob: f32` があったが、[`crate::stores::ExeMapIndex`]
/// は辺に値を持てないので、常に 1.0 を書いて読み捨てるだけの列だった。重みは
/// モデルの持ち物なので、必要になれば [`ModelState`] 側で表現する。
#[derive(Debug, Clone)]
pub struct ExeMapRecord {
    pub exe_path: PathBuf,
    pub map_key: MapKey,
}
