#![forbid(unsafe_code)]

//! エンジンが tick ごとに [`StatusSnapshot`] を publish することの検証。
//!
//! TUI・status ソケット・ベンチハーネスはすべてこの publish に乗るので、ここが
//! 止まると三者が同時に沈黙する。単体テスト（`status::tests`）はスナップショットの
//! 中身を検証するが、エンジンが実際に送っているかはここでしか確かめられない。

use config::{Config, MemoryPolicy};
use orchestrator::clock::SystemClock;
use orchestrator::domain::{MapSegment, MemStat};
use orchestrator::observation::{
    DefaultAdmissionPolicy, DefaultModelUpdater, Observation, ObservationEvent, ObservationOrigin,
    Scanner,
};
use orchestrator::persistence::NoopRepository;
use orchestrator::prediction::MarkovModel;
use orchestrator::prefetch::{GreedyPrefetchPlanner, PrefetchPlan, PrefetchReport, Prefetcher};
use orchestrator::{PreloadEngine, STATUS_SCHEMA_VERSION, Services};
use std::path::Path;
use std::sync::Arc;

struct ScriptedScanner {
    observations: Vec<Observation>,
    index: usize,
}

impl Scanner for ScriptedScanner {
    fn scan(
        &mut self,
        _time: u64,
        _scan_id: u64,
    ) -> Result<Observation, orchestrator::error::Error> {
        let obs = self
            .observations
            .get(self.index)
            .cloned()
            .unwrap_or_default();
        self.index += 1;
        Ok(obs)
    }
}

#[derive(Default)]
struct CountingPrefetcher;

#[async_trait::async_trait]
impl Prefetcher for CountingPrefetcher {
    async fn execute(
        &self,
        plan: &PrefetchPlan,
        stores: &orchestrator::stores::Stores,
    ) -> PrefetchReport {
        // 「全部実際に読んだ」ふりをする spy。パス別の実読みちも同じ扱いにする
        // （同じファイルの複数セグメントは合算される）。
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
        }
    }

    fn name(&self) -> &'static str {
        "counting"
    }
}

fn observation(scan_id: u64, origin: ObservationOrigin) -> Observation {
    let exe: Arc<Path> = Arc::from(Path::new("/test/exe"));
    let map: Arc<Path> = Arc::from(Path::new("/test/lib.so"));
    vec![
        ObservationEvent::ObsBegin { time: 0, scan_id },
        ObservationEvent::ExeSeen {
            path: exe.clone(),
            pid: 4242,
            origin: ObservationOrigin::ProcMaps,
        },
        ObservationEvent::MapSeen {
            exe_path: exe,
            map: MapSegment::from_arc(map, 0, 4096, 0),
            origin,
        },
        ObservationEvent::MemStat {
            mem: MemStat {
                total: 1024,
                available: 512,
                free: 256,
                cached: 128,
                pagein: 0,
                pageout: 0,
            },
        },
        ObservationEvent::ObsEnd {
            time: 0,
            scan_id,
            warnings: Vec::new(),
        },
    ]
}

fn test_config() -> Config {
    let mut config = Config::default();
    config.model.minsize = 1;
    config.model.memory = MemoryPolicy {
        memtotal: 0,
        memavailable: 100,
    };
    config.system.exeprefix = vec!["!/".into(), "/test/".into()];
    config.system.mapprefix = vec!["!/".into(), "/test/".into()];
    config
}

fn services(observations: Vec<Observation>, config: &Config) -> Services {
    Services {
        scanner: Box::new(ScriptedScanner {
            observations,
            index: 0,
        }),
        admission: Box::new(DefaultAdmissionPolicy::new(config)),
        updater: Box::new(DefaultModelUpdater::new(config)),
        model: Box::new(MarkovModel::new(config)),
        planner: Box::new(GreedyPrefetchPlanner::new(config)),
        prefetcher: Box::new(CountingPrefetcher),
        repo: Box::new(NoopRepository),
        clock: Box::new(SystemClock),
    }
}

