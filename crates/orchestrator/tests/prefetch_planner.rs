#![forbid(unsafe_code)]

use config::{Config, MemoryPolicy, SortStrategy};
use half::f16;
use orchestrator::domain::{MapSegment, MemStat};
use orchestrator::prediction::Prediction;
use orchestrator::prefetch::GreedyPrefetchPlanner;
use orchestrator::prefetch::PrefetchPlanner;
use orchestrator::prefetch::ResidencyCache;
use orchestrator::stores::Stores;
use std::os::linux::fs::MetadataExt;
use tempfile::tempdir;

fn segment_with_meta(
    path: impl Into<std::path::PathBuf>,
    offset: u64,
    length: u64,
    device: u64,
    inode: u64,
) -> MapSegment {
    let mut seg = MapSegment::new(path, offset, length, 0);
    seg.device = device;
    seg.inode = inode;
    seg
}

#[test]
fn planner_selects_maps_within_budget() {
    let mut config = Config::default();
    config.model.memory = MemoryPolicy {
        memtotal: 0,
        memavailable: 100,
    };
    config.system.sortstrategy = SortStrategy::None;

    let planner = GreedyPrefetchPlanner::new(&config);
    let mut stores = Stores::default();

    let map_a = stores.ensure_map(MapSegment::new("/a", 0, 2048, 0));
    let map_b = stores.ensure_map(MapSegment::new("/b", 0, 2048, 0));
    let map_c = stores.ensure_map(MapSegment::new("/c", 0, 1024, 0));

    let mut prediction = Prediction::default();
    prediction.map_scores.pin(map_a, f16::from_f32(0.9));
    prediction.map_scores.pin(map_b, f16::from_f32(0.8));
    prediction.map_scores.pin(map_c, f16::from_f32(0.7));

    let mem = MemStat {
        total: 0,
        available: 3,
        free: 3,
        cached: 0,
        pagein: 0,
        pageout: 0,
    };

    let plan = planner.plan(&prediction, &stores, &mem, &ResidencyCache::new(0), 0);

    assert_eq!(plan.maps.len(), 2);
    assert!(plan.maps.contains(&map_a));
    assert!(plan.maps.contains(&map_c));
    assert!(!plan.maps.contains(&map_b));
    assert_eq!(plan.total_bytes, 2048 + 1024);
    assert_eq!(plan.budget_bytes, 3 * 1024);
}

/// The plan stays in score order whatever `sortstrategy` says: reordering for I/O happens in
/// the prefetcher, within one segment of the budget, so that a low score can never overtake a
/// high one across segments.
#[test]
fn the_plan_stays_in_score_order_and_carries_the_sort_strategy() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("data.bin");
    std::fs::write(&path, vec![0u8; 16 * 1024]).unwrap();

    let meta = std::fs::metadata(&path).unwrap();
    let device = meta.st_dev();
    let inode = meta.st_ino();

    for sort in [
        SortStrategy::None,
        SortStrategy::Path,
        SortStrategy::Block,
        SortStrategy::Inode,
    ] {
        let mut config = Config::default();
        config.model.memory = MemoryPolicy {
            memtotal: 0,
            memavailable: 100,
        };
        config.system.sortstrategy = sort;

        let planner = GreedyPrefetchPlanner::new(&config);
        let mut stores = Stores::default();

        // Highest score at the highest offset, so any reordering by offset would show.
        let high = stores.ensure_map(segment_with_meta(&path, 8192, 1024, device, inode));
        let low = stores.ensure_map(segment_with_meta(&path, 0, 1024, device, inode));
        let mid = stores.ensure_map(segment_with_meta(&path, 4096, 1024, device, inode));

        let mut prediction = Prediction::default();
        prediction.map_scores.pin(high, f16::from_f32(0.9));
        prediction.map_scores.pin(low, f16::from_f32(0.1));
        prediction.map_scores.pin(mid, f16::from_f32(0.5));

        let mem = MemStat {
            total: 0,
            available: 64,
            free: 64,
            cached: 0,
            pagein: 0,
            pageout: 0,
        };

        let plan = planner.plan(&prediction, &stores, &mem, &ResidencyCache::new(0), 0);

        assert_eq!(plan.maps, vec![high, mid, low], "{sort:?}");
        assert_eq!(plan.sort, sort);
    }
}

/// `system.prefetch_segment_mib` reaches the prefetcher through the plan, in bytes.
#[test]
fn the_plan_carries_the_segment_cap() {
    let mem = MemStat {
        total: 0,
        available: 64,
        free: 64,
        cached: 0,
        pagein: 0,
        pageout: 0,
    };
    let plan_with = |mib: Option<u64>| {
        let mut config = Config::default();
        if let Some(mib) = mib {
            config.system.prefetch_segment_mib = mib;
        }
        GreedyPrefetchPlanner::new(&config).plan(
            &Prediction::default(),
            &Stores::default(),
            &mem,
            &ResidencyCache::new(0),
            0,
        )
    };
    assert_eq!(plan_with(None).segment_cap, 256 << 20, "the default");
    assert_eq!(plan_with(Some(64)).segment_cap, 64 << 20);
    assert_eq!(plan_with(Some(0)).segment_cap, 0, "no cap");
}
