#![forbid(unsafe_code)]

use crate::domain::{MapSegment, MemStat};
use std::path::Path;
use std::sync::Arc;

#[derive(Debug, Clone)]
pub enum ObservationEvent {
    ObsBegin {
        time: u64,
        scan_id: u64,
    },
    ExeSeen {
        path: Arc<Path>,
        pid: u32,
        /// この観測が何を言っているか。
        ///
        /// **`ProcMaps` だけが「今このプロセスが存在する」を意味する。**
        /// `FileOpen` は「観測窓の中でこの exe がファイルを開いた」であって、
        /// もう終了しているかもしれない。5ms で終わる `git --version` も
        /// fanotify から見れば「開いた」であり、それを実行中と記帳すると
        /// **その tick はスコア 0 になって温められない** — 短命で頻繁に走る
        /// プログラムこそ prefetch の対象なのに、それが最も温まらなくなる。
        ///
        /// 活動集合（[`crate::stores::ActiveSet`]）にはどちらも入れてよい。
        /// そちらが問うのは「最近使われたか」で、両方が答えられる。
        origin: ObservationOrigin,
    },
    MapSeen {
        exe_path: Arc<Path>,
        map: MapSegment,
        origin: ObservationOrigin,
    },
    MemStat {
        mem: MemStat,
    },
    ObsEnd {
        time: u64,
        scan_id: u64,
        warnings: Vec<ScanWarning>,
    },
}

/// `MapSeen` がどこから来たか。
///
/// モデル更新は両者を同じに扱う（どちらも「この exe はこのファイルを使う」の証拠）
/// が、精度計測は区別しなければならない。`ProcMaps` は「今マップされている」で
/// あって「今開かれた」ではないため、既に走っているプロセスのマップを的中と
/// 数えると precision が実態より高く出る。的中判定に使えるのは `FileOpen` だけ。
///
/// **部品としての情報源は [`ObservationSource`](super::ObservationSource)。**
/// こちらはイベントに付く標識で、どの情報源が出したかを表すに過ぎない。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObservationOrigin {
    /// `/proc/[pid]/maps` 由来。観測時点でマップされている。
    ProcMaps,
    /// fanotify `FAN_OPEN` 由来。観測窓の中で実際に open された。
    FileOpen,
}

pub type Observation = Vec<ObservationEvent>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScanWarning {
    MapScanFailed {
        pid: u32,
        reason: String,
    },
    /// 情報源そのものが収集に失敗した。
    ///
    /// 観測は縮むが tick は続く。これを `Err` として上へ返すと `tick()` の `?` を
    /// 経てデーモンが終了するので、一過性の失敗で常駐が落ちることになる。
    SourceFailed {
        source: String,
        reason: String,
    },
}
