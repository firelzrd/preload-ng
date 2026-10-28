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

/// An exe observed by fanotify is not recorded as "running".
///
/// Regression test. All fanotify can say is "this exe opened a file within the observation window";
/// it may already have exited. `git --version` finishes in 5ms.
/// Recording it as running gives it score 0, as running exes get, so
/// **the shorter-lived and more frequently run a program is, the less it gets warmed**, which
/// hits exactly the programs prefetch should help most.
#[test]
fn a_file_open_observation_does_not_mark_the_exe_running() {
    let config = Config::default();
    let mut updater = DefaultModelUpdater::new(&config);
    let policy = DefaultAdmissionPolicy::new(&config);
    let mut stores = Stores::default();

    let exe: Arc<Path> = Arc::from(Path::new("/usr/bin/git"));
    // fanotify saw it open libc. It is an ELF, so it is a learning target.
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
        "merely seeing an open must not make it running"
    );
    assert!(
        stores.active.exes().contains(&id),
        "it does go into the active set. fanotify can answer \"was it used recently\" too"
    );
}

/// An observed exe is listed in the delta's `seen_exes` whether it is running or not.
///
/// Prediction plugins cannot read `Stores`. `running_now` only has what procfs could tell,
/// so this is the only way to convey that a short-lived program, visible only to fanotify,
/// was used.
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
        "only procfs can say it started running"
    );
}

/// An exe observed by procfs is recorded as running.
///
/// If it is in `/proc`, the process exists right now.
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

/// Of files that were only opened, only executables are learned. Mapped files are learned
/// whatever their type.
///
/// A response to one recursive grep putting 5.97 million searched files in as grep's maps.
/// Files read as input cannot be predicted from the exe.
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
        // An opened executable: learned (this is the only way to see a short-lived program's
        // libraries).
        seen(
            segment("/usr/lib/libplugin.so", true),
            ObservationOrigin::FileOpen,
        ),
        // Data that was only opened: not learned.
        seen(
            segment("/home/user/notes.txt", false),
            ObservationOrigin::FileOpen,
        ),
        // Mapped data: learned (fonts and icon caches).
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
