//! The requester side of Mumcord's history sync: after downtime the bot asks the Mumcord users
//! on the server for the messages of its recorded channels it missed (spec 06), ported from
//! the "Requesting" half of Mumcord's `crates/engine/src/history_sync/core.rs`.
//!
//! **Gap:** per recorded channel the store keeps until when the bot received it live. When the
//! bot receives the channel again after a login, the time in between is the channel's gap
//! ([`open_gap`]). A channel without a stored time has no gap.
//!
//! **Asking:** one channel at a time, in rounds of `areq` to everyone, `hreq` to the largest
//! holders with a certificate and `get` for the hashes not stored yet. Rounds start at least
//! [`ROUND_SPACING_MS`] apart, so nobody's request budget is used up, and an open gap is asked
//! again along [`RETRY_PLAN_MS`].
//!
//! **Trust:** what comes back is second-hand and unsigned. Only answers to an own open request
//! are read, only messages inside the asked gap are stored ([`acceptable`]), and every stored
//! message keeps the holder that supplied it.

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet};

use super::{
    Core, MAX_AGE_MS, MAX_BODY, MAX_STREAM, channel_key, channel_locked, content, recorded_channels,
};
use crate::history::hash::{Content, content_hash, text_key, variants};
use crate::history::proof::{self, Nonce};
use crate::history::store::{Backfilled, Gap, Origin, Record};
use crate::history::wire::{self, Hash, MAX_MESSAGES, Packet, WireMessage};

/// Mumcord's clock tolerance: a gap starts this much before the bot was last live, and equal
/// texts of one sender this close together are one message.
pub const SKEW_MS: i64 = 5000;
/// How long `avail` answers are collected.
const DISCOVER_MS: i64 = 1500;
/// A holder's clock within this of the bot's is left alone: the content hashes already match
/// copies stamped in neighbouring seconds.
const CLOCK_TOLERANCE_MS: i64 = 1000;
/// A holder's clock off by more than this is not used: no message that old is synced, so the
/// clock is broken rather than skewed.
const MAX_CLOCK_OFFSET_MS: i64 = MAX_AGE_MS;
/// A holder that does not continue its hash list within this time is dropped.
const LIST_TIMEOUT_MS: i64 = 15_000;
/// A holder that stops sending messages for this long is dropped.
const FETCH_IDLE_MS: i64 = 30_000;
/// Holders asked for their hash lists.
const MAX_HOLDERS: usize = 3;
/// Rounds of at most [`MAX_MESSAGES`] messages per attempt and channel (FR-6.9).
const MAX_ROUNDS: u32 = 4;
/// Least time between two round starts (FR-6.11): a round costs one person at most four
/// requests, which is what their budget for the bot refills in this time.
pub const ROUND_SPACING_MS: i64 = 20_000;
/// When an open gap is asked for, counted from the moment the bot received the channel again
/// (FR-6.7, FR-6.10). After the last entry the gap is closed.
pub const RETRY_PLAN_MS: [i64; 5] = [
    10_000,
    10 * 60_000,
    60 * 60_000,
    6 * 60 * 60_000,
    24 * 60 * 60_000,
];
/// Longest sender name accepted.
const MAX_NAME: usize = 128;
/// Length of a certificate hash (SHA-1 hex).
const CERT_HASH_LEN: usize = 40;
/// Marks an image the holder sent as a reference (mumcord `histimg`); the bot cannot fetch it.
const IMAGE_ATTRIBUTE: &str = "data-mumcord-image";

/// The requester's state of one connection.
#[derive(Default)]
pub(super) struct Backfill {
    /// The recorded channels the bot receives live in this session.
    live: BTreeMap<u32, Live>,
    job: Option<Job>,
    /// Earliest start of the next round.
    next_round: i64,
    last_req: u32,
    pass: Pass,
}

impl Backfill {
    /// The recorded channels the bot receives live.
    pub(super) fn live_channels(&self) -> impl Iterator<Item = u32> + '_ {
        self.live.keys().copied()
    }
}

struct Live {
    key: String,
    gap: Option<Gap>,
}

