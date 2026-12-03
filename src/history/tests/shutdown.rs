//! Clean shutdown (spec 07, FR-7.9, AC-7.5 without a server): the module stores until when it
//! received its channels live and leaves the database as one complete file.

use std::time::Duration;

use super::*;
use crate::history::{HistoryLink, now_millis, run};

/// A connected bot whose server answers pings, or not.
struct Link {
    alive: bool,
}

impl HistoryLink for Link {
    async fn state(&self) -> Option<ServerState> {
        Some(state())
    }

    async fn send(&self, _receivers: &[u32], _data: Vec<u8>) -> anyhow::Result<()> {
        Ok(())
    }

    async fn send_plugin(
        &self,
        _receivers: &[u32],
        _data_id: &str,
        _data: Vec<u8>,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    async fn query_permissions(&self, _channel: u32) -> anyhow::Result<()> {
        Ok(())
    }

    async fn alive(&self) -> bool {
        self.alive
    }
}

/// Runs the module on a database file, asks it to stop and returns when that happened and the
/// stored "live until" time of Lobby afterwards.
async fn stop_a_running_module(alive: bool) -> (i64, i64) {
    let dir = tempfile::tempdir().expect("dir");
    let path = dir.path().join("history.sqlite3");
    let store = Store::open(&path).expect("open");
    let (events, receiver) = tokio::sync::broadcast::channel(16);
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let running = tokio::spawn(run(
        config(&["Lobby", "Raid"], &[]),
        Vec::new(),
        store,
        Link { alive },
        receiver,
        None,
        async {
            let _ = stopped.await;
        },
    ));
    // The module takes the login over on its first ticks and stores the first live time.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let asked = now_millis();
    stop.send(()).expect("still running");
    tokio::time::timeout(Duration::from_secs(5), running)
        .await
        .expect("stops within 5 s")
        .expect("no panic")
        .expect("a clean stop is no error");
    drop(events);

    let wal = dir.path().join("history.sqlite3-wal");
    assert!(
        std::fs::metadata(&wal).map_or(true, |m| m.len() == 0),
        "nothing is left in the write-ahead log"
    );
    let reopened = Store::open(&path).expect("reopen");
    let (live_until, _) = reopened
        .channel_state("Lobby")
        .expect("state")
        .expect("Lobby was live");
    (asked, live_until)
}

#[tokio::test]
async fn a_stop_stores_the_live_time_and_closes_the_database() {
    let (asked, live_until) = stop_a_running_module(true).await;
    assert!(
        live_until >= asked,
        "{live_until} is the moment of the stop"
    );
}

#[tokio::test]
async fn a_stop_without_an_answer_from_the_server_keeps_the_last_confirmed_time() {
    let (asked, live_until) = stop_a_running_module(false).await;
    assert!(live_until < asked);
}
