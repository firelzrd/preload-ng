#![forbid(unsafe_code)]

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// 外部プロセスとして起動する観測プラグイン。
///
/// ```toml
/// [[system.plugin]]
/// name = "pinned"
/// command = "/usr/libexec/preload-ng/pinned.py"
/// args = ["/etc/preload-ng/pinned.list"]
/// user = "nobody"
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginSpec {
    /// 診断に出る名前。情報源の名前としてログと status に現れる。
    pub name: String,

    /// 起動するコマンド。絶対パスで書くこと。
    pub command: PathBuf,

    #[serde(default)]
    pub args: Vec<String>,

    /// exec の前に降格するユーザ名。
    ///
    /// preload-ng は root + `CAP_SYS_ADMIN` で常駐する。第三者のコードを同じ特権で
    /// 走らせない、というのがプラグインをプロセス外に置く主な理由のひとつなので、
    /// 監視に root が要らないなら指定するのが望ましい。
    #[serde(default)]
    pub user: Option<String>,
}

/// 外部プロセスとして起動する予測器プラグイン。
///
/// ```toml
/// [system.predictor]
/// command = "/usr/libexec/preload-ng/recency.py"
/// user = "nobody"
/// timeout_ms = 5000
/// ```
///
/// 観測プラグイン（`[[system.plugin]]`）と違い単数。予測器は 1 つしか選べない。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PredictorSpec {
    pub command: PathBuf,

    #[serde(default)]
    pub args: Vec<String>,

    /// exec の前に降格するユーザ名。
    #[serde(default)]
    pub user: Option<String>,

    /// 応答を待つ上限（ミリ秒）。省略時は `cycle` の 1/4。
    ///
    /// これは tick 全体の予算を予測器が食い潰さないための上限であって、
    /// プラグインの応答時間の目安ではない。超えた tick は内蔵の予測器へ退避する。
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}