/// What the attempts since the last log line did.
#[derive(Default)]
struct Pass {
    channels: u32,
    added: u32,
    dropped: u32,
}

/// One attempt for one channel.
struct Job {
    channel: u32,
    key: String,
    from: i64,
    /// End of the current round's range; moves back with every further round.
    to: i64,
    round: u32,
    added: u32,
    dropped: u32,
    /// A hash list of this round was full, so the holder may have older messages.
    full: bool,
    /// Oldest send time seen in this round.
    oldest: Option<i64>,
    stage: Stage,
}

enum Stage {
    /// Waiting for the next round's start.
    Pause,
    Discover {
        req: u32,
        until: i64,
        /// Session, message count and clock offset (see [`clock_offset`]) of each holder.
        offers: Vec<(u32, u32, i64)>,
    },
    Transfer {
        holders: Vec<Holder>,
        planned: bool,
        known: Known,
    },
}

/// What is already stored, for de-duplication (FR-6.14).
#[derive(Default)]
struct Known {
    /// Send times by hash (all ±1 s variants).
    hashes: HashMap<Hash, i64>,
    /// Send times by [`text_key`], to match copies stamped up to [`SKEW_MS`] apart.
    texts: HashMap<Hash, Vec<i64>>,
}

impl Known {
    fn add(&mut self, content: &Content<'_>) {
        self.add_hashes(content);
        self.texts
            .entry(text_key(content))
            .or_default()
            .push(content.sent_at);
    }

    fn add_hashes(&mut self, content: &Content<'_>) {
        for hash in variants(content) {
            self.hashes.insert(hash, content.sent_at);
        }
    }

    fn contains(&self, hash: &Hash, content: &Content<'_>) -> bool {
        self.hashes.contains_key(hash)
            || self.texts.get(&text_key(content)).is_some_and(|times| {
                times
                    .iter()
                    .any(|t| t.abs_diff(content.sent_at) <= SKEW_MS.unsigned_abs())
            })
    }
}

struct Holder {
    session: u32,
    req: u32,
    /// How far its clock is ahead of the bot's (see [`clock_offset`]).
    offset: i64,
    deadline: i64,
    /// One proof per request: a holder cannot collect more by repeating its challenge.
    proved: bool,
    state: HolderState,
}

enum HolderState {
    Listing {
        hashes: Vec<Hash>,
        next: u16,
    },
    Listed {
        hashes: Vec<Hash>,
    },
    Fetching {
        wanted: HashSet<Hash>,
        stream: Vec<u8>,
        next: u16,
    },
    /// Delivered everything asked for (or had nothing to give).
    Done,
    /// Left, timed out, denied or sent garbage; what it owed is left for the next retry.
    Dropped,
}

impl Backfill {
    /// The open request `req` to `sender`, if any.
    fn holder(&mut self, sender: u32, req: u32) -> Option<&mut Holder> {
        match self.job.as_mut().map(|j| &mut j.stage) {
            Some(Stage::Transfer { holders, .. }) => holders
                .iter_mut()
                .find(|h| h.session == sender && h.req == req),
            _ => None,
        }
    }
}

/// The gap of a channel the bot receives again at `now` (FR-6.4, FR-6.6): from `live_until`
/// minus the clock tolerance, or from the start of a gap that was still `open`, but never
/// further back than `reach_ms`.
pub fn open_gap(live_until: i64, open: Option<Gap>, reach_ms: i64, now: i64) -> Option<Gap> {
    let start = live_until - SKEW_MS;
    let from = open
        .map_or(start, |gap| gap.from.min(start))
        .max(now - reach_ms.min(MAX_AGE_MS));
    (from < now).then_some(Gap {
        from,
        to: now,
        attempts: 0,
    })
}

/// When the attempt after `attempts` earlier ones starts, counted from the gap's end.
fn plan_step(attempts: u32) -> Option<i64> {
    RETRY_PLAN_MS.get(usize::try_from(attempts).ok()?).copied()
}

