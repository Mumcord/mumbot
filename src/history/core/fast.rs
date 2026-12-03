//! The holder side of history sync v2 on the fast link (spec 07, FR-7.20 … FR-7.27, FR-7.40 …
//! FR-7.45), ported from Mumcord's `crates/engine/src/history_sync/core/fast.rs` with the bot's
//! floor (FR-7.3) in place of the client's 7 days. The driver ([`crate::history::link`]) opens
//! nothing and moves the frames; everything that decides what may be read lives here, next to
//! the v1 rules it shares.
//!
//! Every request is checked on its own with the rules of v1 ([`Core::answer_range`]: the
//! requester receives the channel live, only up to when it started to, down to the floor, locked
//! channels only from inside), so a request over the fast link never gets more than over plugin
//! data. The holder keeps no answer between `list` and `get`. It remembers two things: a
//! password proof for 60 s (`get` and `blob` come on their own streams, and a locked channel must
//! not be readable there without the proof `list` asked for), and which pictures a requester was
//! sent, because only those may be fetched with `blob` (Mumcord's grant rule, FR-7.26).

use std::collections::{HashMap, HashSet};

use super::search::SearchJob;
use super::{Core, MAX_BODY, SKEW_MS, channel_locked, content};
use crate::history::hash::content_hash;
use crate::history::images::{self, hex};
use crate::history::proof::{self, Mac, NONCE_TTL_MS, Nonce};
use crate::history::store::Record;
use crate::history::v2::{
    Answer, DenyReason, Dir, Edited, MAX_BLOB, MAX_CHANGES, MAX_FRAME, MAX_HITS, MAX_LIST, Message,
    MessageRef, Request,
};

/// The hello feature of holders and requesters of history sync v2. Mumcord asks a holder over
/// the fast link only when its hello lists this and `p2p`.
pub const HIST2_FEATURE: &str = "hist2";
/// Requests per requester over the fast link: refill per second and burst (FR-7.42).
pub(super) const RATE: f64 = 5.0;
pub(super) const BURST: f64 = 20.0;
/// Open history streams per requester (FR-7.42).
const MAX_STREAMS: usize = 4;
/// How long a password proof covers the `get` and `blob` requests that follow its `list`.
const PROVEN_TTL_MS: i64 = 60_000;
/// How long a requester may fetch the pictures of an answer after it was sent or last used
/// (Mumcord's `GRANT_TTL_MS`).
const GRANT_TTL_MS: i64 = 60 * 60 * 1000;
/// Most picture grants kept per requester; the oldest go first. Bounds the memory one person
/// can make the bot hold (each grant is a few dozen bytes; the pictures stay in the database).
const MAX_GRANTS: usize = 10_000;

/// The answer to one request over the fast link.
#[derive(Debug, PartialEq, Eq)]
pub enum FastReply {
    Refs {
        more: bool,
        floor: Option<i64>,
        refs: Vec<MessageRef>,
    },
    Messages(Vec<Message>),
    Blob(Vec<u8>),
    /// A `hits` or `changes` answer, one frame.
    Answer(Answer),
    /// The requester has to prove a password on the same stream first.
    Challenge(Nonce),
    Deny(DenyReason),
    /// A search to run outside the core; its answer is one frame.
    Search(SearchJob),
}

/// A `list` for a locked channel waiting for the password proof on its stream.
struct Challenge {
    requester: u32,
    stream: u64,
    channel: u32,
    before: i64,
    after: Option<i64>,
    limit: u32,
    dir: Dir,
    nonce: Nonce,
    created: i64,
}

/// A picture `requester` may fetch because it was sent a message containing it; the access
/// rules are checked again on every fetch.
struct Grant {
    channel: u32,
    locked: bool,
    proven: bool,
    used: i64,
}

/// What the holder side remembers between requests.
#[derive(Default)]
pub(super) struct Serving {
    /// Open streams per requester.
    streams: HashMap<u32, HashSet<u64>>,
    challenges: Vec<Challenge>,
    /// Requesters that proved a password for a locked channel, and when.
    proven: HashMap<(u32, u32), i64>,
    grants: HashMap<(u32, [u8; 32]), Grant>,
}

