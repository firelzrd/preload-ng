#![forbid(unsafe_code)]

//! Observation sources.
//!
//! Scanning `/proc` and watching opens with fanotify are both components that produce
//! evidence of "what is being used"; neither owns the other. Here they are peer traits, and
//! [`CompositeScanner`](super::CompositeScanner) combines them.
//!
//! Making sources replaceable has three purposes.
//!
//! 1. Let the configuration choose fanotify only, procfs only, or both.
//! 2. Do not take the daemon down when one source fails.
//! 3. Allow external-process sources (eBPF and so on) to be added later on an equal footing.

use crate::error::Error;
use crate::observation::{ObservationEvent, ScanWarning};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The result of one collection.
///
/// Warnings are returned separately from the event stream because events are facts that
/// update the model, whereas warnings are a different kind of information: "observation has
/// a hole". Mixing them would make `ModelUpdater` carry a branch just to ignore warnings.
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
    /// Return the events this source observed.
    ///
    /// `ObsBegin` / `ObsEnd` / `MemStat` are not included. The observation frame and the
    /// system-wide memory state are the responsibility of the combining side, not of
    /// individual sources.
    fn collect(&mut self, time: u64, scan_id: u64) -> Result<SourceOutput, Error>;

    /// Name for diagnostics. Appears in logs and in [`SourceStats`].
    fn name(&self) -> &str;

    /// Statistics such as missed events.
    fn stats(&self) -> Option<SourceStats> {
        None
    }
}

/// Source statistics.
///
/// `events_dropped` is a first-class field because missed events are holes in observation
/// and mean the denominator of the accuracy metrics is incomplete. That meaning is the same
/// whatever the source is. Source-specific values such as fanotify's `marked_mounts`, on the
/// other hand, go in [`detail`](Self::detail), so that the generic type does not take on the
/// vocabulary of a particular implementation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SourceStats {
    pub name: String,
    /// **Cumulative** events emitted since startup.
    ///
    /// It is cumulative rather than the latest tick's count to match the meaning of
    /// [`events_dropped`](Self::events_dropped). If one of two adjacent numbers were an
    /// instantaneous value and the other cumulative, they would inevitably be confused when
    /// read side by side.
    ///
    /// For sources that report in bursts (external plugins typically do), the instantaneous
    /// value is 0 on most ticks and the source looks idle. The cumulative count is what can
    /// answer "is this source producing anything".
    pub events_emitted: u64,
    /// Cumulative count of missed events. fanotify queue overflows and the like.
    pub events_dropped: u64,
    /// Source-specific values.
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
        // BTreeMap is chosen so that the TUI rows are not reordered every tick.
        let stats = SourceStats::new("fanotify")
            .with_detail("marked_mounts", 10)
            .with_detail("buffered_maps", 41)
            .with_detail("events_seen", 3183);

        let keys: Vec<&str> = stats.detail.keys().map(String::as_str).collect();
        assert_eq!(keys, vec!["buffered_maps", "events_seen", "marked_mounts"]);
    }

    #[test]
    fn stats_roundtrip_through_json() {
        // It goes over the status socket, so it must round-trip.
        let stats = SourceStats::new("procfs").with_detail("cached_pids", 153);
        let line = serde_json::to_string(&stats).unwrap();
        let back: SourceStats = serde_json::from_str(&line).unwrap();
        assert_eq!(stats, back);
    }
}