/// Whether the next attempt of `gap` is due at `now`.
pub fn is_due(gap: &Gap, now: i64) -> bool {
    plan_step(gap.attempts).is_some_and(|after| now >= gap.to + after)
}

/// Whether a holder's message may be stored for the gap `[from, to)` (FR-6.13).
pub fn acceptable(message: &WireMessage, from: i64, to: i64) -> bool {
    let name = &message.n;
    message.ts >= from
        && message.ts < to
        && message.b.len() <= MAX_BODY
        && !message.b.contains(IMAGE_ATTRIBUTE)
        && message.h.as_deref().is_none_or(is_cert_hash)
        && !name.is_empty()
        && name.chars().count() <= MAX_NAME
        && !name.chars().any(char::is_control)
}

fn is_cert_hash(value: &str) -> bool {
    value.len() == CERT_HASH_LEN && value.bytes().all(|b| b.is_ascii_hexdigit())
}

impl Core {
    /// How far back a gap may reach: the retention, at most what holders answer for (FR-7.8:
    /// 7 days also when the retention is longer or unlimited).
    fn reach_ms(&self) -> i64 {
        self.config
            .retention_ms()
            .map_or(MAX_AGE_MS, |keep| keep.min(MAX_AGE_MS))
    }

    /// The server answered a ping at `now`: the bot received its live channels until then
    /// (FR-6.3).
    pub fn alive(&mut self, now: i64) {
        for live in self.backfill.live.values() {
            if let Err(error) = self.store.set_live_until(&live.key, now) {
                tracing::warn!(%error, "history: storing the live time failed");
            }
        }
    }

    /// Drops the stored times and gaps of channels that are no longer recorded.
    pub(super) fn forget_unrecorded(&mut self) {
        let keys: Vec<String> = recorded_channels(&self.config, &self.state)
            .into_iter()
            .filter_map(|c| channel_key(&self.state, c))
            .collect();
        if let Err(error) = self.store.forget_channels_except(&keys) {
            tracing::warn!(%error, "history: cleaning up the channel state failed");
        }
    }

    /// The own user arrived, moved or changed what it listens to: finds the recorded channels
    /// received live from now on and opens their gaps.
    pub(super) fn own_live_changed(&mut self, now: i64) {
        let Some(own) = self.state.own_user() else {
            return;
        };
        let receiving: HashSet<u32> = std::iter::once(own.channel_id)
            .chain(own.listening.iter().copied())
            .collect();
        let live: Vec<u32> = recorded_channels(&self.config, &self.state)
            .into_iter()
            .filter(|c| receiving.contains(c))
            .collect();
        self.backfill.live.retain(|c, _| live.contains(c));
        if self
            .backfill
            .job
            .as_ref()
            .is_some_and(|j| !live.contains(&j.channel))
        {
            self.backfill.job = None;
        }
        for channel in live {
            if !self.backfill.live.contains_key(&channel) {
                self.channel_live(channel, now);
                self.catch_up_channel(channel, now);
            }
        }
    }

    fn channel_live(&mut self, channel: u32, now: i64) {
        let Some(key) = channel_key(&self.state, channel) else {
            return;
        };
        let reach = self.reach_ms();
        let backfill = self.config.backfill;
        let gap = self.store.channel_state(&key).and_then(|stored| {
            // Without a stored time there is nothing to measure a gap from (FR-6.5).
            let gap = stored
                .filter(|_| backfill)
                .and_then(|(live_until, open)| open_gap(live_until, open, reach, now));
            self.store.set_channel_state(&key, now, gap.as_ref())?;
            Ok(gap)
        });
        match gap {
            Ok(gap) => {
                self.backfill.live.insert(channel, Live { key, gap });
            }
            Err(error) => {
                tracing::warn!(%error, "history: reading or storing the channel state failed");
            }
        }
    }

    fn take_req(&mut self) -> u32 {
        self.backfill.last_req = self.backfill.last_req.wrapping_add(1);
        self.backfill.last_req
    }