impl Serving {
    /// The requester is now in `inside`: proofs and challenges for other channels end.
    pub(super) fn moved(&mut self, session: u32, inside: u32) {
        self.challenges
            .retain(|c| c.requester != session || c.channel == inside);
        self.proven
            .retain(|&(requester, channel), _| requester != session || channel == inside);
    }

    pub(super) fn left(&mut self, session: u32) {
        self.streams.remove(&session);
        self.challenges.retain(|c| c.requester != session);
        self.proven
            .retain(|&(requester, _), _| requester != session);
        self.grants
            .retain(|&(requester, _), _| requester != session);
    }

    pub(super) fn expire(&mut self, now: i64) {
        self.challenges
            .retain(|c| now.saturating_sub(c.created) <= NONCE_TTL_MS);
        self.proven
            .retain(|_, at| now.saturating_sub(*at) < PROVEN_TTL_MS);
        self.grants
            .retain(|_, g| now.saturating_sub(g.used) < GRANT_TTL_MS);
    }
}

impl Core {
    /// The certificate hash of `session` when the bot answers its offer for a fast link
    /// (FR-7.12): a person with a certificate whose hello lists `hist2` and `p2p` and who
    /// receives a recorded channel live. The other conditions (slots, a usable relay) are the
    /// endpoint's.
    pub fn fast_requester_cert(&self, session: u32) -> Option<String> {
        let peer = self.peers.get(&session)?;
        let recorded = super::recorded_channels(&self.config, &self.state);
        let eligible = Some(session) != self.state.session
            && peer.fast_capable
            && peer.live.keys().any(|c| recorded.contains(c));
        eligible.then(|| self.cert(session).map(str::to_owned))?
    }

    /// A requester opened a history stream. Refused while it has too many open or too many
    /// requesters are being served (FR-7.42).
    pub fn fast_opened(&mut self, requester: u32, stream: u64) -> Result<(), DenyReason> {
        let streams = &mut self.fast.streams;
        if !streams.contains_key(&requester)
            && streams.len() >= usize::from(self.config.max_requesters)
        {
            return Err(DenyReason::Busy);
        }
        let open = streams.entry(requester).or_default();
        if open.len() >= MAX_STREAMS {
            return Err(DenyReason::Busy);
        }
        open.insert(stream);
        Ok(())
    }

    /// The stream ended, however it did.
    pub fn fast_closed(&mut self, requester: u32, stream: u64) {
        if let Some(open) = self.fast.streams.get_mut(&requester) {
            open.remove(&stream);
            if open.is_empty() {
                self.fast.streams.remove(&requester);
            }
        }
        self.fast
            .challenges
            .retain(|c| c.requester != requester || c.stream != stream);
    }

    /// Answers one request of `requester` on its stream `stream`.
    pub fn fast_serve(
        &mut self,
        requester: u32,
        stream: u64,
        request: &Request,
        now: i64,
    ) -> FastReply {
        if Some(requester) == self.state.session {
            return FastReply::Deny(DenyReason::NotAllowed);
        }
        let Some(peer) = self.peers.get_mut(&requester) else {
            return FastReply::Deny(DenyReason::NotAllowed);
        };
        if !peer.fast_budget.take(now) {
            tracing::debug!("history: fast request budget of a person exhausted");
            return FastReply::Deny(DenyReason::Rate);
        }
        match request {
            Request::List {
                channel,
                before,
                after,
                limit,
                dir,
            } => self.fast_list(
                requester,
                stream,
                Listing {
                    channel: *channel,
                    before: *before,
                    after: *after,
                    limit: *limit,
                    dir: *dir,
                },
                now,
            ),
            Request::Proof { macs } => self.fast_proof(requester, stream, macs, now),
            Request::Get { channel, refs } => self.fast_get(requester, *channel, refs, now),
            Request::Blob {
                channel,
                hash,
                size,
            } => self.fast_blob(requester, *channel, hash, *size, now),
            Request::Search {
                channel,
                query,
                before,
                limit,
            } => {
                let allowed = self
                    .peers
                    .get_mut(&requester)
                    .is_some_and(|p| p.search_budget.take(now));
                if !allowed {
                    return FastReply::Deny(DenyReason::Rate);
                }
                match self.prepare_search(
                    requester,
                    *channel,
                    query,
                    *before,
                    (*limit, MAX_HITS),
                    now,
                ) {
                    Ok(job) => FastReply::Search(job),
                    Err(answer) => FastReply::Answer(answer),
                }
            }
            Request::Changes {
                channel,
                since,
                limit,
            } => {
                let limit = (*limit).min(u32::try_from(MAX_CHANGES).unwrap_or(u32::MAX));
                FastReply::Answer(
                    self.serve_changes(requester, *channel, *since, limit, MAX_FRAME, now),
                )
            }
            Request::Unsupported => FastReply::Deny(DenyReason::Unsupported),
        }
    }

