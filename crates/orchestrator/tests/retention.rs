#![forbid(unsafe_code)]

//! 保持期間を過ぎた記帳を忘れること。
//!
//! これが無いと、記帳は増える一方だった。落ちるのは「ディスクから消えた」か
//! 「`mapprefix` が禁じた」ものだけで、古くなったから落とす経路が存在しない。
//! 観測済みの exe は永久に正のスコアを持ち、観測済みの map は永久に prefetch の
//! 候補に残る。

use orchestrator::domain::{ExeKey, MapSegment};
use orchestrator::stores::Stores;

/// exe 1 つと、それが使う map 1 つ。`seen` の時刻で観測されたことにする。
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
        "最近見た exe は残る"
    );
    assert!(
        stores
            .exes
            .id_by_key(&ExeKey::new("/usr/bin/stale"))
            .is_none(),
        "古い exe は外れる"
    );
}

#[test]
fn a_map_still_used_by_a_live_exe_survives_its_other_exe_being_forgotten() {
    // 共有ライブラリは、使っている exe が 1 つでも残っていれば消えない。
    // map の鮮度は「どれか 1 つの exe がマップしたか」で決まる。
    let mut stores = Stores::default();
    let shared = "/usr/lib/shared.so";
    seed(&mut stores, "/usr/bin/stale", shared, 100);
    // 同じ map を新しい時刻で観測し直す（別の exe が使っている）。
    seed(&mut stores, "/usr/bin/fresh", shared, 900);

    let forgotten = stores.forget_stale(1000, 500);

    assert_eq!(forgotten.exes, 1, "古い exe だけ外れる");
    assert_eq!(forgotten.maps, 0, "共有 map は残る");
    assert_eq!(counts(&stores), (1, 1));
}

#[test]
fn a_map_no_exe_references_any_more_is_dropped() {
    // 参照の無い map はスコアが必ず 0 になる（`derive_map_scores` は
    // その map を使う exe を畳むので、空なら 0）。二度と予測されないものを
    // 数え続ける意味がない。
    let mut stores = Stores::default();
    seed(&mut stores, "/usr/bin/stale", "/usr/lib/only.so", 100);
    // map は最近観測されているが、使っていた exe は古い。
    let map_id = stores.ensure_map(MapSegment::new("/usr/lib/only.so", 0, 4096, 999));
    assert!(stores.maps.get(map_id).is_some());

    let forgotten = stores.forget_stale(1000, 500);

    assert_eq!(forgotten.exes, 1);
    assert_eq!(forgotten.maps, 1, "孤立した map も外れる");
    assert_eq!(counts(&stores), (0, 0));
}

#[test]
fn an_active_exe_is_never_forgotten() {
    // `retention` を `active_window` より短く設定しても、走っている exe が
    // 消えることはない。
    let mut stores = Stores::default();
    seed(&mut stores, "/usr/bin/running", "/usr/lib/x.so", 0);
    let id = stores
        .exes
        .id_by_key(&ExeKey::new("/usr/bin/running"))
        .unwrap();
    stores.active.update([id], 1000);

    let forgotten = stores.forget_stale(1000, 10);

    assert_eq!(forgotten.exes, 0, "活動集合に居る exe は対象外");
    assert!(stores.exes.get(id).is_some());
}

#[test]
fn a_zero_retention_forgets_nothing() {
    // 以前の挙動をそのまま選べること。
    let mut stores = Stores::default();
    seed(&mut stores, "/usr/bin/ancient", "/usr/lib/ancient.so", 0);

    let forgotten = stores.forget_stale(u64::MAX, 0);

    assert_eq!(forgotten, Default::default());
    assert_eq!(counts(&stores), (1, 1));
}

/// `MapSegment::update_time` が観測のたびに更新されること。
///
/// 回帰テスト。`MapStore::ensure_with_flag` が既存キーで早期 return していたため、
/// この値は初回観測時刻のまま凍っていた。名前に反して「最後に見た時刻」では
/// なかったので、map は自分が古いことを表明できず、忘却の判断材料が
/// そもそも存在しなかった。
#[test]
fn re_observing_a_map_refreshes_its_update_time() {
    let mut stores = Stores::default();
    let first = stores.ensure_map(MapSegment::new("/usr/lib/x.so", 0, 4096, 100));
    let again = stores.ensure_map(MapSegment::new("/usr/lib/x.so", 0, 4096, 900));

    assert_eq!(first, again, "同じキーなら同じ map");
    assert_eq!(
        stores.maps.get(first).unwrap().update_time,
        900,
        "観測し直した時刻に更新されること"
    );
}

/// 忘れた exe の id を使い回して別の exe と取り違えないこと。
///
/// `ExeId` は slotmap の版付きキー。枠が再利用されても版が上がるので、
/// 外した後の古い id は `None` を返す。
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

    // 枠が再利用されうる状況を作る。
    for i in 0..4 {
        stores.ensure_exe(ExeKey::new(format!("/usr/bin/new{i}")));
    }
    assert!(
        stores.exes.get(old).is_none(),
        "外した id が後から入った exe を指してはいけない"
    );
}
