//! The history module's state between events: what to record, and the holder side of
//! Mumcord's history sync (spec 04, FR-4.4 to FR-4.16), ported from Mumcord's
//! `crates/engine/src/history_sync/core.rs` (the "Answering" half). The requester side that
//! fills the bot's own gaps after downtime (spec 06) is in [`backfill`].
//!
//! **Recording:** a channel message is stored for every recorded channel it reaches that the
//! bot receives live (its own channel or a channel it listens to). Private messages are never
//! stored.
//!
//! **Answering:** channel messages only, and only up to the moment the requester started
//! receiving that channel live as seen here (join, move or listen; the bot's login for people
//! already there); requests reaching later are clamped. Abuse limits: a per-person request
//! budget, at most [`MAX_SERVES`] open answers, size caps on everything. Outgoing packets are
//! paced below the server's plugin message rate limit and sent round robin per receiver.
//!
//! **Locked channels** (the channel or a parent restricts entering, Mumcord issue #382): only
//! people physically inside are answered, checked at `areq`, `hreq` and `get`; listening is not
//! enough, because Listen is granted to everyone and Enter is not. With channel tokens in its
//! config the bot also asks for the password proof ([`super::proof`]) and answers only while the
//! server confirms, by a PermissionQuery after the challenge, that its own tokens still let it
//! in. Wire contract: Mumcord's `docs/history-sync.md`.
//!
//! Pure logic over Unix milliseconds: packets go out through [`Core::take_outgoing`], so all of
//! it runs in unit tests without a server. Store calls block, so the caller runs this off the
//! async runtime.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};

use mumble_client_protocol::{Event, ServerState, TextMessage, User};

use super::config::HistoryConfig;
use super::hash::{Content, content_hash};
use super::images;
use super::proof::{self, Mac, NONCE_TTL_MS, Nonce};
use super::store::{Record, Searcher, Store};
use super::wire::{self, DATA_ID, Hash, MAX_MESSAGES, Packet, WireMessage};
use super::{msgedit, react};
use crate::checks::resolve_channel;
use crate::peer::wire::{HELLO_ID, P2P_FEATURE, hello_lists};
use crate::webhook::ChannelRef;

mod backfill;
mod catchup;
mod changes;
mod fast;
mod reactions;
mod search;
mod slow;

pub use backfill::{RETRY_PLAN_MS, ROUND_SPACING_MS, SKEW_MS, acceptable, is_due, open_gap};
pub use catchup::{CHANGES_EVERY_MS, MAX_PAGES as MAX_CHANGE_PAGES, OWN_ID_BIT};
pub use fast::{FastReply, HIST2_FEATURE};
pub use search::{QueryError, SearchJob, SlowSearch, excerpt, terms};
pub use slow::DATA_ID as DATA_ID2;

/// How far back the backfill asks and a Mumcord client answers (mumcord FR-1.60). The bot's own
/// answers reach down to the floor of its config instead (FR-7.3).
pub const MAX_AGE_MS: i64 = 7 * 24 * 60 * 60 * 1000;
/// An answer whose hash list was not followed by `get` within this time is dropped.
const SERVE_TTL_MS: i64 = 60_000;
/// Most answers prepared at the same time.
pub const MAX_SERVES: usize = 3;
/// Largest body as sent: with pictures in reference form when they are recorded (FR-7.30),
/// complete on the v1 path (FR-7.32).
pub const MAX_BODY: usize = 8 * 1024;
/// Largest recorded message with its pictures inline (FR-7.30).
pub const MAX_MESSAGE: usize = 1 << 20;
/// Largest message stream of one answer.
pub const MAX_STREAM: usize = 256 * 1024;
/// Requests per person: refill rate per second and burst.
const PEER_RATE: f64 = 0.2;
const PEER_BURST: f64 = 6.0;
/// Outgoing packets per second and burst, below murmur's default plugin message limit
/// (4 per second, burst 15).
const SEND_RATE: f64 = 3.0;
const SEND_BURST: f64 = 10.0;

/// A token bucket over Unix milliseconds.
struct Bucket {
    tokens: f64,
    at: i64,
    rate: f64,
    burst: f64,
}

impl Bucket {
    fn new(rate: f64, burst: f64, now: i64) -> Self {
        Self {
            tokens: burst,
            at: now,
            rate,
            burst,
        }
    }

