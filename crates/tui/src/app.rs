//! TUI の状態と入力処理。
//!
//! 描画（[`crate::ui`]）から分けてあるのは、入力に対する状態遷移を端末なしで
//! 検証できるようにするため。`App` は I/O を持たず、キー入力を受けて自分の
//! 状態を変え、必要なら [`ControlHandle`] へ意図を送るだけ。

use crate::logs::{LogBuffer, LogLine};
use crate::source::{ControlHandle, TuiCommand};
use orchestrator::StatusSnapshot;

/// キー入力を処理した結果、呼び出し側が取るべき行動。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// 何もしない。
    None,
    /// 終了する。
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

    /// 新しいスナップショットを取り込む。一時停止中は無視する。
    ///
    /// 停止中に取り込んで表示だけ止めると、解除した瞬間に途中の値が飛ぶ。
    /// 止めた画面をそのまま読めることのほうが「一時停止」の意図に合う。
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

    /// キー入力を処理する。
    pub fn on_key(&mut self, key: Key) -> Action {
        // 前の操作の結果表示は、次のキー入力で消す。残り続けると今の状態と
        // 取り違える。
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
            // 押しても何も起きない理由を画面に出す。ソケット越しの接続は
            // 読み取り専用なので、ここに来るのは想定内の経路。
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

/// TUI が解釈するキー。crossterm の型をここへ持ち込まないのは、入力処理の
/// テストに端末イベントの構築を要求しないため。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Quit,
    Pause,
    Save,
    Reload,
    Ignored,
}

impl Key {
    /// crossterm のキーイベントから変換する。
    pub fn from_crossterm(event: crossterm::event::KeyEvent) -> Self {
        use crossterm::event::{KeyCode, KeyModifiers};

        // Ctrl-C は端末の慣習として常に終了。q だけだと、キー入力を奪う TUI から
        // 抜ける手段が分からなくなることがある。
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
            "停止中の更新は取り込まない。解除時に値が飛ばないため"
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
            "古い操作結果が残り続けると現状と取り違える"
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
            "Ctrl-C は端末の慣習として常に脱出口"
        );
    }
}