    /// Timeouts, the next round and the next due channel.
    pub(super) fn backfill_tick(&mut self, now: i64) {
        if !self.config.backfill {
            return;
        }
        let round_due = now >= self.backfill.next_round;
        match self.backfill.job.as_mut().map(|j| &mut j.stage) {
            None if round_due => self.start_due(now),
            Some(Stage::Pause) if round_due => self.start_round(now),
            Some(Stage::Discover { until, .. }) if now >= *until => self.ask_holders(now),
            Some(Stage::Transfer { holders, .. }) => {
                for holder in holders.iter_mut().filter(|h| now >= h.deadline) {
                    // Listed holders wait for the others; nothing more is expected from them.
                    if matches!(
                        holder.state,
                        HolderState::Listing { .. } | HolderState::Fetching { .. }
                    ) {
                        holder.state = HolderState::Dropped;
                    }
                }
                self.advance(now);
            }
            _ => {}
        }
    }

    /// The live channel whose gap is due. A locked channel is only asked for from inside:
    /// holders refuse everyone else (FR-6.19).
    fn next_due(&self, now: i64) -> Option<u32> {
        let inside = self.state.own_user()?.channel_id;
        self.backfill
            .live
            .iter()
            .find(|&(&channel, live)| {
                live.gap.as_ref().is_some_and(|gap| is_due(gap, now))
                    && (channel == inside || !channel_locked(&self.state, channel))
            })
            .map(|(&channel, _)| channel)
    }

    fn start_due(&mut self, now: i64) {
        let floor = now - self.reach_ms();
        for live in self.backfill.live.values_mut() {
            // Nothing that old is asked for or stored (FR-6.17).
            if live.gap.is_some_and(|gap| gap.to <= floor) {
                live.gap = None;
                if let Err(error) = self.store.set_gap(&live.key, None) {
                    tracing::warn!(%error, "history: closing a gap failed");
                }
            }
        }
        let Some(channel) = self.next_due(now) else {
            return;
        };
        let Some((key, gap)) = self
            .backfill
            .live
            .get(&channel)
            .and_then(|live| Some((live.key.clone(), live.gap?)))
        else {
            return;
        };
        self.backfill.job = Some(Job {
            channel,
            key,
            from: gap.from.max(floor),
            to: gap.to,
            round: 0,
            added: 0,
            dropped: 0,
            full: false,
            oldest: None,
            stage: Stage::Pause,
        });
        self.start_round(now);
    }

    /// Asks everyone who has messages of the job's range.
    fn start_round(&mut self, now: i64) {
        self.backfill.next_round = now + ROUND_SPACING_MS;
        let own = self.state.session;
        let mut others: Vec<u32> = self
            .peers
            .keys()
            .copied()
            .filter(|&s| Some(s) != own)
            .collect();
        if others.is_empty() {
            self.finish_attempt(now);
            return;
        }
        others.sort_unstable();
        let req = self.take_req();
        let Some(job) = self.backfill.job.as_mut() else {
            return;
        };
        tracing::debug!(
            receivers = others.len(),
            "history: backfill asks who has messages"
        );
        self.outbox.push(
            others,
            &Packet::AvailabilityRequest {
                req,
                channel: job.channel,
                from: job.from,
                to: job.to,
            },
        );
        job.stage = Stage::Discover {
            req,
            until: now + DISCOVER_MS,
            offers: Vec::new(),
        };
    }

    /// Ends the attempt: the gap stays open for the next step of the retry plan, or is closed
    /// after the last one.
    fn finish_attempt(&mut self, now: i64) {
        let Some(job) = self.backfill.job.take() else {
            return;
        };
        if let Some(live) = self.backfill.live.get_mut(&job.channel)
            && let Some(mut gap) = live.gap
        {
            gap.attempts += 1;
            live.gap = plan_step(gap.attempts).map(|_| gap);
            if let Err(error) = self.store.set_gap(&live.key, live.gap.as_ref()) {
                tracing::warn!(%error, "history: storing a gap failed");
            }
        }
        let pass = &mut self.backfill.pass;
        pass.channels += 1;
        pass.added = pass.added.saturating_add(job.added);
        pass.dropped = pass.dropped.saturating_add(job.dropped);
        if self.next_due(now).is_none() {
            let pass = std::mem::take(&mut self.backfill.pass);
            tracing::info!(
                channels = pass.channels,
                added = pass.added,
                dropped = pass.dropped,
                "history: backfill asked for missed messages"
            );
        }
    }

