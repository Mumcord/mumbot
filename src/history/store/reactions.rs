//! Reactions to recorded messages (Mumcord spec 27 MB-27.3 … MB-27.5): first-hand reactions
//! only, one row per message, reactor and emoji, keyed by the message's reference as
//! originally sent (FR-27.30) so an edit keeps them. Every row is also the reaction's record in
//! the change log: its `seq` comes from the counter edits and deletions use, and a newer state
//! takes a new one. [`Store::apply_reaction`] is the only way a reaction is stored.

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};

use super::Store;
use super::changes::{Key, next_seq, tombstoned};
use crate::history::core::SKEW_MS;

/// Different emoji on one message at most (FR-27.43).
pub const MAX_EMOJI_PER_MESSAGE: i64 = 20;
/// Different emoji of one person on one message at most (FR-27.44).
pub const MAX_EMOJI_PER_PERSON: i64 = 10;
/// A removed reaction, and an added one whose message never arrives, is kept this long after
/// its change (FR-27.53, section 7 of spec 27).
pub const REACTION_KEEP_MS: i64 = 90 * 24 * 60 * 60 * 1000;

/// A first-hand reaction to store: from a live notice the bot verified, or from the change
/// list of the reactor's own client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reaction {
    pub channel: String,
    /// The message as originally sent: its reference key and the send time by the bot's clock.
    pub key: Key,
    pub sent_at: i64,
    /// When the reaction was added or removed.
    pub at: i64,
    /// The reactor's certificate hash; guests without one are never stored (FR-27.35).
    pub by: String,
    /// One fully-qualified emoji, checked by the caller.
    pub emoji: String,
    /// Added (`true`) or removed.
    pub on: bool,
}

/// Why a reaction was not stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReactionRefusal {
    /// The message is deleted (FR-27.50).
    Deleted,
    /// It would be the 21st different emoji on the message (FR-27.43).
    MessageFull,
    /// It would be the 11th different emoji of this person on the message (FR-27.44).
    PersonFull,
    /// The stored state is as new or newer (FR-27.36: the later `at` wins, on a tie "removed").
    Stale,
}

/// What [`Store::apply_reaction`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reacted {
    /// Stored and written to the change log.
    Done,
    Refused(ReactionRefusal),
}

/// The stored state of one reaction.
struct Held {
    seq: i64,
    sent_at: i64,
    on: bool,
    at: i64,
}

impl Store {
    /// Stores `reaction` in one transaction: checks that its message is not deleted, the
    /// order of changes and the limits, and gives it the next sequence number of the change
    /// log. A removal is kept too, so an older addition that arrives later cannot bring the
    /// reaction back. A reaction whose message is not here yet is kept for when it arrives.
    pub fn apply_reaction(&self, reaction: &Reaction) -> Result<Reacted> {
        let tx = self.conn.unchecked_transaction()?;
        let reacted = apply(&tx, reaction)?;
        tx.commit()?;
        Ok(reacted)
    }

    /// Prunes reactions (FR-27.53): removed states 90 days after their change; added ones
    /// together with their message, that is once it is older than the retention
    /// (`retention_before`) or older than every message the channel still keeps, and 90 days
    /// after their change if their message never arrived.
    pub(super) fn prune_reactions(&self, now: i64, retention_before: Option<i64>) -> Result<usize> {
        let mut removed = self.conn.execute(
            "DELETE FROM reaction WHERE added = 0 AND at < ?1",
            [now - REACTION_KEEP_MS],
        )?;
        if let Some(before) = retention_before {
            removed += self
                .conn
                .execute("DELETE FROM reaction WHERE sent_at < ?1", [before])?;
        }
        removed += self.conn.execute(
            "DELETE FROM reaction WHERE NOT EXISTS (
                 SELECT 1 FROM message m
                 WHERE m.channel = reaction.channel
                   AND COALESCE(m.orig_ref_key, m.ref_key) = reaction.ref_key
                   AND m.sent_at BETWEEN reaction.sent_at - ?2 AND reaction.sent_at + ?2)
             AND (at < ?1 OR sent_at < (
                 SELECT MIN(sent_at) - ?2 FROM message m WHERE m.channel = reaction.channel))",
            params![now - REACTION_KEEP_MS, SKEW_MS],
        )?;
        Ok(removed)
    }
}

