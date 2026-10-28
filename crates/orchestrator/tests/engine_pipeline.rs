#![forbid(unsafe_code)]

use config::{Config, MemoryPolicy, SortStrategy};
use orchestrator::clock::SystemClock;
use orchestrator::domain::{MapSegment, MemStat};
use orchestrator::observation::{
    DefaultAdmissionPolicy, DefaultModelUpdater, Observation, ObservationEvent, ObservationOrigin,
    Scanner,
};
use orchestrator::persistence::{NoopRepository, SqliteRepository};
use orchestrator::prediction::{ModelContext, Prediction, PredictionModel, derive_map_scores};
use orchestrator::prefetch::{
    GreedyPrefetchPlanner, NoopPrefetcher, PrefetchPlan, PrefetchReport, Prefetcher,
};
use orchestrator::{PreloadEngine, Services};
use std::path::Path;
use std::sync::{Arc, Mutex};
use tempfile::tempdir;

#[derive(Debug)]
struct StaticScanner {
    observation: Observation,
}

impl Scanner for StaticScanner {
    fn scan(
        &mut self,
        _time: u64,
        _scan_id: u64,
    ) -> Result<Observation, orchestrator::error::Error> {
        Ok(self.observation.clone())
    }
}

/// A test model that places scores on given paths. It neither learns nor persists.
#[derive(Debug)]
struct PathScoreModel {
    scores: Vec<(Arc<Path>, f32)>,
}

impl PredictionModel for PathScoreModel {
    fn learn(&mut self, _ctx: ModelContext<'_>) {}

    fn predict(&mut self, ctx: ModelContext<'_>) -> Prediction {
        let stores = ctx.stores;
        // This double is meant to target maps directly, but what a model outputs is exe
        // scores. The score meant for a map is moved onto the exe that uses that map.
        // `derive_map_scores` carries the same value back to the map (with one exe,
        // 1 - (1 - s) = s).
        let mut exe_scores = rustc_hash::FxHashMap::default();
        for (map_id, map) in stores.maps.iter() {
            let Some(score) = self
                .scores
                .iter()
                .find(|(path, _)| path == &map.path)
                .map(|(_, score)| *score)
            else {
                continue;
            };
            for exe_id in stores.exe_maps.exes_for_map(map_id) {
                exe_scores.insert(exe_id, half::f16::from_f32(score));
            }
        }
        Prediction {
            map_scores: derive_map_scores(stores, &exe_scores),
            exe_scores,
        }
    }

    fn name(&self) -> &str {
        "path-score"
    }

    fn size(&self) -> Option<usize> {
        Some(self.scores.len())
    }
}

#[derive(Debug, Default)]
struct SpyPrefetcher {
    plans: Arc<Mutex<Vec<PrefetchPlan>>>,
}

impl SpyPrefetcher {
    fn take_inner(plans: &Arc<Mutex<Vec<PrefetchPlan>>>) -> Vec<PrefetchPlan> {
        let mut guard = plans.lock().unwrap();
        std::mem::take(&mut *guard)
    }
}

#[async_trait::async_trait]
impl Prefetcher for SpyPrefetcher {
    async fn execute(
        &self,
        plan: &PrefetchPlan,
        stores: &orchestrator::stores::Stores,
    ) -> PrefetchReport {
        self.plans.lock().unwrap().push(plan.clone());
        // A spy that pretends "everything was actually read". Per-path actual reads are treated the
        // same way.
        let mut fetched_per_path: rustc_hash::FxHashMap<Arc<Path>, u64> =
            rustc_hash::FxHashMap::default();
        for map_id in &plan.maps {
            if let Some(map) = stores.maps.get(*map_id) {
                let slot = fetched_per_path.entry(map.path.clone()).or_insert(0u64);
                *slot = slot.saturating_add(map.length);
            }
        }
        PrefetchReport {
            num_maps: plan.maps.len(),
            fully_resident: Vec::new(),
            total_bytes: plan.total_bytes,
            fetched_bytes: plan.total_bytes,
            skipped_cached_bytes: 0,
            failures: Vec::new(),
            fetched_per_path,
            not_reached: Vec::new(),
            memory_checks: 0,
        }
    }

    fn name(&self) -> &'static str {
        "spy"
    }
}

