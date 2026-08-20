#![forbid(unsafe_code)]

use tokio_util::sync::CancellationToken;
use tracing::warn;

/// 停止要求を待って token を落とす。
///
/// **SIGINT だけでなく SIGTERM も見る。** `systemctl stop`、再起動、コンテナの
/// 停止が送るのは SIGTERM で、以前はこれを取りこぼしていた。既定の
/// `system.autosave` は 1 時間なので、SIGTERM で落とされるたびに最大 1 時間ぶんの
/// 学習が丸ごと失われていた。SIGINT（Ctrl-C）は拾えていたので、端末から手で
/// 止めるかぎり気づけない類の欠陥だった。
pub fn install_shutdown(cancel: CancellationToken) {
    tokio::spawn(async move {
        wait_for_shutdown().await;
        cancel.cancel();
    });
}

#[cfg(unix)]
async fn wait_for_shutdown() {
    use tokio::signal::unix::{SignalKind, signal};

    let mut term = match signal(SignalKind::terminate()) {
        Ok(stream) => stream,
        Err(err) => {
            // SIGTERM が取れなくても SIGINT では畳めるようにする。黙って
            // 「停止で保存されない」状態に戻るのが一番まずい。
            warn!(
                ?err,
                "failed to install the SIGTERM handler; only SIGINT will shut down cleanly \
                 and state may be lost on service stop"
            );
            let _ = tokio::signal::ctrl_c().await;
            return;
        }
    };

    tokio::select! {
        _ = term.recv() => {}
        result = tokio::signal::ctrl_c() => {
            if result.is_err() {
                // Ctrl-C を待てないなら SIGTERM だけを待つ。ここで抜けると
                // 誰も要求していない停止を起こしてしまう。
                let _ = term.recv().await;
            }
        }
    }
}

#[cfg(not(unix))]
async fn wait_for_shutdown() {
    let _ = tokio::signal::ctrl_c().await;
}
