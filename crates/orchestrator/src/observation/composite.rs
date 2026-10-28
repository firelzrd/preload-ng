#![forbid(unsafe_code)]

//! Combines several sources into a single stream of observation events.
//!
//! The frame (`ObsBegin` / `ObsEnd`) and the system memory state are added here, not by the
//! individual sources.

use crate::domain::MemStat;
use crate::error::Error;
use crate::observation::{
    Observation, ObservationEvent, ObservationSource, ScanWarning, Scanner, SourceStats,
};
use procfs::{Current, Meminfo, page_size, vmstat};
use rustc_hash::FxHashMap;
use tracing::{debug, info, trace, warn};

pub struct CompositeScanner {
    sources: Vec<Box<dyn ObservationSource>>,
    /// Consecutive failure count per source. Kept so that the same warning does not flood the
    /// log.
    failures: FxHashMap<String, u32>,
}

impl CompositeScanner {
    pub fn new(sources: Vec<Box<dyn ObservationSource>>) -> Self {
        if sources.is_empty() {
            // The tick runs even without observation, but the model stays empty forever and
            // no prefetch happens. Better to notice than to silently keep running.
            warn!(
                "no observation sources configured; the model will stay empty and \
                 nothing will be prefetched"
            );
        }
        Self {
            sources,
            failures: FxHashMap::default(),
        }
    }

    /// A setup that only scans `/proc`. For tests, and the default where fanotify is not
    /// available.
    pub fn procfs_only() -> Self {
        Self::new(vec![Box::new(super::ProcfsSource::new())])
    }

    /// Read the system-wide memory state.
    ///
    /// This is not a source because it answers a different kind of question, "how much
    /// memory is there now" rather than "what did a process do", and because it is a
    /// precondition for `GreedyPrefetchPlanner` to produce a budget. As a source, the moment
    /// a fanotify-only setup was chosen the budget could not be computed and the plan would
    /// be empty. A precondition is not a replaceable component.
    pub fn read_memstat() -> Result<MemStat, Error> {
        let mem = Meminfo::current()?;
        let vm = vmstat()?;
        let page = page_size() as i64;
        let pagein = vm.get("pgpgin").map(|v| v * page / 1024).unwrap_or(0);
        let pageout = vm.get("pgpgout").map(|v| v * page / 1024).unwrap_or(0);

        let slab_reclaim = mem.s_reclaimable.unwrap_or(0);
        let reserves = (mem.mem_total / 200).max(64 * 1024 * 1024);
        let available = mem
            .mem_free
            .saturating_add(slab_reclaim / 2)
            .saturating_sub(reserves);

        Ok(MemStat {
            total: mem.mem_total / 1024,
            available: available / 1024,
            free: mem.mem_free / 1024,
            cached: mem.cached / 1024,
            pagein,
            pageout,
        })
    }

    /// Record a source failure and decide the log level.
    ///
    /// So that a persistent failure does not log a warning every tick, only the first time
    /// is `warn!`; after that it drops to `debug!`.
    fn record_failure(&mut self, name: &str, err: &Error) {
        let count = self.failures.entry(name.to_string()).or_insert(0);
        *count += 1;
        if *count == 1 {
            warn!(source = name, ?err, "observation source failed");
        } else {
            debug!(
                source = name,
                ?err,
                count = *count,
                "observation source failed"
            );
        }
    }

    fn record_success(&mut self, name: &str) {
        if let Some(count) = self.failures.remove(name)
            && count > 0
        {
            info!(
                source = name,
                failures = count,
                "observation source recovered"
            );
        }
    }
}

