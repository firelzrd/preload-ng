//! Abstraction over the paths that feed state to the TUI.
//!
//! The drawing code should be written only once. Holding the engine in process and peeking
//! at a running daemon over a socket differ in just 2 points, "where the [`StatusSnapshot`]
//! comes from" and "whether commands can be sent back", so only those
//! go into a trait.

use orchestrator::StatusSnapshot;
use tokio::sync::mpsc;

/// A command sent from the TUI to the engine.
///
/// `ControlEvent` is not used directly because `ControlEvent::Reload` requires a
/// `ReloadBundle` (= loading the config and building services), which is the CLI's
/// job. Only the intent is sent, so the TUI does not have to depend on the config crate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TuiCommand {
    /// Saves the state immediately (equivalent to SIGUSR2).
    Save,
    /// Reloads the config (equivalent to SIGHUP).
    Reload,
}

/// The handle for sending commands to the engine.
#[derive(Debug, Clone)]
pub struct ControlHandle {
    tx: mpsc::UnboundedSender<TuiCommand>,
}

impl ControlHandle {
    pub fn new(tx: mpsc::UnboundedSender<TuiCommand>) -> Self {
        Self { tx }
    }

    /// false if sending failed (the receiver is down).
    pub fn send(&self, command: TuiCommand) -> bool {
        self.tx.send(command).is_ok()
    }
}

/// The source of snapshots.
pub trait StatusSource: Send {
    /// Waits for the next update. `None` means the supply has ended (daemon exited, connection
    /// lost).
    fn next(&mut self) -> impl std::future::Future<Output = Option<StatusSnapshot>> + Send;

    /// The handle for sending commands back, if possible. `None` for a read-only connection over
    /// the socket.
    fn control(&self) -> Option<&ControlHandle> {
        None
    }

    /// A description of the source. Shown because numbers without knowing what they come from are
    /// of little use.
    fn describe(&self) -> String;
}

/// Receives directly from an engine in the same process.
pub struct EmbeddedSource {
    rx: tokio::sync::watch::Receiver<StatusSnapshot>,
    control: Option<ControlHandle>,
}

impl EmbeddedSource {
    pub fn new(
        rx: tokio::sync::watch::Receiver<StatusSnapshot>,
        control: Option<ControlHandle>,
    ) -> Self {
        Self { rx, control }
    }
}

impl StatusSource for EmbeddedSource {
    async fn next(&mut self) -> Option<StatusSnapshot> {
        // `changed()` waits for an update since the last borrow. When the engine exits and
        // the Sender is dropped it returns Err, which is treated as the end of the supply.
        self.rx.changed().await.ok()?;
        Some(self.rx.borrow_and_update().clone())
    }

    fn control(&self) -> Option<&ControlHandle> {
        self.control.as_ref()
    }

    fn describe(&self) -> String {
        "embedded".to_string()
    }
}
