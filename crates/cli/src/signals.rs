#![forbid(unsafe_code)]

use tokio_util::sync::CancellationToken;
use tracing::warn;

/// Waits for a stop request and cancels the token.
///
/// **Watches SIGTERM as well as SIGINT.** `systemctl stop`, reboots and container
/// shutdowns send SIGTERM, and this used to be missed. The default
/// `system.autosave` is 1 hour, so every stop by SIGTERM lost up to 1 hour of
/// learning. SIGINT (Ctrl-C) was handled, so as long as the daemon was stopped by hand
/// from a terminal, the defect went unnoticed.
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
            // Even without SIGTERM, still shut down on SIGINT. Silently going back
            // to "stopping does not save" is the worst outcome.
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
                // If Ctrl-C cannot be awaited, wait for SIGTERM only. Returning here
                // would trigger a stop nobody asked for.
                let _ = term.recv().await;
            }
        }
    }
}

#[cfg(not(unix))]
async fn wait_for_shutdown() {
    let _ = tokio::signal::ctrl_c().await;
}
