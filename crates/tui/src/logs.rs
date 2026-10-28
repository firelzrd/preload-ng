//! A ring buffer that routes tracing output to the TUI's log pane.
//!
//! In TUI mode ratatui owns the terminal, so `tracing_subscriber::fmt` writing to stdout
//! breaks the screen. But dropping the logs loses the clues to "why the numbers look like
//! this", such as prefetch failures and fanotify warnings. So this layer is added in place
//! of the stdout layer and keeps only the latest N lines.

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::sync::{Arc, Mutex};
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::Layer;
use tracing_subscriber::layer::Context;

/// The number of lines kept. A dozen or so lines are on screen, but there is headroom for
/// scrolling.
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

/// The handle the TUI side reads from.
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

    /// Returns up to `limit` lines, newest first.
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

    /// Builds the layer to add to `tracing_subscriber`.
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

/// Folds an event's fields into one line.
///
/// `message` comes first, followed by the remaining fields as `key=value`. tracing's
/// structured fields carry things like the reason a prefetch failed, so they are kept.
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
        assert_eq!(
            buffer.len(),
            CAPACITY,
            "old lines are dropped so it stays within the cap"
        );

        // What remains is the newer side.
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
            "message is missing: {}",
            line.message
        );
        assert!(
            line.message.contains("marked=10"),
            "structured fields are missing: {}",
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
