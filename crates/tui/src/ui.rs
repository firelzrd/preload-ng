//! 描画。
//!
//! [`render`] は `&App` から `Frame` へ書くだけの関数で、状態を持たず I/O も
//! しない。`ratatui::backend::TestBackend` に対して呼べるので、端末を起動せずに
//! 画面全体をスナップショット検証できる。

use crate::app::App;
use crate::format;
use orchestrator::StatusSnapshot;
use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Cell, Gauge, Paragraph, Row, Sparkline, Table};
use tracing::Level;

/// 画面全体を描く。
pub fn render(frame: &mut Frame, app: &App) {
    let area = frame.area();

    // 上から: ヘッダ / メモリ / カウンタ / (所要時間 | 精度) / 上位予測 / ログ / 操作説明。
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(4),  // header (identity + runtime)
            Constraint::Length(4),  // memory
            Constraint::Length(4),  // counters + sources
            Constraint::Length(10), // timings | accuracy (7 stages + total + borders)
            Constraint::Min(5),     // top predictions (header + 2 rows at 34 lines)
            Constraint::Length(6),  // logs
            Constraint::Length(1),  // key hints
        ])
        .split(area);

    render_header(frame, chunks[0], app);
    render_memory(frame, chunks[1], app);
    render_counters(frame, chunks[2], app);

    let middle = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(45), Constraint::Percentage(55)])
        .split(chunks[3]);
    render_timings(frame, middle[0], app);
    render_accuracy(frame, middle[1], app);

    render_predictions(frame, chunks[4], app);
    render_logs(frame, chunks[5], app);
    render_hints(frame, chunks[6], app);
}

fn block(title: &str) -> Block<'_> {
    Block::default()
        .borders(Borders::ALL)
        .title(format!(" {title} "))
}

fn render_header(frame: &mut Frame, area: Rect, app: &App) {
    let snap = app.snapshot();

    // 2 行に分ける。1 行に詰めると、幅 100 の端末で右端から切れ落ちる。切れるのは
    // 常に最後に置いたもの（実測では退避の警告）で、それは最も見せたいものだった。
    let mut identity = vec![
        Span::styled(
            "preload-ng",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(format!("  v{}", snap.app_version)),
        Span::raw(format!("  uptime {}", format::uptime(snap.uptime))),
        Span::raw(format!("  cycle {}s", snap.cycle.as_secs())),
        Span::raw(format!("  tick #{}", snap.scan_id)),
        Span::raw(format!("  src {}", app.source_label())),
    ];

    if app.paused() {
        identity.push(Span::styled(
            "  [PAUSED]",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ));
    }

    // スキーマ不一致は数字より先に気づかせる必要がある。フィールドが欠けたまま
    // それらしい値が並ぶと、古い値を現状と誤読する。
    if snap.scan_id > 0 && snap.schema_version != orchestrator::STATUS_SCHEMA_VERSION {
        identity.push(Span::styled(
            format!(
                "  [SCHEMA {} != {}]",
                snap.schema_version,
                orchestrator::STATUS_SCHEMA_VERSION
            ),
            Style::default().fg(Color::Black).bg(Color::Red),
        ));
    }

    let runtime = Line::from(vec![
        Span::styled("backend ", Style::default().fg(Color::DarkGray)),
        Span::styled(
            snap.backend.clone(),
            Style::default().add_modifier(Modifier::BOLD),
        ),
        predictor_span(snap),
    ]);

    frame.render_widget(
        Paragraph::new(vec![Line::from(identity), runtime]).block(block("status")),
        area,
    );
}

/// ヘッダに出す予測器の表示。
///
/// 退避しているとき（設定した予測器と実際に動いている実装が違うとき）を
/// 目立たせる。これが見えないと、プラグインが死んで内蔵の Markov が動いている
/// のに、利用者は自分の予測器を評価しているつもりでベンチの数字を読む。
fn predictor_span(snap: &StatusSnapshot) -> Span<'static> {
    let Some(status) = &snap.predictor else {
        // プラグインを使っていない。内蔵の予測器しかありえないので特筆しない。
        return Span::raw(String::new());
    };

    if status.configured == status.active {
        return Span::raw(format!("  predictor {}", status.active));
    }

    Span::styled(
        format!(
            "  predictor {}→{} ({} fallbacks)",
            status.configured, status.active, status.fallbacks
        ),
        Style::default().fg(Color::Black).bg(Color::Yellow),
    )
}