    /// After the discovery window: asks the largest holders for their hash lists.
    fn ask_holders(&mut self, now: i64) {
        let Some(job) = self.backfill.job.as_ref() else {
            return;
        };
        let Stage::Discover { offers, .. } = &job.stage else {
            return;
        };
        let (channel, from, to) = (job.channel, job.from, job.to);
        // Messages of a holder without a certificate could not be attributed (FR-6.8).
        let mut offers: Vec<(u32, u32, i64)> = offers
            .iter()
            .copied()
            .filter(|&(session, _, _)| self.cert(session).is_some())
            .collect();
        offers.sort_by_key(|&(session, count, _)| (Reverse(count), session));
        offers.truncate(MAX_HOLDERS);
        if offers.is_empty() {
            self.finish_attempt(now);
            return;
        }
        // Corrected times of a skewed holder may fall outside the asked gap.
        let spread = offers
            .iter()
            .map(|&(_, _, offset)| offset.abs())
            .max()
            .unwrap_or(0);
        let known = self.known_messages(&job.key, from, to, spread);
        let mut holders = Vec::new();
        for (session, _, offset) in offers {
            let req = self.take_req();
            self.outbox.push(
                vec![session],
                &Packet::HashRequest {
                    req,
                    channel,
                    from,
                    to,
                },
            );
            holders.push(Holder {
                session,
                req,
                offset,
                deadline: now + LIST_TIMEOUT_MS,
                proved: false,
                state: HolderState::Listing {
                    hashes: Vec::new(),
                    next: 0,
                },
            });
        }
        if let Some(job) = self.backfill.job.as_mut() {
            job.stage = Stage::Transfer {
                holders,
                planned: false,
                known,
            };
        }
    }

    /// The stored messages around `[from, to)`, widened by `spread` for skewed holder clocks.
    fn known_messages(&self, key: &str, from: i64, to: i64, spread: i64) -> Known {
        let margin = SKEW_MS + 1000 + spread;
        let rows = self.store.messages_between(
            key,
            from - margin,
            to.saturating_add(margin),
            self.config.max_messages().unwrap_or(u32::MAX),
        );
        let mut known = Known::default();
        match rows {
            Ok(rows) => rows.iter().for_each(|m| known.add(&content(m))),
            Err(error) => tracing::warn!(%error, "history: reading stored messages failed"),
        }
        known
    }

    /// Plans the fetch once every hash list is in, and ends the round when all holders are
    /// done.
    fn advance(&mut self, now: i64) {
        let Some(job) = self.backfill.job.as_mut() else {
            return;
        };
        let Stage::Transfer {
            holders,
            planned,
            known,
        } = &mut job.stage
        else {
            return;
        };
        let mut fetches = Vec::new();
        if !*planned
            && holders
                .iter()
                .all(|h| !matches!(h.state, HolderState::Listing { .. }))
        {
            *planned = true;
            for holder in holders.iter() {
                if let HolderState::Listed { hashes } = &holder.state {
                    job.full |= hashes.len() >= MAX_MESSAGES;
                    // Messages already here count for where a further round ends.
                    let oldest = hashes.iter().filter_map(|h| known.hashes.get(h)).min();
                    job.oldest = job.oldest.into_iter().chain(oldest.copied()).min();
                }
            }
            fetches = plan_fetch(holders, known, now);
        }
        let done = *planned
            && holders
                .iter()
                .all(|h| matches!(h.state, HolderState::Done | HolderState::Dropped));
        for (holder, packet) in fetches {
            self.outbox.push(vec![holder], &packet);
        }
        if done {
            self.round_done(now);
        }
    }

