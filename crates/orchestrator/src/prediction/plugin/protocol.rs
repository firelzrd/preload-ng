#![forbid(unsafe_code)]

//! 予測器プラグインとの通信の契約。
//!
//! 観測プラグイン（`observation::plugin`）と同じ NDJSON だが、こちらは**双方向**。
//! tick ごとにデーモンが状態の差分を送り、プラグインがスコアを返す。
//!
//! # なぜ差分だけ送るのか
//!
//! `Stores` は実測で 13693 map・15225 エッジある。毎 tick 全量を線に載せるのは
//! 現実的でない。`ModelDelta` は既に「この tick で何が変わったか」をパス基準で
//! 持っているので、プラグインは自分の側に累積を組み立てられる。
//!
//! # なぜ exe のスコアだけ返させるのか
//!
//! map のスコアは `derive_map_scores` が exe スコアから機械的に導く。予測
//! アルゴリズムに依存しない変換なので、プラグインに返させると全実装が同じ式を
//! 書き直すことになり、しかも `MapKey`（パス + オフセット + 長さ）を線に載せる
//! 必要が出る。

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// プロトコルの版。互換性を壊す変更のときだけ上げる。
pub const PROTOCOL_VERSION: u32 = 1;

/// デーモンからプラグインへ。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DaemonMessage {
    /// 起動直後に 1 度だけ。
    Hello { protocol: u32, role: String },
    /// tick ごとの状態差分。これに対して [`PluginMessage::Scores`] を返す。
    Tick {
        scan_id: u64,
        /// モデル内部の論理時刻（秒）。
        model_time: u64,
        cycle_secs: u64,
        /// 現在走っている exe。
        running: Vec<PathBuf>,
        /// この tick で走り始めた exe。
        started: Vec<PathBuf>,
        /// この tick で止まった exe。
        stopped: Vec<PathBuf>,
        /// 初めて観測された exe。
        new_exes: Vec<PathBuf>,
        /// この周期にどれかの情報源が観測した exe（走っているかは問わない）。
        ///
        /// fanotify でしか見えない短命なプログラムは `running` にも `started` にも
        /// 入らない。「何が使われたか」はこれで分かる。後から足した欄なので、
        /// 受け取る側は無いものとして扱えるようにしておくこと（既定は空）。
        #[serde(default)]
        seen: Vec<PathBuf>,
    },
}

impl DaemonMessage {
    pub fn hello() -> Self {
        Self::Hello {
            protocol: PROTOCOL_VERSION,
            role: "predictor".to_string(),
        }
    }
}

/// プラグインからデーモンへ。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PluginMessage {
    /// 起動完了。スコアより前に 1 度だけ。
    Ready { name: String, protocol: u32 },
    /// [`DaemonMessage::Tick`] への応答。
    Scores {
        /// 対応する tick の `scan_id`。一致しないものは捨てられる。
        scan_id: u64,
        /// (exe のパス, 次のサイクルで必要になる確率 0.0..=1.0)。
        exes: Vec<(PathBuf, f32)>,
    },
    /// プラグイン側の異常。デーモンのログへ転送される。
    Warning { message: String },
}

/// 応答を受け入れるかどうかの判定結果。
#[derive(Debug, Clone, PartialEq)]
pub enum ScoreVerdict {
    /// 使える。範囲外だった要素は落としてある。
    Accepted {
        exes: Vec<(PathBuf, f32)>,
        /// 範囲外で落とした要素数。
        rejected: usize,
    },
    /// 求めた tick の応答ではない。捨てる。
    StaleScanId { expected: u64, got: u64 },
}