fn render_memory(frame: &mut Frame, area: Rect, app: &App) {
    let snap = app.snapshot();
    let inner = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Length(1)])
        .split(block_inner(frame, area, "memory"));

    let Some(mem) = snap.memory else {
        let text = if is_empty_snapshot(snap) {
            "waiting for the first snapshot"
        } else {
            "memstat not observed (is [system] doscan enabled?)"
        };
        frame.render_widget(
            Paragraph::new(text).style(Style::default().fg(Color::DarkGray)),
            inner[0],
        );
        return;
    };

    let used = mem.total_bytes.saturating_sub(mem.available_bytes);
    let used_ratio = ratio(used, mem.total_bytes);
    frame.render_widget(
        Gauge::default()
            .gauge_style(Style::default().fg(Color::Blue))
            .percent(format::gauge_percent(used_ratio))
            .label(format!(
                "used {} / {}   avail {}   cached {}",
                format::bytes(used),
                format::bytes(mem.total_bytes),
                format::bytes(mem.available_bytes),
                format::bytes(mem.cached_bytes),
            )),
        inner[0],
    );

    let plan_ratio = ratio(mem.planned_bytes, mem.budget_bytes);
    let p = &snap.prefetch;
    frame.render_widget(
        Gauge::default()
            .gauge_style(Style::default().fg(Color::Green))
            .percent(format::gauge_percent(plan_ratio))
            // 計画のうち実際にディスクから引いた分を併記する。差が大きいほど、
            // 予算が既に常駐しているものに費やされていることになる。
            .label(format!(
                "plan {} / budget {}   fetched {}   already cached {}{}",
                format::bytes(mem.planned_bytes),
                format::bytes(mem.budget_bytes),
                format::bytes(p.fetched_bytes),
                format::bytes(p.skipped_cached_bytes),
                // 失敗を出さないと「計画は立つが 1 つも温まらない」が見えない。
                // `O_NOATIME` が非 root で全ファイルを弾いていたとき、まさに
                // それが起きていて `debug!` にしか痕跡が無かった。
                if p.failures > 0 {
                    format!("   FAILED {}/{}", p.failures, p.planned_maps)
                } else {
                    String::new()
                },
            )),
        inner[1],
    );
}

fn render_counters(frame: &mut Frame, area: Rect, app: &App) {
    let snap = app.snapshot();
    let c = snap.counts;

    // モデルの規模と観測の状態は別種の情報なので行を分ける。1 行に詰めると
    // 幅 100 の端末で情報源の側から切れ落ちる。
    let model_line = Line::from(
        [
            labelled("exes", c.exes.to_string()),
            labelled("maps", c.maps.to_string()),
            // 候補数と計画数を並べると、制約が予測モデルか予算かが一目で分かる。
            labelled(
                "cand",
                format!("{}→{}", c.scored_maps, snap.prefetch.planned_maps),
            ),
            // モデルが覚えている項目の数。何を 1 項目と数えるかはモデルが決める
            // （Markov なら辺の本数）。プロセス外のモデルは自分の状態を自分で
            // 持つので数えられず、0 ではなく `-` を出す。
            labelled(
                "model",
                c.model_entries
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| "-".to_string()),
            ),
            labelled("active", c.active_exes.to_string()),
            labelled("new", format!("{}e/{}m", c.new_exes, c.new_maps)),
            // 入ってくる数だけでなく出ていく数も出す。ここが常に 0 なら記帳は
            // 伸びる一方で、保持期間が効いていない。
            labelled("gone", format!("{}e/{}m", c.gone_exes, c.gone_maps)),
            // open されたが学習しなかったデータファイル。ここが大きいのは、何かが
            // 大量のファイルを入力として読んでいるとき（再帰 grep など）。
            labelled("unlearned", c.unlearned_opens.to_string()),
        ]
        .concat(),
    );

    frame.render_widget(
        Paragraph::new(vec![model_line, source_line(snap)]).block(block("model")),
        area,
    );
}