#[tokio::test]
async fn engine_tick_flows_through_pipeline() {
    let exe_path: Arc<Path> = Arc::from(Path::new("/test/exe"));
    let map_a: Arc<Path> = Arc::from(Path::new("/test/map-a"));
    let map_b: Arc<Path> = Arc::from(Path::new("/test/map-b"));

    let observation = vec![
        ObservationEvent::ObsBegin {
            time: 0,
            scan_id: 1,
        },
        ObservationEvent::ExeSeen {
            path: exe_path.clone(),
            pid: 1234,
            origin: ObservationOrigin::ProcMaps,
        },
        ObservationEvent::MapSeen {
            exe_path: exe_path.clone(),
            map: MapSegment::from_arc(map_a.clone(), 0, 2048, 0),
            origin: ObservationOrigin::ProcMaps,
        },
        ObservationEvent::MapSeen {
            exe_path: exe_path.clone(),
            map: MapSegment::from_arc(map_b.clone(), 0, 1024, 0),
            origin: ObservationOrigin::ProcMaps,
        },
        ObservationEvent::MemStat {
            mem: MemStat {
                total: 0,
                available: 64,
                free: 64,
                cached: 0,
                pagein: 0,
                pageout: 0,
            },
        },
        ObservationEvent::ObsEnd {
            time: 0,
            scan_id: 1,
            warnings: Vec::new(),
        },
    ];

    let mut config = Config::default();
    config.model.minsize = 1;
    config.model.memory = MemoryPolicy {
        memtotal: 0,
        memavailable: 100,
    };
    config.system.exeprefix = vec!["!/".into(), "/test/".into()];
    config.system.mapprefix = vec!["!/".into(), "/test/".into()];
    config.system.sortstrategy = SortStrategy::None;

    let spy = SpyPrefetcher::default();
    let spy_handle = spy.plans.clone();

    let services = Services {
        scanner: Box::new(StaticScanner { observation }),
        admission: Box::new(DefaultAdmissionPolicy::new(&config)),
        updater: Box::new(DefaultModelUpdater::new(&config)),
        model: Box::new(PathScoreModel {
            scores: vec![(map_a.clone(), 0.9), (map_b.clone(), 0.1)],
        }),
        planner: Box::new(GreedyPrefetchPlanner::new(&config)),
        prefetcher: Box::new(spy),
        repo: Box::new(NoopRepository),
        clock: Box::new(SystemClock),
    };

    let mut engine = PreloadEngine::new(config, services).await.unwrap();
    let _ = engine.tick().await.unwrap();

    let plans = SpyPrefetcher::take_inner(&spy_handle);
    assert_eq!(plans.len(), 1);
    let plan = &plans[0];
    assert_eq!(plan.maps.len(), 2);
    assert_eq!(plan.total_bytes, 2048 + 1024);

    let stores = engine.stores();
    let map_ids = plan.maps.clone();
    let first_path = stores.maps.get(map_ids[0]).unwrap().path.clone();
    let second_path = stores.maps.get(map_ids[1]).unwrap().path.clone();
    assert_eq!(first_path, map_a);
    assert_eq!(second_path, map_b);
}

#[tokio::test]
async fn engine_persists_and_loads_state() {
    // The prune at startup (`prune_missing` in `PreloadEngine::load`) removes maps that
    // disappeared from disk from the records (not exes). This test looks at "what survives
    // save -> reload", so the paths are made to exist. Nonexistent paths are handled in
    // `tests/startup_prune.rs`.
    let dir = tempdir().unwrap();
    let exe_path: Arc<Path> = Arc::from(dir.path().join("exe").as_path());
    let map_a: Arc<Path> = Arc::from(dir.path().join("map-a").as_path());
    let map_b: Arc<Path> = Arc::from(dir.path().join("map-b").as_path());
    for path in [&exe_path, &map_a, &map_b] {
        std::fs::write(path, "not really an executable").unwrap();
    }

    let observation = vec![
        ObservationEvent::ObsBegin {
            time: 10,
            scan_id: 1,
        },
        ObservationEvent::ExeSeen {
            path: exe_path.clone(),
            pid: 1234,
            origin: ObservationOrigin::ProcMaps,
        },
        ObservationEvent::MapSeen {
            exe_path: exe_path.clone(),
            map: MapSegment::from_arc(map_a.clone(), 0, 2048, 10),
            origin: ObservationOrigin::ProcMaps,
        },
        ObservationEvent::MapSeen {
            exe_path: exe_path.clone(),
            map: MapSegment::from_arc(map_b.clone(), 0, 1024, 10),
            origin: ObservationOrigin::ProcMaps,
        },
        ObservationEvent::ObsEnd {
            time: 10,
            scan_id: 1,
            warnings: Vec::new(),
        },
    ];

    let mut config = Config::default();
    config.model.minsize = 1;
    config.system.exeprefix = vec!["!/".into(), dir.path().to_string_lossy().into_owned()];
    config.system.mapprefix = vec!["!/".into(), dir.path().to_string_lossy().into_owned()];
    config.system.dopredict = false;

    let db_path = dir.path().join("state.db");
    let repo = SqliteRepository::new(db_path.clone()).await.unwrap();

    let services = Services {
        scanner: Box::new(StaticScanner { observation }),
        admission: Box::new(DefaultAdmissionPolicy::new(&config)),
        updater: Box::new(DefaultModelUpdater::new(&config)),
        model: Box::new(PathScoreModel { scores: Vec::new() }),
        planner: Box::new(GreedyPrefetchPlanner::new(&config)),
        prefetcher: Box::new(NoopPrefetcher),
        repo: Box::new(repo),
        clock: Box::new(SystemClock),
    };

    let mut engine = PreloadEngine::new(config.clone(), services).await.unwrap();
    let _ = engine.tick().await.unwrap();
    engine.save().await.unwrap();

    let repo = SqliteRepository::new(db_path).await.unwrap();
    let services = Services {
        scanner: Box::new(StaticScanner {
            observation: Vec::new(),
        }),
        admission: Box::new(DefaultAdmissionPolicy::new(&config)),
        updater: Box::new(DefaultModelUpdater::new(&config)),
        model: Box::new(PathScoreModel { scores: Vec::new() }),
        planner: Box::new(GreedyPrefetchPlanner::new(&config)),
        prefetcher: Box::new(NoopPrefetcher),
        repo: Box::new(repo),
        clock: Box::new(SystemClock),
    };

    let engine = PreloadEngine::load(config, services).await.unwrap();
    let stores = engine.stores();

    let exe_id = stores
        .exes
        .iter()
        .find(|(_, exe)| exe.key.path() == &*exe_path)
        .map(|(id, _)| id)
        .expect("exe missing after reload");

    let map_paths: std::collections::HashSet<Arc<Path>> = stores
        .exe_maps
        .maps_for_exe(exe_id)
        .filter_map(|map_id| stores.maps.get(map_id))
        .map(|map| map.path.clone())
        .collect();

    let expected: std::collections::HashSet<Arc<Path>> = [map_a, map_b].into_iter().collect();
    assert_eq!(map_paths, expected);
}
