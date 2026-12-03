//! History module: records the chat of the configured channels and answers Mumcord's history
//! sync (mumcord FR-1.60) like a Mumcord client that shares its history, so Mumcord users who
//! were offline can load what they missed. Spec: `specs/04-history-specification.md`. After
//! its own downtime the bot asks the same way for what it missed
//! (`specs/06-history-backfill-specification.md`).
//!
//! Nothing is added to or required by the Mumble server: the bot sits in a channel, listens to
//! the other recorded channels, stores what it receives in a local SQLite file ([`store`]) and
//! answers plugin data requests ([`wire`], [`hash`]) through [`core::Core`]. Runs as a module
//! (`mumbot history --config bot.toml`, or `mumbot run` with other modules) with a `[history]`
//! section.

pub mod config;
pub mod core;
pub mod hash;
pub mod proof;
pub mod store;
pub mod wire;

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Context, Result};
use mumble_client_protocol::{Event, ServerState, permissions};
use tokio::sync::broadcast;

pub use config::HistoryConfig;

use self::core::{Core, recorded_channels, unresolved};
use self::store::Store;
use crate::Bot;

/// How often queued packets go out and stale answers are dropped.
const TICK: Duration = Duration::from_millis(100);
/// How often the retention runs (FR-4.7).
const PRUNE_INTERVAL: Duration = Duration::from_secs(60 * 60);
/// How often the bot checks that the server still answers and stores until when it received
/// its channels live (FR-6.3: at least once a minute).
const ALIVE_INTERVAL: Duration = Duration::from_secs(30);
/// Longest wait for the server's answer to that check; the answer can take until the
/// connection's next keep-alive ping (every 5 s).
const ALIVE_TIMEOUT: Duration = Duration::from_secs(10);

/// The narrow view of the bot the module needs.
pub trait HistoryLink {
    /// The connection's current state; `None` while the bot is not connected.
    fn state(&self) -> impl Future<Output = Option<ServerState>> + Send;
    /// Sends history sync plugin data.
    fn send(&self, receivers: &[u32], data: Vec<u8>) -> impl Future<Output = Result<()>> + Send;
    /// Asks the server for the bot's own permissions in `channel`; the answer arrives as
    /// [`Event::PermissionsUpdated`].
    fn query_permissions(&self, channel: u32) -> impl Future<Output = Result<()>> + Send;
    /// Whether the server answers a ping now: events alone do not tell on a quiet server, and
    /// a silently lost connection is noticed only much later.
    fn alive(&self) -> impl Future<Output = bool> + Send;
}

/// Unix milliseconds of the bot's clock: Mumble has no server timestamps.
pub fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// Runs `f` on the core off the async runtime: store calls block.
async fn blocking<T: Send + 'static>(
    core: &Arc<Mutex<Core>>,
    f: impl FnOnce(&mut Core) -> T + Send + 'static,
) -> Result<T> {
    let core = Arc::clone(core);
    tokio::task::spawn_blocking(move || {
        let mut core = core.lock().unwrap_or_else(PoisonError::into_inner);
        f(&mut core)
    })
    .await
    .context("history worker failed")
}

