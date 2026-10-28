#![forbid(unsafe_code)]

//! Contract for communicating with predictor plugins.
//!
//! The same NDJSON as observation plugins (`observation::plugin`), but **bidirectional**. Each
//! tick the daemon sends a delta of the state and the plugin returns scores.
//!
//! # Why only deltas are sent
//!
//! `Stores` measured 13693 maps and 15225 edges. Sending all of it over the wire every tick is
//! not realistic. `ModelDelta` already holds "what changed in this tick" keyed by path, so the
//! plugin can build up the accumulated state on its own side.
//!
//! # Why plugins return only exe scores
//!
//! Map scores are derived mechanically from exe scores by `derive_map_scores`. It is a transform
//! that does not depend on the prediction algorithm, so having plugins return them would make
//! every implementation rewrite the same formula, and would also require sending `MapKey` (path
//! + offset + length) over the wire.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Protocol version. Bumped only for incompatible changes.
pub const PROTOCOL_VERSION: u32 = 1;

/// From the daemon to the plugin.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DaemonMessage {
    /// Sent once, right after startup.
    Hello { protocol: u32, role: String },
    /// State delta for each tick. Answered with [`PluginMessage::Scores`].
    Tick {
        scan_id: u64,
        /// Logical time inside the model (seconds).
        model_time: u64,
        cycle_secs: u64,
        /// Exes currently running.
        running: Vec<PathBuf>,
        /// Exes that started running in this tick.
        started: Vec<PathBuf>,
        /// Exes that stopped in this tick.
        stopped: Vec<PathBuf>,
        /// Exes observed for the first time.
        new_exes: Vec<PathBuf>,
        /// Exes observed by any source in this period (whether running or not).
        ///
        /// Short-lived programs visible only through fanotify appear in neither `running` nor
        /// `started`. This tells "what was used". The field was added later, so receivers must
        /// be able to treat it as absent (the default is empty).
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

/// From the plugin to the daemon.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PluginMessage {
    /// Startup finished. Sent once, before any scores.
    Ready { name: String, protocol: u32 },
    /// Response to [`DaemonMessage::Tick`].
    Scores {
        /// `scan_id` of the tick being answered. Responses that do not match are discarded.
        scan_id: u64,
        /// (exe path, probability 0.0..=1.0 that it is needed in the next cycle).
        exes: Vec<(PathBuf, f32)>,
    },
    /// A problem on the plugin side. Forwarded to the daemon's log.
    Warning { message: String },
}

/// Result of deciding whether to accept a response.
#[derive(Debug, Clone, PartialEq)]
pub enum ScoreVerdict {
    /// Usable. Out-of-range entries have been removed.
    Accepted {
        exes: Vec<(PathBuf, f32)>,
        /// Number of entries removed for being out of range.
        rejected: usize,
    },
    /// Not the response to the requested tick. Discarded.
    StaleScanId { expected: u64, got: u64 },
}

/// Checks a response.
///
/// Matching `scan_id` is mandatory so that when the response to a timed-out tick arrives during
/// the next tick, prefetch does not run on stale scores. With a slow peer, the only way to
/// guarantee that round trips are one-to-one is in the protocol.
///
/// Out-of-range scores are **not clamped; only those entries are dropped**. Clamping would make a
/// broken predictor look healthy and make `bench accuracy` comparisons meaningless. The caller
/// counts the dropped entries and makes the number visible.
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
            // NaN always compares false, so this condition rejects it as well.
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
        // The response to a timed-out tick arrives during the next tick. Do not let prefetch
        // run on stale scores.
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
        // Clamping would make a broken predictor look healthy and the comparison meaningless.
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
        // Passing NaN through would break sorting after the f16 conversion.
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
        // "Predict nothing this time" is a valid response. Keep it distinct from a fallback.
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
        // `seen` was added later. Ticks without it (records from older daemons, etc.) still parse.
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
