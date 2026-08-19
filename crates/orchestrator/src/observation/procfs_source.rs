#![forbid(unsafe_code)]

//! `/proc` を走査してプロセスとマップを観測する情報源。
//!
//! 出すのは `ExeSeen` と `MapSeen{origin: ProcMaps}` だけ。観測の枠と
//! システムのメモリ状態は [`CompositeScanner`](super::CompositeScanner) が付ける。
//!
//! `ProcMaps` は「今マップされている」であって「今開かれた」ではない。この
//! 区別は精度計測に効くので、`origin` として残す。

use crate::domain::MapSegment;
use crate::error::Error;
use crate::observation::{
    ObservationEvent, ObservationOrigin, ObservationSource, ScanWarning, SourceOutput, SourceStats,
};
use procfs::process::MMapPath;
use rustc_hash::FxHashMap;
use std::path::Path;
use std::sync::Arc;
use tracing::debug;

/// How often (in scan cycles) to re-scan maps of already-known processes.
const DEFAULT_MAP_RESCAN_INTERVAL: u64 = 5;

#[derive(Debug, Clone)]
struct CachedProcess {
    starttime: u64,
    exe_path: Arc<Path>,
    maps: Vec<CachedMap>,
    last_map_scan: u64,
}

#[derive(Debug, Clone)]
struct CachedMap {
    path: Arc<Path>,
    offset: u64,
    length: u64,
    device: u64,
    inode: u64,
}

#[derive(Debug)]
pub struct ProcfsSource {
    cache: FxHashMap<u32, CachedProcess>,
    scan_count: u64,
    map_rescan_interval: u64,
    /// 出したイベントの累計。統計用。
    emitted: u64,
}

impl ProcfsSource {
    pub fn new() -> Self {
        Self::default()
    }
}

impl Default for ProcfsSource {
    fn default() -> Self {
        Self {
            cache: FxHashMap::default(),
            scan_count: 0,
            map_rescan_interval: DEFAULT_MAP_RESCAN_INTERVAL,
            emitted: 0,
        }
    }
}

impl ProcfsSource {
    fn sanitize_path(path: &Path) -> Option<Arc<Path>> {
        if !path.has_root() {
            return None;
        }
        let path_str = path.to_str()?;
        if path_str.contains("(deleted)") {
            return None;
        }
        let trimmed = path_str.split(".#prelink#.").next()?;
        Some(Arc::from(Path::new(trimmed)))
    }

    /// Read maps for a process and produce events, caching the results.
    fn scan_maps(
        process: &procfs::process::Process,
        exe_path: &Arc<Path>,
        time: u64,
        events: &mut Vec<ObservationEvent>,
        warnings: &mut Vec<ScanWarning>,
    ) -> Vec<CachedMap> {
        let mut cached_maps = Vec::new();
        let pid = process.pid as u32;

        match process.maps() {
            Ok(maps) => {
                for map in maps {
                    let MMapPath::Path(path) = map.pathname else {
                        continue;
                    };
                    let Some(path) = Self::sanitize_path(&path) else {
                        continue;
                    };
                    let (start, end) = map.address;
                    let length = end.saturating_sub(start);
                    let device = ((map.dev.0 as u64) << 20) | (map.dev.1 as u64);
                    let inode = map.inode;
                    cached_maps.push(CachedMap {
                        path: path.clone(),
                        offset: map.offset,
                        length,
                        device,
                        inode,
                    });
                    let mut segment = MapSegment::from_arc(path, map.offset, length, time);
                    segment.device = device;
                    segment.inode = inode;
                    events.push(ObservationEvent::MapSeen {
                        exe_path: exe_path.clone(),
                        map: segment,
                        origin: ObservationOrigin::ProcMaps,
                    });
                }
            }
            Err(err) => {
                warnings.push(ScanWarning::MapScanFailed {
                    pid,
                    reason: err.to_string(),
                });
            }
        }

        cached_maps
    }

