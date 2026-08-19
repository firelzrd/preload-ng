#![forbid(unsafe_code)]

use config::Config;
use orchestrator::domain::{ExeKey, MapSegment, MarkovState};
use orchestrator::observation::ModelDelta;
use orchestrator::prediction::{MarkovPredictor, PredictionContext, Predictor, derive_map_scores};
use orchestrator::stores::{EdgeKey, Stores};
use std::path::PathBuf;
use std::time::Duration;

#[test]
fn predictor_scores_non_running_exe_from_edge() {
    let mut config = Config::default();
    config.model.use_correlation = false;
    config.model.cycle = Duration::from_secs(1);

    let mut stores = Stores::default();
    let exe_a = stores.ensure_exe(ExeKey::new(PathBuf::from("/usr/bin/a")));
    let exe_b = stores.ensure_exe(ExeKey::new(PathBuf::from("/usr/bin/b")));

    stores.model_time = 10;
    stores.exes.get_mut(exe_a).unwrap().running = false;
    stores.exes.get_mut(exe_b).unwrap().running = true;

    let now = stores.model_time;
    stores.ensure_markov_edge(exe_a, exe_b, now, MarkovState::BOnly);
    let edge_key = EdgeKey::new(exe_a, exe_b);
    let edge = stores.markov.get_mut(edge_key).unwrap();
    edge.time_to_leave[MarkovState::BOnly.index()] = half::f16::from_f32(1.0);
    edge.transition_prob[MarkovState::BOnly.index()][MarkovState::AOnly.index()] =
        half::f16::from_f32(1.0);

    let map_id = stores.ensure_map(MapSegment::new("/usr/lib/libfoo.so", 0, 2048, now));
    stores.attach_map(exe_a, map_id);

    let mut predictor = MarkovPredictor::new(&config);
    let delta = ModelDelta::default();
    let exe_scores = predictor.score_exes(PredictionContext {
        stores: &stores,
        delta: &delta,
        scan_id: 1,
        cycle: config.model.cycle,
    });

    let expected = 1.0 - (-1.0f32).exp();
    let a_score = exe_scores.get(&exe_a).copied().unwrap().to_f32();
    let b_score = exe_scores.get(&exe_b).copied().unwrap().to_f32();

    assert!((a_score - expected).abs() < 1e-3);
    assert_eq!(b_score, 0.0);

    // map スコアの導出は予測器から切り離した。exe が 1 つだけ紐づく map では
    // `1 - (1 - s) = s` になるので、その exe のスコアがそのまま出る。
    let map_scores = derive_map_scores(&stores, &exe_scores);
    let map_score = map_scores.get(&map_id).copied().unwrap().to_f32();
    assert!((map_score - a_score).abs() < 1e-3);
}

/// map スコアの導出は予測アルゴリズムから独立していること。
///
/// 分割前は `predict` の内側にあり、単体で検証できなかった。
#[test]
fn map_scores_combine_every_exe_that_uses_the_map() {
    let mut stores = Stores::default();
    let exe_a = stores.ensure_exe(ExeKey::new(PathBuf::from("/usr/bin/a")));
    let exe_b = stores.ensure_exe(ExeKey::new(PathBuf::from("/usr/bin/b")));
    let shared = stores.ensure_map(MapSegment::new("/usr/lib/shared.so", 0, 4096, 0));
    let only_a = stores.ensure_map(MapSegment::new("/usr/lib/a.so", 0, 4096, 0));
    stores.attach_map(exe_a, shared);
    stores.attach_map(exe_b, shared);
    stores.attach_map(exe_a, only_a);

    let mut exe_scores = rustc_hash::FxHashMap::default();
    exe_scores.insert(exe_a, half::f16::from_f32(0.5));
    exe_scores.insert(exe_b, half::f16::from_f32(0.5));

    let map_scores = derive_map_scores(&stores, &exe_scores);

    // 2 つの exe が使う map は「どちらか一方でも必要になる確率」。
    // 1 - (1 - 0.5)(1 - 0.5) = 0.75
    let shared_score = map_scores.get(&shared).copied().unwrap().to_f32();
    assert!((shared_score - 0.75).abs() < 1e-2, "got {shared_score}");

    // 1 つだけなら、その exe のスコアがそのまま。
    let only_a_score = map_scores.get(&only_a).copied().unwrap().to_f32();
    assert!((only_a_score - 0.5).abs() < 1e-2, "got {only_a_score}");
}

/// どの exe からも参照されない map はスコア 0。
///
/// プランナは `> 0` で絞るので、これが 0 でないと孤立した map が計画に入り続ける。
#[test]
fn an_unreferenced_map_scores_zero() {
    let mut stores = Stores::default();
    let orphan = stores.ensure_map(MapSegment::new("/usr/lib/orphan.so", 0, 4096, 0));

    let map_scores = derive_map_scores(&stores, &rustc_hash::FxHashMap::default());
    assert_eq!(map_scores.get(&orphan).copied().unwrap().to_f32(), 0.0);
}
