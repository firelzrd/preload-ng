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
        /// What this observation says.
        ///
        /// **Only `ProcMaps` means "this process exists now".**
        /// `FileOpen` means "this exe opened a file within the observation window", and it
        /// may already have exited. A `git --version` that finishes in 5ms is also "opened"
        /// as far as fanotify is concerned, and accounting it as running means **it scores 0
        /// that tick and cannot be warmed**: short-lived, frequently run programs are exactly
        /// what prefetch is for, yet they would be warmed the least.
        ///
        /// Both may go into the active set ([`crate::stores::ActiveSet`]). What it asks is
        /// "was it used recently", and both can answer that.
        origin: ObservationOrigin,
    },
    MapSeen {
        exe_path: Arc<Path>,
        map: MapSegment,
        origin: ObservationOrigin,
    },
    /// Every file-backed mapping of one process, from `/proc/[pid]/maps` (origin `ProcMaps`).
    ///
    /// One event per process rather than one `MapSeen` per mapping: a cycle sees about
    /// 100,000 mappings in a few hundred processes, nearly all unchanged since the last
    /// cycle. The list is shared, and the source hands out the same list while the
    /// mappings do not change, so a consumer can recognise an unchanged process by pointer
    /// and skip it as a whole. `update_time` inside is the time the list was read, not now.
    ProcessMaps {
        exe_path: Arc<Path>,
        pid: u32,
        maps: Arc<[MapSegment]>,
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

/// Where a `MapSeen` came from.
///
/// Model updates treat both the same (both are evidence that "this exe uses this file"),
/// but accuracy measurement must tell them apart. `ProcMaps` means "mapped now", not
/// "opened now", so counting maps of already running processes as hits makes precision come
/// out higher than it really is. Only `FileOpen` can be used to judge hits.
///
/// **The source as a component is [`ObservationSource`](super::ObservationSource).**
/// This is a tag attached to events and only says which source produced it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObservationOrigin {
    /// From `/proc/[pid]/maps`. Mapped at the time of observation.
    ProcMaps,
    /// From fanotify `FAN_OPEN`. Actually opened within the observation window.
    FileOpen,
}

pub type Observation = Vec<ObservationEvent>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScanWarning {
    MapScanFailed {
        pid: u32,
        reason: String,
    },
    /// The source itself failed to collect.
    ///
    /// Observation shrinks but the tick goes on. Returning this upward as `Err` would end the
    /// daemon via the `?` in `tick()`, so a transient failure would take the daemon down.
    SourceFailed {
        source: String,
        reason: String,
    },
}
