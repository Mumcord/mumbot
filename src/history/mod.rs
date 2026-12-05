//! History module: records the chat of the configured channels and answers Mumcord's history
//! sync (mumcord FR-1.60) like a Mumcord client that shares its history, so Mumcord users who
//! were offline can load what they missed. Spec: `specs/04-history-specification.md`. After
//! its own downtime the bot asks the same way for what it missed
//! (`specs/06-history-backfill-specification.md`). How long messages are kept and how far back
//! people may read is the operator's choice, up to unlimited
//! (`specs/07-history-v2-specification.md`).
//!
//! Nothing is added to or required by the Mumble server: the bot sits in a channel, listens to
//! the other recorded channels, stores what it receives in a local SQLite file ([`store`]) and
//! answers plugin data requests ([`wire`], [`hash`]) through [`core::Core`]. Runs as a module
//! (`mumbot history --config bot.toml`, or `mumbot run` with other modules) with a `[history]`
//! section.

pub mod config;
pub mod core;
pub mod hash;
pub mod images;
pub mod link;
pub mod msgedit;
pub mod proof;
pub mod react;
pub mod slices;
pub mod store;
pub mod v2;
pub mod wire;

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Context, Result};
use mumble_client_protocol::{ClientIdentity, Event, ServerState, permissions};
use tokio::sync::{broadcast, mpsc, watch};

pub use config::HistoryConfig;

use self::core::{Core, SlowSearch, recorded_channels, unresolved};
use self::link::{Fast, PEER_DATA_ID, SIGNAL_ID};
use self::store::Store;
use crate::Bot;

/// How often queued packets go out and stale answers are dropped.
const TICK: Duration = Duration::from_millis(100);
/// How often the retention runs (FR-4.7); with unlimited retention still for the size cap
/// (FR-7.7).
const PRUNE_INTERVAL: Duration = Duration::from_secs(60 * 60);
/// How often the bot checks that the server still answers and stores until when it received
/// its channels live (FR-6.3: at least once a minute).
const ALIVE_INTERVAL: Duration = Duration::from_secs(30);
/// Longest wait for the server's answer to that check; the answer comes after everything the
/// bot still has queued for the server, which can take a few seconds behind its rate limit.
const ALIVE_TIMEOUT: Duration = Duration::from_secs(10);
/// Longest wait for that answer when the bot stops: the whole shutdown has 5 seconds (FR-7.9).
const SHUTDOWN_ALIVE_TIMEOUT: Duration = Duration::from_secs(3);