/// 情報源ごとの 1 行。procfs / fanotify / 将来のプラグインが同列に並ぶので、
/// 情報源が増えても描画側の変更は要らない。
fn source_line(snap: &StatusSnapshot) -> Line<'static> {
    if snap.sources.is_empty() {
        return Line::from(Span::styled(
            "no sources — the model will stay empty",
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        ));
    }

    let mut spans = vec![Span::styled(
        "sources ",
        Style::default().fg(Color::DarkGray),
    )];

    for source in &snap.sources {
        spans.push(Span::styled(
            format!("{} ", source.name),
            Style::default().fg(Color::Cyan),
        ));
        spans.push(Span::styled(
            source.events_emitted.to_string(),
            Style::default().add_modifier(Modifier::BOLD),
        ));
        // 取りこぼしは観測の穴で、精度の分母が欠けている印。0 でないなら
        // 目立たせないと、精度が低い理由を取り違える。
        if source.events_dropped > 0 {
            spans.push(Span::styled(
                format!(" drop {}", source.events_dropped),
                Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
            ));
        }
        if let Some(mounts) = source.detail.get("marked_mounts") {
            spans.push(Span::styled(
                format!(" mounts {mounts}"),
                Style::default().fg(Color::DarkGray),
            ));
        }
        // 読めなかったプロセス。落ちているわけではないので赤ではなく黄。
        // 「動いているが全部は見えていない」を伝えるための欄で、0 なら出さない。
        if let Some(hidden) = source.detail.get("unreadable_pids").filter(|n| **n > 0) {
            let of = source
                .detail
                .get("userspace_pids")
                .map(|n| format!("/{n}"))
                .unwrap_or_default();
            spans.push(Span::styled(
                format!(" unreadable {hidden}{of}"),
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ));
        }
        spans.push(Span::raw("   "));
    }

    Line::from(spans)
}

fn render_timings(frame: &mut Frame, area: Rect, app: &App) {
    let snap = app.snapshot();
    let t = snap.timings;
    let stages = [
        ("scan", t.scan),
        ("update", t.update),
        // 学習と推論は別の段。prefetch を切っていても学習は走るので、片方だけが
        // 伸びているのか両方なのかが分かる形にする。
        ("learn", t.learn),
        ("predict", t.predict),
        ("plan", t.plan),
        ("prefetch", t.prefetch),
        // status の組み立て自身。ここだけ伸びるなら表示のための計算が重い。
        ("status", t.status),
    ];

    // 最長の段を基準に相対長のバーを引く。絶対時間でスケールすると、全段が
    // 速いときにバーが消えて比較にならない。
    let max = stages
        .iter()
        .map(|(_, d)| d.as_secs_f64())
        .fold(0.0f64, f64::max)
        .max(f64::EPSILON);

    let width = area.width.saturating_sub(22).max(1) as usize;
    let lines: Vec<Line> = stages
        .iter()
        .map(|(name, duration)| {
            let filled = ((duration.as_secs_f64() / max) * width as f64).round() as usize;
            let bar: String = "█".repeat(filled.min(width));
            Line::from(vec![
                Span::raw(format!("{name:<9}")),
                Span::styled(
                    format!("{bar:<width$}"),
                    Style::default().fg(Color::Magenta),
                ),
                Span::raw(format!(" {:>9}", format::millis(*duration))),
            ])
        })
        .chain(std::iter::once(Line::from(vec![
            Span::styled("total    ", Style::default().add_modifier(Modifier::BOLD)),
            Span::raw(format!("{:width$}", "", width = width)),
            Span::styled(
                format!(" {:>9}", format::millis(t.total)),
                Style::default().add_modifier(Modifier::BOLD),
            ),
        ])))
        .collect();

    frame.render_widget(Paragraph::new(lines).block(block("tick timings")), area);
}

