//! 描画のスナップショット検証。
//!
//! `TestBackend` に描いてバッファを文字列化し、画面に出るべき情報が実際に
//! 出ているかを確かめる。端末は起動しない。
//!
//! ここで押さえたいのは見た目の細部ではなく「読み手が誤解しないか」で、
//! 特に次の 2 点は数値そのものより重要:
//!   - 測定不能（fanotify なし）が 0% に見えないこと
//!   - 情報源の取りこぼしが埋もれないこと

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

/// バッファを行ごとの文字列にする。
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
        },
        accuracy: AccuracyView {
            available: true,
            io_performed: true,
            precision: 0.782,
            recall: 0.614,
            recall_total: 0.614,
            // 実測の実態に合わせて、計画由来は総当たりの約 1/6 にとどめる。
            recall_plan_attributed: 0.093,
            plan_attributed_opens: 133,
            resident_only_opens: 747,
            hits: 3201,
            prefetched: 4094,
            covered_opens: 880,
            eligible_opens: 1433,
            // 他のどこにも出ない値にして、表示されたことを確かめられるようにする。
            recall_executable: 0.871,
            executable_opens: 412,
            executable_covered_opens: 359,
            // 計画長ベースの名目値と、実読みちベースの実測値をわざと離す。
            // （777 MiB はこのフィクスチャの他のどこにも出ない値にする）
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
        "uptime が HH:MM:SS で出る\n{screen}"
    );
    assert!(screen.contains("cycle 20s"), "{screen}");
    assert!(
        screen.contains("backend readahead"),
        "実際に動いているバックエンドが出る\n{screen}"
    );
    assert!(screen.contains("tick #137"), "{screen}");
}

#[test]
fn renders_memory_and_budget() {
    let screen = draw(&app_with(populated_snapshot()));

    assert!(screen.contains("32.0 GiB"), "総メモリ\n{screen}");
    assert!(screen.contains("17.0 GiB"), "利用可能\n{screen}");
    assert!(screen.contains("budget 16.0 GiB"), "{screen}");
    assert!(screen.contains("plan 4.0 GiB"), "{screen}");
}

#[test]
fn renders_counters_and_mounts() {
    let screen = draw(&app_with(populated_snapshot()));

    assert!(screen.contains("412"), "exe 数\n{screen}");
    assert!(screen.contains("8331"), "map 数\n{screen}");
    assert!(screen.contains("24102"), "エッジ数\n{screen}");
    assert!(
        screen.contains("mounts 10"),
        "マーク済みマウント数\n{screen}"
    );
}

#[test]
fn renders_stage_timings_separately() {
    let screen = draw(&app_with(populated_snapshot()));

    // 段ごとに分かれていないと、どこが遅いのか分からない。
    for stage in [
        "scan", "update", "predict", "plan", "prefetch", "status", "total",
    ] {
        assert!(screen.contains(stage), "段 {stage} が出ていない\n{screen}");
    }
    assert!(screen.contains("12.4 ms"), "scan の実測値\n{screen}");
    assert!(screen.contains("21.0 ms"), "prefetch の実測値\n{screen}");
    assert!(screen.contains("3.3 ms"), "status の組み立て\n{screen}");
    assert!(screen.contains("48.8 ms"), "合計\n{screen}");
}

#[test]
fn renders_accuracy_when_measurable() {
    let screen = draw(&app_with(populated_snapshot()));

    assert!(screen.contains("78.2%"), "precision\n{screen}");
    assert!(screen.contains("61.4%"), "recall\n{screen}");
    assert!(screen.contains("412.0 MiB"), "無駄バイト\n{screen}");
    assert!(screen.contains("3201/4094"), "的中/温めた\n{screen}");
}

#[test]
fn unavailable_accuracy_is_not_shown_as_zero_percent() {
    // これを 0% と表示すると、fanotify が動いていないことに気づけない。
    let mut snapshot = populated_snapshot();
    snapshot.accuracy = AccuracyView::default();
    let screen = draw(&app_with(snapshot));

    assert!(screen.contains("unavailable"), "{screen}");
    assert!(
        screen.contains("CAP_SYS_ADMIN"),
        "測れない理由と対処が出ること\n{screen}"
    );
    assert!(
        !screen.contains("precision"),
        "測れないときに精度の数字を出さないこと\n{screen}"
    );
}

#[test]
fn dropped_events_are_visible() {
    // 取りこぼしは観測の穴。精度が低い理由を取り違えさせないため、埋もれては
    // いけない。情報源が何であっても同じ扱いになる。
    let mut snapshot = populated_snapshot();
    snapshot.sources[1].events_dropped = 57;
    let screen = draw(&app_with(snapshot));

    assert!(screen.contains("drop 57"), "{screen}");
}

