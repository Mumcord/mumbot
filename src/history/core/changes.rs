//! Edits and deletions (spec 07 FR-7.60 … FR-7.67, Mumcord spec 21 MB-21.1 … MB-21.6, MB-21.9):
//! live change notices (`mumcord.msgedit`) verified like a Mumcord client verifies them, and
//! the bot's change log served with `changes` on both carriers, as Mumcord's
//! `history_sync/core/changes.rs` serves its own.
//!
//! A notice is carried out only when the certificate the server reports for its sender is the
//! one the message was recorded with (FR-21.17). Guests without a certificate cannot be told
//! apart from someone who took their name, so their notices are not carried out (FR-21.22).
//! Notices count against a per-sender budget and are dropped beyond it (FR-21.26); refusals
//! are counted, never shown, and logs name only the kind of refusal (FR-21.46).

use std::collections::HashMap;

use super::{Bucket, Core, channel_key, recorded_channels};
use crate::history::msgedit::{self, Assembled, Assembler, Change as Notice, MAX_REVISION};
use crate::history::store::{Applied, Change, ChangeKind, Trust};
use crate::history::v2::{
    Answer, ChangeRecord, ChangeWhat, DenyReason, MAX_QUOTE_KEYS, MessageRef,
};

/// Notices per sender: refill per second and burst (FR-21.26).
const NOTICE_RATE: f64 = 0.5;
const NOTICE_BURST: f64 = 10.0;

/// What the notice side remembers.
pub(super) struct Notices {
    assembler: Assembler,
    budgets: HashMap<String, Bucket>,
}

impl Default for Notices {
    fn default() -> Self {
        Self {
            assembler: msgedit::SLICES.assembler(),
            budgets: HashMap::new(),
        }
    }
}

impl Notices {
    pub(super) fn left(&mut self, session: u32) {
        self.assembler.forget(session);
    }
}

impl Core {
    /// One packet of a change notice from `sender`.
    pub(super) fn on_notice(&mut self, sender: u32, data: &[u8], now: i64) {
        if Some(sender) == self.state.session {
            return;
        }
        let Some(cert) = self
            .state
            .users
            .get(&sender)
            .and_then(|user| user.cert_hash.clone())
        else {
            return refused("no certificate");
        };
        let slice = match msgedit::decode_packet(data) {
            Ok(slice) => slice,
            Err(_) => return refused("malformed"),
        };
        // A notice counts once, with its first slice.
        if slice.index == 0
            && !self
                .notices
                .budgets
                .entry(cert.clone())
                .or_insert_with(|| Bucket::new(NOTICE_RATE, NOTICE_BURST, now))
                .take(now)
        {
            self.notices.assembler.forget(sender);
            return refused("rate");
        }
        let document = match self.notices.assembler.push(sender, slice) {
            Assembled::Waiting => return,
            Assembled::Refused => return refused("slice"),
            Assembled::Document(document) => document,
        };
        let notice = match msgedit::decode(&document) {
            Ok(notice) => notice,
            Err(_) => return refused("malformed"),
        };
        // Private chats are never recorded.
        let Some(channel) = notice.channel.filter(|key| self.records_key(key)) else {
            return;
        };
        let edit = matches!(notice.change, Notice::Edit { .. });
        if notice.rev == 0 || (edit && notice.rev > MAX_REVISION) {
            return refused("revision");
        }
        let kind = match notice.change {
            Notice::Edit { body } if body.trim().is_empty() => return refused("body"),
            Notice::Edit { body } => ChangeKind::Edit(body),
            Notice::Delete => ChangeKind::Delete,
        };
        // The author's clock says how old the message is; counted back from the bot's own
        // clock, two clocks that disagree still match (FR-21.13).
        let age = notice.now.saturating_sub(notice.message.ts);
        let change = Change {
            channel,
            key: notice.message.k,
            sent_at: now.saturating_sub(age),
            // A change cannot be newer than the notice that tells of it.
            at: now.saturating_sub(notice.now.saturating_sub(notice.at.min(notice.now))),
            by: cert,
            rev: notice.rev,
            quote_keys: notice.quote_keys,
            kind,
        };
        match self.store.apply_change(&change, Trust::Author, now) {
            Ok(Applied::Done | Applied::NotHeld | Applied::Hidden) => {
                tracing::debug!("history: change notice carried out");
            }
            Ok(Applied::Refused(why)) => {
                tracing::debug!(?why, "history: change notice refused");
            }
            Err(error) => tracing::warn!(%error, "history: carrying out a change failed"),
        }
    }

    /// Whether `key` is the key of a channel the bot records.
    fn records_key(&self, key: &str) -> bool {
        recorded_channels(&self.config, &self.state)
            .into_iter()
            .any(|id| channel_key(&self.state, id).as_deref() == Some(key))
    }

    /// The answer to a `changes` request of `requester` for `channel`, within `budget` bytes
    /// of the encoded answer. Who may ask follows the rules of `list`; deletion records carry
    /// no text and are listed whatever the read-back limit, edit records outside it without
    /// their body (MB-21.9).
    pub(super) fn serve_changes(
        &mut self,
        requester: u32,
        channel: u32,
        since: Option<(u64, u64)>,
        limit: u32,
        budget: usize,
        now: i64,
    ) -> Answer {
        let Some((key, from, to)) = self.answer_range(requester, channel, 0, i64::MAX, now) else {
            return Answer::Deny {
                why: self.fast_refusal(requester, channel),
            };
        };
        // A locked channel needs the password proof of a `list` moments before; a request for
        // changes alone never opens it.
        if !self.fast_proven(requester, channel, now) {
            return Answer::Deny {
                why: DenyReason::Locked,
            };
        }
        let listed = self.store.epoch().and_then(|epoch| {
            let known = since.filter(|(e, _)| *e == epoch);
            let start = known.map_or(1, |(_, seq)| seq.max(1));
            self.store
                .changes_from(&key, start, limit.max(1))
                .map(|(records, more)| {
                    (
                        epoch,
                        start,
                        since.is_some() && known.is_none(),
                        records,
                        more,
                    )
                })
        });
        let (epoch, start, reset, mut records, mut more) = match listed {
            Ok(listed) => listed,
            Err(error) => {
                tracing::warn!(%error, "history: reading the change log failed");
                return Answer::Deny {
                    why: DenyReason::Busy,
                };
            }
        };
        // Every byte of a body may be escaped once; the rest of a record is small.
        let mut used = 256;
        let fits = records
            .iter()
            .take_while(|r| {
                used += 512 + r.body.as_ref().map_or(0, |b| 2 * b.len());
                used <= budget
            })
            .count();
        if fits < records.len() {
            records.truncate(fits);
            more = true;
        }
        let next = records.last().map_or(start, |r| r.seq + 1);
        tracing::debug!(count = records.len(), "history: sending changes");
        Answer::Changes {
            epoch,
            next,
            more,
            reset,
            records: records
                .into_iter()
                .map(|r| ChangeRecord {
                    q: r.seq,
                    what: match r.body {
                        Some(body) => ChangeWhat::Edit {
                            body: (r.sent_at >= from && r.sent_at < to).then_some(body),
                        },
                        None => ChangeWhat::Delete,
                    },
                    m: MessageRef {
                        k: r.key,
                        ts: r.sent_at,
                    },
                    at: r.at,
                    by: r.by,
                    rev: r.rev.max(1),
                    qk: r.quote_keys.into_iter().take(MAX_QUOTE_KEYS).collect(),
                })
                .collect(),
        }
    }
}

fn refused(why: &'static str) {
    tracing::debug!(why, "history: change notice refused");
}