#[tokio::test]
async fn tick_publishes_a_status_snapshot() {
    let config = test_config();
    let observations = vec![observation(1, ObservationOrigin::ProcMaps)];
    let mut engine = PreloadEngine::new(config.clone(), services(observations, &config))
        .await
        .expect("engine");

    let mut rx = engine.status_rx();
    assert_eq!(
        rx.borrow().scan_id,
        0,
        "tick 前は既定値。scan_id 0 は「まだ一度も回っていない」を意味する"
    );

    engine.tick().await.expect("tick");

    let snap = rx.borrow_and_update().clone();
    assert_eq!(snap.schema_version, STATUS_SCHEMA_VERSION);
    assert_eq!(snap.scan_id, 1);
    assert_eq!(snap.backend, "counting", "実際に動いている実装の名前が載る");
    assert_eq!(snap.counts.exes, 1);
    assert_eq!(snap.counts.maps, 1);
    assert_eq!(snap.counts.new_exes, 1);
    assert_eq!(snap.cycle, config.model.cycle);

    let mem = snap.memory.expect("memstat was observed");
    assert_eq!(mem.total_bytes, 1024 * 1024, "MemStat は KB、出力はバイト");
    assert_eq!(mem.available_bytes, 512 * 1024);

    assert!(
        snap.timings.total >= snap.timings.scan,
        "total は各段の合計以上でなければならない: {:?}",
        snap.timings
    );
}

#[tokio::test]
async fn accuracy_stays_unavailable_without_file_open_events() {
    // procfs 由来の MapSeen しか来ない = fanotify が動いていない。
    // このとき精度を 0% と表示すると「測れない」と「当たっていない」の区別が
    // つかなくなるので、available が false のままであることを保証する。
    let config = test_config();
    let observations = (1..=3)
        .map(|id| observation(id, ObservationOrigin::ProcMaps))
        .collect();
    let mut engine = PreloadEngine::new(config.clone(), services(observations, &config))
        .await
        .expect("engine");
    let rx = engine.status_rx();

    for _ in 0..3 {
        engine.tick().await.expect("tick");
    }

    let snap = rx.borrow().clone();
    assert!(
        !snap.accuracy.available,
        "procfs の MapSeen は open ではないので計測は成立しない"
    );
    assert_eq!(snap.accuracy.eligible_opens, 0);
}

#[tokio::test]
async fn accuracy_becomes_available_once_file_opens_are_observed() {
    let config = test_config();
    let observations = (1..=3)
        .map(|id| observation(id, ObservationOrigin::FileOpen))
        .collect();
    let mut engine = PreloadEngine::new(config.clone(), services(observations, &config))
        .await
        .expect("engine");
    let rx = engine.status_rx();

    for _ in 0..3 {
        engine.tick().await.expect("tick");
    }

    let snap = rx.borrow().clone();
    assert!(
        snap.accuracy.available,
        "fanotify 由来の open を観測したら計測可能になる"
    );
    assert!(
        snap.accuracy.eligible_opens > 0,
        "mapprefix が許すパスなので recall の分母に入る"
    );
}

#[tokio::test]
async fn snapshot_survives_ndjson_roundtrip() {
    // status ソケットは NDJSON を流す。エンジンが実際に作るスナップショット
    // （既定値ではない）が往復できることを確かめる。
    let config = test_config();
    let observations = vec![observation(1, ObservationOrigin::FileOpen)];
    let mut engine = PreloadEngine::new(config.clone(), services(observations, &config))
        .await
        .expect("engine");
    let rx = engine.status_rx();
    engine.tick().await.expect("tick");

    let snap = rx.borrow().clone();
    let line = serde_json::to_string(&snap).expect("serialize");
    assert!(!line.contains('\n'));
    let back: orchestrator::StatusSnapshot = serde_json::from_str(&line).expect("deserialize");
    assert_eq!(snap, back);
}
