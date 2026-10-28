//! Drawing.
//!
//! [`render`] is a function that only writes from `&App` to a `Frame`; it holds no state and
//! does no I/O. It can be called against `ratatui::backend::TestBackend`, so the whole
//! screen can be snapshot-tested without starting a terminal.

use crate::app::App;
use crate::format;
use orchestrator::StatusSnapshot;
use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Cell, Gauge, Paragraph, Row, Sparkline, Table};
use tracing::Level;

/// Draws the whole screen.
pub fn render(frame: &mut Frame, app: &App) {
    let area = frame.area();

    // From the top: header / memory / counters / (durations | accuracy) / top predictions / logs /
    // key help.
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

    // Split into 2 lines. Packed into 1 line, the right end gets cut off on a 100-column terminal.
    // What gets cut is always whatever comes last (the fallback warning, as measured), which was
    // what most needed to be seen.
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

    // A schema mismatch must be noticed before the numbers. Plausible values shown with
    // fields missing get misread, old values taken for the current state.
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

/// The predictor shown in the header.
///
/// Highlights a fallback (when the configured predictor differs from the implementation
/// actually running). Without this, when the plugin has died and the built-in Markov is running,
/// the user reads the benchmark numbers believing they are evaluating their own predictor.
fn predictor_span(snap: &StatusSnapshot) -> Span<'static> {
    let Some(status) = &snap.predictor else {
        // No plugin in use. Only the built-in predictor is possible, so nothing to point out.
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
            // Show alongside how much of the plan was actually read from disk. The bigger the gap,
            // the more of the budget is spent on things already resident.
            .label(format!(
                "plan {} / budget {}  fetched {}  already cached {}{}{}",
                format::bytes(mem.planned_bytes),
                format::bytes(mem.budget_bytes),
                format::bytes(p.fetched_bytes),
                format::bytes(p.skipped_cached_bytes),
                // Without showing failures, "plans are made but nothing gets warmed" is invisible.
                // That is exactly what happened when `O_NOATIME` rejected every file for non-root,
                // and the only trace was in `debug!`.
                if p.failures > 0 {
                    format!("  FAILED {}/{}", p.failures, p.planned_maps)
                } else {
                    String::new()
                },
                // Memory ran short while reading: say how much of the plan was left, and how
                // often the budget was checked on the way. Short, to fit 100 columns.
                if p.not_reached > 0 {
                    format!(
                        "  unread {}/{} ({} chk)",
                        p.not_reached, p.planned_maps, p.memory_checks
                    )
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

    // Model size and observation state are different kinds of information, so they get separate
    // lines. Packed into 1 line, the sources side gets cut off on a 100-column terminal.
    let model_line = Line::from(
        [
            labelled("exes", c.exes.to_string()),
            labelled("maps", c.maps.to_string()),
            // Showing candidates next to planned makes it obvious whether the limit is the
            // prediction model or the budget.
            labelled(
                "cand",
                format!("{}→{}", c.scored_maps, snap.prefetch.planned_maps),
            ),
            // The number of items the model remembers. What counts as 1 item is up to the model
            // (edges for Markov). An out-of-process model keeps its own state, so it cannot be
            // counted, and `-` is shown instead of 0.
            labelled(
                "model",
                c.model_entries
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| "-".to_string()),
            ),
            labelled("active", c.active_exes.to_string()),
            labelled("new", format!("{}e/{}m", c.new_exes, c.new_maps)),
            // Show what goes out as well as what comes in. If this is always 0, the records
            // only grow and retention is not working.
            labelled("gone", format!("{}e/{}m", c.gone_exes, c.gone_maps)),
            // Data files that were opened but not learned. This is large when something
            // reads many files as input (a recursive grep and so on).
            labelled("unlearned", c.unlearned_opens.to_string()),
        ]
        .concat(),
    );

    frame.render_widget(
        Paragraph::new(vec![model_line, source_line(snap)]).block(block("model")),
        area,
    );
}

/// One line per source. procfs / fanotify / future plugins sit side by side, so adding
/// sources needs no change on the drawing side.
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
        // Drops are holes in observation, a sign that part of the accuracy denominator is missing.
        // If nonzero and not highlighted, the reason for low accuracy gets misattributed.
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
        // Processes that could not be read. Nothing is down, so yellow rather than red.
        // The field conveys "running, but not everything is visible"; hidden when 0.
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
        // Learning and inference are separate stages. Learning runs even with prefetch off,
        // so the layout shows whether only one of them or both are growing.
        ("learn", t.learn),
        ("predict", t.predict),
        ("plan", t.plan),
        ("prefetch", t.prefetch),
        // Building the status itself. If only this grows, the computation for display is heavy.
        ("status", t.status),
    ];

    // Bars are drawn relative to the longest stage. Scaled by absolute time, the bars vanish
    // when every stage is fast, and nothing can be compared.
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
        // Saying "fanotify is needed" before the first tick would misdiagnose a permission
        // problem even when running as root. The cause is known only after the first
        // snapshot arrives.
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
            // Writing "cannot measure" as "0%" would hide that fanotify is not running.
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
            // Without I/O the number is hypothetical: "would it have hit if it had been warmed".
            // Shown looking the same as measured values, it would be mistaken for one.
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
            // When prefetch is a no-op, writing only "wasted 0 B" reads as if there were no
            // waste. State explicitly that nothing was read.
            //
            // What is shown is the bytes **actually read and wasted**
            // (`wasted_fetched_bytes`). The plan-length based `wasted_bytes` counted even
            // what `mincore` skipped as "wasted", and came out 3 orders of magnitude above
            // the measurement (nominal 31.16 GB / actual disk read 7.2 MiB). Do not repeat
            // the same mistake on screen.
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
        // Sparkline takes u64, so map to 0..=100.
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

    // The recall numerator includes "not warmed but already resident" (82% of the numerator
    // as measured). Without showing prefetch's own hit rate alongside, the page cache's
    // credit would be read as this program's achievement.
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
            // Files that were only opened are learned only if they are executables. Recall over all
            // opens counts data files it never tries to hit as misses, so show the value
            // limited to the learning scope alongside.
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

    // The width available to the path column: minus the other table columns and the borders.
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
        // Leaving keys that do nothing on screen leaves the user unable to tell why pressing them
        // does nothing.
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

/// Draws a border and returns the area inside it.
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

/// Turns a 0..1 score into a colour. The thresholds are a display guide and do not affect the
/// model's decisions.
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

/// Shortens `orchestrator::observation::fanotify::marks` to `fanotify::marks`.
/// Showing all of it pushes the message body out.
fn short_target(target: &str) -> &str {
    target
        .rsplit_once("::")
        .map(|(_, tail)| tail)
        .unwrap_or(target)
}

/// Whether the snapshot is empty (no tick yet).
pub fn is_empty_snapshot(snapshot: &StatusSnapshot) -> bool {
    snapshot.scan_id == 0
}
