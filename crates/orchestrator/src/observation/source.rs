#![forbid(unsafe_code)]

//! 観測の情報源。
//!
//! `/proc` の走査と fanotify の open 監視は、どちらも「何が使われているか」の
//! 証拠を出す部品であって、片方がもう片方を所有する関係にはない。ここで対等な
//! trait にし、[`CompositeScanner`](super::CompositeScanner) が束ねる。
//!
//! 情報源を差し替え可能にする目的は 3 つある。
//!
//! 1. fanotify 単独・procfs 単独・両方、という構成を設定で選べるようにする。
//! 2. 情報源 1 つの失敗でデーモンを落とさない。
//! 3. 外部プロセスの情報源（eBPF など）を後から同列に足せるようにする。

use crate::error::Error;
use crate::observation::{ObservationEvent, ScanWarning};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// 1 回の収集の結果。
///
/// 警告をイベント列と分けて返すのは、イベントがモデルを更新する事実であるのに対し、
/// 警告は「観測に穴が開いた」という別種の情報だから。混ぜると `ModelUpdater` が
/// 警告を無視するための分岐を持つことになる。
#[derive(Debug, Default)]
pub struct SourceOutput {
    pub events: Vec<ObservationEvent>,
    pub warnings: Vec<ScanWarning>,
}

impl SourceOutput {
    pub fn from_events(events: Vec<ObservationEvent>) -> Self {
        Self {
            events,
            warnings: Vec::new(),
        }
    }
}

pub trait ObservationSource: Send + Sync {
    /// この情報源が観測したイベントを返す。
    ///
    /// `ObsBegin` / `ObsEnd` / `MemStat` は含めない。観測の枠と、システム全体の
    /// メモリ状態は、個々の情報源ではなく合成側の責務。
    fn collect(&mut self, time: u64, scan_id: u64) -> Result<SourceOutput, Error>;

    /// 診断用の名前。ログと [`SourceStats`] に出る。
    fn name(&self) -> &str;

    /// 取りこぼしなどの統計。
    fn stats(&self) -> Option<SourceStats> {
        None
    }
}

/// 情報源の統計。
///
/// `events_dropped` を第一級のフィールドにするのは、取りこぼしが観測の穴であり、
/// 精度メトリクスの分母が欠けていることを意味するため。この意味は情報源が何で
/// あっても変わらない。一方 fanotify の `marked_mounts` のような固有の値は
/// [`detail`](Self::detail) に置き、汎用の型に特定実装の語彙を持ち込まない。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SourceStats {
    pub name: String,
    /// 起動以降に出したイベントの**累計**。
    ///
    /// 直近の tick 分ではなく累計にするのは、[`events_dropped`](Self::events_dropped)
    /// と意味を揃えるため。隣り合う 2 つの数の一方が瞬間値でもう一方が累計だと、
    /// 並べて読んだときに必ず取り違える。
    ///
    /// バースト的に報告する情報源（外部プラグインは典型的にそうなる）では、
    /// 瞬間値はほとんどの tick で 0 になり、動いていないように見えてしまう。
    /// 「この情報源は何か出しているか」に答えられるのは累計のほう。
    pub events_emitted: u64,
    /// 取りこぼした数の累計。fanotify のキュー溢れなど。
    pub events_dropped: u64,
    /// 情報源固有の値。
    pub detail: BTreeMap<String, u64>,
}

impl SourceStats {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            ..Default::default()
        }
    }

    pub fn with_detail(mut self, key: &str, value: u64) -> Self {
        self.detail.insert(key.to_string(), value);
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detail_entries_are_ordered_for_stable_display() {
        // BTreeMap を選ぶのは、TUI の行が tick ごとに並び替わらないため。
        let stats = SourceStats::new("fanotify")
            .with_detail("marked_mounts", 10)
            .with_detail("buffered_maps", 41)
            .with_detail("events_seen", 3183);

        let keys: Vec<&str> = stats.detail.keys().map(String::as_str).collect();
        assert_eq!(keys, vec!["buffered_maps", "events_seen", "marked_mounts"]);
    }

    #[test]
    fn stats_roundtrip_through_json() {
        // status ソケットに載るので往復できること。
        let stats = SourceStats::new("procfs").with_detail("cached_pids", 153);
        let line = serde_json::to_string(&stats).unwrap();
        let back: SourceStats = serde_json::from_str(&line).unwrap();
        assert_eq!(stats, back);
    }
}
