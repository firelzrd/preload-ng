//! Snapshot tests of the rendering.
//!
//! Draws into a `TestBackend`, turns the buffer into a string, and checks that the
//! information that should be on screen actually is. No terminal is started.
//!
//! What matters here is not visual detail but "whether the reader could be misled", and
//! the following two points matter more than the numbers themselves:
//!   - unmeasurable (no fanotify) must not look like 0%
//!   - events dropped by a source must not be buried

use orchestrator::observation::SourceStats;
use orchestrator::prediction::PredictorStatus;
use orchestrator::{
    AccuracyView, Counts, MemoryView, PrefetchView, STATUS_SCHEMA_VERSION, ScoredExe,
    StatusSnapshot, TickTimings,
};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use std::time::Duration;
use tui::{App, LogBuffer};

const WIDTH: u16 = 100;
const HEIGHT: u16 = 34;

/// Turns the buffer into one string per line.
fn draw(app: &App) -> String {
    let backend = TestBackend::new(WIDTH, HEIGHT);
    let mut terminal = Terminal::new(backend).expect("terminal");
    terminal
        .draw(|frame| tui::ui::render(frame, app))
        .expect("draw");

    let buffer = terminal.backend().buffer();
    (0..HEIGHT)
        .map(|y| {
            (0..WIDTH)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
                .trim_end()
                .to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn populated_snapshot() -> StatusSnapshot {
    StatusSnapshot {
        schema_version: STATUS_SCHEMA_VERSION,
        app_version: "0.3.4".into(),
        scan_id: 137,
        model_time: 2740,
        uptime: Duration::from_secs(8047),
        cycle: Duration::from_secs(20),
        backend: "readahead".into(),
        counts: Counts {
            exes: 412,
            maps: 8331,
            model_entries: Some(24102),
            active_exes: 37,
            scored_maps: 940,
            new_exes: 2,
            new_maps: 19,
            gone_exes: 1,
            gone_maps: 6,
            unlearned_opens: 3,
        },
        memory: Some(MemoryView {
            total_bytes: 32 * 1024 * 1024 * 1024,
            available_bytes: 17 * 1024 * 1024 * 1024,
            free_bytes: 15 * 1024 * 1024 * 1024,
            cached_bytes: 3 * 1024 * 1024 * 1024,
            budget_bytes: 16 * 1024 * 1024 * 1024,
            planned_bytes: 4 * 1024 * 1024 * 1024,
        }),
        timings: TickTimings {
            learn: Duration::from_millis(2),
            scan: Duration::from_micros(12_400),
            update: Duration::from_micros(3_100),
            predict: Duration::from_micros(7_800),
            plan: Duration::from_micros(1_200),
            prefetch: Duration::from_micros(21_000),
            status: Duration::from_micros(3_300),
            total: Duration::from_micros(48_800),
        },
        prefetch: PrefetchView {
            planned_maps: 214,
            issued_maps: 214,
            planned_bytes: 4 * 1024 * 1024 * 1024,
            total_bytes: 4 * 1024 * 1024 * 1024,
            fetched_bytes: 512 * 1024 * 1024,
            skipped_cached_bytes: 4 * 1024 * 1024 * 1024 - 512 * 1024 * 1024,
            skipped_resident_maps: 1_031,
            skipped_resident_bytes: 3 * 1024 * 1024 * 1024,
            failures: 0,
            not_reached: 0,
            memory_checks: 0,
        },
        accuracy: AccuracyView {
            available: true,
            io_performed: true,
            precision: 0.782,
            recall: 0.614,
            recall_total: 0.614,
            // Matching what was actually measured, plan-attributed is kept at about 1/6 of
            // the overall value.
            recall_plan_attributed: 0.093,
            plan_attributed_opens: 133,
            resident_only_opens: 747,
            hits: 3201,
            prefetched: 4094,
            covered_opens: 880,
            eligible_opens: 1433,
            // A value that appears nowhere else, so that we can confirm it was displayed.
            recall_executable: 0.871,
            executable_opens: 412,
            executable_covered_opens: 359,
            // The nominal value based on plan length and the measured value based on actual
            // reads are deliberately set apart.
            // (777 MiB is a value that appears nowhere else in this fixture.)
            wasted_bytes: 777 * 1024 * 1024,
            planned_bytes: 6 * 1024 * 1024 * 1024,
            fetched_bytes: 900 * 1024,
            wasted_fetched_bytes: 640 * 1024,
            window_ticks: 120,
            top_uncovered: Vec::new(),
            precision_history: vec![0.4, 0.5, 0.62, 0.7, 0.75, 0.78],
        },
        top_maps: Vec::new(),
        top_exes: vec![
            ScoredExe {
                path: "/usr/bin/firefox".into(),
                score: 0.94,
                maps: 184,
                bytes: 412 * 1024 * 1024,
            },
            ScoredExe {
                path: "/home/user/.local/share/Steam/steamapps/common/A Very Long Game Name/game/bin/linux64/libengine.so".into(),
                score: 0.31,
                maps: 12,
                bytes: 198 * 1024 * 1024,
            },
        ],
        admission: None,
        predictor: None,
        sources: vec![
            SourceStats::new("procfs").with_detail("tracked_pids", 151),
            SourceStats {
                name: "fanotify".into(),
                events_emitted: 3183,
                events_dropped: 0,
                detail: Default::default(),
            }
            .with_detail("marked_mounts", 10),
        ],
    }
}

fn app_with(snapshot: StatusSnapshot) -> App {
    let mut app = App::new(LogBuffer::new(), None, "socket".into());
    app.apply(snapshot);
    app
}

#[test]
fn renders_headline_state() {
    let screen = draw(&app_with(populated_snapshot()));

    assert!(screen.contains("preload-ng"), "{screen}");
    assert!(screen.contains("v0.3.4"), "{screen}");
    assert!(
        screen.contains("02:14:07"),
        "uptime is shown as HH:MM:SS\n{screen}"
    );
    assert!(screen.contains("cycle 20s"), "{screen}");
    assert!(
        screen.contains("backend readahead"),
        "the backend actually in use is shown\n{screen}"
    );
    assert!(screen.contains("tick #137"), "{screen}");
}

#[test]
fn renders_memory_and_budget() {
    let screen = draw(&app_with(populated_snapshot()));

    assert!(screen.contains("32.0 GiB"), "total memory\n{screen}");
    assert!(screen.contains("17.0 GiB"), "available\n{screen}");
    assert!(screen.contains("budget 16.0 GiB"), "{screen}");
    assert!(screen.contains("plan 4.0 GiB"), "{screen}");
}

#[test]
fn renders_counters_and_mounts() {
    let screen = draw(&app_with(populated_snapshot()));

    assert!(screen.contains("412"), "exe count\n{screen}");
    assert!(screen.contains("8331"), "map count\n{screen}");
    assert!(screen.contains("24102"), "edge count\n{screen}");
    assert!(
        screen.contains("mounts 10"),
        "number of marked mounts\n{screen}"
    );
}

#[test]
fn renders_stage_timings_separately() {
    let screen = draw(&app_with(populated_snapshot()));

    // Without a per-stage breakdown, there is no telling which part is slow.
    for stage in [
        "scan", "update", "predict", "plan", "prefetch", "status", "total",
    ] {
        assert!(
            screen.contains(stage),
            "stage {stage} is not shown\n{screen}"
        );
    }
    assert!(screen.contains("12.4 ms"), "measured scan time\n{screen}");
    assert!(
        screen.contains("21.0 ms"),
        "measured prefetch time\n{screen}"
    );
    assert!(screen.contains("3.3 ms"), "building the status\n{screen}");
    assert!(screen.contains("48.8 ms"), "total\n{screen}");
}

#[test]
fn renders_accuracy_when_measurable() {
    let screen = draw(&app_with(populated_snapshot()));

    assert!(screen.contains("78.2%"), "precision\n{screen}");
    assert!(screen.contains("61.4%"), "recall\n{screen}");
    assert!(screen.contains("412.0 MiB"), "wasted bytes\n{screen}");
    assert!(screen.contains("3201/4094"), "hits/warmed\n{screen}");
}

#[test]
fn unavailable_accuracy_is_not_shown_as_zero_percent() {
    // Showing this as 0% would hide the fact that fanotify is not working.
    let mut snapshot = populated_snapshot();
    snapshot.accuracy = AccuracyView::default();
    let screen = draw(&app_with(snapshot));

    assert!(screen.contains("unavailable"), "{screen}");
    assert!(
        screen.contains("CAP_SYS_ADMIN"),
        "the reason it cannot be measured and the remedy are shown\n{screen}"
    );
    assert!(
        !screen.contains("precision"),
        "no accuracy numbers are shown when it cannot be measured\n{screen}"
    );
}

#[test]
fn dropped_events_are_visible() {
    // Dropped events are holes in the observation. They must not be buried, so that the
    // reason for low accuracy is not misattributed. It is the same whatever the source is.
    let mut snapshot = populated_snapshot();
    snapshot.sources[1].events_dropped = 57;
    let screen = draw(&app_with(snapshot));

    assert!(screen.contains("drop 57"), "{screen}");
}

#[test]
fn every_source_appears_with_its_own_counters() {
    // One section per source. Adding a plugin source needs no change on the rendering side.
    let screen = draw(&app_with(populated_snapshot()));
    assert!(screen.contains("procfs"), "{screen}");
    assert!(screen.contains("fanotify 3183"), "{screen}");
    assert!(screen.contains("mounts 10"), "{screen}");
}

#[test]
fn having_no_sources_at_all_is_flagged() {
    // With zero sources the model stays empty forever. Do not let it keep running quietly.
    let mut snapshot = populated_snapshot();
    snapshot.sources.clear();
    let screen = draw(&app_with(snapshot));
    assert!(screen.contains("no sources"), "{screen}");
}

#[test]
fn long_paths_are_truncated_not_wrapped() {
    // On a 100-wide screen, 72 columns are available for the path column. The Steam path in
    // the fixture above is 110 characters long, so truncation always happens.
    let screen = draw(&app_with(populated_snapshot()));

    assert!(
        screen.contains("/usr/bin/firefox"),
        "short paths are shown as is\n{screen}"
    );
    // Long paths lose their head and keep their tail. The file name is what identifies them.
    assert!(
        screen.contains("libengine.so"),
        "the tail is kept\n{screen}"
    );
    assert!(screen.contains('…'), "a truncation mark is shown\n{screen}");
    assert!(
        !screen.contains("/home/user/.local/share/Steam"),
        "the head is cut off\n{screen}"
    );

    for line in screen.lines() {
        assert!(
            line.chars().count() <= WIDTH as usize,
            "lines fit the width without wrapping: {line:?}"
        );
    }
}

#[test]
fn empty_snapshot_does_not_panic_and_says_so() {
    // Right after startup, before the first tick. Must not crash on division by zero or
    // zero widths.
    let app = App::new(LogBuffer::new(), None, "embedded".into());
    let screen = draw(&app);

    assert!(screen.contains("preload-ng"), "{screen}");
    // Not received yet and "observed but empty" are different states. Pointing at
    // CAP_SYS_ADMIN here would misdiagnose a permission problem even when running as root.
    assert!(
        screen.contains("waiting for the first snapshot"),
        "it is clear that nothing has arrived yet\n{screen}"
    );
    assert!(
        !screen.contains("CAP_SYS_ADMIN"),
        "do not blame permissions before the cause is known\n{screen}"
    );
}

#[test]
fn readonly_source_hides_save_and_reload_hints() {
    // Hinting at keys that do nothing leaves the user wondering why pressing them has no
    // effect.
    let screen = draw(&app_with(populated_snapshot()));
    assert!(screen.contains("q quit"), "{screen}");
    assert!(screen.contains("p pause"), "{screen}");
    assert!(
        screen.contains("read-only"),
        "states explicitly that it is read-only\n{screen}"
    );
    assert!(!screen.contains("s save"), "{screen}");
}

#[test]
fn schema_mismatch_is_flagged() {
    // An old `preload-ng top` connected to a newer daemon. Show the mismatch first rather
    // than plausible-looking numbers with fields missing.
    let mut snapshot = populated_snapshot();
    snapshot.schema_version = STATUS_SCHEMA_VERSION + 1;
    let screen = draw(&app_with(snapshot));

    assert!(screen.contains("SCHEMA"), "{screen}");
}

#[test]
fn renders_at_a_small_terminal_without_panicking() {
    // The layout must not break down and crash on a small terminal. ratatui can panic when
    // an area becomes negative.
    let app = app_with(populated_snapshot());
    for (w, h) in [(20u16, 10u16), (40, 15), (80, 24), (200, 60)] {
        let backend = TestBackend::new(w, h);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| tui::ui::render(frame, &app))
            .unwrap_or_else(|e| panic!("rendering failed at {w}x{h}: {e}"));
    }
}

#[test]
fn recall_shows_the_plan_attributed_share_separately() {
    // 82% of the recall numerator is "not warmed, but already loaded" (measured: 1,676
    // plan-attributed out of 6,264 covered). Showing only the overall value would read the
    // page cache's work as this program's achievement. Show them side by side.
    let screen = draw(&app_with(populated_snapshot()));

    assert!(screen.contains("61.4%"), "recall\n{screen}");
    assert!(
        screen.contains("9.3%"),
        "the plan-attributed recall is shown alongside\n{screen}"
    );
}

#[test]
fn recall_shows_the_executable_share_and_unlearned_opens() {
    // Files that are only opened teach the model nothing but executables. The recall over
    // all opens counts data files it never tries to predict as misses, so the value
    // limited to the scope of learning is shown alongside, along with the number of opens
    // that were not learned.
    let screen = draw(&app_with(populated_snapshot()));

    assert!(screen.contains("exec"), "{screen}");
    assert!(
        screen.contains("87.1%"),
        "recall limited to executables\n{screen}"
    );
    assert!(screen.contains("unlearned"), "{screen}");
}

#[test]
fn wasted_shows_bytes_actually_read_not_the_plan() {
    // Show the value based on actual reads (640 KiB), not the nominal value based on plan
    // length (412 MiB). The nominal value counted even what `mincore` skipped as waste and
    // came out 3 orders of magnitude above the measured value (nominal 31.16 GB / actual
    // disk read 7.2 MiB).
    let screen = draw(&app_with(populated_snapshot()));

    assert!(screen.contains("640.0 KiB"), "shows actual reads\n{screen}");
    assert!(
        !screen.contains("777.0 MiB"),
        "the nominal value based on plan length is not shown as wasted\n{screen}"
    );
}

#[test]
fn hypothetical_accuracy_is_marked_when_nothing_is_read() {
    // With `--no-prefetch` a plan is made but not a single byte is read. Writing only
    // "wasted 0 B" would read as no waste, and showing precision the same way as a
    // measured value would mislead.
    let mut snapshot = populated_snapshot();
    snapshot.accuracy.io_performed = false;
    snapshot.accuracy.wasted_bytes = 0;
    let screen = draw(&app_with(snapshot));

    assert!(
        screen.contains("wasted n/a (prefetch disabled)"),
        "states explicitly that nothing was read\n{screen}"
    );
    assert!(
        screen.contains("precision*"),
        "a mark showing it is a hypothetical value\n{screen}"
    );
    assert!(
        screen.contains("hypothetical"),
        "the meaning of the mark is explained on screen\n{screen}"
    );
}

#[test]
fn the_memory_panel_separates_fetched_from_already_cached() {
    // Looking only at planned bytes, one would misread it as "reading 4 GiB every tick".
    // What was actually pulled from disk is 512 MiB; the rest was already loaded. This gap
    // is a direct indicator that the planner hands out the budget without looking at
    // residency, so it is shown on screen.
    let screen = draw(&app_with(populated_snapshot()));
    assert!(screen.contains("fetched 512.0 MiB"), "{screen}");
    assert!(screen.contains("already cached 3.5 GiB"), "{screen}");
}

#[test]
fn the_model_panel_shows_candidates_next_to_the_plan() {
    // Only 214 of the 940 candidates made it into the plan = the budget is in effect.
    // If the candidates themselves are few, it is the predictor that needs fixing; without
    // showing the two side by side there is no telling which case it is.
    let screen = draw(&app_with(populated_snapshot()));
    assert!(screen.contains("940→214"), "{screen}");
}

#[test]
fn a_predictor_falling_back_is_flagged() {
    // If the plugin has died and the built-in Markov is running unnoticed, users read the
    // benchmark numbers believing they are evaluating their own predictor.
    let mut snapshot = populated_snapshot();
    snapshot.predictor = Some(PredictorStatus {
        configured: "recency.py".into(),
        active: "markov".into(),
        fallbacks: 12,
        ..Default::default()
    });
    let screen = draw(&app_with(snapshot));

    assert!(screen.contains("recency.py→markov"), "{screen}");
    assert!(screen.contains("12 fallbacks"), "{screen}");
}

#[test]
fn a_predictor_running_normally_is_shown_without_alarm() {
    let mut snapshot = populated_snapshot();
    snapshot.predictor = Some(PredictorStatus {
        configured: "recency.py".into(),
        active: "recency.py".into(),
        ..Default::default()
    });
    let screen = draw(&app_with(snapshot));

    assert!(screen.contains("predictor recency.py"), "{screen}");
    // `→` itself is already used by the candidate count display (cand 940→214), so the
    // check is limited to the predictor notation.
    assert!(
        !screen.contains("recency.py→"),
        "no fallback, so there is no arrow\n{screen}"
    );
    assert!(!screen.contains("fallbacks"), "{screen}");
}

#[test]
fn the_builtin_predictor_needs_no_header_entry() {
    // Nothing worth mentioning when no plugin is used. The header is already cramped.
    let screen = draw(&app_with(populated_snapshot()));
    assert!(!screen.contains("predictor"), "{screen}");
}

/// The screen shows that every map in the plan failed.
///
/// Regression test. When `O_NOATIME` rejected every file for non-root, a plan was made every
/// tick but not a single byte got warmed. The failures went only to `debug!`, and the TUI
/// did not show `failures` at all, so nothing more could be learned than "for some reason
/// it does not get faster".
#[test]
fn a_plan_that_entirely_fails_is_shown() {
    let mut snapshot = populated_snapshot();
    snapshot.prefetch.planned_maps = 33;
    snapshot.prefetch.issued_maps = 0;
    snapshot.prefetch.failures = 33;
    snapshot.prefetch.fetched_bytes = 0;

    let text = draw(&app_with(snapshot));
    assert!(
        text.contains("FAILED 33/33"),
        "the fully failed plan is not shown on screen:\n{text}"
    );
}

/// A plan cut short because memory ran out while reading is shown, with how much was left.
#[test]
fn a_plan_stopped_for_memory_is_shown() {
    let mut snapshot = populated_snapshot();
    snapshot.prefetch.not_reached = 120;
    snapshot.prefetch.memory_checks = 41;

    let text = draw(&app_with(snapshot));
    assert!(
        text.contains("unread 120/214 (41 chk)"),
        "the stop is not shown on screen:\n{text}"
    );
    let text = draw(&app_with(populated_snapshot()));
    assert!(
        !text.contains("stopped"),
        "shown although nothing stopped:\n{text}"
    );
}

/// No field at all when there are no failures. Always showing 0 buries real anomalies.
#[test]
fn no_failures_means_no_failure_field() {
    let snapshot = populated_snapshot();
    let text = draw(&app_with(snapshot));
    assert!(
        !text.contains("FAILED"),
        "the field is shown although there are no failures:\n{text}"
    );
}