/// Runs the module until the bot's event stream ends. Subscribe `events` before the login, so
/// the module sees everyone arrive. `tokens` are the channel passwords the bot logs in with;
/// with any, locked channels need the password proof.
pub async fn run<L: HistoryLink>(
    config: HistoryConfig,
    tokens: Vec<String>,
    store: Store,
    link: L,
    mut events: broadcast::Receiver<Event>,
) -> Result<()> {
    let core = Arc::new(Mutex::new(Core::new(config, tokens, store, now_millis())));
    blocking(&core, |core| core.prune(now_millis())).await?;
    let mut tick = tokio::time::interval(TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut prune = tokio::time::interval(PRUNE_INTERVAL);
    prune.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // The check waits for the server, so it runs beside the loop and reports when the server
    // last answered; recording and answering never wait for it.
    let (confirmed, mut confirmations) = tokio::sync::mpsc::channel::<i64>(1);
    let checks = async {
        loop {
            tokio::time::sleep(ALIVE_INTERVAL).await;
            if confirm_alive(&link).await {
                // A full channel means the loop has not taken the last time yet.
                let _ = confirmed.try_send(now_millis());
            }
        }
    };
    tokio::pin!(checks);
    // When the core took over the current login.
    let mut synced_at = 0;
    // The protocol does not announce the channels and people already there at login, so the
    // core takes a snapshot after every login (and after missed events).
    let mut synced = false;
    loop {
        tokio::select! {
            event = events.recv() => match event {
                Ok(Event::TextMessage(message)) => {
                    // The own user (what the bot receives live) is only known in the state.
                    let Some(state) = link.state().await else { continue };
                    blocking(&core, move |core| core.record(&message, &state, now_millis()))
                        .await?;
                }
                Ok(Event::PermissionsUpdated { channel_id: Some(channel), .. }) => {
                    // The bits are only in the state; a flush without a channel changes nothing
                    // the proof relies on (it needs an answer after the challenge). The `flush`
                    // flag does not affect it either.
                    let Some(bits) = link
                        .state()
                        .await
                        .and_then(|s| s.permissions.get(&channel).copied())
                    else {
                        continue;
                    };
                    let enter = bits & permissions::ENTER != 0;
                    blocking(&core, move |core| core.own_permissions(channel, enter, now_millis()))
                        .await?;
                }
                Ok(event) => {
                    if matches!(event, Event::Disconnected(_)) {
                        synced = false;
                    }
                    blocking(&core, move |core| core.on_event(event, now_millis())).await?;
                }
                Err(broadcast::error::RecvError::Lagged(missed)) => {
                    // Missed joins and moves would hide who may ask; take the current state.
                    tracing::warn!(missed, "history: fell behind the event stream, resyncing");
                    synced = false;
                }
                Err(broadcast::error::RecvError::Closed) => {
                    // The bot shuts down: store the live time once more (FR-6.3).
                    if synced && confirm_alive(&link).await {
                        blocking(&core, |core| core.alive(now_millis())).await?;
                    }
                    return Ok(());
                }
            },
            _ = tick.tick() => {
                if !synced
                    && let Some(state) = link.state().await.filter(|s| s.session.is_some())
                {
                    synced_at = now_millis();
                    blocking(&core, move |core| core.resync(&state, synced_at)).await?;
                    synced = true;
                }
                let (queries, outgoing) = blocking(&core, |core| {
                    let now = now_millis();
                    core.tick(now);
                    (core.take_permission_queries(), core.take_outgoing(now))
                })
                .await?;
                // Before the challenges go out, so the answer can arrive in time.
                for channel in queries {
                    if let Err(error) = link.query_permissions(channel).await {
                        tracing::warn!(%error, "history: asking for the own permissions failed");
                    }
                }
                for (receivers, data) in outgoing {
                    if let Err(error) = link.send(&receivers, data).await {
                        tracing::warn!(%error, "history: plugin data not sent");
                    }
                }
            }
            _ = prune.tick() => blocking(&core, |core| core.prune(now_millis())).await?,
            () = &mut checks => {}
            Some(at) = confirmations.recv() => {
                // Only for the login the core describes: after it took that login over, and
                // with every event handled, because a pending one may be the end of that
                // connection while the server answered on the next one.
                if synced && at >= synced_at && events.is_empty() {
                    blocking(&core, move |core| core.alive(at)).await?;
                }
            }
        }
    }
}

/// Whether the server answered a ping within [`ALIVE_TIMEOUT`].
async fn confirm_alive<L: HistoryLink>(link: &L) -> bool {
    tokio::time::timeout(ALIVE_TIMEOUT, link.alive())
        .await
        .unwrap_or(false)
}

/// After every login: listens to the recorded channels other than the own one and sets the
/// notice as the comment (FR-4.4, FR-4.17).
pub fn announce(bot: &Bot, config: &HistoryConfig) -> Result<()> {
    let state = bot.state();
    for entry in unresolved(config, &state) {
        tracing::warn!(channel = ?entry, "history: configured channel not found, skipped");
    }
    let recorded = recorded_channels(config, &state);
    let own = bot.own_user()?.channel_id;
    let listen: Vec<u32> = recorded.iter().copied().filter(|&c| c != own).collect();
    if !listen.is_empty() {
        bot.handle()
            .listen(&listen)
            .context("history: listening to the recorded channels")?;
    }
    let mut names: Vec<&str> = recorded
        .iter()
        .filter_map(|id| state.channels.get(id).map(|c| c.name.as_str()))
        .collect();
    names.sort_unstable();
    tracing::info!(channels = recorded.len(), "history: recording");
    bot.set_comment(&notice(config, &names))
}

/// The comment that tells everyone what the bot records (FR-4.17), how long it keeps it and
/// how far back people may read (FR-7.70), and that it asks for what it missed (FR-6.21).
pub fn notice(config: &HistoryConfig, channels: &[&str]) -> String {
    let which = if config.records_all() && config.exclude.is_empty() {
        "all channels".to_owned()
    } else if channels.is_empty() {
        "no channel yet".to_owned()
    } else {
        channels
            .iter()
            .map(|name| escape(name))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let days = |n: u32| format!("{n} day{}", if n == 1 { "" } else { "s" });
    let unlimited_days = config.retention_ms().is_none();
    let kept = match (unlimited_days, config.max_messages()) {
        (false, Some(max)) => format!(
            "Messages are kept for {} (at most {max} per channel).",
            days(config.retention_days)
        ),
        (false, None) => format!("Messages are kept for {}.", days(config.retention_days)),
        (true, Some(max)) => {
            format!("The newest {max} messages per channel are kept, without a time limit.")
        }
        (true, None) => "Messages are kept without a time limit.".to_owned(),
    };
    let read = if config.read_back_days == 0 {
        String::new()
    } else {
        format!(
            " People who join can read the last {}.",
            days(config.read_back_days)
        )
    };
    let backfill = if config.backfill {
        " After downtime the bot asks Mumcord users who share their history for the messages it \
         missed in these channels."
    } else {
        ""
    };
    format!(
        "<b>History bot</b><br>This bot records the chat of {which}, so Mumcord users can load \
         messages from before they joined (history sync). {kept}{read} Private messages and \
         voice are never recorded.{backfill}"
    )
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

#[cfg(test)]
mod tests;
