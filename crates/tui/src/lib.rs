#![forbid(unsafe_code)]

//! A terminal UI for viewing preload-ng's state.
//!
//! It shows the same screen both from the in-process engine (`--tui`) and from a socket
//! connection to a running daemon (`preload-ng top`). The only difference is the
//! [`StatusSource`] implementation; the drawing code is shared.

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

/// The minimum interval between screen redraws.
///
/// Both key input and tick updates trigger a redraw, but a lower bound keeps drawing from
/// eating CPU when updates come too fast. cycle defaults to 20 seconds, so this mainly
/// protects against rapid key presses.
const MIN_REDRAW_INTERVAL: Duration = Duration::from_millis(50);

/// Starts the TUI and runs it until `source` runs dry or the user quits.
pub async fn run<S: StatusSource>(mut source: S, logs: LogBuffer) -> io::Result<()> {
    let label = source.describe();
    let control = source.control().cloned();
    let mut app = App::new(logs, control, label);

    let mut terminal = enter()?;
    let result = event_loop(&mut terminal, &mut app, &mut source).await;
    // Restoring always happens, whatever the result. Skipping it leaves the terminal in raw
    // mode and the shell unusable.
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
                    // The supply ended = the daemon stopped or the connection was cut.
                    // Closing is less misleading than keeping old numbers on screen.
                    None => return Ok(()),
                }
            }
            event = events.next() => {
                match event {
                    Some(Ok(Event::Key(key))) => {
                        // Some terminals also deliver Release, so only Press is taken.
                        // Otherwise a single keystroke looks like two.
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

    // Restore the terminal even on panic. Even with `panic = "abort"` the hook runs before the
    // abort. Otherwise the user's shell stays in raw mode with no obvious way to recover.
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
