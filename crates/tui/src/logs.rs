//! tracing の出力を TUI のログ pane へ回すためのリングバッファ。
//!
//! TUI モードでは端末を ratatui が占有するので、`tracing_subscriber::fmt` が
//! stdout へ書くと画面が壊れる。かといってログを捨てると、prefetch の失敗や
//! fanotify の警告といった「なぜ数字がこうなのか」の手がかりが消える。
//! そこで stdout レイヤの代わりにこのレイヤを挿し、直近 N 行だけを保持する。

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::sync::{Arc, Mutex};
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::Layer;
use tracing_subscriber::layer::Context;

/// 保持する行数。画面に出るのは十数行だが、スクロールできるよう余裕を持たせる。
const CAPACITY: usize = 512;

#[derive(Debug, Clone)]
pub struct LogLine {
    pub level: Level,
    pub target: String,
    pub message: String,
}

#[derive(Debug, Default)]
struct Buffer {
    lines: VecDeque<LogLine>,
}

/// TUI 側から読むためのハンドル。
#[derive(Debug, Clone, Default)]
pub struct LogBuffer {
    inner: Arc<Mutex<Buffer>>,
}

impl LogBuffer {
    pub fn new() -> Self {
        Self::default()
    }

    fn push(&self, line: LogLine) {
        let mut guard = match self.inner.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if guard.lines.len() == CAPACITY {
            guard.lines.pop_front();
        }
        guard.lines.push_back(line);
    }

    /// 新しい順に最大 `limit` 行を返す。
    pub fn recent(&self, limit: usize) -> Vec<LogLine> {
        let guard = match self.inner.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.lines.iter().rev().take(limit).cloned().collect()
    }

    pub fn len(&self) -> usize {
        let guard = match self.inner.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.lines.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// `tracing_subscriber` に挿すレイヤを作る。
    pub fn layer(&self) -> LogLayer {
        LogLayer {
            buffer: self.clone(),
        }
    }
}

pub struct LogLayer {
    buffer: LogBuffer,
}

impl<S: Subscriber> Layer<S> for LogLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let mut visitor = MessageVisitor::default();
        event.record(&mut visitor);

        self.buffer.push(LogLine {
            level: *event.metadata().level(),
            target: event.metadata().target().to_string(),
            message: visitor.finish(),
        });
    }
}

/// イベントのフィールドを 1 行に畳む。
///
/// `message` を先頭に置き、残りのフィールドを `key=value` で続ける。tracing の
/// 構造化フィールドは prefetch の失敗理由などを載せているので、捨てずに残す。
#[derive(Default)]
struct MessageVisitor {
    message: String,
    fields: String,
}

impl MessageVisitor {
    fn finish(self) -> String {
        if self.fields.is_empty() {
            self.message
        } else if self.message.is_empty() {
            self.fields
        } else {
            format!("{} {}", self.message, self.fields)
        }
    }
}

impl Visit for MessageVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            let _ = write!(self.message, "{value:?}");
        } else {
            if !self.fields.is_empty() {
                self.fields.push(' ');
            }
            let _ = write!(self.fields, "{}={value:?}", field.name());
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message.push_str(value);
        } else {
            if !self.fields.is_empty() {
                self.fields.push(' ');
            }
            let _ = write!(self.fields, "{}={value}", field.name());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracing_subscriber::prelude::*;

    #[test]
    fn recent_returns_newest_first() {
        let buffer = LogBuffer::new();
        for i in 0..5 {
            buffer.push(LogLine {
                level: Level::INFO,
                target: "t".into(),
                message: format!("line {i}"),
            });
        }

        let recent = buffer.recent(3);
        let messages: Vec<&str> = recent.iter().map(|l| l.message.as_str()).collect();
        assert_eq!(messages, vec!["line 4", "line 3", "line 2"]);
    }

    #[test]
    fn buffer_is_bounded() {
        let buffer = LogBuffer::new();
        for i in 0..(CAPACITY + 100) {
            buffer.push(LogLine {
                level: Level::INFO,
                target: "t".into(),
                message: format!("line {i}"),
            });
        }
        assert_eq!(buffer.len(), CAPACITY, "古い行が捨てられて上限に収まる");

        // 残っているのは新しい側。
        let newest = &buffer.recent(1)[0];
        assert_eq!(newest.message, format!("line {}", CAPACITY + 99));
    }

    #[test]
    fn layer_captures_message_and_fields() {
        let buffer = LogBuffer::new();
        let subscriber = tracing_subscriber::registry().with(buffer.layer());

        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(marked = 10, "fanotify filesystem marks updated");
        });

        let lines = buffer.recent(1);
        assert_eq!(lines.len(), 1);
        let line = &lines[0];
        assert_eq!(line.level, Level::INFO);
        assert!(
            line.message.contains("fanotify filesystem marks updated"),
            "message が落ちている: {}",
            line.message
        );
        assert!(
            line.message.contains("marked=10"),
            "構造化フィールドが落ちている: {}",
            line.message
        );
    }

    #[test]
    fn layer_captures_events_without_a_message() {
        let buffer = LogBuffer::new();
        let subscriber = tracing_subscriber::registry().with(buffer.layer());

        tracing::subscriber::with_default(subscriber, || {
            tracing::warn!(overflow = 3u64);
        });

        let lines = buffer.recent(1);
        assert_eq!(lines[0].level, Level::WARN);
        assert_eq!(lines[0].message, "overflow=3");
    }
}
