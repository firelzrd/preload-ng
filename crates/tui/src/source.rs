//! TUI へ状態を供給する経路の抽象。
//!
//! 描画コードは 1 本しか書きたくない。プロセス内でエンジンを抱えている場合と、
//! 稼働中のデーモンをソケット越しに覗いている場合とで、違うのは「どこから
//! [`StatusSnapshot`] が来るか」と「操作を送り返せるか」の 2 点だけなので、
//! そこだけを trait にする。

use orchestrator::StatusSnapshot;
use tokio::sync::mpsc;

/// TUI からエンジンへ送る操作。
///
/// `ControlEvent` をそのまま使わないのは、`ControlEvent::Reload` が
/// `ReloadBundle`（= 設定の読み込みとサービス構築）を要求し、それは CLI 側の
/// 責務だから。TUI が config クレートに依存せずに済むよう、意図だけを送る。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TuiCommand {
    /// 状態を即座に保存する（SIGUSR2 相当）。
    Save,
    /// 設定を再読み込みする（SIGHUP 相当）。
    Reload,
}

/// エンジンへ操作を送る口。
#[derive(Debug, Clone)]
pub struct ControlHandle {
    tx: mpsc::UnboundedSender<TuiCommand>,
}

impl ControlHandle {
    pub fn new(tx: mpsc::UnboundedSender<TuiCommand>) -> Self {
        Self { tx }
    }

    /// 送信に失敗したら（受け手が落ちている）false。
    pub fn send(&self, command: TuiCommand) -> bool {
        self.tx.send(command).is_ok()
    }
}

/// スナップショットの供給元。
pub trait StatusSource: Send {
    /// 次の更新を待つ。`None` は供給が終わったこと（デーモン終了・接続断）。
    fn next(&mut self) -> impl std::future::Future<Output = Option<StatusSnapshot>> + Send;

    /// 操作を送り返せる場合はその口。ソケット経由の読み取り専用接続では `None`。
    fn control(&self) -> Option<&ControlHandle> {
        None
    }

    /// 供給元の説明。接続先が分からないまま数字だけ見せられても困るので出す。
    fn describe(&self) -> String;
}

/// 同一プロセスのエンジンから直接受け取る。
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
        // `changed()` は前回 borrow 以降の更新を待つ。エンジンが終了して
        // Sender が落ちると Err になり、供給終了として扱う。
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
