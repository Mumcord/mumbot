//! Waiting for the request to stop the bot (spec 07, FR-7.9): `SIGTERM` (what Docker and systemd
//! send) or `SIGINT` (Ctrl+C); on Windows Ctrl+C only.

/// Completes when the process is asked to stop. Call it early: the signals are taken over when
/// the future is first polled, and until then they end the process the hard way.
pub async fn requested() {
    if let Err(error) = wait().await {
        // Without a handler the signals keep ending the process as before.
        tracing::warn!(%error, "cannot wait for the stop signal, a stop will not be clean");
        std::future::pending::<()>().await;
    }
}

#[cfg(unix)]
async fn wait() -> std::io::Result<()> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    tokio::select! {
        _ = terminate.recv() => {}
        _ = interrupt.recv() => {}
    }
    Ok(())
}

#[cfg(not(unix))]
async fn wait() -> std::io::Result<()> {
    tokio::signal::ctrl_c().await
}
