//! Catching up on edits and deletions after downtime (Mumcord spec 21 MB-21.8, FR-21.29): the
//! change notices sent while the bot was away never reached it, but the Mumcord clients that
//! witnessed them keep them in their change lists. The bot reads those lists with `changes` on
//! the slow carrier, as a Mumcord requester does (Mumcord `history_sync/changes.rs`).
//!
//! **Whom:** every person with a certificate whose hello lists `hist2`, for each recorded
//! channel both receive live: when the bot starts receiving a channel (after its login, a move
//! or a new listen) and when the person says hello, at most every [`CHANGES_EVERY_MS`] per
//! person and channel. The list is read from the cursor stored for that person's certificate,
//! up to [`MAX_PAGES`] answers in a row.
//!
//! **Trust:** a record whose author (`by`) is the person asked comes from the author's own
//! client and is carried out like a live notice, its age measured at the change (FR-21.17).
//! Every other record is second-hand (FR-21.19): a deletion only hides a message the bot
//! recorded live until its author confirms it or `unconfirmed_deletion_days` pass, an edit
//! never replaces its text, and neither is logged or passed on (FR-21.21). When a deletion
//! hid something, the authors present are asked for their own lists at once.

use std::collections::HashMap;

use super::slow::{DATA_ID as SLOW_ID, SLICES, SLOW_CHANGES};
use super::{Core, channel_key};
use crate::history::msgedit::MAX_REVISION;
use crate::history::store::{Applied, Change, ChangeKind, Origin, Reacted, Trust};
use crate::history::v2::{self, Answer, ChangeRecord, ChangeWhat, DenyReason, Request};

/// Least time between two asks of one person for one channel (Mumcord asks as often).
pub const CHANGES_EVERY_MS: i64 = 10 * 60 * 1000;
/// Answers read in a row from one person for one channel; the rest waits for the next ask.
pub const MAX_PAGES: u32 = 10;
/// How long an answer may take on the slow carrier.
const ANSWER_TIMEOUT_MS: i64 = 60_000;
/// When a person whose request budget for the bot was used up is asked again.
const RETRY_MS: i64 = 30_000;
/// Set in the ids of the own requests. A Mumcord client counts its own request ids up from 1
/// and takes a document as an answer when its sender and id match an open request, so ids
/// from the other half never meet one of its own.
pub const OWN_ID_BIT: u32 = 1 << 31;

/// What the bot asked for and when.
#[derive(Default)]
pub(super) struct Catchup {
    /// When each certificate was last asked for each channel.
    asked: HashMap<(String, u32), i64>,
    /// Own requests waiting for their answer, by session and request id.
    pending: HashMap<(u32, u32), Ask>,
    /// Asks refused for the budget: session, channel and when to ask again.
    retry: Vec<(u32, u32, i64)>,
    last_id: u32,
}

/// One change list being read.
struct Ask {
    channel: u32,
    key: String,
    cert: String,
    /// The person's name, which a copy changed by its second-hand edit is labelled with.
    name: String,
    deadline: i64,
    page: u32,
}

/// What one answer did.
#[derive(Default)]
struct Tally {
    applied: u32,
    hidden: u32,
    refused: u32,
}

impl Catchup {
    /// Whether the slow-carrier document `id` from `session` answers an own request.
    pub(super) fn awaits(&self, session: u32, id: u32) -> bool {
        self.pending.contains_key(&(session, id))
    }

    pub(super) fn left(&mut self, session: u32) {
        self.pending.retain(|(s, _), _| *s != session);
        self.retry.retain(|(s, _, _)| *s != session);
    }
}

impl Core {
    /// The bot receives `channel` live from now on: everyone there who keeps a change list is
    /// asked what changed while the bot was away.
    pub(super) fn catch_up_channel(&mut self, channel: u32, now: i64) {
        let holders: Vec<u32> = self
            .peers
            .iter()
            .filter(|(_, peer)| peer.hist2 && peer.live.contains_key(&channel))
            .map(|(&session, _)| session)
            .collect();
        for holder in holders {
            self.ask_changes(holder, channel, false, now);
        }
    }

