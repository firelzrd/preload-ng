#![forbid(unsafe_code)]

//! preload-ng の状態を見るための端末 UI。
//!
//! プロセス内のエンジン（`--tui`）と、稼働中デーモンへのソケット接続
//! （`preload-ng top`）の両方から同じ画面を出す。違いは
//! [`StatusSource`] の実装だけで、描画コードは共通。

pub mod app;
pub mod format;
pub mod logs;
pub mod socket;
pub mod source;
pub mod ui;

pub use app::{Action, App, Key};
pub use logs::{LogBuffer, LogLine};
pub use socket::SocketSource;
pub use source::{ControlHandle, EmbeddedSource, StatusSource, TuiCommand};

use crossterm::event::{Event, EventStream, KeyEventKind};
use futures::StreamExt as _;
use ratatui::{Terminal, prelude::CrosstermBackend};
use std::io::{self, Stdout};
use std::time::Duration;

/// 画面の最短再描画間隔。
///
/// キー入力と tick 更新のどちらでも描画するが、更新が速すぎるときに描画で
/// CPU を食わないよう下限を設ける。cycle は既定 20 秒なので、これは主に
/// キー入力の連打に対する保護。
const MIN_REDRAW_INTERVAL: Duration = Duration::from_millis(50);

/// TUI を起動し、`source` が尽きるか利用者が終了するまで回す。
pub async fn run<S: StatusSource>(mut source: S, logs: LogBuffer) -> io::Result<()> {
    let label = source.describe();
    let control = source.control().cloned();
    let mut app = App::new(logs, control, label);

    let mut terminal = enter()?;
    let result = event_loop(&mut terminal, &mut app, &mut source).await;
    // 復帰は結果によらず必ず行う。ここを飛ばすと端末が raw mode のまま残り、
    // シェルが使えなくなる。
    leave(&mut terminal)?;
    result
}

async fn event_loop<S: StatusSource>(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    app: &mut App,
    source: &mut S,
) -> io::Result<()> {
    let mut events = EventStream::new();
    let mut last_draw = std::time::Instant::now();
    terminal.draw(|frame| ui::render(frame, app))?;

    loop {
        let mut dirty = false;

        tokio::select! {
            snapshot = source.next() => {
                match snapshot {
                    Some(snapshot) => {
                        app.apply(snapshot);
                        dirty = true;
                    }
                    // 供給が終わった = デーモンが止まったか接続が切れた。
                    // 古い数字を出し続けるより畳むほうが誤読がない。
                    None => return Ok(()),
                }
            }
            event = events.next() => {
                match event {
                    Some(Ok(Event::Key(key))) => {
                        // Release も届く端末があるので Press だけ拾う。
                        // 拾わないと 1 回の打鍵が 2 回に見える。
                        if key.kind == KeyEventKind::Press
                            && app.on_key(Key::from_crossterm(key)) == Action::Quit
                        {
                            return Ok(());
                        }
                        dirty = true;
                    }
                    Some(Ok(Event::Resize(_, _))) => dirty = true,
                    Some(Ok(_)) => {}
                    Some(Err(err)) => return Err(err),
                    None => return Ok(()),
                }
            }
        }

        if dirty && last_draw.elapsed() >= MIN_REDRAW_INTERVAL {
            terminal.draw(|frame| ui::render(frame, app))?;
            last_draw = std::time::Instant::now();
        }
    }
}

fn enter() -> io::Result<Terminal<CrosstermBackend<Stdout>>> {
    use crossterm::execute;
    use crossterm::terminal::{EnterAlternateScreen, enable_raw_mode};

    // パニックしても端末を戻す。`panic = "abort"` でもフックは abort の前に走る。
    // 戻さないと利用者のシェルが raw mode のまま残り、復旧手段が分からなくなる。
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = restore_terminal();
        previous(info);
    }));

    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    Terminal::new(CrosstermBackend::new(stdout))
}

fn leave(terminal: &mut Terminal<CrosstermBackend<Stdout>>) -> io::Result<()> {
    restore_terminal()?;
    terminal.show_cursor()?;
    Ok(())
}

fn restore_terminal() -> io::Result<()> {
    use crossterm::execute;
    use crossterm::terminal::{LeaveAlternateScreen, disable_raw_mode};

    disable_raw_mode()?;
    execute!(io::stdout(), LeaveAlternateScreen)?;
    Ok(())
}
