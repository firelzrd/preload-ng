#![forbid(unsafe_code)]

use config::Config;
use orchestrator::{
    ModelUpdater,
    domain::{ExeKey, MapSegment},
    observation::{
        DefaultAdmissionPolicy, DefaultModelUpdater, ObservationEvent, ObservationOrigin,
    },
    stores::Stores,
};
use std::path::Path;
use std::sync::Arc;

#[test]
fn admits_exe_and_maps() {
    let config = Config::default();
    let policy = DefaultAdmissionPolicy::new(&config);
    let mut updater = DefaultModelUpdater::new(&config);
    let mut stores = Stores::default();

    let exe_path: Arc<Path> = Arc::from(Path::new("/usr/bin/app"));
    let map = MapSegment::from_arc(
        Arc::from(Path::new("/usr/lib/libfoo.so")),
        0,
        config.model.minsize,
        0,
    );

    let observation = vec![
        ObservationEvent::ObsBegin {
            time: 0,
            scan_id: 1,
        },
        ObservationEvent::ExeSeen {
            path: exe_path.clone(),
            pid: 1,
            origin: ObservationOrigin::ProcMaps,
        },
        ObservationEvent::MapSeen {
            exe_path: exe_path.clone(),
            map,
            origin: ObservationOrigin::ProcMaps,
        },
        ObservationEvent::ObsEnd {
            time: 0,
            scan_id: 1,
            warnings: Vec::new(),
        },
    ];

    let delta = updater.apply(&mut stores, &observation, &policy).unwrap();

    assert_eq!(delta.new_exes.len(), 1, "delta: {:?}", delta);
    assert_eq!(delta.new_maps.len(), 1, "delta: {:?}", delta);
    assert_eq!(stores.exes.iter().count(), 1);
    assert_eq!(stores.maps.iter().count(), 1);
}

/// fanotify が観測した exe を「実行中」と記帳しないこと。
///
/// 回帰テスト。fanotify が言えるのは「観測窓の中でこの exe がファイルを開いた」
/// までで、もう終了しているかもしれない。`git --version` は 5ms で終わる。
/// それを実行中として記帳すると、走っている exe はスコア 0 なので
/// **短命で頻繁に走るプログラムほど温まらなくなる** — prefetch が最も効く
/// はずの相手がそうなる。
#[test]
fn a_file_open_observation_does_not_mark_the_exe_running() {
    let config = Config::default();
    let mut updater = DefaultModelUpdater::new(&config);
    let policy = DefaultAdmissionPolicy::new(&config);
    let mut stores = Stores::default();

    let exe: Arc<Path> = Arc::from(Path::new("/usr/bin/git"));
    let observation = vec![
        ObservationEvent::ObsBegin {
            time: 10,
            scan_id: 1,
        },
        ObservationEvent::ExeSeen {
            path: exe.clone(),
            pid: 0,
            origin: ObservationOrigin::FileOpen,
        },
        ObservationEvent::MapSeen {
            exe_path: exe.clone(),
            map: MapSegment::new("/usr/lib/libc.so.6", 0, 2_220_400, 10),
            origin: ObservationOrigin::FileOpen,
        },
        ObservationEvent::ObsEnd {
            time: 10,
            scan_id: 1,
            warnings: Vec::new(),
        },
    ];

    updater.apply(&mut stores, &observation, &policy).unwrap();

    let id = stores
        .exes
        .id_by_key(&ExeKey::from_arc(exe.clone()))
        .expect("the exe still enters the model");
    assert!(
        !stores.exes.get(id).unwrap().running,
        "open を見ただけで実行中にしてはいけない"
    );
    assert!(
        stores.active.exes().contains(&id),
        "活動集合には入れる。「最近使われたか」には fanotify も答えられる"
    );
}

/// procfs が観測した exe は実行中と記帳すること。
///
/// `/proc` に居るなら、そのプロセスは今存在する。
#[test]
fn a_procfs_observation_does_mark_the_exe_running() {
    let config = Config::default();
    let mut updater = DefaultModelUpdater::new(&config);
    let policy = DefaultAdmissionPolicy::new(&config);
    let mut stores = Stores::default();

    let exe: Arc<Path> = Arc::from(Path::new("/usr/bin/firefox"));
    let observation = vec![
        ObservationEvent::ObsBegin {
            time: 10,
            scan_id: 1,
        },
        ObservationEvent::ExeSeen {
            path: exe.clone(),
            pid: 42,
            origin: ObservationOrigin::ProcMaps,
        },
        ObservationEvent::MapSeen {
            exe_path: exe.clone(),
            map: MapSegment::new("/usr/lib/libxul.so", 0, 198_000_000, 10),
            origin: ObservationOrigin::ProcMaps,
        },
        ObservationEvent::ObsEnd {
            time: 10,
            scan_id: 1,
            warnings: Vec::new(),
        },
    ];

    updater.apply(&mut stores, &observation, &policy).unwrap();

    let id = stores
        .exes
        .id_by_key(&ExeKey::from_arc(exe.clone()))
        .expect("exe");
    assert!(stores.exes.get(id).unwrap().running);
}