    /// A full hash list means the holder may have older messages: another round ends where
    /// this one's oldest message was sent (FR-6.9).
    fn round_done(&mut self, now: i64) {
        let Some(job) = self.backfill.job.as_mut() else {
            return;
        };
        let further = job
            .oldest
            .filter(|_| job.full && job.round + 1 < MAX_ROUNDS)
            .filter(|&oldest| oldest > job.from && oldest < job.to);
        match further {
            Some(oldest) => {
                job.round += 1;
                job.to = oldest;
                job.full = false;
                job.oldest = None;
                job.stage = Stage::Pause;
            }
            None => self.finish_attempt(now),
        }
    }

    /// A holder's summary, with its clock `holder_now` if it sends one, received at `now`.
    pub(super) fn on_availability(
        &mut self,
        sender: u32,
        req: u32,
        channel: u32,
        count: u32,
        holder_now: Option<i64>,
        now: i64,
    ) {
        if let Some(Job {
            channel: c,
            stage: Stage::Discover { req: r, offers, .. },
            ..
        }) = self.backfill.job.as_mut()
            && *r == req
            && *c == channel
            && count > 0
            && !offers.iter().any(|&(s, _, _)| s == sender)
        {
            offers.push((sender, count, clock_offset(holder_now, now)));
        }
    }

    pub(super) fn on_hashes(
        &mut self,
        sender: u32,
        req: u32,
        index: u16,
        last: bool,
        hashes: Vec<Hash>,
        now: i64,
    ) {
        if let Some(holder) = self.backfill.holder(sender, req) {
            receive_hashes(holder, index, last, hashes, now);
            self.advance(now);
        }
    }

    pub(super) fn on_part(
        &mut self,
        sender: u32,
        req: u32,
        index: u16,
        last: bool,
        data: Vec<u8>,
        now: i64,
    ) {
        let Some(holder) = self.backfill.holder(sender, req) else {
            return;
        };
        if let Some((wanted, stream)) = receive_part(holder, index, last, data, now) {
            self.deliver(sender, wanted, &stream, now);
        }
        self.advance(now);
    }

    pub(super) fn on_deny(&mut self, sender: u32, req: u32, now: i64) {
        if let Some(holder) = self.backfill.holder(sender, req) {
            holder.state = HolderState::Dropped;
            self.advance(now);
        }
    }

    /// A person left: nothing more comes from them.
    pub(super) fn holder_left(&mut self, session: u32, now: i64) {
        match self.backfill.job.as_mut().map(|j| &mut j.stage) {
            Some(Stage::Discover { offers, .. }) => offers.retain(|&(s, _, _)| s != session),
            Some(Stage::Transfer { holders, .. }) => {
                for holder in holders.iter_mut().filter(|h| h.session == session) {
                    holder.state = HolderState::Dropped;
                }
                self.advance(now);
            }
            _ => {}
        }
    }

    /// A holder asks for the password proof of an own `hreq` (FR-6.20). Proofs go only to
    /// holders inside the channel, so nobody outside it can collect them to guess the password
    /// offline.
    pub(super) fn on_challenge(
        &mut self,
        sender: u32,
        req: u32,
        channel: u32,
        nonce: &Nonce,
        now: i64,
    ) {
        let asked = self.backfill.job.as_ref().map(|j| j.channel) == Some(channel);
        let inside = self.peers.get(&sender).is_some_and(|p| p.inside == channel);
        let macs = match (self.cert(sender), self.own_cert()) {
            (Some(holder), Some(own)) if asked && inside && !self.tokens.is_empty() => {
                Some(proof::prove(&self.tokens, nonce, channel, own, holder))
            }
            _ => None,
        };
        let Some(holder) = self.backfill.holder(sender, req) else {
            return;
        };
        if !matches!(holder.state, HolderState::Listing { .. }) {
            return;
        }
        match macs.filter(|_| !holder.proved) {
            Some(macs) => {
                holder.proved = true;
                self.outbox.push(vec![sender], &Packet::Proof { req, macs });
            }
            None => {
                // No proof to give: do not wait for this holder.
                holder.state = HolderState::Dropped;
                self.advance(now);
            }
        }
    }