#[test]
fn every_source_appears_with_its_own_counters() {
    // 情報源ごとに 1 区画。プラグイン情報源を足しても描画側の変更は要らない。
    let screen = draw(&app_with(populated_snapshot()));
    assert!(screen.contains("procfs"), "{screen}");
    assert!(screen.contains("fanotify 3183"), "{screen}");
    assert!(screen.contains("mounts 10"), "{screen}");
}

#[test]
fn having_no_sources_at_all_is_flagged() {
    // 情報源ゼロならモデルは永遠に空。静かに動き続けさせない。
    let mut snapshot = populated_snapshot();
    snapshot.sources.clear();
    let screen = draw(&app_with(snapshot));
    assert!(screen.contains("no sources"), "{screen}");
}

#[test]
fn long_paths_are_truncated_not_wrapped() {
    // 幅 100 の画面では、パス列に使えるのは 72 文字。上のフィクスチャの Steam の
    // パスは 110 文字あるので必ず切り詰めが起きる。
    let screen = draw(&app_with(populated_snapshot()));

    assert!(
        screen.contains("/usr/bin/firefox"),
        "短いパスはそのまま\n{screen}"
    );
    // 長いパスは先頭を削って末尾を残す。識別に効くのはファイル名のほう。
    assert!(screen.contains("libengine.so"), "末尾が残る\n{screen}");
    assert!(screen.contains('…'), "切り詰めの印が出る\n{screen}");
    assert!(
        !screen.contains("/home/user/.local/share/Steam"),
        "先頭側が削られている\n{screen}"
    );

    for line in screen.lines() {
        assert!(
            line.chars().count() <= WIDTH as usize,
            "行が折り返さず幅に収まる: {line:?}"
        );
    }
}

#[test]
fn empty_snapshot_does_not_panic_and_says_so() {
    // 起動直後、まだ tick していない状態。ゼロ除算やゼロ幅で落ちないこと。
    let app = App::new(LogBuffer::new(), None, "embedded".into());
    let screen = draw(&app);

    assert!(screen.contains("preload-ng"), "{screen}");
    // 未受信と「観測したが空」は別の状態。ここで CAP_SYS_ADMIN を案内すると、
    // root で動かしていても権限の問題だと誤診させる。
    assert!(
        screen.contains("waiting for the first snapshot"),
        "まだ何も届いていないことが分かる\n{screen}"
    );
    assert!(
        !screen.contains("CAP_SYS_ADMIN"),
        "原因が確定する前に権限のせいにしない\n{screen}"
    );
}

#[test]
fn readonly_source_hides_save_and_reload_hints() {
    // 効かないキーを案内すると、押しても何も起きない理由が分からない。
    let screen = draw(&app_with(populated_snapshot()));
    assert!(screen.contains("q quit"), "{screen}");
    assert!(screen.contains("p pause"), "{screen}");
    assert!(
        screen.contains("read-only"),
        "読み取り専用であることを明示する\n{screen}"
    );
    assert!(!screen.contains("s save"), "{screen}");
}

#[test]
fn schema_mismatch_is_flagged() {
    // 古い `preload-ng top` が新しいデーモンに繋いだ場合。フィールドが欠けたまま
    // それらしい数字が並ぶより、不一致を先に見せる。
    let mut snapshot = populated_snapshot();
    snapshot.schema_version = STATUS_SCHEMA_VERSION + 1;
    let screen = draw(&app_with(snapshot));

    assert!(screen.contains("SCHEMA"), "{screen}");
}

#[test]
fn renders_at_a_small_terminal_without_panicking() {
    // 小さい端末でレイアウトが破綻して落ちないこと。ratatui は領域が負に
    // なるとパニックしうる。
    let app = app_with(populated_snapshot());
    for (w, h) in [(20u16, 10u16), (40, 15), (80, 24), (200, 60)] {
        let backend = TestBackend::new(w, h);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| tui::ui::render(frame, &app))
            .unwrap_or_else(|e| panic!("{w}x{h} で描画に失敗: {e}"));
    }
}

#[test]
fn recall_shows_the_plan_attributed_share_separately() {
    // recall の分子の 82% は「温めていないが既に載っていた」（実測: covered 6,264
    // のうち計画由来 1,676）。総当たり値だけを出すと、ページキャッシュの功績を
    // このプログラムの成果として読むことになる。並べて出す。
    let screen = draw(&app_with(populated_snapshot()));

    assert!(screen.contains("61.4%"), "recall\n{screen}");
    assert!(
        screen.contains("9.3%"),
        "計画由来の recall も並べる\n{screen}"
    );
}