    /// Why `requester` gets nothing from `channel`: a locked channel it only listens to is
    /// named as such, everything else looks the same from outside (FR-7.27).
    pub(super) fn fast_refusal(&self, requester: u32, channel: u32) -> DenyReason {
        let listening_only = self
            .peers
            .get(&requester)
            .is_some_and(|p| p.live.contains_key(&channel) && p.inside != channel);
        if listening_only && channel_locked(&self.state, channel) {
            DenyReason::Locked
        } else {
            DenyReason::NotAllowed
        }
    }

    fn fast_list(&mut self, requester: u32, stream: u64, list: Listing, now: i64) -> FastReply {
        let range = self.answer_range(
            requester,
            list.channel,
            list.after.unwrap_or(0),
            list.before,
            now,
        );
        if range.is_none() {
            return FastReply::Deny(self.fast_refusal(requester, list.channel));
        }
        if !channel_locked(&self.state, list.channel) || self.tokens.is_empty() {
            // Without tokens the bot cannot tell a password channel from one locked by groups:
            // being inside is all it checks, as on the slow path.
            return self.fast_list_refs(requester, &list, now);
        }
        let (Some(_), Some(_), Some(nonce)) =
            (self.cert(requester), self.own_cert(), proof::nonce())
        else {
            return FastReply::Deny(DenyReason::Locked);
        };
        self.queries.push(list.channel);
        self.fast
            .challenges
            .retain(|c| c.requester != requester || c.stream != stream);
        self.fast.challenges.push(Challenge {
            requester,
            stream,
            channel: list.channel,
            before: list.before,
            after: list.after,
            limit: list.limit,
            dir: list.dir,
            nonce,
            created: now,
        });
        FastReply::Challenge(nonce)
    }

    /// The requester's password proof for the challenge on its stream. The nonce is used up by
    /// the first proof, valid or not.
    fn fast_proof(&mut self, requester: u32, stream: u64, macs: &[Mac], now: i64) -> FastReply {
        let Some(at) = self
            .fast
            .challenges
            .iter()
            .position(|c| c.requester == requester && c.stream == stream)
        else {
            return FastReply::Deny(DenyReason::NotAllowed);
        };
        let challenge = self.fast.challenges.swap_remove(at);
        let fresh = now.saturating_sub(challenge.created) <= NONCE_TTL_MS;
        let proven = fresh
            && self.may_enter_since(challenge.channel, challenge.created)
            && match (self.cert(requester), self.own_cert()) {
                (Some(requester_cert), Some(own)) => proof::verify(
                    &self.tokens,
                    macs,
                    &challenge.nonce,
                    challenge.channel,
                    requester_cert,
                    own,
                ),
                _ => false,
            };
        if !proven {
            tracing::debug!("history: password proof not accepted");
            return FastReply::Deny(DenyReason::Locked);
        }
        self.fast.proven.insert((requester, challenge.channel), now);
        let list = Listing {
            channel: challenge.channel,
            before: challenge.before,
            after: challenge.after,
            limit: challenge.limit,
            dir: challenge.dir,
        };
        self.fast_list_refs(requester, &list, now)
    }

