#![forbid(unsafe_code)]

use config::Config;
use half::f16;
use orchestrator::domain::{ExeKey, MapSegment, MarkovState};
use orchestrator::observation::ModelDelta;
use orchestrator::prediction::{
    MarkovModel, ModelContext, ModelRow, PredictionModel, derive_map_scores,
    plugin::protocol::{ScoreVerdict, verify_scores},
};
use orchestrator::stores::Stores;
use proptest::prelude::*;
use rustc_hash::FxHashMap;
use std::path::PathBuf;
use std::time::Duration;

/// Builds the values for one edge.
///
/// The layout is up to the model and can only be touched from outside through `save_state` /
/// `load_state`. The test reaches into it because it needs to place Markov values on purpose.
/// The meaning of each position follows `ROW_VALUES` in [`MarkovModel`].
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

    // An edge that surely moves from only b running to only a running.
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
    assert_eq!(model.size(), Some(1), "the edge is restored");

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
    assert_eq!(b_score, 0.0, "a running exe does not need warming again");

    // For a map tied to only one exe, `1 - (1 - s) = s`, so that exe's
    // score comes out as is.
    let map_score = prediction.map_scores.get(&stores, map_id).unwrap().to_f32();
    assert!((map_score - a_score).abs() < 1e-3);
}

/// Training and inference mesh inside the same model.
///
/// Before the split, training lived in `ModelUpdater` and inference in `Predictor`, and the two
/// were connected through the graph in `Stores`. This checks it is self-contained in one
/// implementation.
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

    assert_eq!(
        model.size(),
        Some(1),
        "an edge is drawn for the active pair"
    );
    let prediction = model.predict(ctx);
    assert_eq!(
        prediction.exe_scores.len(),
        2,
        "every observed exe has a score"
    );
}

/// Deriving map scores can be verified independently of the prediction algorithm.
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

    // A map used by 2 exes gets "the probability that either one of them is needed".
    // 1 - (1 - 0.5)(1 - 0.5) = 0.75
    let shared_score = map_scores.get(&stores, shared).unwrap().to_f32();
    assert!((shared_score - 0.75).abs() < 1e-2, "got {shared_score}");

    // With only one, that exe's score as is.
    let only_a_score = map_scores.get(&stores, only_a).unwrap().to_f32();
    assert!((only_a_score - 0.5).abs() < 1e-2, "got {only_a_score}");
}

/// A map no exe refers to gets no score.
///
/// The planner walks only maps with a score above zero, so if it got one, isolated maps would
/// keep getting into the plan.
#[test]
fn an_unreferenced_map_gets_no_score() {
    let mut stores = Stores::default();
    let orphan = stores.ensure_map(MapSegment::new("/usr/lib/orphan.so", 0, 4096, 0));

    let map_scores = derive_map_scores(&stores, &rustc_hash::FxHashMap::default());
    assert_eq!(map_scores.get(&stores, orphan), None);
    assert_eq!(map_scores.ranked(&stores).count(), 0);
}

// ---------------------------------------------------------------------------
// Score range (restored proptest)
//
// `predictor_scores_are_bounded` came in with `prediction/predictor.rs` in 72d7e33 and
// disappeared along with the whole file in the c64b1f5 reorganisation. There was no replacement,
// yet docs/superpowers/specs/2026-08-20-predictor-plugin-design.md still requires "this proptest
// passes", so it is brought back, adapted to the current API.
//
// What goes wrong if the range breaks: the planner fills the budget in score order, so values above
// 1 or NaN break the sorting and the budget calculation (the use of `total_cmp` is a remnant of
// that).
// ---------------------------------------------------------------------------

/// Builds the values for one edge, with `both_running_time` specified too.
fn edge_row_with_both(
    a: &str,
    b: &str,
    time_to_leave: [f32; 4],
    transition_prob: [[f32; 4]; 4],
    both_running_time: u64,
) -> ModelRow {
    let mut values: Vec<f64> = time_to_leave.iter().map(|v| *v as f64).collect();
    for row in transition_prob {
        values.extend(row.iter().map(|v| *v as f64));
    }
    values.push(both_running_time as f64);
    ModelRow {
        keys: vec![PathBuf::from(a), PathBuf::from(b)],
        values,
    }
}

