//! Reactions (Mumcord spec 27 MB-27.1 … MB-27.7): live reaction notices (`mumcord.react`)
//! verified like a Mumcord client verifies them, stored with the recorded message and served
//! as `react` records in `changes` ([`super::changes`]).
//!
//! A notice never names the reactor: it is always the certificate the server reports for the
//! sender (FR-27.32), so a notice can only add or remove the sender's own reaction. Guests
//! without a certificate are never recorded (MB-27.2), private chats never reach the bot
//! (MB-27.7). Notices count against a per-sender budget and are dropped beyond it (FR-27.46);
//! refusals are counted, never shown, and logs name only the kind of refusal, never an emoji,
//! a reference, a name or a certificate hash (MB-27.8).

use super::Core;
use super::changes::SenderBudgets;
use crate::history::react::{self, Action, Assembled, Assembler};
use crate::history::store::{Reacted, Reaction};
use crate::history::v2::{ChangeRecord, ChangeWhat};

/// Reaction notices per sender: refill per second and burst (FR-27.46).
const REACT_RATE: f64 = 2.0;
const REACT_BURST: f64 = 20.0;

/// What the reaction side remembers.
pub(super) struct Reactions {
    assembler: Assembler,
    budgets: SenderBudgets,
}

impl Default for Reactions {
    fn default() -> Self {
        Self {
            assembler: react::SLICES.assembler(),
            budgets: SenderBudgets::new(REACT_RATE, REACT_BURST),
        }
    }
}

impl Reactions {
    pub(super) fn left(&mut self, session: u32) {
        self.assembler.forget(session);
    }
}

impl Core {
    /// One packet of a reaction notice from `sender`.
    pub(super) fn on_reaction(&mut self, sender: u32, data: &[u8], now: i64) {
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
        let slice = match react::decode_packet(data) {
            Ok(slice) => slice,
            Err(_) => return refused("malformed"),
        };
        // A notice counts once, with its first slice.
        if slice.index == 0 && !self.reactions.budgets.take(&cert, now) {
            self.reactions.assembler.forget(sender);
            return refused("rate");
        }
        let document = match self.reactions.assembler.push(sender, slice) {
            Assembled::Waiting => return,
            Assembled::Refused => return refused("slice"),
            Assembled::Document(document) => document,
        };
        let notice = match react::decode(&document) {
            Ok(notice) => notice,
            Err(_) => return refused("malformed"),
        };
        // Private chats are never recorded.
        let Some(channel) = notice.channel.filter(|key| self.records_key(key)) else {
            return;
        };
        // The reactor's clock says how old the message is; counted back from the bot's own
        // clock, two clocks that disagree still match (FR-27.31).
        let age = notice.now.saturating_sub(notice.message.ts);
        let reaction = Reaction {
            channel,
            key: notice.message.k,
            sent_at: now.saturating_sub(age),
            // A change cannot be newer than the notice that tells of it.
            at: now.saturating_sub(notice.now.saturating_sub(notice.at.min(notice.now))),
            by: cert,
            emoji: notice.emoji,
            on: notice.action == Action::Add,
        };
        self.store_reaction(&reaction);
    }

    /// A `react` record from the change list of the holder with the certificate `holder` for
    /// the channel `key`. Only the reactor's own client is first-hand (FR-27.33); a reaction
    /// passed on by anyone else is used for nothing (MB-27.6). `None` when it is not stored.
    pub(super) fn apply_reaction_record(
        &mut self,
        key: &str,
        holder: &str,
        record: &ChangeRecord,
        now: i64,
    ) -> Option<Reacted> {
        let ChangeWhat::React { emoji, on } = &record.what else {
            return None;
        };
        if !record.by.eq_ignore_ascii_case(holder) {
            return None;
        }
        let reaction = Reaction {
            channel: key.to_owned(),
            key: record.m.k,
            sent_at: record.m.ts,
            // A change cannot be newer than the moment it is read.
            at: record.at.min(now),
            // Stored as the server reports certificates, so a live notice of the same person
            // finds the same reaction.
            by: holder.to_owned(),
            emoji: emoji.clone(),
            on: *on,
        };
        self.store_reaction(&reaction)
    }

    /// Checks the emoji and stores a first-hand reaction.
    fn store_reaction(&mut self, reaction: &Reaction) -> Option<Reacted> {
        if !react::is_emoji(&reaction.emoji) {
            refused("emoji");
            return None;
        }
        match self.store.apply_reaction(reaction) {
            Ok(Reacted::Done) => {
                tracing::debug!("history: reaction stored");
                Some(Reacted::Done)
            }
            Ok(Reacted::Refused(why)) => {
                tracing::debug!(?why, "history: reaction refused");
                Some(Reacted::Refused(why))
            }
            Err(error) => {
                tracing::warn!(%error, "history: storing a reaction failed");
                None
            }
        }
    }
}

fn refused(why: &'static str) {
    tracing::debug!(why, "history: reaction notice refused");
}