impl Scanner for CompositeScanner {
    fn scan(&mut self, time: u64, scan_id: u64) -> Result<Observation, Error> {
        let mut events = vec![ObservationEvent::ObsBegin { time, scan_id }];
        let mut warnings = Vec::new();

        // Go in registration order. If the order wobbled, model updates would not be
        // reproducible.
        for index in 0..self.sources.len() {
            let name = self.sources[index].name().to_string();
            match self.sources[index].collect(time, scan_id) {
                Ok(output) => {
                    self.record_success(&name);
                    trace!(
                        source = %name,
                        events = output.events.len(),
                        "observation source collected"
                    );
                    events.extend(output.events);
                    warnings.extend(output.warnings);
                }
                Err(err) => {
                    // One failing only shrinks observation and is no reason to stop
                    // prefetch. Returning `?` here would end the daemon via `tick()`.
                    self.record_failure(&name, &err);
                    warnings.push(ScanWarning::SourceFailed {
                        source: name,
                        reason: err.to_string(),
                    });
                }
            }
        }

        match Self::read_memstat() {
            Ok(mem) => events.push(ObservationEvent::MemStat { mem }),
            Err(err) => {
                // Without memstat there is no budget and the plan is empty. Observation goes
                // on, so the tick does not fail, but this is not something to pass quietly
                // either.
                warn!(
                    ?err,
                    "failed to read memory statistics; no prefetch budget this cycle"
                );
                warnings.push(ScanWarning::SourceFailed {
                    source: "memstat".to_string(),
                    reason: err.to_string(),
                });
            }
        }

        events.push(ObservationEvent::ObsEnd {
            time,
            scan_id,
            warnings,
        });

        Ok(events)
    }

    fn source_stats(&self) -> Vec<SourceStats> {
        self.sources.iter().filter_map(|s| s.stats()).collect()
    }
}