    /// Whether the bucket has refilled by `now`: it then behaves exactly like a new one, so
    /// forgetting it loses nothing.
    fn is_full(&self, now: i64) -> bool {
        let elapsed = now.saturating_sub(self.at).max(0) as f64 / 1000.0;
        self.tokens + elapsed * self.rate >= self.burst
    }

    fn take(&mut self, now: i64) -> bool {
        let elapsed = now.saturating_sub(self.at).max(0) as f64 / 1000.0;
        self.tokens = (self.tokens + elapsed * self.rate).min(self.burst);
        self.at = now;
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

/// Outgoing packets, one queue per receiver list, served round robin.
#[derive(Default)]
struct Outbox {
    queues: VecDeque<(Vec<u32>, VecDeque<Outgoing>)>,
}

/// One queued packet: its plugin data id and bytes.
type Outgoing = (&'static str, Vec<u8>);

impl Outbox {
    fn push(&mut self, to: Vec<u32>, packet: &Packet) {
        self.push_data(to, DATA_ID, wire::encode(packet));
    }

    /// Queues plugin data of any history data id (v1 and the slow carrier share the pace).
    fn push_data(&mut self, to: Vec<u32>, data_id: &'static str, data: Vec<u8>) {
        match self.queues.iter_mut().find(|(t, _)| *t == to) {
            Some((_, queue)) => queue.push_back((data_id, data)),
            None => self
                .queues
                .push_back((to, VecDeque::from([(data_id, data)]))),
        }
    }

    fn pop(&mut self) -> Option<(Vec<u32>, &'static str, Vec<u8>)> {
        let (to, mut queue) = self.queues.pop_front()?;
        let (data_id, data) = queue.pop_front()?;
        if !queue.is_empty() {
            self.queues.push_back((to.clone(), queue));
        }
        Some((to, data_id, data))
    }

    fn forget(&mut self, session: u32) {
        self.queues.retain(|(to, _)| to != &[session]);
    }
}

struct Peer {
    /// The channel this person is physically in.
    inside: u32,
    /// Channels this person receives live (in it or listening to it) and since when.
    live: HashMap<u32, i64>,
    budget: Bucket,
    /// Requests over the fast link (FR-7.42).
    fast_budget: Bucket,
    /// The person's hello lists `hist2` and `p2p`: a Mumcord that may ask over the fast link.
    fast_capable: bool,
    /// The person's hello lists `hist2`: it may ask on the slow carrier (FR-7.56).
    hist2: bool,
    /// The person's hello lists `react`: it gets reaction records (Mumcord FR-27.55).
    react: bool,
    /// Searches on the fast link (FR-7.55).
    search_budget: Bucket,
}

struct Serve {
    requester: u32,
    req: u32,
    channel: u32,
    /// Answered after the password proof: the own Enter permission must still hold at `get`.
    proven: bool,
    created: i64,
    messages: Vec<Record>,
}

/// A `hreq` for a locked channel waiting for the requester's password proof.
struct Challenge {
    requester: u32,
    req: u32,
    channel: u32,
    from: i64,
    to: i64,
    nonce: Nonce,
    created: i64,
}

pub struct Core {
    config: HistoryConfig,
    /// The channel passwords (access tokens) the bot logs in with.
    tokens: Vec<String>,
    store: Store,
    /// The read-only connection searches run on, outside the core ([`SearchJob`]).
    searcher: Option<Arc<Mutex<Searcher>>>,
    /// Searches of the slow carrier waiting to be run ([`Core::take_searches`]).
    searches: Vec<SlowSearch>,
    /// Channels and users as the events describe them.
    state: ServerState,
    peers: HashMap<u32, Peer>,
    serves: Vec<Serve>,
    challenges: Vec<Challenge>,
    /// The own Enter permission per channel as last answered by the server, and when.
    permissions: HashMap<u32, (i64, bool)>,
    /// Channels to send an own PermissionQuery for ([`Core::take_permission_queries`]).
    queries: Vec<u32>,
    outbox: Outbox,
    pacing: Bucket,
    /// The requester side (spec 06).
    backfill: backfill::Backfill,
    /// The holder side of the fast link (spec 07, FR-7.20 … FR-7.27).
    fast: fast::Serving,
    /// The slow carrier (FR-7.56).
    slow: slow::Slow,
    /// Change notices (Mumcord spec 21).
    notices: changes::Notices,
    /// Reaction notices (Mumcord spec 27).
    reactions: reactions::Reactions,
    /// Reading other holders' change lists (MB-21.8).
    catchup: catchup::Catchup,
    /// When the next background step of the search index fill is due, and whether it is
    /// complete (FR-7.53).
    fill_at: i64,
    fill_done: bool,
}

impl Core {
    pub fn new(config: HistoryConfig, tokens: Vec<String>, store: Store, now: i64) -> Self {
        if let Err(error) = store.set_search(config.search) {
            tracing::warn!(%error, "history: setting up the search index failed");
        }
        let searcher = store
            .searcher()
            .inspect_err(|error| tracing::warn!(%error, "history: opening the search failed"))
            .ok()
            .map(|searcher| Arc::new(Mutex::new(searcher)));
        Self {
            config,
            tokens,
            store,
            searcher,
            searches: Vec::new(),
            state: ServerState::default(),
            peers: HashMap::new(),
            serves: Vec::new(),
            challenges: Vec::new(),
            permissions: HashMap::new(),
            queries: Vec::new(),
            outbox: Outbox::default(),
            pacing: Bucket::new(SEND_RATE, SEND_BURST, now),
            backfill: backfill::Backfill::default(),
            fast: fast::Serving::default(),
            slow: slow::Slow::default(),
            notices: changes::Notices::default(),
            reactions: reactions::Reactions::default(),
            catchup: catchup::Catchup::default(),
            fill_at: now,
            fill_done: false,
        }
    }

    #[cfg(test)]
    pub fn store(&self) -> &Store {
        &self.store
    }

    /// Takes over a snapshot of the connection after a login or missed events. People keep the
    /// times they were already known to receive a channel.
    pub fn resync(&mut self, state: &ServerState, now: i64) {
        self.state.channels = state.channels.clone();
        self.state.users = state.users.clone();
        self.state.session = state.session;
        let gone: Vec<u32> = self
            .peers
            .keys()
            .filter(|session| !state.users.contains_key(session))
            .copied()
            .collect();
        for session in gone {
            self.peers.remove(&session);
            self.fast.left(session);
        }
        for user in state.users.values() {
            self.user_seen(user, now);
        }
        self.forget_unrecorded();
        self.own_live_changed(now);
    }

    /// One event of the connection; text messages go through [`Core::record`].
    pub fn on_event(&mut self, event: Event, now: i64) {
        match event {
            Event::ChannelUpdated(channel) => {
                self.state.channels.insert(channel.id, channel);
            }
            Event::ChannelRemoved(channel) => {
                self.state.channels.remove(&channel.id);
            }
            Event::UserUpdated(change) => {
                self.user_seen(&change.user, now);
                let own = Some(change.user.session) == self.state.session;
                self.state.users.insert(change.user.session, change.user);
                if own {
                    self.own_live_changed(now);
                }
            }
            Event::UserRemoved { user, .. } => {
                self.state.users.remove(&user.session);
                self.user_left(user.session, now);
            }
            Event::PluginData(data) if data.data_id == DATA_ID => {
                if let Some(sender) = data.sender {
                    self.on_packet(sender, &data.data, now);
                }
            }
            Event::PluginData(data) if data.data_id == slow::DATA_ID => {
                if let Some(sender) = data.sender {
                    self.on_packet2(sender, &data.data, now);
                }
            }
            Event::PluginData(data) if data.data_id == msgedit::DATA_ID => {
                if let Some(sender) = data.sender {
                    self.on_notice(sender, &data.data, now);
                }
            }
            Event::PluginData(data) if data.data_id == react::DATA_ID => {
                if let Some(sender) = data.sender {
                    self.on_reaction(sender, &data.data, now);
                }
            }
            Event::PluginData(data) if data.data_id == HELLO_ID => {
                let Some(sender) = data.sender else {
                    return;
                };
                if let Some(peer) = self.peers.get_mut(&sender) {
                    peer.hist2 = hello_lists(&data.data, HIST2_FEATURE);
                    peer.fast_capable = peer.hist2 && hello_lists(&data.data, P2P_FEATURE);
                    peer.react = hello_lists(&data.data, react::FEATURE);
                }
                self.catch_up_holder(sender, now);
            }
            // Sessions are only valid per connection; the next login describes everyone again.
            Event::Disconnected(_) => {
                self.state = ServerState::default();
                self.peers.clear();
                self.serves.clear();
                self.challenges.clear();
                self.permissions.clear();
                self.queries.clear();
                self.outbox = Outbox::default();
                self.backfill = backfill::Backfill::default();
                self.fast = fast::Serving::default();
                self.slow = slow::Slow::default();
                self.notices = changes::Notices::default();
                self.reactions = reactions::Reactions::default();
                self.catchup = catchup::Catchup::default();
                self.searches.clear();
            }
            _ => {}
        }
    }

    fn user_seen(&mut self, user: &User, now: i64) {
        let peer = self.peers.entry(user.session).or_insert_with(|| Peer {
            inside: user.channel_id,
            live: HashMap::new(),
            budget: Bucket::new(PEER_RATE, PEER_BURST, now),
            fast_budget: Bucket::new(fast::RATE, fast::BURST, now),
            fast_capable: false,
            hist2: false,
            react: false,
            search_budget: Bucket::new(search::SEARCH_RATE, search::SEARCH_BURST, now),
        });
        peer.inside = user.channel_id;
        let channels: HashSet<u32> = std::iter::once(user.channel_id)
            .chain(user.listening.iter().copied())
            .collect();
        peer.live.retain(|c, _| channels.contains(c));
        for channel in channels {
            peer.live.entry(channel).or_insert(now);
        }
        // Answers for a locked channel end as soon as the requester is no longer inside it.
        let session = user.session;
        let inside = user.channel_id;
        let state = &self.state;
        self.serves.retain(|s| {
            s.requester != session || s.channel == inside || !channel_locked(state, s.channel)
        });
        self.challenges
            .retain(|c| c.requester != session || c.channel == inside);
        self.fast.moved(session, inside);
    }

    /// The server's answer to an own PermissionQuery in `channel`: whether the bot may enter.
    pub fn own_permissions(&mut self, channel: u32, enter: bool, now: i64) {
        self.permissions.insert(channel, (now, enter));
    }

    /// Channels to send an own PermissionQuery for, one per password challenge.
    pub fn take_permission_queries(&mut self) -> Vec<u32> {
        std::mem::take(&mut self.queries)
    }

    fn user_left(&mut self, session: u32, now: i64) {
        self.peers.remove(&session);
        self.serves.retain(|s| s.requester != session);
        self.challenges.retain(|c| c.requester != session);
        self.outbox.forget(session);
        self.fast.left(session);
        self.slow.left(session);
        self.notices.left(session);
        self.reactions.left(session);
        self.catchup.left(session);
        self.searches.retain(|search| search.requester != session);
        self.holder_left(session, now);
    }

    /// Stores a text message for every recorded channel it reaches (FR-4.5, FR-4.6). `state`
    /// is the connection's current state (the own user is only known there). Returns how many
    /// records were written.
    pub fn record(&mut self, message: &TextMessage, state: &ServerState, now: i64) -> usize {
        let records = records_for(&self.config, message, state, now);
        let mut written = 0;
        for record in &records {
            let stored = self
                .store
                .insert(record)
                .and_then(|()| self.trim(&record.channel));
            match stored {
                Ok(()) => written += 1,
                Err(error) => tracing::warn!(%error, "history: storing a message failed"),
            }
        }
        written
    }

    /// Cuts `channel` to its newest `max_messages_per_channel`, unless that is unlimited.
    fn trim(&self, channel: &str) -> anyhow::Result<()> {
        if let Some(max) = self.config.max_messages() {
            self.store.trim_channel(channel, max)?;
        }
        Ok(())
    }

    /// Applies the retention (FR-4.7, FR-7.1) and the size cap (FR-7.5), then removes unused
    /// pictures and returns free space (FR-7.6, FR-7.33).
    pub fn prune(&mut self, now: i64) {
        let before = self.config.retention_ms().map(|keep| now - keep);
        match self.store.prune(before, self.config.max_messages()) {
            Ok(0) => {}
            Ok(deleted) => {
                tracing::info!(deleted, "history: retention removed old messages");
                if let Err(error) = self.store.optimize_index() {
                    tracing::warn!(%error, "history: compacting the search index failed");
                }
            }
            Err(error) => tracing::warn!(%error, "history: applying the retention failed"),
        }
        if let Some(cap) = self.config.max_database_bytes() {
            match self.store.shrink_below(cap) {
                Ok(0) => {}
                Ok(deleted) => tracing::warn!(
                    deleted,
                    max_database_mb = self.config.max_database_mb,
                    "history: the database was over max_database_mb, removed its oldest messages"
                ),
                Err(error) => tracing::warn!(%error, "history: applying the size cap failed"),
            }
        }
        let retention_before = self.config.retention_ms().map(|keep| now - keep);
        match self
            .store
            .prune_changes(now, retention_before, self.config.unconfirmed_before(now))
        {
            Ok(0) => {}
            Ok(removed) => tracing::info!(removed, "history: pruned the change log"),
            Err(error) => tracing::warn!(%error, "history: pruning the change log failed"),
        }
        match self.store.collect_garbage() {
            Ok(0) => {}
            Ok(pictures) => tracing::info!(pictures, "history: removed unused pictures"),
            Err(error) => tracing::warn!(%error, "history: removing unused pictures failed"),
        }
    }

    /// The bot stops: moves the write-ahead log into the database file (FR-7.9).
    pub fn close(&mut self) {
        if let Err(error) = self.store.checkpoint() {
            tracing::warn!(%error, "history: closing the database failed");
        }
    }

    /// Drops answers whose `get` never came and denies challenges nobody answered in time.
    pub fn tick(&mut self, now: i64) {
        self.serves
            .retain(|s| now.saturating_sub(s.created) < SERVE_TTL_MS);
        let (expired, open): (Vec<_>, Vec<_>) = std::mem::take(&mut self.challenges)
            .into_iter()
            .partition(|c| now.saturating_sub(c.created) > NONCE_TTL_MS);
        self.challenges = open;
        for challenge in expired {
            self.outbox.push(
                vec![challenge.requester],
                &Packet::Deny { req: challenge.req },
            );
        }
        self.fast.expire(now);
        self.fill_search(now);
        self.backfill_tick(now);
        self.catch_up_tick(now);
    }

    /// Packets due now, paced below the server's limit, as (receivers, data).
    pub fn take_outgoing(&mut self, now: i64) -> Vec<(Vec<u32>, &'static str, Vec<u8>)> {
        let mut out = Vec::new();
        while !self.outbox.queues.is_empty() && self.pacing.take(now) {
            out.extend(self.outbox.pop());
        }
        out
    }

    fn on_packet(&mut self, sender: u32, data: &[u8], now: i64) {
        if Some(sender) == self.state.session || !self.peers.contains_key(&sender) {
            return;
        }
        let packet = match wire::decode(data) {
            Ok(packet) => packet,
            Err(error) => {
                tracing::debug!(%error, "history: ignoring a history sync packet");
                return;
            }
        };
        match packet {
            Packet::AvailabilityRequest {
                req,
                channel,
                from,
                to,
            } => self.answer_summary(sender, req, channel, from, to, now),
            Packet::HashRequest {
                req,
                channel,
                from,
                to,
            } => self.answer_hashes(sender, req, channel, from, to, now),
            Packet::Fetch { req, wanted } => self.answer_fetch(sender, req, &wanted, now),
            Packet::Proof { req, macs } => self.answer_proof(sender, req, &macs, now),
            // Answers to the bot's own requests (spec 06); without an open request of that
            // number to that person they are dropped.
            Packet::Availability {
                req,
                channel,
                count,
                now: holder_now,
                ..
            } => self.on_availability(sender, req, channel, count, holder_now, now),
            Packet::Hashes {
                req,
                index,
                last,
                hashes,
            } => self.on_hashes(sender, req, index, last, hashes, now),
            Packet::Part {
                req,
                index,
                last,
                data,
            } => self.on_part(sender, req, index, last, data, now),
            Packet::Deny { req } => self.on_deny(sender, req, now),
            Packet::Challenge {
                req,
                channel,
                nonce,
            } => self.on_challenge(sender, req, channel, &nonce, now),
        }
    }

    /// The channel key and clamped range for answering `sender`, or `None` if not allowed.
    fn answer_range(
        &self,
        sender: u32,
        channel: u32,
        from: i64,
        to: i64,
        now: i64,
    ) -> Option<(String, i64, i64)> {
        // Only people who receive the channel live, and only up to when they started to.
        let peer = self.peers.get(&sender)?;
        let since = *peer.live.get(&channel)?;
        // Following a locked channel is not enough: only people inside it may read it.
        if peer.inside != channel && channel_locked(&self.state, channel) {
            return None;
        }
        let to = to.min(since).min(now);
        // The floor is the same for everyone and for every kind of request (FR-7.3).
        let from = self.config.floor(now).map_or(from, |floor| from.max(floor));
        if from >= to {
            return None;
        }
        Some((channel_key(&self.state, channel)?, from, to))
    }

    fn spend(&mut self, sender: u32, now: i64) -> bool {
        let allowed = self
            .peers
            .get_mut(&sender)
            .is_some_and(|p| p.budget.take(now));
        if !allowed {
            tracing::debug!("history: request budget of a person exhausted");
        }
        allowed
    }

    fn answer_summary(
        &mut self,
        sender: u32,
        req: u32,
        channel: u32,
        from: i64,
        to: i64,
        now: i64,
    ) {
        if !self.spend(sender, now) {
            return;
        }
        // Asked everyone at once: stay silent rather than deny.
        let Some((key, from, to)) = self.answer_range(sender, channel, from, to, now) else {
            return;
        };
        let summary = match self.store.range_summary(&key, from, to) {
            Ok(summary) => summary,
            Err(error) => {
                tracing::warn!(%error, "history: reading the summary failed");
                return;
            }
        };
        let (Some(oldest), Some(newest)) = (summary.oldest, summary.newest) else {
            return;
        };
        self.outbox.push(
            vec![sender],
            &Packet::Availability {
                req,
                channel,
                count: u32::try_from(summary.count).unwrap_or(u32::MAX),
                oldest,
                newest,
                now: Some(now),
            },
        );
    }

    fn answer_hashes(&mut self, sender: u32, req: u32, channel: u32, from: i64, to: i64, now: i64) {
        if !self.spend(sender, now) {
            return;
        }
        self.serves.retain(|s| s.requester != sender);
        self.challenges.retain(|c| c.requester != sender);
        let range = self.answer_range(sender, channel, from, to, now);
        let Some((key, clamped_from, clamped_to)) =
            range.filter(|_| self.serves.len() + self.challenges.len() < MAX_SERVES)
        else {
            self.outbox.push(vec![sender], &Packet::Deny { req });
            return;
        };
        if !channel_locked(&self.state, channel) || self.tokens.is_empty() {
            // Without tokens the bot cannot tell a password channel from one locked by groups:
            // being inside is all it checks.
            self.serve_hashes(
                sender,
                req,
                channel,
                &key,
                clamped_from,
                clamped_to,
                false,
                now,
            );
            return;
        }
        // Holding tokens: the requester proves a password first, and the server confirms that
        // the bot's own tokens still let it in.
        let (Some(_), Some(_), Some(nonce)) = (self.cert(sender), self.own_cert(), proof::nonce())
        else {
            self.outbox.push(vec![sender], &Packet::Deny { req });
            return;
        };
        self.queries.push(channel);
        self.challenges.push(Challenge {
            requester: sender,
            req,
            channel,
            from,
            to,
            nonce,
            created: now,
        });
        self.outbox.push(
            vec![sender],
            &Packet::Challenge {
                req,
                channel,
                nonce,
            },
        );
    }

    /// The requester's password proof for an open challenge. The nonce is used up by the first
    /// proof that names it, valid or not.
    fn answer_proof(&mut self, sender: u32, req: u32, macs: &[Mac], now: i64) {
        if !self.spend(sender, now) {
            return;
        }
        let Some(at) = self
            .challenges
            .iter()
            .position(|c| c.requester == sender && c.req == req)
        else {
            return;
        };
        let challenge = self.challenges.swap_remove(at);
        let fresh = now.saturating_sub(challenge.created) <= NONCE_TTL_MS;
        let range = self.answer_range(sender, challenge.channel, challenge.from, challenge.to, now);
        let proven = fresh
            && self.may_enter_since(challenge.channel, challenge.created)
            && match (self.cert(sender), self.own_cert()) {
                (Some(requester), Some(own)) => proof::verify(
                    &self.tokens,
                    macs,
                    &challenge.nonce,
                    challenge.channel,
                    requester,
                    own,
                ),
                _ => false,
            };
        match range.filter(|_| proven && self.serves.len() < MAX_SERVES) {
            Some((key, from, to)) => {
                self.serve_hashes(sender, req, challenge.channel, &key, from, to, true, now);
            }
            None => {
                tracing::debug!("history: password proof not accepted");
                self.outbox.push(vec![sender], &Packet::Deny { req });
            }
        }
    }

    /// Whether the server confirmed the own Enter permission in `channel` at or after `since`.
    fn may_enter_since(&self, channel: u32, since: i64) -> bool {
        self.permissions
            .get(&channel)
            .is_some_and(|&(at, enter)| enter && at >= since)
    }

    fn cert(&self, session: u32) -> Option<&str> {
        self.state.users.get(&session)?.cert_hash.as_deref()
    }

    fn own_cert(&self) -> Option<&str> {
        self.cert(self.state.session?)
    }

    /// Answers a hash request the requester may read: sends the hash list and keeps the
    /// messages for the requester's `get`.
    #[allow(clippy::too_many_arguments)]
    fn serve_hashes(
        &mut self,
        sender: u32,
        req: u32,
        channel: u32,
        key: &str,
        from: i64,
        to: i64,
        proven: bool,
        now: i64,
    ) {
        let limit = u32::try_from(MAX_MESSAGES).unwrap_or(u32::MAX);
        let messages: Vec<Record> = match self.store.messages_between(key, from, to, limit) {
            Ok(rows) => rows
                .into_iter()
                .filter(|m| m.body.len() <= MAX_BODY)
                .collect(),
            Err(error) => {
                tracing::warn!(%error, "history: reading messages failed");
                self.outbox.push(vec![sender], &Packet::Deny { req });
                return;
            }
        };
        let hashes: Vec<Hash> = messages.iter().map(|m| content_hash(&content(m))).collect();
        tracing::debug!(count = hashes.len(), "history: sending a hash list");
        for packet in wire::chunk_hashes(req, &hashes) {
            self.outbox.push(vec![sender], &packet);
        }
        self.serves.push(Serve {
            requester: sender,
            req,
            channel,
            proven,
            created: now,
            messages,
        });
    }

    fn answer_fetch(&mut self, sender: u32, req: u32, wanted: &[u8], now: i64) {
        if !self.spend(sender, now) {
            return;
        }
        let Some(at) = self
            .serves
            .iter()
            .position(|s| s.requester == sender && s.req == req)
        else {
            return;
        };
        let serve = self.serves.swap_remove(at);
        // Checked again: the requester may have left a locked channel, or the own password may
        // no longer be valid.
        let still_inside = !channel_locked(&self.state, serve.channel)
            || self
                .peers
                .get(&sender)
                .is_some_and(|p| p.inside == serve.channel);
        let still_entering = !serve.proven
            || self
                .permissions
                .get(&serve.channel)
                .is_some_and(|&(_, enter)| enter);
        if !still_inside || !still_entering {
            self.outbox.push(vec![sender], &Packet::Deny { req });
            return;
        }
        let mut size = 0;
        let mut messages = Vec::new();
        for k in wire::selected(wanted, serve.messages.len()) {
            let m = &serve.messages[k];
            let message = WireMessage {
                ts: m.sent_at,
                n: m.sender_name.clone(),
                h: m.sender_cert.clone(),
                b: m.body.clone(),
            };
            size += wire::encode_messages(std::slice::from_ref(&message)).len();
            if size > MAX_STREAM {
                break;
            }
            messages.push(message);
        }
        tracing::debug!(count = messages.len(), "history: sending messages");
        for packet in wire::chunk_stream(req, &wire::encode_messages(&messages)) {
            self.outbox.push(vec![sender], &packet);
        }
    }
}

fn content(m: &Record) -> Content<'_> {
    Content {
        channel: &m.channel,
        sender_name: &m.sender_name,
        sender_cert_hash: m.sender_cert.as_deref(),
        sent_at: m.sent_at,
        body: &m.body,
    }
}

/// Mumcord's key of a channel: its path below the root joined with `/` (root: empty).
pub fn channel_key(state: &ServerState, id: u32) -> Option<String> {
    let mut path = Vec::new();
    let mut current = state.channels.get(&id)?;
    while let Some(parent) = current.parent {
        path.push(current.name.as_str());
        current = state.channels.get(&parent)?;
    }
    path.reverse();
    Some(path.join("/"))
}

/// Whether `channel` or one of its parents restricts entering (Mumcord #382). The server flags
/// only channels whose own ACL restricts Enter, so a sub-channel inheriting a deny from its
/// parent is found through the parent. Unknown channels count as locked.
pub fn channel_locked(state: &ServerState, channel: u32) -> bool {
    let mut next = Some(channel);
    // Bounded by the channel count, so a malformed tree with a loop cannot hang.
    for _ in 0..=state.channels.len() {
        let Some(id) = next else {
            return false;
        };
        let Some(c) = state.channels.get(&id) else {
            return true;
        };
        if c.is_enter_restricted {
            return true;
        }
        next = c.parent;
    }
    true
}

/// Whether `channel` is `ancestor` or below it.
fn is_within(state: &ServerState, channel: u32, ancestor: u32) -> bool {
    let mut current = Some(channel);
    // Bounded by the channel count, so a malformed tree with a loop cannot hang.
    for _ in 0..=state.channels.len() {
        match current {
            Some(id) if id == ancestor => return true,
            Some(id) => current = state.channels.get(&id).and_then(|c| c.parent),
            None => return false,
        }
    }
    false
}

/// The configured channels that exist in `state` (allow list minus deny list, FR-4.4).
/// Entries that do not resolve are left out; [`unresolved`] names them.
pub fn recorded_channels(config: &HistoryConfig, state: &ServerState) -> Vec<u32> {
    let resolve = |entry: &ChannelRef| match entry {
        ChannelRef::Id(id) => state.channels.contains_key(id).then_some(*id),
        ChannelRef::Name(name) => resolve_channel(state, name).ok(),
    };
    let excluded: HashSet<u32> = config.exclude.iter().filter_map(resolve).collect();
    let mut ids: Vec<u32> = if config.records_all() {
        state.channels.keys().copied().collect()
    } else {
        config.channels.iter().filter_map(resolve).collect()
    };
    ids.retain(|id| !excluded.contains(id));
    ids.sort_unstable();
    ids.dedup();
    ids
}

/// Config entries that name no channel in `state`.
pub fn unresolved<'a>(config: &'a HistoryConfig, state: &ServerState) -> Vec<&'a ChannelRef> {
    config
        .channels
        .iter()
        .chain(&config.exclude)
        .filter(|entry| match entry {
            ChannelRef::Id(id) => !state.channels.contains_key(id),
            ChannelRef::Name(name) => {
                name != super::config::ALL_CHANNELS && resolve_channel(state, name).is_err()
            }
        })
        .collect()
}