    /// Checks, de-duplicates and stores the messages of one holder (FR-6.13 to FR-6.17).
    fn deliver(&mut self, sender: u32, mut wanted: HashSet<Hash>, stream: &[u8], now: i64) {
        let Some(job) = self.backfill.job.as_mut() else {
            return;
        };
        let Stage::Transfer { known, holders, .. } = &mut job.stage else {
            return;
        };
        let offset = holders
            .iter()
            .find(|h| h.session == sender)
            .map_or(0, |h| h.offset);
        let asked = u32::try_from(wanted.len()).unwrap_or(u32::MAX);
        let origin = self.state.users.get(&sender).and_then(|user| {
            Some(Origin {
                name: user.name.clone(),
                cert: user.cert_hash.clone()?,
            })
        });
        let (Some(origin), Ok(messages)) = (origin, wire::decode_messages(stream)) else {
            tracing::debug!("history: backfill answer not usable");
            job.dropped = job.dropped.saturating_add(asked);
            return;
        };
        let surplus = messages.len().saturating_sub(wanted.len());
        job.dropped = job
            .dropped
            .saturating_add(u32::try_from(surplus).unwrap_or(u32::MAX));
        let mut accepted: Vec<(Hash, Record)> = Vec::new();
        // Text keys of this answer join `known` only afterwards: one holder's repeated message
        // ("ok", "ok") is two messages, while another source's copy is a duplicate.
        let mut texts = Vec::new();
        for message in messages.into_iter().take(wanted.len()) {
            let content = Content {
                channel: &job.key,
                sender_name: &message.n,
                sender_cert_hash: message.h.as_deref(),
                sent_at: message.ts,
                body: &message.b,
            };
            let hash = content_hash(&content);
            // Only inside the asked gap, only what this holder was asked for, each hash once.
            if !acceptable(&message, job.from, job.to) || !wanted.remove(&hash) {
                job.dropped = job.dropped.saturating_add(1);
                continue;
            }
            job.oldest = Some(job.oldest.map_or(message.ts, |o| o.min(message.ts)));
            // The holder's hashes use its clock; what is stored uses the bot's.
            let sent_at = message.ts - offset;
            let content = Content { sent_at, ..content };
            if known.contains(&content_hash(&content), &content) {
                continue;
            }
            known.add_hashes(&content);
            texts.push((text_key(&content), sent_at));
            accepted.push((
                hash,
                Record {
                    channel: job.key.clone(),
                    sender_name: message.n,
                    sender_cert: message.h,
                    sent_at,
                    body: message.b,
                },
            ));
        }
        for (key, sent_at) in texts {
            known.texts.entry(key).or_default().push(sent_at);
        }
        accepted.sort_by_key(|(hash, record)| (record.sent_at, *hash));
        for (_, record) in &accepted {
            match self.store.insert_backfilled(record, &origin, now) {
                Ok(Backfilled::Stored) => job.added = job.added.saturating_add(1),
                // Deleted messages never come back (FR-7.64); counted, as dropped ones are.
                Ok(Backfilled::Deleted) => job.dropped = job.dropped.saturating_add(1),
                Ok(Backfilled::Duplicate) => {}
                Err(error) => tracing::warn!(%error, "history: storing a message failed"),
            }
        }
        if !accepted.is_empty()
            && let Some(max) = self.config.max_messages()
            && let Err(error) = self.store.trim_channel(&job.key, max)
        {
            tracing::warn!(%error, "history: trimming a channel failed");
        }
    }
}

/// How far a holder's clock is ahead of the bot's (negative: behind), from the clock
/// `holder_now` it sent with its summary, received at `now`. Includes the summary's way through
/// the server, far below [`SKEW_MS`]. 0 for holders that send no clock, for clocks within
/// [`CLOCK_TOLERANCE_MS`] and for clocks off by more than [`MAX_CLOCK_OFFSET_MS`].
fn clock_offset(holder_now: Option<i64>, now: i64) -> i64 {
    let Some(holder_now) = holder_now else {
        return 0;
    };
    let offset = holder_now.saturating_sub(now);
    if (CLOCK_TOLERANCE_MS + 1..=MAX_CLOCK_OFFSET_MS).contains(&offset.saturating_abs()) {
        offset
    } else {
        0
    }
}