/// 応答を検査する。
///
/// `scan_id` の照合を必須にするのは、タイムアウトした tick の応答が次の tick に
/// 届いたときに、古いスコアで prefetch してしまうのを防ぐため。往復が 1 対 1 で
/// ある保証は、遅い相手がいる以上プロトコル側で作るしかない。
///
/// 範囲外のスコアは**クランプせず、その要素だけ落とす**。クランプすると壊れた
/// 予測器が正常に見えてしまい、`bench accuracy` の比較が意味を失う。落とした数は
/// 呼び出し側が数えて表に出す。
pub fn verify_scores(
    expected_scan_id: u64,
    scan_id: u64,
    exes: Vec<(PathBuf, f32)>,
) -> ScoreVerdict {
    if scan_id != expected_scan_id {
        return ScoreVerdict::StaleScanId {
            expected: expected_scan_id,
            got: scan_id,
        };
    }

    let before = exes.len();
    let exes: Vec<(PathBuf, f32)> = exes
        .into_iter()
        .filter(|(path, score)| {
            // NaN は比較で常に false になるので、この条件が同時に弾く。
            (0.0..=1.0).contains(score) && path.has_root()
        })
        .collect();

    ScoreVerdict::Accepted {
        rejected: before - exes.len(),
        exes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scores(scan_id: u64, exes: &[(&str, f32)]) -> ScoreVerdict {
        verify_scores(
            42,
            scan_id,
            exes.iter().map(|(p, s)| (PathBuf::from(*p), *s)).collect(),
        )
    }

    #[test]
    fn hello_has_the_predictor_role() {
        let line = serde_json::to_string(&DaemonMessage::hello()).unwrap();
        assert_eq!(line, r#"{"type":"hello","protocol":1,"role":"predictor"}"#);
    }

    #[test]
    fn a_matching_response_is_accepted() {
        let verdict = scores(42, &[("/usr/bin/a", 0.9), ("/usr/bin/b", 0.1)]);
        match verdict {
            ScoreVerdict::Accepted { exes, rejected } => {
                assert_eq!(exes.len(), 2);
                assert_eq!(rejected, 0);
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn a_response_for_another_tick_is_rejected() {
        // タイムアウトした tick の応答が次の tick に届く状況。古いスコアで
        // prefetch させない。
        let verdict = scores(41, &[("/usr/bin/a", 0.9)]);
        assert_eq!(
            verdict,
            ScoreVerdict::StaleScanId {
                expected: 42,
                got: 41
            }
        );
    }

    #[test]
    fn out_of_range_scores_are_dropped_not_clamped() {
        // クランプすると壊れた予測器が正常に見え、比較が意味を失う。
        let verdict = scores(
            42,
            &[
                ("/usr/bin/ok", 0.5),
                ("/usr/bin/high", 1.5),
                ("/usr/bin/negative", -0.1),
            ],
        );
        match verdict {
            ScoreVerdict::Accepted { exes, rejected } => {
                assert_eq!(exes.len(), 1);
                assert_eq!(exes[0].0, PathBuf::from("/usr/bin/ok"));
                assert_eq!(rejected, 2);
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn nan_is_dropped() {
        // NaN をそのまま入れると f16 変換を経て並べ替えが壊れる。
        let verdict = scores(42, &[("/usr/bin/a", f32::NAN), ("/usr/bin/b", 0.5)]);
        match verdict {
            ScoreVerdict::Accepted { exes, rejected } => {
                assert_eq!(exes.len(), 1);
                assert_eq!(rejected, 1);
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn relative_paths_are_dropped() {
        let verdict = scores(42, &[("bin/a", 0.5), ("/usr/bin/b", 0.5)]);
        match verdict {
            ScoreVerdict::Accepted { exes, rejected } => {
                assert_eq!(exes.len(), 1);
                assert_eq!(exes[0].0, PathBuf::from("/usr/bin/b"));
                assert_eq!(rejected, 1);
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn the_boundary_values_are_accepted() {
        let verdict = scores(42, &[("/a", 0.0), ("/b", 1.0)]);
        match verdict {
            ScoreVerdict::Accepted { rejected, .. } => assert_eq!(rejected, 0),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn an_empty_response_is_accepted() {
        // 「今回は何も予測しない」は正当な応答。退避と区別する。
        match scores(42, &[]) {
            ScoreVerdict::Accepted { exes, rejected } => {
                assert!(exes.is_empty());
                assert_eq!(rejected, 0);
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn a_tick_without_seen_still_parses() {
        // `seen` は後から足した欄。無い tick（古いデーモンの記録など）も読める。
        let line = r#"{"type":"tick","scan_id":1,"model_time":0,"cycle_secs":20,"running":[],"started":[],"stopped":[],"new_exes":[]}"#;
        match serde_json::from_str::<DaemonMessage>(line).unwrap() {
            DaemonMessage::Tick { seen, .. } => assert!(seen.is_empty()),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn messages_roundtrip() {
        let daemon = DaemonMessage::Tick {
            scan_id: 7,
            model_time: 140,
            cycle_secs: 20,
            running: vec![PathBuf::from("/usr/bin/a")],
            started: vec![],
            stopped: vec![PathBuf::from("/usr/bin/b")],
            new_exes: vec![PathBuf::from("/usr/bin/c")],
            seen: vec![PathBuf::from("/usr/bin/a"), PathBuf::from("/usr/bin/git")],
        };
        let line = serde_json::to_string(&daemon).unwrap();
        assert!(!line.contains('\n'));
        assert_eq!(
            serde_json::from_str::<DaemonMessage>(&line).unwrap(),
            daemon
        );

        let plugin = PluginMessage::Scores {
            scan_id: 7,
            exes: vec![(PathBuf::from("/usr/bin/a"), 0.25)],
        };
        let line = serde_json::to_string(&plugin).unwrap();
        assert_eq!(
            serde_json::from_str::<PluginMessage>(&line).unwrap(),
            plugin
        );
    }

    #[test]
    fn an_unknown_message_type_fails_to_parse() {
        assert!(serde_json::from_str::<PluginMessage>(r#"{"type":"future"}"#).is_err());
    }
}