fn assert_bounded(label: &str, score: f16) -> Result<(), proptest::test_runner::TestCaseError> {
    let value = score.to_f32();
    prop_assert!(!value.is_nan(), "{label}: a NaN slipped in");
    prop_assert!(
        (0.0..=1.0).contains(&value),
        "{label}: {value} is outside 0..=1"
    );
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    /// The scores from the built-in Markov always stay within 0..=1.
    #[test]
    fn predictor_scores_are_bounded(
        exe_count in 0usize..8usize,
        map_count in 0usize..8usize,
        model_time in 0u64..1_000,
        use_correlation in any::<bool>(),
        edges in prop::collection::vec(
            (
                0u8..16,
                0u8..16,
                prop::array::uniform4(0f32..100f32),
                prop::array::uniform4(prop::array::uniform4(0f32..1f32)),
                0u64..10_000,
            ),
            0..20,
        ),
        attachments in prop::collection::vec((0u8..16, 0u8..16), 0..30),
    ) {
        let mut config = Config::default();
        config.model.use_correlation = use_correlation;

        let mut stores = Stores {
            model_time,
            last_accounting_time: model_time,
            ..Default::default()
        };
        let exe_ids: Vec<_> = (0..exe_count)
            .map(|i| {
                let id = stores.ensure_exe(ExeKey::new(format!("/exe/{i}")));
                if let Some(exe) = stores.exes.get_mut(id) {
                    exe.running = i % 2 == 0;
                    exe.total_running_time = (i as u64) * 10;
                    exe.last_seen_time = Some(model_time);
                }
                stores.active.update([id], model_time);
                id
            })
            .collect();
        let map_ids: Vec<_> = (0..map_count)
            .map(|i| {
                stores.ensure_map(MapSegment::new(
                    format!("/map/{i}"),
                    (i as u64) * 4096,
                    1024,
                    model_time,
                ))
            })
            .collect();
        if !exe_ids.is_empty() && !map_ids.is_empty() {
            for (e, m) in attachments {
                let exe = exe_ids[e as usize % exe_ids.len()];
                let map = map_ids[m as usize % map_ids.len()];
                stores.attach_map(exe, map);
            }
        }

        let mut model = MarkovModel::new(&config);
        let mut state = model.save_state(&stores);
        if exe_count >= 2 {
            for (a, b, ttl, tp, both) in edges {
                let a = a % exe_count as u8;
                let b = b % exe_count as u8;
                if a == b {
                    continue;
                }
                state.rows.push(edge_row_with_both(
                    &format!("/exe/{a}"),
                    &format!("/exe/{b}"),
                    ttl,
                    tp,
                    both,
                ));
            }
        }
        model.load_state(state, &stores);

        let delta = ModelDelta {
            period: config.model.cycle.as_secs(),
            ..Default::default()
        };
        let ctx = ModelContext {
            stores: &stores,
            delta: &delta,
            scan_id: 1,
            cycle: config.model.cycle,
        };
        model.learn(ctx);
        let prediction = model.predict(ctx);

        for (id, score) in prediction.exe_scores {
            assert_bounded(&format!("exe {id:?}"), score)?;
        }
        for (id, score) in prediction.map_scores.ranked(&stores) {
            assert_bounded(&format!("map {id:?}"), score)?;
        }
    }

    /// Only scores within the unit interval get through from an out-of-process predictor.
    ///
    /// `verify_scores` is what rejects them at the boundary. A NaN that slipped past here would
    /// break the sorting after going through f16, and values above 1 would throw off the budget
    /// calculation.
    #[test]
    fn plugin_scores_cannot_escape_the_unit_interval(
        raw in prop::collection::vec(prop::num::f32::ANY, 0..24),
    ) {
        let exes: Vec<(PathBuf, f32)> = raw
            .iter()
            .enumerate()
            .map(|(i, score)| (PathBuf::from(format!("/exe/{i}")), *score))
            .collect();
        let expected_rejected = raw
            .iter()
            .filter(|score| !f64::from(**score).is_finite() || !(0.0..=1.0).contains(&f64::from(**score)))
            .count();

        let accepted = match verify_scores(7, 7, exes) {
            ScoreVerdict::Accepted { exes, rejected } => {
                prop_assert_eq!(
                    rejected, expected_rejected,
                    "the number rejected does not match"
                );
                exes
            }
            ScoreVerdict::StaleScanId { expected, got } => {
                prop_assert!(false, "scan_id was matched up: {expected} vs {got}");
                return Ok(());
            }
        };
        for (_, score) in &accepted {
            prop_assert!(!score.is_nan(), "a NaN got through");
            prop_assert!(
                (0.0..=1.0).contains(score),
                "{score} is outside 0..=1"
            );
        }

        // Propagating the scores that got through to maps keeps them in range.
        let mut stores = Stores::default();
        let mut exe_scores = FxHashMap::default();
        for (i, (_, score)) in accepted.iter().enumerate() {
            let id = stores.ensure_exe(ExeKey::new(format!("/exe/{i}")));
            let map = stores.ensure_map(MapSegment::new(format!("/map/{i}"), 0, 4096, 0));
            stores.attach_map(id, map);
            exe_scores.insert(id, f16::from_f32(*score));
        }
        for (id, score) in derive_map_scores(&stores, &exe_scores).ranked(&stores) {
            assert_bounded(&format!("map {id:?}"), score)?;
        }
    }
}
