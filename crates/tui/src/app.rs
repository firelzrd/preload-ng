//! TUI state and input handling.
//!
//! It is kept apart from drawing ([`crate::ui`]) so that state transitions on input can be
//! verified without a terminal. `App` has no I/O; it takes key input, changes its own
//! state and, when needed, only sends an intent to [`ControlHandle`].

use crate::logs::{LogBuffer, LogLine};
use crate::source::{ControlHandle, TuiCommand};
use orchestrator::StatusSnapshot;

/// What the caller should do as a result of handling a key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Nothing.
    None,
    /// Quit.
    Quit,
}

pub struct App {
    snapshot: StatusSnapshot,
    logs: LogBuffer,
    control: Option<ControlHandle>,
    source_label: String,
    paused: bool,
    status_message: Option<String>,
}

impl App {
    pub fn new(logs: LogBuffer, control: Option<ControlHandle>, source_label: String) -> Self {
        Self {
            snapshot: StatusSnapshot::default(),
            logs,
            control,
            source_label,
            paused: false,
            status_message: None,
        }
    }

    /// Takes in a new snapshot. Ignored while paused.
    ///
    /// Taking it in while paused and only freezing the display would make the value jump the moment
    /// it is resumed. Being able to read the frozen screen as is fits the intent of "pause" better.
    pub fn apply(&mut self, snapshot: StatusSnapshot) {
        if !self.paused {
            self.snapshot = snapshot;
        }
    }

    pub fn snapshot(&self) -> &StatusSnapshot {
        &self.snapshot
    }

    pub fn paused(&self) -> bool {
        self.paused
    }

    pub fn source_label(&self) -> &str {
        &self.source_label
    }

    pub fn can_control(&self) -> bool {
        self.control.is_some()
    }

    pub fn status_message(&self) -> Option<&str> {
        self.status_message.as_deref()
    }

    pub fn logs(&self, limit: usize) -> Vec<LogLine> {
        self.logs.recent(limit)
    }

    /// Handles a key.
    pub fn on_key(&mut self, key: Key) -> Action {
        // The result of the previous action is cleared by the next key. If it stayed, it would be
        // mistaken for the current state.
        self.status_message = None;

        match key {
            Key::Quit => Action::Quit,
            Key::Pause => {
                self.paused = !self.paused;
                Action::None
            }
            Key::Save => {
                self.dispatch(TuiCommand::Save, "save requested");
                Action::None
            }
            Key::Reload => {
                self.dispatch(TuiCommand::Reload, "reload requested");
                Action::None
            }
            Key::Ignored => Action::None,
        }
    }

    fn dispatch(&mut self, command: TuiCommand, ok_message: &str) {
        match &self.control {
            // Show on screen why pressing does nothing. A connection over the socket is
            // read-only, so reaching here is an expected path.
            None => {
                self.status_message = Some("this source is read-only; command ignored".to_string());
            }
            Some(handle) => {
                if handle.send(command) {
                    self.status_message = Some(ok_message.to_string());
                } else {
                    self.status_message =
                        Some("engine is no longer accepting commands".to_string());
                }
            }
        }
    }
}

/// Keys the TUI interprets. crossterm's types are not brought in here so that input
/// handling tests do not need to build terminal events.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Quit,
    Pause,
    Save,
    Reload,
    Ignored,
}

impl Key {
    /// Converts from a crossterm key event.
    pub fn from_crossterm(event: crossterm::event::KeyEvent) -> Self {
        use crossterm::event::{KeyCode, KeyModifiers};

        // Ctrl-C always quits, by terminal convention. With only q, users can be left not
        // knowing how to get out of a TUI that captures key input.
        if event.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(event.code, KeyCode::Char('c'))
        {
            return Key::Quit;
        }

        match event.code {
            KeyCode::Char('q') | KeyCode::Esc => Key::Quit,
            KeyCode::Char('p') => Key::Pause,
            KeyCode::Char('s') => Key::Save,
            KeyCode::Char('r') => Key::Reload,
            _ => Key::Ignored,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc;

    fn app_with_control() -> (App, mpsc::UnboundedReceiver<TuiCommand>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let app = App::new(
            LogBuffer::new(),
            Some(ControlHandle::new(tx)),
            "embedded".into(),
        );
        (app, rx)
    }

    fn readonly_app() -> App {
        App::new(LogBuffer::new(), None, "socket".into())
    }

    fn snapshot_with_scan_id(scan_id: u64) -> StatusSnapshot {
        StatusSnapshot {
            scan_id,
            ..Default::default()
        }
    }

    #[test]
    fn quit_keys() {
        let (mut app, _rx) = app_with_control();
        assert_eq!(app.on_key(Key::Quit), Action::Quit);
    }

    #[test]
    fn pause_freezes_the_displayed_snapshot() {
        let (mut app, _rx) = app_with_control();
        app.apply(snapshot_with_scan_id(1));
        assert_eq!(app.snapshot().scan_id, 1);

        app.on_key(Key::Pause);
        assert!(app.paused());

        app.apply(snapshot_with_scan_id(2));
        assert_eq!(
            app.snapshot().scan_id,
            1,
            "updates while paused are not taken in, so the value does not jump on resume"
        );

        app.on_key(Key::Pause);
        assert!(!app.paused());
        app.apply(snapshot_with_scan_id(3));
        assert_eq!(app.snapshot().scan_id, 3);
    }

    #[test]
    fn save_and_reload_reach_the_engine() {
        let (mut app, mut rx) = app_with_control();

        app.on_key(Key::Save);
        assert_eq!(rx.try_recv(), Ok(TuiCommand::Save));
        assert_eq!(app.status_message(), Some("save requested"));

        app.on_key(Key::Reload);
        assert_eq!(rx.try_recv(), Ok(TuiCommand::Reload));
        assert_eq!(app.status_message(), Some("reload requested"));
    }

    #[test]
    fn readonly_source_explains_why_commands_do_nothing() {
        let mut app = readonly_app();
        assert!(!app.can_control());

        app.on_key(Key::Save);
        assert_eq!(
            app.status_message(),
            Some("this source is read-only; command ignored")
        );
    }

    #[test]
    fn dead_engine_is_reported_rather_than_silently_dropped() {
        let (mut app, rx) = app_with_control();
        drop(rx);

        app.on_key(Key::Save);
        assert_eq!(
            app.status_message(),
            Some("engine is no longer accepting commands")
        );
    }

    #[test]
    fn status_message_clears_on_the_next_key() {
        let (mut app, _rx) = app_with_control();
        app.on_key(Key::Save);
        assert!(app.status_message().is_some());

        app.on_key(Key::Ignored);
        assert_eq!(
            app.status_message(),
            None,
            "a stale action result left on screen would be mistaken for the current state"
        );
    }

    #[test]
    fn crossterm_key_mapping() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let map = |code| Key::from_crossterm(KeyEvent::new(code, KeyModifiers::NONE));
        assert_eq!(map(KeyCode::Char('q')), Key::Quit);
        assert_eq!(map(KeyCode::Esc), Key::Quit);
        assert_eq!(map(KeyCode::Char('p')), Key::Pause);
        assert_eq!(map(KeyCode::Char('s')), Key::Save);
        assert_eq!(map(KeyCode::Char('r')), Key::Reload);
        assert_eq!(map(KeyCode::Char('x')), Key::Ignored);

        assert_eq!(
            Key::from_crossterm(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Key::Quit,
            "Ctrl-C is always the way out, by terminal convention"
        );
    }
}
