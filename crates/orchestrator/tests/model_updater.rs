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
    // fanotify は libc を開いたのを見た。ELF なので学習の対象になる。
    let mut libc = MapSegment::new("/usr/lib/libc.so.6", 0, 2_220_400, 10);
    libc.executable = true;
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
            map: libc,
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

/// 観測された exe は、走っているかに関わらず差分の `seen_exes` に載る。
///
/// 予測プラグインは `Stores` を読めない。`running_now` は procfs が言えたものだけ
/// なので、fanotify でしか見えない短命なプログラムが使われたことはこれでしか
/// 伝わらない。
#[test]
fn every_observed_exe_is_reported_as_seen_whether_running_or_not() {
    let config = Config::default();
    let mut updater = DefaultModelUpdater::new(&config);
    let policy = DefaultAdmissionPolicy::new(&config);
    let mut stores = Stores::default();

    let exe_event = |path: &str, origin| {
        let path: Arc<Path> = Arc::from(Path::new(path));
        let mut lib = MapSegment::new(format!("{}.so", path.display()), 0, 2_220_400, 10);
        lib.executable = true;
        [
            ObservationEvent::ExeSeen {
                path: path.clone(),
                pid: 0,
                origin,
            },
            ObservationEvent::MapSeen {
                exe_path: path,
                map: lib,
                origin,
            },
        ]
    };
    let mut observation = vec![ObservationEvent::ObsBegin {
        time: 10,
        scan_id: 1,
    }];
    observation.extend(exe_event("/usr/bin/git", ObservationOrigin::FileOpen));
    observation.extend(exe_event("/usr/bin/vim", ObservationOrigin::ProcMaps));
    observation.push(ObservationEvent::ObsEnd {
        time: 10,
        scan_id: 1,
        warnings: Vec::new(),
    });

    let delta = updater.apply(&mut stores, &observation, &policy).unwrap();

    let mut seen: Vec<String> = delta
        .seen_exes
        .iter()
        .map(|key| key.path().display().to_string())
        .collect();
    seen.sort();
    assert_eq!(seen, vec!["/usr/bin/git", "/usr/bin/vim"]);
    let started: Vec<String> = delta
        .running_now
        .iter()
        .map(|key| key.path().display().to_string())
        .collect();
    assert_eq!(
        started,
        vec!["/usr/bin/vim"],
        "走り始めたと言えるのは procfs だけ"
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

/// open されただけのファイルは実行形式だけを学習する。マップされているファイルは
/// 種類を問わず学習する。
///
/// 再帰 grep 1 回で、検索対象 597 万件が grep の map として入ったことへの対処。
/// 入力として読まれたファイルは exe から予測できない。
#[test]
fn only_executables_are_learned_from_opens_while_mapped_files_are_learned_regardless() {
    let config = Config::default();
    let policy = DefaultAdmissionPolicy::new(&config);
    let mut updater = DefaultModelUpdater::new(&config);
    let mut stores = Stores::default();

    let exe_path: Arc<Path> = Arc::from(Path::new("/usr/bin/app"));
    let segment = |path: &str, executable: bool| {
        let mut map = MapSegment::from_arc(Arc::from(Path::new(path)), 0, config.model.minsize, 0);
        map.executable = executable;
        map
    };
    let seen = |map: MapSegment, origin| ObservationEvent::MapSeen {
        exe_path: exe_path.clone(),
        map,
        origin,
    };

    let observation = vec![
        ObservationEvent::ObsBegin {
            time: 0,
            scan_id: 1,
        },
        ObservationEvent::ExeSeen {
            path: exe_path.clone(),
            pid: 1,
            origin: ObservationOrigin::FileOpen,
        },
        // open された実行形式: 学習する（短命なプログラムのライブラリはこれでしか見えない）。
        seen(
            segment("/usr/lib/libplugin.so", true),
            ObservationOrigin::FileOpen,
        ),
        // open されただけのデータ: 学習しない。
        seen(
            segment("/home/user/notes.txt", false),
            ObservationOrigin::FileOpen,
        ),
        // マップされているデータ: 学習する（フォントやアイコンキャッシュ）。
        seen(
            segment("/usr/share/fonts/font.ttf", false),
            ObservationOrigin::ProcMaps,
        ),
        ObservationEvent::ObsEnd {
            time: 0,
            scan_id: 1,
            warnings: Vec::new(),
        },
    ];

    let delta = updater.apply(&mut stores, &observation, &policy).unwrap();

    let mut learned: Vec<String> = stores
        .maps
        .iter()
        .map(|(_, map)| map.path.display().to_string())
        .collect();
    learned.sort();
    assert_eq!(
        learned,
        vec!["/usr/lib/libplugin.so", "/usr/share/fonts/font.ttf"],
        "delta: {delta:?}"
    );
    assert_eq!(delta.unlearned_opens, 1);
}