    /// Whether `requester` may be sent content of `channel` without a new `list`: an open
    /// channel always, a locked one only while the proof of the `list` before is fresh and the
    /// own Enter permission still holds.
    pub(super) fn fast_proven(&self, requester: u32, channel: u32, now: i64) -> bool {
        if !channel_locked(&self.state, channel) || self.tokens.is_empty() {
            return true;
        }
        let fresh = self
            .fast
            .proven
            .get(&(requester, channel))
            .is_some_and(|at| now.saturating_sub(*at) < PROVEN_TTL_MS);
        fresh
            && self
                .permissions
                .get(&channel)
                .is_some_and(|&(_, enter)| enter)
    }

    pub(super) fn fast_list_refs(&mut self, requester: u32, list: &Listing, now: i64) -> FastReply {
        // Checked again: the proof may have taken a moment.
        let Some((key, from, to)) = self.answer_range(
            requester,
            list.channel,
            list.after.unwrap_or(0),
            list.before,
            now,
        ) else {
            return FastReply::Deny(self.fast_refusal(requester, list.channel));
        };
        let limit = list
            .limit
            .clamp(1, u32::try_from(MAX_LIST).unwrap_or(u32::MAX));
        let newest_first = list.dir == Dir::Back;
        let listed = self
            .store
            .refs_between(&key, (from, to), limit, newest_first, MAX_BODY)
            .and_then(|refs| {
                // Whether the range holds more on the far side of what is listed.
                let rest = match (list.dir, refs.first(), refs.last()) {
                    (Dir::Back, Some(oldest), _) => (from, oldest.1),
                    (Dir::Fwd, _, Some(newest)) => (newest.1.saturating_add(1), to),
                    _ => (from, from),
                };
                let more = self.store.range_summary(&key, rest.0, rest.1)?.count > 0;
                Ok((refs, more))
            });
        let (refs, more) = match listed {
            Ok(listed) => listed,
            Err(error) => {
                tracing::warn!(%error, "history: reading messages failed");
                return FastReply::Deny(DenyReason::Busy);
            }
        };
        tracing::debug!(count = refs.len(), "history: sending a reference list");
        FastReply::Refs {
            more,
            floor: self.config.floor(now),
            refs: refs
                .into_iter()
                .map(|(k, ts)| MessageRef { k, ts })
                .collect(),
        }
    }

    pub(super) fn fast_get(
        &mut self,
        requester: u32,
        channel: u32,
        refs: &[MessageRef],
        now: i64,
    ) -> FastReply {
        if refs.len() > MAX_LIST {
            return FastReply::Deny(DenyReason::TooLarge);
        }
        // Nothing is kept from the `list` before: every rule is applied to this request.
        let Some((key, from, to)) = self.answer_range(requester, channel, 0, i64::MAX, now) else {
            return FastReply::Deny(self.fast_refusal(requester, channel));
        };
        if !self.fast_proven(requester, channel, now) {
            return FastReply::Deny(DenyReason::Locked);
        }
        let locked = channel_locked(&self.state, channel);
        let proven = locked && !self.tokens.is_empty();
        let mut used = HashSet::new();
        let mut messages = Vec::new();
        for reference in refs {
            let lo = reference.ts.saturating_sub(SKEW_MS).max(from);
            let hi = reference.ts.saturating_add(SKEW_MS + 1).min(to);
            if lo >= hi {
                continue;
            }
            let rows = match self.store.messages_by_ref(&key, &reference.k, lo, hi) {
                Ok(rows) => rows,
                Err(error) => {
                    tracing::warn!(%error, "history: reading messages failed");
                    return FastReply::Deny(DenyReason::Busy);
                }
            };
            // Several copies match (the same text twice within seconds): the nearest in time,
            // the older one on a tie, each sent once (FR-7.23).
            let Some(stored) = rows
                .into_iter()
                .filter(|m| !used.contains(&m.id) && m.body.len() <= MAX_BODY)
                .min_by_key(|m| (m.sent_at.abs_diff(reference.ts), m.sent_at))
            else {
                continue;
            };
            used.insert(stored.id);
            let pictures = images::references(&stored.body);
            // With pictures, `k` is the v1 hash of the body as received, which the requester
            // cannot compute without the picture bytes (FR-7.25).
            let k = if pictures.is_empty() {
                None
            } else {
                match self.store.restore(&stored.body) {
                    Ok(body) => Some(hex(&content_hash(&content(&Record {
                        channel: key.clone(),
                        sender_name: stored.sender_name.clone(),
                        sender_cert: stored.sender_cert.clone(),
                        sent_at: stored.sent_at,
                        body,
                    })))),
                    Err(error) => {
                        tracing::warn!(%error, "history: reading pictures failed");
                        return FastReply::Deny(DenyReason::Busy);
                    }
                }
            };
            for picture in pictures {
                self.grant(requester, picture.hash, channel, locked, proven, now);
            }
            messages.push(Message {
                ts: stored.sent_at,
                n: stored.sender_name,
                h: stored.sender_cert,
                b: stored.body,
                k,
                second_hand: stored.backfilled,
                edited: stored.edited.map(|(at, k, rev)| Edited { at, k, rev }),
            });
        }
        tracing::debug!(count = messages.len(), "history: sending messages");
        FastReply::Messages(messages)
    }