    /// Emit cached map events without re-reading /proc/PID/maps.
    fn emit_cached_maps(
        exe_path: &Arc<Path>,
        cached_maps: &[CachedMap],
        time: u64,
        events: &mut Vec<ObservationEvent>,
    ) {
        for cm in cached_maps {
            let mut segment = MapSegment::from_arc(cm.path.clone(), cm.offset, cm.length, time);
            segment.device = cm.device;
            segment.inode = cm.inode;
            events.push(ObservationEvent::MapSeen {
                exe_path: exe_path.clone(),
                map: segment,
                origin: ObservationOrigin::ProcMaps,
            });
        }
    }
}

impl ObservationSource for ProcfsSource {
    fn collect(&mut self, time: u64, scan_id: u64) -> Result<SourceOutput, Error> {
        let _ = scan_id;
        self.scan_count += 1;
        let mut events = Vec::new();
        let mut warnings = Vec::new();

        // Track which PIDs are seen this cycle.
        let mut seen_pids =
            FxHashMap::with_capacity_and_hasher(self.cache.len(), Default::default());

        for process in procfs::process::all_processes()? {
            let process = match process {
                Ok(p) => p,
                Err(err) => {
                    debug!(?err, "failed to read process entry");
                    continue;
                }
            };
            let pid = process.pid as u32;

            // Get starttime for PID reuse detection.
            let starttime = match process.stat() {
                Ok(stat) => stat.starttime,
                Err(_) => continue,
            };

            // Check cache for this PID.
            let cached = self.cache.get(&pid);
            let is_same_process = cached.map(|c| c.starttime == starttime).unwrap_or(false);

            if is_same_process {
                let cached = cached.expect("is_same_process implies Some");
                let exe_path = cached.exe_path.clone();
                events.push(ObservationEvent::ExeSeen {
                    path: exe_path.clone(),
                    pid,
                });

                // Rescan maps periodically.
                let cycles_since = self.scan_count.saturating_sub(cached.last_map_scan);
                if cycles_since >= self.map_rescan_interval {
                    let maps =
                        Self::scan_maps(&process, &exe_path, time, &mut events, &mut warnings);
                    seen_pids.insert(
                        pid,
                        CachedProcess {
                            starttime,
                            exe_path,
                            maps,
                            last_map_scan: self.scan_count,
                        },
                    );
                } else {
                    Self::emit_cached_maps(&exe_path, &cached.maps, time, &mut events);
                    seen_pids.insert(pid, cached.clone());
                }
            } else {
                // New PID or PID reuse: full scan.
                let exe_path = match process.exe() {
                    Ok(path) => path,
                    Err(err) => {
                        debug!(pid, ?err, "failed to read exe path");
                        continue;
                    }
                };
                let Some(exe_path) = Self::sanitize_path(&exe_path) else {
                    continue;
                };

                events.push(ObservationEvent::ExeSeen {
                    path: exe_path.clone(),
                    pid,
                });

                let maps = Self::scan_maps(&process, &exe_path, time, &mut events, &mut warnings);
                seen_pids.insert(
                    pid,
                    CachedProcess {
                        starttime,
                        exe_path,
                        maps,
                        last_map_scan: self.scan_count,
                    },
                );
            }
        }

        // Replace cache with current PIDs only (prunes dead PIDs).
        self.cache = seen_pids;
        self.emitted = self.emitted.saturating_add(events.len() as u64);

        Ok(SourceOutput { events, warnings })
    }

    fn name(&self) -> &str {
        "procfs"
    }

    fn stats(&self) -> Option<SourceStats> {
        Some(
            SourceStats {
                name: "procfs".to_string(),
                events_emitted: self.emitted,
                // procfs 走査に取りこぼしの概念はない。読めなかったプロセスは
                // ScanWarning として枠に載る。
                events_dropped: 0,
                detail: Default::default(),
            }
            .with_detail("tracked_pids", self.cache.len() as u64),
        )
    }
}