fn render_accuracy(frame: &mut Frame, area: Rect, app: &App) {
    let snap = app.snapshot();
    let acc = &snap.accuracy;
    let inner = block_inner(frame, area, "prefetch accuracy");

    if !acc.available {
        // まだ 1 度も tick していない状態で「fanotify が要る」と書くと、root で
        // 動かしていても権限の問題だと誤診させる。原因が確定するのは最初の
        // スナップショットが届いてから。
        let lines = if is_empty_snapshot(snap) {
            vec![
                Line::from(Span::styled(
                    "waiting",
                    Style::default()
                        .fg(Color::DarkGray)
                        .add_modifier(Modifier::BOLD),
                )),
                Line::from(Span::styled(
                    "no snapshot received yet.",
                    Style::default().fg(Color::DarkGray),
                )),
            ]
        } else {
            // 「測れない」を「0%」と書くと、fanotify が動いていないことに気づけない。
            vec![
                Line::from(Span::styled(
                    "unavailable",
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                )),
                Line::from(Span::styled(
                    "no file-open events observed.",
                    Style::default().fg(Color::DarkGray),
                )),
                Line::from(Span::styled(
                    "fanotify needs CAP_SYS_ADMIN (run as root).",
                    Style::default().fg(Color::DarkGray),
                )),
            ]
        };
        frame.render_widget(Paragraph::new(lines), inner);
        return;
    }

    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1), // precision text
            Constraint::Length(1), // sparkline
            Constraint::Length(1), // recall
            Constraint::Length(1), // counters
            Constraint::Min(0),
        ])
        .split(inner);

    frame.render_widget(
        Paragraph::new(Line::from(vec![
            // I/O をしていないときの数値は「もし温めていたら当たっていたか」という
            // 仮定の値。実測と同じ見た目で並べると取り違える。
            Span::raw(if acc.io_performed {
                "precision "
            } else {
                "precision*"
            }),
            Span::styled(
                format!("{:>7}", format::percent(acc.precision)),
                Style::default()
                    .fg(quality_color(acc.precision))
                    .add_modifier(Modifier::BOLD),
            ),
            // prefetch が no-op のときに「wasted 0 B」とだけ書くと、無駄がないの
            // だと読めてしまう。読んでいないことを明示する。
            //
            // 表示するのは **実際に読んで無駄にした** バイト
            // （`wasted_fetched_bytes`）。計画長ベースの `wasted_bytes` は
            // `mincore` でスキップされた分まで「無駄」と数え、実測の 3 桁に
            // なった（名目 31.16 GB / 実 disk read 7.2 MiB）。画面で同じ誤りを
            // 繰り返さない。
            if acc.io_performed {
                Span::styled(
                    format!("   wasted {}", format::bytes(acc.wasted_fetched_bytes)),
                    Style::default().fg(Color::DarkGray),
                )
            } else {
                Span::styled(
                    "   wasted n/a (prefetch disabled)",
                    Style::default().fg(Color::DarkGray),
                )
            },
        ])),
        rows[0],
    );

    if !acc.precision_history.is_empty() {
        // Sparkline は u64 を取るので 0..=100 に写す。
        let data: Vec<u64> = acc
            .precision_history
            .iter()
            .map(|v| format::gauge_percent(*v) as u64)
            .collect();
        frame.render_widget(
            Sparkline::default()
                .data(&data)
                .max(100)
                .style(Style::default().fg(Color::Green)),
            rows[1],
        );
    }

    // recall の分子には「温めていないが既に載っていた」が混ざる（実測で分子の
    // 82%）。プリフェッチ自身の的中率を並べて出さないと、ページキャッシュの功績を
    // このプログラムの成果として読むことになる。
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::raw("recall    "),
            Span::styled(
                format!("{:>7}", format::percent(acc.recall)),
                Style::default()
                    .fg(quality_color(acc.recall))
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw("   plan "),
            Span::styled(
                format!("{:>6}", format::percent(acc.recall_plan_attributed)),
                Style::default().fg(quality_color(acc.recall_plan_attributed)),
            ),
            // open されただけのファイルは実行形式しか学習しない。全 open の recall には
            // 当てに行かないデータファイルが外れとして入るので、学習の範囲に限った
            // 値を並べる。
            Span::raw("   exec "),
            Span::styled(
                format!("{:>6}", format::percent(acc.recall_executable)),
                Style::default().fg(quality_color(acc.recall_executable)),
            ),
        ])),
        rows[2],
    );

    let footer = if acc.io_performed {
        format!(
            "hits {}/{}   covered {}/{}",
            acc.hits, acc.prefetched, acc.covered_opens, acc.eligible_opens
        )
    } else {
        format!(
            "hits {}/{}   covered {}/{}   * hypothetical: nothing is being read",
            acc.hits, acc.prefetched, acc.covered_opens, acc.eligible_opens
        )
    };
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            footer,
            Style::default().fg(Color::DarkGray),
        ))),
        rows[3],
    );
}

