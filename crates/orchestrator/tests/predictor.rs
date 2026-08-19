#![forbid(unsafe_code)]

use config::Config;
use orchestrator::domain::{ExeKey, MapSegment, MarkovState};
use orchestrator::observation::ModelDelta;
use orchestrator::prediction::{
    MarkovModel, ModelContext, ModelRow, PredictionModel, derive_map_scores,
};
use orchestrator::stores::Stores;
use std::path::PathBuf;
use std::time::Duration;

/// 辺 1 本ぶんの値を組み立てる。
///
/// 並びはモデルが決めるもので、外からは `save_state` / `load_state` を通してしか
/// 触れない。テストがそこに手を伸ばすのは、Markov の値を狙って置く必要がある
/// ため。位置の意味は [`MarkovModel`] 側の `ROW_VALUES` に対応する。
fn edge_row(a: &str, b: &str, time_to_leave: [f32; 4], transition_prob: [[f32; 4]; 4]) -> ModelRow {
    let mut values: Vec<f64> = time_to_leave.iter().map(|v| *v as f64).collect();
    for row in transition_prob {
        values.extend(row.iter().map(|v| *v as f64));
    }
    values.push(0.0); // both_running_time
    ModelRow {
        keys: vec![PathBuf::from(a), PathBuf::from(b)],
        values,
    }
}

#[test]
fn the_model_scores_a_stopped_exe_from_an_edge_to_a_running_one() {
    let mut config = Config::default();
    config.model.use_correlation = false;
    config.model.cycle = Duration::from_secs(1);

    let mut stores = Stores::default();
    let exe_a = stores.ensure_exe(ExeKey::new(PathBuf::from("/usr/bin/a")));
    let exe_b = stores.ensure_exe(ExeKey::new(PathBuf::from("/usr/bin/b")));

    stores.model_time = 10;
    stores.exes.get_mut(exe_a).unwrap().running = false;
    stores.exes.get_mut(exe_b).unwrap().running = true;
    stores.active.update([exe_a, exe_b], stores.model_time);

    // b だけが走っている状態から、a だけが走る状態へ確実に移る辺。
    let mut time_to_leave = [0.0f32; 4];
    time_to_leave[MarkovState::BOnly.index()] = 1.0;
    let mut transition_prob = [[0.0f32; 4]; 4];
    transition_prob[MarkovState::BOnly.index()][MarkovState::AOnly.index()] = 1.0;

    let mut model = MarkovModel::new(&config);
    let mut state = model.save_state(&stores);
    state.rows.push(edge_row(
        "/usr/bin/a",
        "/usr/bin/b",
        time_to_leave,
        transition_prob,
    ));
    model.load_state(state, &stores);
    assert_eq!(model.size(), Some(1), "辺が復元されていること");

    let map_id = stores.ensure_map(MapSegment::new("/usr/lib/libfoo.so", 0, 2048, 10));
    stores.attach_map(exe_a, map_id);

    let delta = ModelDelta::default();
    let prediction = model.predict(ModelContext {
        stores: &stores,
        delta: &delta,
        scan_id: 1,
        cycle: config.model.cycle,
    });

    let expected = 1.0 - (-1.0f32).exp();
    let a_score = prediction.exe_scores.get(&exe_a).copied().unwrap().to_f32();
    let b_score = prediction.exe_scores.get(&exe_b).copied().unwrap().to_f32();

    assert!((a_score - expected).abs() < 1e-3, "got {a_score}");
    assert_eq!(b_score, 0.0, "走っている exe は温め直す必要がない");

    // exe が 1 つだけ紐づく map では `1 - (1 - s) = s` になるので、その exe の
    // スコアがそのまま出る。
    let map_score = prediction
        .map_scores
        .get(&map_id)
        .copied()
        .unwrap()
        .to_f32();
    assert!((map_score - a_score).abs() < 1e-3);
}

/// 訓練と推論が同じモデルの中で噛み合うこと。
///
/// 分割前は訓練が `ModelUpdater`、推論が `Predictor` にあり、両者が `Stores` の
/// グラフを介して繋がっていた。同じ実装の中で完結することを確かめる。
#[test]
fn learning_then_predicting_needs_no_shared_store() {
    let config = Config::default();
    let mut stores = Stores::default();
    let a = stores.ensure_exe(ExeKey::new("/usr/bin/a"));
    let b = stores.ensure_exe(ExeKey::new("/usr/bin/b"));
    stores.exes.get_mut(a).unwrap().running = true;
    stores.exes.get_mut(b).unwrap().running = true;
    stores.active.update([a, b], 0);
    stores.model_time = 20;

    let mut model = MarkovModel::new(&config);
    assert_eq!(model.size(), Some(0));

    let delta = ModelDelta {
        period: 20,
        ..Default::default()
    };
    let ctx = ModelContext {
        stores: &stores,
        delta: &delta,
        scan_id: 1,
        cycle: config.model.cycle,
    };
    model.learn(ctx);

    assert_eq!(model.size(), Some(1), "活動中の対に辺が張られる");
    let prediction = model.predict(ctx);
    assert_eq!(
        prediction.exe_scores.len(),
        2,
        "観測済みの exe は全てスコアを持つ"
    );
}

/// map スコアの導出は予測アルゴリズムから独立して検証できること。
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