    fn grant(
        &mut self,
        requester: u32,
        hash: [u8; 32],
        channel: u32,
        locked: bool,
        proven: bool,
        now: i64,
    ) {
        let held = self
            .fast
            .grants
            .keys()
            .filter(|(r, _)| *r == requester)
            .count();
        if held >= MAX_GRANTS
            && !self.fast.grants.contains_key(&(requester, hash))
            && let Some(oldest) = self
                .fast
                .grants
                .iter()
                .filter(|((r, _), _)| *r == requester)
                .min_by_key(|(_, g)| g.used)
                .map(|(key, _)| *key)
        {
            self.fast.grants.remove(&oldest);
        }
        self.fast.grants.insert(
            (requester, hash),
            Grant {
                channel,
                locked,
                proven,
                used: now,
            },
        );
    }

    /// One picture of a message sent to `requester` before, by Mumcord's grant rule (FR-7.26):
    /// for one hour after last use, in the channel it was sent for, and only while that
    /// channel may still be read. Everything else is `not-allowed`, so a hash alone gives no
    /// access and the reasons look the same to the requester.
    fn fast_blob(
        &mut self,
        requester: u32,
        channel: u32,
        hash: &[u8; 32],
        size: u32,
        now: i64,
    ) -> FastReply {
        let denied = FastReply::Deny(DenyReason::NotAllowed);
        if usize::try_from(size).map_or(true, |size| size > MAX_BLOB) {
            return FastReply::Deny(DenyReason::TooLarge);
        }
        let Some(grant) = self.fast.grants.get(&(requester, *hash)) else {
            return denied;
        };
        let Some(peer) = self.peers.get(&requester) else {
            return denied;
        };
        let locked = grant.locked || channel_locked(&self.state, grant.channel);
        let allowed = grant.channel == channel
            && now.saturating_sub(grant.used) < GRANT_TTL_MS
            && peer.live.contains_key(&channel)
            && (!locked || peer.inside == channel)
            && (!grant.proven
                || self
                    .permissions
                    .get(&channel)
                    .is_some_and(|&(_, enter)| enter));
        if !allowed {
            return denied;
        }
        match self.store.picture(hash, size) {
            Ok(Some(bytes)) => {
                if let Some(grant) = self.fast.grants.get_mut(&(requester, *hash)) {
                    grant.used = now;
                }
                FastReply::Blob(bytes)
            }
            // Removed by the retention since: the message can no longer be read either.
            Ok(None) => denied,
            Err(error) => {
                tracing::warn!(%error, "history: reading a picture failed");
                FastReply::Deny(DenyReason::Busy)
            }
        }
    }
}

/// The parts of a `list` request, kept with its challenge.
pub(super) struct Listing {
    pub(super) channel: u32,
    pub(super) before: i64,
    pub(super) after: Option<i64>,
    pub(super) limit: u32,
    pub(super) dir: Dir,
}