#[test]
fn recall_shows_the_executable_share_and_unlearned_opens() {
    // open されただけのファイルは実行形式しか学習しない。全 open の recall には当てに
    // 行かないデータファイルが外れとして入るので、学習の範囲に限った値を並べ、
    // 学習しなかった open の数も出す。
    let screen = draw(&app_with(populated_snapshot()));

    assert!(screen.contains("exec"), "{screen}");
    assert!(
        screen.contains("87.1%"),
        "実行形式に限った recall\n{screen}"
    );
    assert!(screen.contains("unlearned"), "{screen}");
}

#[test]
fn wasted_shows_bytes_actually_read_not_the_plan() {
    // 計画長ベースの名目値（412 MiB）ではなく、実読みちベースの値（640 KiB）を
    // 出すこと。名目値は `mincore` でスキップされた分まで無駄に数え、実測の 3 桁に
    // なった（名目 31.16 GB / 実 disk read 7.2 MiB）。
    let screen = draw(&app_with(populated_snapshot()));

    assert!(screen.contains("640.0 KiB"), "実読みちを表示\n{screen}");
    assert!(
        !screen.contains("777.0 MiB"),
        "計画長ベースの名目値を wasted として出さない\n{screen}"
    );
}

#[test]
fn hypothetical_accuracy_is_marked_when_nothing_is_read() {
    // `--no-prefetch` では計画は立つが 1 バイトも読まない。このとき
    // 「wasted 0 B」とだけ書くと無駄がないのだと読めてしまうし、precision を
    // 実測と同じ見た目で出すと取り違える。
    let mut snapshot = populated_snapshot();
    snapshot.accuracy.io_performed = false;
    snapshot.accuracy.wasted_bytes = 0;
    let screen = draw(&app_with(snapshot));

    assert!(
        screen.contains("wasted n/a (prefetch disabled)"),
        "読んでいないことを明示する\n{screen}"
    );
    assert!(
        screen.contains("precision*"),
        "仮定の値だと分かる印\n{screen}"
    );
    assert!(
        screen.contains("hypothetical"),
        "印の意味が画面内で説明される\n{screen}"
    );
}

#[test]
fn the_memory_panel_separates_fetched_from_already_cached() {
    // 計画バイト数だけ見ると「毎 tick 4 GiB 読んでいる」と誤読する。実際に
    // ディスクから引いたのは 512 MiB で、残りは既に載っていた分。この差は
    // プランナが常駐状況を見ずに予算を配っていることの直接の指標なので、
    // 画面に出す。
    let screen = draw(&app_with(populated_snapshot()));
    assert!(screen.contains("fetched 512.0 MiB"), "{screen}");
    assert!(screen.contains("already cached 3.5 GiB"), "{screen}");
}

#[test]
fn the_model_panel_shows_candidates_next_to_the_plan() {
    // 候補 940 のうち 214 しか計画に入っていない = 予算が効いている。
    // 候補自体が少ないなら直すべきは予測器のほうで、この 2 つを並べないと
    // どちらの話なのか判別できない。
    let screen = draw(&app_with(populated_snapshot()));
    assert!(screen.contains("940→214"), "{screen}");
}

#[test]
fn a_predictor_falling_back_is_flagged() {
    // プラグインが死んで内蔵の Markov が動いているのに気づかないと、利用者は
    // 自分の予測器を評価しているつもりでベンチの数字を読むことになる。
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
    // `→` そのものは候補数の表示（cand 940→214）が既に使っているので、
    // 予測器の表記に限って確かめる。
    assert!(
        !screen.contains("recency.py→"),
        "退避していないので矢印付きにはならない\n{screen}"
    );
    assert!(!screen.contains("fallbacks"), "{screen}");
}

#[test]
fn the_builtin_predictor_needs_no_header_entry() {
    // プラグインを使っていないときは特筆することがない。ヘッダは既に狭い。
    let screen = draw(&app_with(populated_snapshot()));
    assert!(!screen.contains("predictor"), "{screen}");
}

/// 計画が全滅していることが画面に出ること。
///
/// 回帰テスト。`O_NOATIME` が非 root で全ファイルを弾いていたとき、計画は毎 tick
/// 立つのに 1 バイトも温まらなかった。失敗は `debug!` にしか出ず、TUI は
/// `failures` を一切表示していなかったので、「なぜか速くならない」以上のことが
/// 分からなかった。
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
        "全滅した計画が画面に出ていない:\n{text}"
    );
}

/// 失敗が無いときは欄自体を出さない。常時 0 を並べると本当の異常が埋もれる。
#[test]
fn no_failures_means_no_failure_field() {
    let snapshot = populated_snapshot();
    let text = draw(&app_with(snapshot));
    assert!(
        !text.contains("FAILED"),
        "失敗ゼロなのに欄が出ている:\n{text}"
    );
}