fn receive_hashes(holder: &mut Holder, index: u16, last: bool, chunk: Vec<Hash>, now: i64) {
    let HolderState::Listing { hashes, next } = &mut holder.state else {
        return;
    };
    if index != *next || hashes.len() + chunk.len() > MAX_MESSAGES {
        holder.state = HolderState::Dropped;
        return;
    }
    hashes.extend(chunk);
    *next = next.saturating_add(1);
    holder.deadline = now + LIST_TIMEOUT_MS;
    if last {
        holder.state = HolderState::Listed {
            hashes: std::mem::take(hashes),
        };
    }
}

/// Adds a chunk; returns the wanted hashes and the whole stream once complete.
fn receive_part(
    holder: &mut Holder,
    index: u16,
    last: bool,
    data: Vec<u8>,
    now: i64,
) -> Option<(HashSet<Hash>, Vec<u8>)> {
    let HolderState::Fetching {
        wanted,
        stream,
        next,
    } = &mut holder.state
    else {
        return None;
    };
    if index != *next || stream.len() + data.len() > MAX_STREAM {
        holder.state = HolderState::Dropped;
        return None;
    }
    stream.extend(data);
    *next = next.saturating_add(1);
    holder.deadline = now + FETCH_IDLE_MS;
    if !last {
        return None;
    }
    let complete = (std::mem::take(wanted), std::mem::take(stream));
    holder.state = HolderState::Done;
    Some(complete)
}

/// Assigns every missing hash (newest first, at most [`MAX_MESSAGES`]) to the holder with the
/// fewest assignments among those that have it; returns the `get` packets to send.
fn plan_fetch(holders: &mut [Holder], known: &Known, now: i64) -> Vec<(u32, Packet)> {
    let lists: Vec<Vec<Hash>> = holders
        .iter()
        .map(|h| match &h.state {
            HolderState::Listed { hashes } => hashes.clone(),
            _ => Vec::new(),
        })
        .collect();
    let mut places: HashMap<Hash, Vec<(usize, usize)>> = HashMap::new();
    let mut order: Vec<Hash> = Vec::new();
    let longest = lists.iter().map(Vec::len).max().unwrap_or(0);
    // Interleave the lists from their newest end so the cap keeps the newest messages.
    for back in 0..longest {
        for (h, list) in lists.iter().enumerate() {
            let Some(k) = list.len().checked_sub(back + 1) else {
                continue;
            };
            let found = places.entry(list[k]).or_default();
            if found.is_empty() {
                order.push(list[k]);
            }
            found.push((h, k));
        }
    }
    let mut assigned: Vec<Vec<usize>> = vec![Vec::new(); holders.len()];
    let mut wanted: Vec<HashSet<Hash>> = vec![HashSet::new(); holders.len()];
    for hash in order
        .into_iter()
        .filter(|h| !known.hashes.contains_key(h))
        .take(MAX_MESSAGES)
    {
        let holder = places
            .get(&hash)
            .and_then(|found| found.iter().min_by_key(|(h, _)| assigned[*h].len()));
        if let Some(&(h, k)) = holder {
            assigned[h].push(k);
            wanted[h].insert(hash);
        }
    }
    let mut packets = Vec::new();
    for (h, holder) in holders.iter_mut().enumerate() {
        if !matches!(holder.state, HolderState::Listed { .. }) {
            continue;
        }
        if assigned[h].is_empty() {
            holder.state = HolderState::Done;
            continue;
        }
        packets.push((
            holder.session,
            Packet::Fetch {
                req: holder.req,
                wanted: wire::bitmap(lists[h].len(), assigned[h].iter().copied()),
            },
        ));
        holder.state = HolderState::Fetching {
            wanted: std::mem::take(&mut wanted[h]),
            stream: Vec::new(),
            next: 0,
        };
        holder.deadline = now + FETCH_IDLE_MS;
    }
    packets
}