fn apply(conn: &Connection, reaction: &Reaction) -> Result<Reacted> {
    let Reaction {
        channel,
        key,
        emoji,
        by,
        ..
    } = reaction;
    if tombstoned(conn, channel, key, reaction.sent_at)? {
        return Ok(Reacted::Refused(ReactionRefusal::Deleted));
    }
    let held = held(conn, reaction)?;
    if let Some(held) = &held {
        let newer = reaction.at > held.at || (reaction.at == held.at && held.on && !reaction.on);
        if !newer {
            return Ok(Reacted::Refused(ReactionRefusal::Stale));
        }
    }
    // The copy the bot holds gives the send time; otherwise the reaction keeps its own until
    // the message arrives.
    let sent_at = match &held {
        Some(held) => held.sent_at,
        None => message_time(conn, reaction)?.unwrap_or(reaction.sent_at),
    };
    let new = reaction.on && !held.as_ref().is_some_and(|held| held.on);
    if new {
        let (on_message, has_emoji, of_person): (i64, bool, i64) = conn.query_row(
            "SELECT COUNT(DISTINCT emoji), COALESCE(MAX(emoji = ?5), 0),
                    COUNT(DISTINCT CASE WHEN reactor = ?6 THEN emoji END)
             FROM reaction
             WHERE channel = ?1 AND ref_key = ?2 AND added = 1
               AND sent_at BETWEEN ?3 - ?4 AND ?3 + ?4",
            params![channel, key.as_slice(), sent_at, SKEW_MS, emoji, by],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        if !has_emoji && on_message >= MAX_EMOJI_PER_MESSAGE {
            return Ok(Reacted::Refused(ReactionRefusal::MessageFull));
        }
        if of_person >= MAX_EMOJI_PER_PERSON {
            return Ok(Reacted::Refused(ReactionRefusal::PersonFull));
        }
    }
    let seq = next_seq(conn)?;
    match held {
        Some(held) => conn.execute(
            "UPDATE reaction SET seq = ?2, added = ?3, at = ?4 WHERE seq = ?1",
            params![held.seq, seq, reaction.on, reaction.at],
        )?,
        None => conn.execute(
            "INSERT INTO reaction (seq, channel, ref_key, sent_at, reactor, emoji, added, at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                seq,
                channel,
                key.as_slice(),
                sent_at,
                by,
                emoji,
                reaction.on,
                reaction.at
            ],
        )?,
    };
    Ok(Reacted::Done)
}

/// The stored state of the same reactor's same emoji on the same message, nearest in time.
fn held(conn: &Connection, reaction: &Reaction) -> Result<Option<Held>> {
    Ok(conn
        .query_row(
            "SELECT seq, sent_at, added, at FROM reaction
             WHERE channel = ?1 AND ref_key = ?2 AND reactor = ?3 AND emoji = ?4
               AND sent_at BETWEEN ?5 - ?6 AND ?5 + ?6
             ORDER BY abs(sent_at - ?5), sent_at LIMIT 1",
            params![
                reaction.channel,
                reaction.key.as_slice(),
                reaction.by,
                reaction.emoji,
                reaction.sent_at,
                SKEW_MS
            ],
            |row| {
                Ok(Held {
                    seq: row.get(0)?,
                    sent_at: row.get(1)?,
                    on: row.get(2)?,
                    at: row.get(3)?,
                })
            },
        )
        .optional()?)
}

/// The send time of the stored message the reaction names, matched as an edit is: by the
/// reference key as originally sent, the nearest copy within [`SKEW_MS`].
fn message_time(conn: &Connection, reaction: &Reaction) -> Result<Option<i64>> {
    Ok(conn
        .query_row(
            "SELECT sent_at FROM message
             WHERE channel = ?1 AND COALESCE(orig_ref_key, ref_key) = ?2
               AND sent_at BETWEEN ?3 - ?4 AND ?3 + ?4
             ORDER BY abs(sent_at - ?3), sent_at, id LIMIT 1",
            params![
                reaction.channel,
                reaction.key.as_slice(),
                reaction.sent_at,
                SKEW_MS
            ],
            |row| row.get(0),
        )
        .optional()?)
}

/// Erases the reactions of a message the author deleted, and with them their log records
/// (FR-27.49, MB-27.4).
pub(super) fn erase(conn: &Connection, channel: &str, key: &Key, sent_at: i64) -> Result<()> {
    conn.execute(
        "DELETE FROM reaction WHERE channel = ?1 AND ref_key = ?2
           AND sent_at BETWEEN ?3 - ?4 AND ?3 + ?4",
        params![channel, key.as_slice(), sent_at, SKEW_MS],
    )?;
    Ok(())
}