    /// `holder` said hello: if it keeps a change list, it is asked for every recorded channel
    /// both receive live.
    pub(super) fn catch_up_holder(&mut self, holder: u32, now: i64) {
        let Some(peer) = self.peers.get(&holder).filter(|peer| peer.hist2) else {
            return;
        };
        let channels: Vec<u32> = self
            .backfill
            .live_channels()
            .filter(|channel| peer.live.contains_key(channel))
            .collect();
        for channel in channels {
            self.ask_changes(holder, channel, false, now);
        }
    }

    /// Answers that did not come in time are given up; refused asks are retried when due.
    pub(super) fn catch_up_tick(&mut self, now: i64) {
        self.catchup.pending.retain(|_, ask| now < ask.deadline);
        let (due, later) = std::mem::take(&mut self.catchup.retry)
            .into_iter()
            .partition(|(_, _, at)| now >= *at);
        self.catchup.retry = later;
        for (holder, channel, _) in due {
            self.ask_changes(holder, channel, true, now);
        }
    }

    /// Asks `holder` for its change list of `channel`, unless it was asked within
    /// [`CHANGES_EVERY_MS`] (`again` overrides that) or is being read already.
    fn ask_changes(&mut self, holder: u32, channel: u32, again: bool, now: i64) {
        if Some(holder) == self.state.session {
            return;
        }
        // Without a certificate nobody can be the author of a record, and the list could be
        // anyone's under that name.
        let (Some(cert), Some(key)) = (
            self.cert(holder).map(str::to_owned),
            channel_key(&self.state, channel),
        ) else {
            return;
        };
        if self
            .catchup
            .pending
            .values()
            .any(|ask| ask.cert == cert && ask.channel == channel)
        {
            return;
        }
        let asked = self.catchup.asked.get(&(cert.clone(), channel));
        if !again && asked.is_some_and(|at| now.saturating_sub(*at) < CHANGES_EVERY_MS) {
            return;
        }
        self.catchup.asked.insert((cert.clone(), channel), now);
        let name = self
            .state
            .users
            .get(&holder)
            .map(|user| user.name.clone())
            .unwrap_or_default();
        let ask = Ask {
            channel,
            key,
            cert,
            name,
            deadline: 0,
            page: 0,
        };
        self.request_changes(holder, ask, now);
    }

    /// Sends the `changes` request of `ask` from the stored cursor.
    fn request_changes(&mut self, holder: u32, mut ask: Ask, now: i64) {
        let since = match self.store.holder_cursor(&ask.cert, &ask.key) {
            Ok(since) => since,
            Err(error) => {
                tracing::warn!(%error, "history: reading a change list cursor failed");
                return;
            }
        };
        self.catchup.last_id = self.catchup.last_id.wrapping_add(1);
        let id = self.catchup.last_id | OWN_ID_BIT;
        let request = Request::Changes {
            channel: ask.channel,
            since,
            limit: SLOW_CHANGES as u32,
        };
        for packet in SLICES.packets(id, &v2::encode_request(&request)) {
            self.outbox.push_data(vec![holder], SLOW_ID, packet);
        }
        ask.deadline = now + ANSWER_TIMEOUT_MS;
        self.catchup.pending.insert((holder, id), ask);
    }