/// The narrow view of the bot the module needs.
pub trait HistoryLink {
    /// The connection's current state; `None` while the bot is not connected.
    fn state(&self) -> impl Future<Output = Option<ServerState>> + Send;
    /// Sends plugin data: history sync (v1 and the slow carrier of v2) and the fast link's
    /// signalling.
    fn send_plugin(
        &self,
        receivers: &[u32],
        data_id: &str,
        data: Vec<u8>,
    ) -> impl Future<Output = Result<()>> + Send;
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

/// What the fast link needs (spec 07, phase B): the bot's certificate, and the peer module when
/// it runs in the same process.
pub struct FastSetup {
    pub identity: ClientIdentity,
    pub local: Option<LocalRelay>,
}

/// The receiving ends of [`crate::peer::LocalHistory`] (FR-7.15).
pub struct LocalRelay {
    pub announcements: watch::Receiver<Option<Vec<u8>>>,
    pub tokens: mpsc::Receiver<Vec<u8>>,
}

/// The two ends of the hand-over between the peer and the history module in one process.
pub fn local_relay() -> (crate::peer::LocalHistory, LocalRelay) {
    let (announced, announcements) = watch::channel(None);
    // A few tokens at a time at most; the peer module logs one that does not fit.
    let (token_sender, tokens) = mpsc::channel(16);
    (
        crate::peer::LocalHistory {
            announcements: announced,
            tokens: token_sender,
        },
        LocalRelay {
            announcements,
            tokens,
        },
    )
}

/// Runs `f` on the core off the async runtime: store calls block.
pub(crate) async fn blocking<T: Send + 'static>(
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

/// Runs the module until `shutdown` completes or the bot's event stream ends; either way it
/// stores the live time and closes the database first (FR-7.9). Subscribe `events` before the
/// login, so the module sees everyone arrive. `tokens` are the channel passwords the bot logs
/// in with; with any, locked channels need the password proof. With `fast` the bot accepts the
/// fast link the config's `link` names: through a relay, direct, or both (FR-7.13, FR-7.14).
pub async fn run<L: HistoryLink>(
    config: HistoryConfig,
    tokens: Vec<String>,
    store: Store,
    link: L,
    mut events: broadcast::Receiver<Event>,
    fast: Option<FastSetup>,
    shutdown: impl Future<Output = ()>,
) -> Result<()> {
    let (out, mut outgoing) = mpsc::unbounded_channel();
    let (fast, local) = match fast {
        Some(setup) => (
            Some(Arc::new(Fast::new(&setup.identity, &config, out))),
            setup.local,
        ),
        None => (None, None),
    };
    let (mut announcements, mut own_tokens) = match local {
        Some(local) => (Some(local.announcements), Some(local.tokens)),
        None => (None, None),
    };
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
    tokio::pin!(shutdown);
    // When the core took over the current login.
    let mut synced_at = 0;
    // The protocol does not announce the channels and people already there at login, so the
    // core takes a snapshot after every login (and after missed events).
    let mut synced = false;
    loop {
        tokio::select! {
            event = events.recv() => {
                // Mumcord greets a joining bot right away: its hello can wait here from before
                // the first tick, and the core only knows the greeter after the snapshot.
                if !synced && let Some(at) = take_over(&core, &link, fast.as_deref()).await? {
                    (synced_at, synced) = (at, true);
                }
                if let (Some(fast), Ok(event)) = (&fast, &event) {
                    on_fast_event(fast, &core, &link, event).await;
                }
                match event {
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
                    let searches = blocking(&core, move |core| {
                        core.on_event(event, now_millis());
                        core.take_searches()
                    })
                    .await?;
                    run_searches(&core, searches);
                }
                Err(broadcast::error::RecvError::Lagged(missed)) => {
                    // Missed joins and moves would hide who may ask; take the current state.
                    tracing::warn!(missed, "history: fell behind the event stream, resyncing");
                    synced = false;
                }
                Err(broadcast::error::RecvError::Closed) => {
                    return finish(&core, &link, fast.as_deref(), synced && events.is_empty()).await;
                }
            }},
            // Requests still waiting in the event stream are not answered any more. The live
            // time is stored only with every event handled, as below for the regular check.
            () = &mut shutdown => {
                return finish(&core, &link, fast.as_deref(), synced && events.is_empty()).await;
            }
            _ = tick.tick() => {
                if !synced && let Some(at) = take_over(&core, &link, fast.as_deref()).await? {
                    (synced_at, synced) = (at, true);
                }
                if let Some(fast) = &fast {
                    fast.tick();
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
                for (receivers, data_id, data) in outgoing {
                    if let Err(error) = link.send_plugin(&receivers, data_id, data).await {
                        tracing::warn!(%error, "history: plugin data not sent");
                    }
                }
            }
            _ = prune.tick() => blocking(&core, |core| core.prune(now_millis())).await?,
            Some((receivers, data_id, data)) = outgoing.recv() => {
                if let Err(error) = link.send_plugin(&receivers, data_id, data).await {
                    tracing::warn!(%error, "history: signalling message not sent");
                }
            }
            changed = changed(&mut announcements) => match (changed, &fast) {
                (Some(Some(data)), Some(fast)) => fast.local_announcement(&data),
                (Some(None), Some(fast)) => fast.local_announcement_gone(),
                // The peer module ended; its relay is gone with it.
                (None, Some(fast)) => {
                    announcements = None;
                    fast.local_announcement_gone();
                }
                _ => {}
            },
            Some(data) = next_token(&mut own_tokens) => {
                if let Some(fast) = &fast {
                    fast.local_token(&data);
                }
            }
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

/// Runs searches of the slow carrier beside the loop on the search connection, so recording
/// never waits for them, and hands each answer back to the core to send.
fn run_searches(core: &Arc<Mutex<Core>>, searches: Vec<SlowSearch>) {
    for SlowSearch { requester, id, job } in searches {
        let core = Arc::clone(core);
        tokio::spawn(async move {
            let Ok(answer) = tokio::task::spawn_blocking(move || job.run()).await else {
                tracing::warn!("history: a search failed");
                return;
            };
            if let Err(error) =
                blocking(&core, move |core| core.slow_answer(requester, id, answer)).await
            {
                tracing::warn!(%error, "history: sending search hits failed");
            }
        });
    }
}

/// Signalling, relay messages, leaves and reconnects for the fast link.
async fn on_fast_event<L: HistoryLink>(
    fast: &Arc<Fast>,
    core: &Arc<Mutex<Core>>,
    link: &L,
    event: &Event,
) {
    match event {
        Event::PluginData(data) if data.data_id == SIGNAL_ID || data.data_id == PEER_DATA_ID => {
            let (Some(sender), Some(state)) = (data.sender, link.state().await) else {
                return;
            };
            fast.on_plugin_data(core, sender, &data.data_id, &data.data, &state);
        }
        Event::UserRemoved { user, .. } => fast.left(user.session),
        Event::Disconnected(_) => fast.disconnected(),
        _ => {}
    }
}

/// The next relay announcement of the peer module in this process: `Some(None)` when it has
/// none, `None` when the module is gone; never ready without one.
async fn changed(
    announcements: &mut Option<watch::Receiver<Option<Vec<u8>>>>,
) -> Option<Option<Vec<u8>>> {
    match announcements {
        Some(receiver) => match receiver.changed().await {
            Ok(()) => Some(receiver.borrow_and_update().clone()),
            Err(_) => None,
        },
        None => std::future::pending().await,
    }
}

/// The next own token the peer module in this process hands over; never ready without one.
async fn next_token(tokens: &mut Option<mpsc::Receiver<Vec<u8>>>) -> Option<Vec<u8>> {
    match tokens {
        Some(receiver) => receiver.recv().await,
        None => std::future::pending().await,
    }
}

/// The core takes the current login over from a snapshot of the state, once the bot is logged
/// in. Returns when it did.
async fn take_over<L: HistoryLink>(
    core: &Arc<Mutex<Core>>,
    link: &L,
    fast: Option<&Fast>,
) -> Result<Option<i64>> {
    let Some(state) = link.state().await.filter(|s| s.session.is_some()) else {
        return Ok(None);
    };
    let at = now_millis();
    if let (Some(fast), Some(own)) = (fast, state.session) {
        fast.logged_in(own);
    }
    blocking(core, move |core| core.resync(&state, at)).await?;
    Ok(Some(at))
}

/// The bot stops: closes the fast link's connections, stores until when it received its
/// channels live, if `live` and the server still answers (FR-6.3), and closes the database
/// (FR-7.9).
async fn finish<L: HistoryLink>(
    core: &Arc<Mutex<Core>>,
    link: &L,
    fast: Option<&Fast>,
    live: bool,
) -> Result<()> {
    if let Some(fast) = fast {
        fast.close_all();
    }
    let confirmed = live
        && tokio::time::timeout(SHUTDOWN_ALIVE_TIMEOUT, link.alive())
            .await
            .unwrap_or(false);
    blocking(core, move |core| {
        if confirmed {
            core.alive(now_millis());
        }
        core.close();
    })
    .await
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
    let pictures = if config.record_images {
        " Pictures posted in the chat are stored with the messages."
    } else {
        ""
    };
    let read = if config.read_back_days == 0 {
        String::new()
    } else {
        format!(
            " People who join can read the last {}.",
            days(config.read_back_days)
        )
    };
    let search = if config.search {
        " Mumcord users can search the recorded messages of channels they are in."
    } else {
        ""
    };
    let backfill = if config.backfill {
        " After downtime the bot asks Mumcord users who share their history for the messages it \
         missed in these channels."
    } else {
        ""
    };
    format!(
        "<b>History bot</b><br>This bot records the chat of {which}, so Mumcord users can load \
         messages from before they joined (history sync). {kept}{pictures}{read}{search} Private \
         messages and voice are never recorded. Messages their authors delete are removed from \
         the record; people who already saw them keep them. Mumcord users' emoji reactions to \
         messages in these channels are recorded too.{backfill}"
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