fn render_predictions(frame: &mut Frame, area: Rect, app: &App) {
    let snap = app.snapshot();

    if snap.top_exes.is_empty() {
        let text = if is_empty_snapshot(snap) {
            "waiting for the first snapshot"
        } else {
            "no scored executables yet"
        };
        frame.render_widget(
            Paragraph::new(Span::styled(text, Style::default().fg(Color::DarkGray)))
                .block(block("top predictions")),
            area,
        );
        return;
    }

    // パス列に使える幅。テーブルの他の列と枠の分を引く。
    let path_width = area.width.saturating_sub(28).max(8) as usize;

    let rows: Vec<Row> = snap
        .top_exes
        .iter()
        .map(|exe| {
            Row::new(vec![
                Cell::from(format!("{:.3}", exe.score))
                    .style(Style::default().fg(quality_color(exe.score))),
                Cell::from(format::truncate_path(&exe.path, path_width)),
                Cell::from(exe.maps.to_string()),
                Cell::from(format::bytes(exe.bytes)),
            ])
        })
        .collect();

    let table = Table::new(
        rows,
        [
            Constraint::Length(6),
            Constraint::Min(10),
            Constraint::Length(6),
            Constraint::Length(10),
        ],
    )
    .header(
        Row::new(vec!["score", "exe", "maps", "bytes"])
            .style(Style::default().add_modifier(Modifier::BOLD)),
    )
    .block(block("top predictions"));

    frame.render_widget(table, area);
}

fn render_logs(frame: &mut Frame, area: Rect, app: &App) {
    let inner = block_inner(frame, area, "log");
    let lines: Vec<Line> = app
        .logs(inner.height as usize)
        .into_iter()
        .map(|line| {
            Line::from(vec![
                Span::styled(
                    format!("{:<5} ", level_label(line.level)),
                    Style::default().fg(level_color(line.level)),
                ),
                Span::styled(
                    format!("{} ", short_target(&line.target)),
                    Style::default().fg(Color::DarkGray),
                ),
                Span::raw(line.message),
            ])
        })
        .collect();

    frame.render_widget(Paragraph::new(lines), inner);
}

fn render_hints(frame: &mut Frame, area: Rect, app: &App) {
    let mut hints = vec!["q quit", "p pause"];
    if app.can_control() {
        hints.push("s save");
        hints.push("r reload");
    }
    let text = hints.join("   ");

    let mut spans = vec![Span::styled(text, Style::default().fg(Color::DarkGray))];
    if !app.can_control() {
        // 効かないキーを出したままにすると、押しても何も起きない理由が分からない。
        spans.push(Span::styled(
            "   (read-only source: save/reload unavailable)",
            Style::default().fg(Color::DarkGray),
        ));
    }
    if let Some(message) = app.status_message() {
        spans.push(Span::styled(
            format!("   {message}"),
            Style::default().fg(Color::Yellow),
        ));
    }

    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

/// 枠を描いて、その内側の領域を返す。
fn block_inner(frame: &mut Frame, area: Rect, title: &str) -> Rect {
    let b = block(title);
    let inner = b.inner(area);
    frame.render_widget(b, area);
    inner
}

fn labelled(name: &str, value: String) -> Vec<Span<'static>> {
    vec![
        Span::styled(format!("{name} "), Style::default().fg(Color::DarkGray)),
        Span::styled(
            format!("{value}  "),
            Style::default().add_modifier(Modifier::BOLD),
        ),
    ]
}

fn ratio(numerator: u64, denominator: u64) -> f32 {
    if denominator == 0 {
        0.0
    } else {
        numerator as f32 / denominator as f32
    }
}

/// 0..1 のスコアを色にする。閾値は表示上の目安で、モデルの判断には影響しない。
fn quality_color(value: f32) -> Color {
    if !value.is_finite() {
        Color::DarkGray
    } else if value >= 0.7 {
        Color::Green
    } else if value >= 0.4 {
        Color::Yellow
    } else {
        Color::Red
    }
}

fn level_color(level: Level) -> Color {
    match level {
        Level::ERROR => Color::Red,
        Level::WARN => Color::Yellow,
        Level::INFO => Color::Green,
        Level::DEBUG => Color::Blue,
        Level::TRACE => Color::DarkGray,
    }
}

fn level_label(level: Level) -> &'static str {
    match level {
        Level::ERROR => "ERROR",
        Level::WARN => "WARN",
        Level::INFO => "INFO",
        Level::DEBUG => "DEBUG",
        Level::TRACE => "TRACE",
    }
}

/// `orchestrator::observation::fanotify::marks` を `fanotify::marks` に縮める。
/// 全部出すとメッセージ本体が押し出される。
fn short_target(target: &str) -> &str {
    target
        .rsplit_once("::")
        .map(|(_, tail)| tail)
        .unwrap_or(target)
}

/// スナップショットが空（まだ tick していない）かどうか。
pub fn is_empty_snapshot(snapshot: &StatusSnapshot) -> bool {
    snapshot.scan_id == 0
}