/// Whether a body is small enough to record (FR-4.6, FR-7.30): with `record_images` its text
/// without the pictures it can store as references is at most [`MAX_BODY`] and the whole
/// message at most [`MAX_MESSAGE`]; without, the whole body is at most [`MAX_BODY`].
fn recordable(config: &HistoryConfig, body: &str) -> bool {
    if body.len() <= MAX_BODY {
        return true;
    }
    config.record_images
        && body.len() <= MAX_MESSAGE
        && images::to_references(body).0.len() <= MAX_BODY
}

/// The records a text message makes (FR-4.5, FR-4.6): one per recorded channel it reaches
/// that the bot receives live. Private messages and server messages make none.
pub fn records_for(
    config: &HistoryConfig,
    message: &TextMessage,
    state: &ServerState,
    now: i64,
) -> Vec<Record> {
    let target = &message.target;
    if target.channels.is_empty() && target.trees.is_empty() {
        return Vec::new();
    }
    let (Some(actor), Some(own)) = (message.actor, state.own_user()) else {
        return Vec::new();
    };
    let Some(sender) = state.users.get(&actor) else {
        return Vec::new();
    };
    if !recordable(config, &message.message) {
        return Vec::new();
    }
    let live: HashSet<u32> = std::iter::once(own.channel_id)
        .chain(own.listening.iter().copied())
        .collect();
    recorded_channels(config, state)
        .into_iter()
        .filter(|c| live.contains(c))
        .filter(|&c| {
            target.channels.contains(&c) || target.trees.iter().any(|&t| is_within(state, c, t))
        })
        .filter_map(|c| channel_key(state, c))
        .map(|channel| Record {
            channel,
            sender_name: sender.name.clone(),
            sender_cert: sender.cert_hash.clone(),
            sent_at: now,
            body: message.message.clone(),
        })
        .collect()
}
