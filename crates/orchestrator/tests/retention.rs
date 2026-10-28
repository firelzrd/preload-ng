#![forbid(unsafe_code)]

//! Records past the retention period are forgotten.
//!
//! Without this, the records only grew. The only things dropped were those "gone from disk"
//! or "forbidden by `mapprefix`"; there was no path for dropping things because they got old.
//! An observed exe kept a positive score forever, and an observed map stayed a prefetch
//! candidate forever.

use orchestrator::domain::{ExeKey, MapSegment};
use orchestrator::stores::Stores;

/// One exe and one map it uses, treated as observed at the time `seen`.
fn seed(stores: &mut Stores, exe: &str, map: &str, seen: u64) {
    let exe_id = stores.ensure_exe(ExeKey::new(exe));
    if let Some(e) = stores.exes.get_mut(exe_id) {
        e.last_seen_time = Some(seen);
    }
    let map_id = stores.ensure_map(MapSegment::new(map, 0, 4096, seen));
    stores.attach_map(exe_id, map_id);
}

fn counts(stores: &Stores) -> (usize, usize) {
    (stores.exes.iter().count(), stores.maps.iter().count())
}

#[test]
fn an_exe_not_seen_within_the_window_is_forgotten_with_its_maps() {
    let mut stores = Stores::default();
    seed(&mut stores, "/usr/bin/stale", "/usr/lib/stale.so", 100);
    seed(&mut stores, "/usr/bin/fresh", "/usr/lib/fresh.so", 900);

    let forgotten = stores.forget_stale(1000, 500);

    assert_eq!(forgotten.exes, 1);
    assert_eq!(forgotten.maps, 1);
    assert_eq!(counts(&stores), (1, 1));
    assert!(
        stores
            .exes
            .id_by_key(&ExeKey::new("/usr/bin/fresh"))
            .is_some(),
        "an exe seen recently stays"
    );
    assert!(
        stores
            .exes
            .id_by_key(&ExeKey::new("/usr/bin/stale"))
            .is_none(),
        "an old exe is dropped"
    );
}

#[test]
fn a_map_still_used_by_a_live_exe_survives_its_other_exe_being_forgotten() {
    // A shared library does not go away while even one exe using it remains.
    // A map's freshness is decided by "whether any exe mapped it".
    let mut stores = Stores::default();
    let shared = "/usr/lib/shared.so";
    seed(&mut stores, "/usr/bin/stale", shared, 100);
    // Observe the same map again at a newer time (another exe uses it).
    seed(&mut stores, "/usr/bin/fresh", shared, 900);

    let forgotten = stores.forget_stale(1000, 500);

    assert_eq!(forgotten.exes, 1, "only the old exe is dropped");
    assert_eq!(forgotten.maps, 0, "the shared map stays");
    assert_eq!(counts(&stores), (1, 1));
}

#[test]
fn a_map_no_exe_references_any_more_is_dropped() {
    // A map with no references always scores 0 (`derive_map_scores` folds the exes
    // using that map, so with none it is 0). There is no point in keeping count of
    // something that will never be predicted again.
    let mut stores = Stores::default();
    seed(&mut stores, "/usr/bin/stale", "/usr/lib/only.so", 100);
    // The map was observed recently, but the exe that used it is old.
    let map_id = stores.ensure_map(MapSegment::new("/usr/lib/only.so", 0, 4096, 999));
    assert!(stores.maps.get(map_id).is_some());

    let forgotten = stores.forget_stale(1000, 500);

    assert_eq!(forgotten.exes, 1);
    assert_eq!(forgotten.maps, 1, "an isolated map is dropped too");
    assert_eq!(counts(&stores), (0, 0));
}

#[test]
fn an_active_exe_is_never_forgotten() {
    // Even with `retention` set shorter than `active_window`, a running exe
    // never disappears.
    let mut stores = Stores::default();
    seed(&mut stores, "/usr/bin/running", "/usr/lib/x.so", 0);
    let id = stores
        .exes
        .id_by_key(&ExeKey::new("/usr/bin/running"))
        .unwrap();
    stores.active.update([id], 1000);

    let forgotten = stores.forget_stale(1000, 10);

    assert_eq!(forgotten.exes, 0, "exes in the active set are exempt");
    assert!(stores.exes.get(id).is_some());
}

#[test]
fn a_zero_retention_forgets_nothing() {
    // The previous behaviour can still be chosen as is.
    let mut stores = Stores::default();
    seed(&mut stores, "/usr/bin/ancient", "/usr/lib/ancient.so", 0);

    let forgotten = stores.forget_stale(u64::MAX, 0);

    assert_eq!(forgotten, Default::default());
    assert_eq!(counts(&stores), (1, 1));
}

/// `MapSegment::update_time` is updated on every observation.
///
/// Regression test. `MapStore::ensure_with_flag` returned early for an existing key, so
/// this value stayed frozen at the first observation time. Contrary to its name it was not
/// "the last time seen", so a map could not tell that it was old, and there was nothing to
/// base the decision to forget on in the first place.
#[test]
fn re_observing_a_map_refreshes_its_update_time() {
    let mut stores = Stores::default();
    let first = stores.ensure_map(MapSegment::new("/usr/lib/x.so", 0, 4096, 100));
    let again = stores.ensure_map(MapSegment::new("/usr/lib/x.so", 0, 4096, 900));

    assert_eq!(first, again, "the same key gives the same map");
    assert_eq!(
        stores.maps.get(first).unwrap().update_time,
        900,
        "it is updated to the time of the new observation"
    );
}

/// The id of a forgotten exe is not reused and confused with another exe.
///
/// `ExeId` is a slotmap versioned key. Even if a slot is reused its version goes up, so
/// an old id after removal returns `None`.
#[test]
fn a_forgotten_exe_id_does_not_resolve_to_a_later_exe() {
    let mut stores = Stores::default();
    seed(&mut stores, "/usr/bin/gone", "/usr/lib/gone.so", 0);
    let old = stores
        .exes
        .id_by_key(&ExeKey::new("/usr/bin/gone"))
        .unwrap();

    stores.forget_stale(1000, 500);
    assert!(stores.exes.get(old).is_none());

    // Set up a situation where the slot can be reused.
    for i in 0..4 {
        stores.ensure_exe(ExeKey::new(format!("/usr/bin/new{i}")));
    }
    assert!(
        stores.exes.get(old).is_none(),
        "a removed id must not point at an exe added later"
    );
}