    /// The answer `document` of `holder` to the own request `id`.
    pub(super) fn on_changes_answer(&mut self, holder: u32, id: u32, document: &[u8], now: i64) {
        let Some(ask) = self.catchup.pending.remove(&(holder, id)) else {
            return;
        };
        let (epoch, next, more, records) = match v2::decode_answer(document).map(|f| f.answer) {
            Ok(Answer::Changes {
                epoch,
                next,
                more,
                records,
                ..
            }) => (epoch, next, more, records),
            Ok(Answer::Deny {
                why: DenyReason::Rate,
            }) => {
                self.catchup
                    .retry
                    .push((holder, ask.channel, now + RETRY_MS));
                return;
            }
            Ok(_) => {
                tracing::debug!("history: a holder did not give its change list");
                return;
            }
            Err(error) => {
                tracing::debug!(%error, "history: unusable change list");
                return;
            }
        };
        let origin = Origin {
            name: ask.name.clone(),
            cert: ask.cert.clone(),
        };
        let mut tally = Tally::default();
        for record in &records {
            if matches!(record.what, ChangeWhat::React { .. }) {
                match self.apply_reaction_record(&ask.key, &ask.cert, record, now) {
                    Some(Reacted::Done) => tally.applied += 1,
                    _ => tally.refused += 1,
                }
                continue;
            }
            match self.apply_record(&ask, &origin, record, now) {
                Some(Applied::Done | Applied::NotHeld) => tally.applied += 1,
                Some(Applied::Hidden) => tally.hidden += 1,
                Some(Applied::Refused(_)) | None => tally.refused += 1,
            }
        }
        tracing::debug!(
            applied = tally.applied,
            hidden = tally.hidden,
            refused = tally.refused,
            "history: change list read"
        );
        if let Err(error) = self
            .store
            .set_holder_cursor(&ask.cert, &ask.key, (epoch, next), now)
        {
            tracing::warn!(%error, "history: storing a change list cursor failed");
            return;
        }
        let channel = ask.channel;
        if more && ask.page + 1 < MAX_PAGES {
            let ask = Ask {
                page: ask.page + 1,
                ..ask
            };
            self.request_changes(holder, ask, now);
        }
        if tally.hidden > 0 {
            self.ask_authors(channel, now);
        }
    }

    /// Carries out one record of the change list of `ask`; `None` when it cannot be.
    fn apply_record(
        &mut self,
        ask: &Ask,
        holder: &Origin,
        record: &ChangeRecord,
        now: i64,
    ) -> Option<Applied> {
        let kind = match &record.what {
            ChangeWhat::Delete => ChangeKind::Delete,
            // Without its text an edit cannot be carried out.
            ChangeWhat::Edit { body: None } => return None,
            ChangeWhat::Edit { body: Some(body) }
                if body.trim().is_empty() || record.rev > MAX_REVISION =>
            {
                return None;
            }
            ChangeWhat::Edit { body: Some(body) } => ChangeKind::Edit(body.clone()),
            ChangeWhat::React { .. } => return None,
        };
        // A change cannot be newer than the moment it is read.
        let at = record.at.min(now);
        let change = Change {
            channel: ask.key.clone(),
            key: record.m.k,
            sent_at: record.m.ts,
            at,
            by: record.by.clone(),
            rev: record.rev,
            quote_keys: record.qk.clone(),
            kind,
        };
        let applied = if record.by.eq_ignore_ascii_case(&ask.cert) {
            // The author's own client: measured at the change, an edit made within 24 hours
            // counts however late it arrives.
            self.store.apply_change(&change, Trust::Author, at)
        } else {
            self.store
                .apply_change(&change, Trust::SecondHand(holder), now)
        };
        applied
            .inspect_err(|error| tracing::warn!(%error, "history: carrying out a change failed"))
            .ok()
    }

    /// Asks the authors present whose messages in `channel` a passed-on deletion hid for their
    /// own change lists, so a deletion they made erases the text now (FR-21.29).
    fn ask_authors(&mut self, channel: u32, now: i64) {
        let Some(key) = channel_key(&self.state, channel) else {
            return;
        };
        let authors = match self.store.hidden_authors(&key) {
            Ok(authors) => authors,
            Err(error) => {
                tracing::warn!(%error, "history: reading hidden messages failed");
                return;
            }
        };
        let present: Vec<u32> = self
            .peers
            .iter()
            .filter(|&(&session, peer)| {
                peer.hist2
                    && self
                        .cert(session)
                        .is_some_and(|cert| authors.iter().any(|a| a.eq_ignore_ascii_case(cert)))
            })
            .map(|(&session, _)| session)
            .collect();
        for author in present {
            self.ask_changes(author, channel, true, now);
        }
    }
}