impl std::fmt::Debug for CompositeScanner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let names: Vec<&str> = self.sources.iter().map(|s| s.name()).collect();
        f.debug_struct("CompositeScanner")
            .field("sources", &names)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::MapSegment;
    use crate::observation::{ObservationOrigin, SourceOutput};
    use std::path::Path;
    use std::sync::Arc;

    struct FakeSource {
        name: &'static str,
        events: Vec<ObservationEvent>,
        fail: bool,
        warnings: Vec<ScanWarning>,
        collected: u32,
    }

    impl FakeSource {
        fn emitting(name: &'static str, paths: &[&str]) -> Self {
            let exe: Arc<Path> = Arc::from(Path::new("/test/exe"));
            let events = paths
                .iter()
                .map(|p| ObservationEvent::MapSeen {
                    exe_path: exe.clone(),
                    map: MapSegment::new(*p, 0, 4096, 0),
                    origin: ObservationOrigin::ProcMaps,
                })
                .collect();
            Self {
                name,
                events,
                fail: false,
                warnings: Vec::new(),
                collected: 0,
            }
        }

        fn failing(name: &'static str) -> Self {
            Self {
                name,
                events: Vec::new(),
                fail: true,
                warnings: Vec::new(),
                collected: 0,
            }
        }
    }

    impl ObservationSource for FakeSource {
        fn collect(&mut self, _time: u64, _scan_id: u64) -> Result<SourceOutput, Error> {
            self.collected += 1;
            if self.fail {
                return Err(Error::Io(std::io::Error::other("source is broken")));
            }
            Ok(SourceOutput {
                events: self.events.clone(),
                warnings: self.warnings.clone(),
            })
        }

        fn name(&self) -> &str {
            self.name
        }

        fn stats(&self) -> Option<SourceStats> {
            Some(SourceStats::new(self.name).with_detail("collected", u64::from(self.collected)))
        }
    }

    fn map_paths(observation: &Observation) -> Vec<String> {
        observation
            .iter()
            .filter_map(|e| match e {
                ObservationEvent::MapSeen { map, .. } => {
                    Some(map.path.to_string_lossy().into_owned())
                }
                _ => None,
            })
            .collect()
    }

    fn warnings_of(observation: &Observation) -> Vec<ScanWarning> {
        observation
            .iter()
            .find_map(|e| match e {
                ObservationEvent::ObsEnd { warnings, .. } => Some(warnings.clone()),
                _ => None,
            })
            .expect("ObsEnd is always present")
    }

    #[test]
    fn events_are_framed_and_ordered_by_registration() {
        let mut scanner = CompositeScanner::new(vec![
            Box::new(FakeSource::emitting("first", &["/a", "/b"])),
            Box::new(FakeSource::emitting("second", &["/c"])),
        ]);

        let obs = scanner.scan(10, 1).expect("scan");

        assert!(matches!(
            obs.first(),
            Some(ObservationEvent::ObsBegin { .. })
        ));
        assert!(matches!(obs.last(), Some(ObservationEvent::ObsEnd { .. })));
        assert_eq!(
            map_paths(&obs),
            vec!["/a", "/b", "/c"],
            "ordered deterministically by registration; if it wobbled, model updates would not reproduce"
        );
    }

    #[test]
    fn memstat_is_emitted_exactly_once() {
        let mut scanner = CompositeScanner::new(vec![
            Box::new(FakeSource::emitting("first", &["/a"])),
            Box::new(FakeSource::emitting("second", &["/b"])),
        ]);
        let obs = scanner.scan(0, 1).expect("scan");

        let count = obs
            .iter()
            .filter(|e| matches!(e, ObservationEvent::MemStat { .. }))
            .count();
        assert_eq!(count, 1, "once, regardless of the number of sources");
    }

    #[test]
    fn a_failing_source_does_not_stop_the_others() {
        // Currently a transient procfs failure ends the daemon. One failing should only
        // shrink observation and is no reason to stop prefetch.
        let mut scanner = CompositeScanner::new(vec![
            Box::new(FakeSource::failing("broken")),
            Box::new(FakeSource::emitting("healthy", &["/a"])),
        ]);

        let obs = scanner.scan(0, 1).expect("the tick succeeds");
        assert_eq!(map_paths(&obs), vec!["/a"], "the living sources remain");

        let warnings = warnings_of(&obs);
        assert!(
            warnings.iter().any(|w| matches!(
                w,
                ScanWarning::SourceFailed { source, .. } if source == "broken"
            )),
            "the failure is recorded: {warnings:?}"
        );
    }

    #[test]
    fn repeated_failures_are_logged_once_then_demoted() {
        // Do not flood the log. The behaviour is checked through the recorded failure count.
        let mut scanner = CompositeScanner::new(vec![Box::new(FakeSource::failing("broken"))]);
        for _ in 0..5 {
            let _ = scanner.scan(0, 1);
        }
        assert_eq!(scanner.failures.get("broken"), Some(&5));
    }

    #[test]
    fn recovery_clears_the_failure_count() {
        struct Flaky {
            calls: u32,
        }
        impl ObservationSource for Flaky {
            fn collect(&mut self, _: u64, _: u64) -> Result<SourceOutput, Error> {
                self.calls += 1;
                if self.calls <= 2 {
                    Err(Error::Io(std::io::Error::other("not yet")))
                } else {
                    Ok(SourceOutput::default())
                }
            }
            fn name(&self) -> &str {
                "flaky"
            }
        }

        let mut scanner = CompositeScanner::new(vec![Box::new(Flaky { calls: 0 })]);
        let _ = scanner.scan(0, 1);
        let _ = scanner.scan(0, 2);
        assert_eq!(scanner.failures.get("flaky"), Some(&2));

        let _ = scanner.scan(0, 3);
        assert_eq!(
            scanner.failures.get("flaky"),
            None,
            "the record is dropped once it recovers"
        );
    }

    #[test]
    fn no_sources_still_produces_a_well_formed_observation() {
        // Even with zero sources the frame and memstat are produced. The planner needs
        // memstat, so if this broke, "turning off all observation would also remove the
        // budget".
        let mut scanner = CompositeScanner::new(Vec::new());
        let obs = scanner.scan(0, 1).expect("scan");

        assert!(matches!(
            obs.first(),
            Some(ObservationEvent::ObsBegin { .. })
        ));
        assert!(matches!(obs.last(), Some(ObservationEvent::ObsEnd { .. })));
        assert!(
            obs.iter()
                .any(|e| matches!(e, ObservationEvent::MemStat { .. })),
            "memstat is produced independently of the sources"
        );
    }

    #[test]
    fn source_stats_are_collected_from_every_source() {
        let mut scanner = CompositeScanner::new(vec![
            Box::new(FakeSource::emitting("first", &["/a"])),
            Box::new(FakeSource::emitting("second", &["/b"])),
        ]);
        let _ = scanner.scan(0, 1);

        let stats = scanner.source_stats();
        let names: Vec<&str> = stats.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["first", "second"]);
        assert_eq!(stats[0].detail.get("collected"), Some(&1));
    }

    #[test]
    fn warnings_from_sources_reach_obs_end() {
        let mut source = FakeSource::emitting("noisy", &["/a"]);
        source.warnings.push(ScanWarning::MapScanFailed {
            pid: 42,
            reason: "permission denied".into(),
        });
        let mut scanner = CompositeScanner::new(vec![Box::new(source)]);

        let obs = scanner.scan(0, 1).expect("scan");
        assert!(
            warnings_of(&obs)
                .iter()
                .any(|w| matches!(w, ScanWarning::MapScanFailed { pid: 42, .. })),
            "warnings produced by sources also go into the frame"
        );
    }
}
