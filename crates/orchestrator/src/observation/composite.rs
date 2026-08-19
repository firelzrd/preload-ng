#![forbid(unsafe_code)]

//! 複数の情報源を束ねて 1 本の観測イベント列にする。
//!
//! 枠（`ObsBegin` / `ObsEnd`）とシステムのメモリ状態は、個々の情報源ではなく
//! ここが付ける。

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
    /// 情報源ごとの連続失敗回数。同じ警告でログを埋めないために持つ。
    failures: FxHashMap<String, u32>,
}

impl CompositeScanner {
    pub fn new(sources: Vec<Box<dyn ObservationSource>>) -> Self {
        if sources.is_empty() {
            // 観測なしでも tick は回るが、モデルは永遠に空のままで prefetch も
            // 起きない。黙って動き続けるより気づけたほうがよい。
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

    /// `/proc` の走査だけを行う構成。テストと、fanotify が使えない環境の既定。
    pub fn procfs_only() -> Self {
        Self::new(vec![Box::new(super::ProcfsSource::new())])
    }

    /// システム全体のメモリ状態を読む。
    ///
    /// これを情報源にしないのは、「プロセスが何をしたか」ではなく「今どれだけ
    /// メモリがあるか」という別種の問いであり、かつ `GreedyPrefetchPlanner` が
    /// 予算を出すための前提条件だから。情報源にすると、fanotify 単独構成にした
    /// 瞬間に予算が算出できず計画が空になる。前提条件は差し替え可能な部品では
    /// ない。
    fn read_memstat() -> Result<MemStat, Error> {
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

    /// 情報源の失敗を記録し、ログの段階を決める。
    ///
    /// 恒常的な失敗で毎 tick warn が出ないよう、1 回目だけ `warn!`、以降は
    /// `debug!` に落とす。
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

        // 登録順に回す。順序が揺れるとモデル更新の結果が再現しなくなる。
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
                    // 1 つが落ちても観測が縮むだけで、prefetch を止める理由には
                    // ならない。ここで `?` を返すと `tick()` を経てデーモンが
                    // 終了する。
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
                // memstat が無いと予算が出ず計画が空になる。観測は続くので
                // tick は失敗させないが、静かに済ませてよいことでもない。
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
            "登録順で決定的に並ぶこと。揺れるとモデル更新が再現しない"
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
        assert_eq!(count, 1, "情報源の数によらず 1 回");
    }

    #[test]
    fn a_failing_source_does_not_stop_the_others() {
        // 現状は procfs の一過性の失敗がデーモンを終了させる。1 つ落ちても
        // 観測が縮むだけで、prefetch を止める理由にはならない。
        let mut scanner = CompositeScanner::new(vec![
            Box::new(FakeSource::failing("broken")),
            Box::new(FakeSource::emitting("healthy", &["/a"])),
        ]);

        let obs = scanner.scan(0, 1).expect("tick は成功する");
        assert_eq!(map_paths(&obs), vec!["/a"], "生きている情報源は残る");

        let warnings = warnings_of(&obs);
        assert!(
            warnings.iter().any(|w| matches!(
                w,
                ScanWarning::SourceFailed { source, .. } if source == "broken"
            )),
            "失敗が記録される: {warnings:?}"
        );
    }

    #[test]
    fn repeated_failures_are_logged_once_then_demoted() {
        // ログを埋めないこと。挙動としては失敗回数の記録で確認する。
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
            "復帰したら記録を捨てる"
        );
    }

    #[test]
    fn no_sources_still_produces_a_well_formed_observation() {
        // 情報源ゼロでも枠と memstat は出る。プランナが memstat を必要とするので、
        // ここが崩れると「観測を全部切ったら予算も消える」ことになる。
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
            "memstat は情報源とは独立に出る"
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
            "情報源が出した警告も枠に載る"
        );
    }
}
