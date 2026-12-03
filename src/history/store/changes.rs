//! Edited and deleted messages (spec 07 FR-7.60 … FR-7.67, Mumcord spec 21 MB-21.3 …
//! MB-21.8): the change log the bot serves with `changes`, deletion markers that keep a deleted
//! message from coming back, and messages hidden by a second-hand deletion until the author
//! confirms it. [`Store::apply_change`] is the only way a change is carried out.
//!
//! A message is matched as Mumcord matches it: same channel, the reference key of its text as
//! originally sent (`orig_ref_key` after an edit, else `ref_key`), send times at most
//! [`SKEW_MS`] apart, the nearest copy, the older one on a tie.

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};

use super::Store;
use crate::history::core::SKEW_MS;
use crate::history::hash::{Content, REF_KEY_LEN, ref_key};
use crate::history::images;

type Key = [u8; REF_KEY_LEN];

/// How long an edit is accepted after the message was sent: 24 hours plus 5 minutes of
/// tolerance for clocks (Mumcord FR-21.3, FR-21.18).
pub const EDIT_LIMIT_MS: i64 = (24 * 60 + 5) * 60 * 1000;
/// Change records are kept at least this long after the change (MB-21.5).
pub const CHANGE_LOG_KEEP_MS: i64 = 90 * 24 * 60 * 60 * 1000;

/// What a change does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChangeKind {
    /// The new body, pictures in reference form.
    Edit(String),
    Delete,
}

/// A change to carry out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub channel: String,
    /// The message as originally sent: its reference key and the send time by the bot's clock.
    pub key: Key,
    pub sent_at: i64,
    pub at: i64,
    /// The author's certificate hash.
    pub by: String,
    pub rev: u32,
    pub quote_keys: Vec<Key>,
    pub kind: ChangeKind,
}

/// Where a change comes from (Mumcord FR-21.17, FR-21.19).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trust {
    /// From the author: a live notice the bot verified, or a record whose holder is the author.
    Author,
    /// From someone else: never logged or passed on (FR-21.21).
    SecondHand,
}

/// Why a change was not carried out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// The message here was written with another certificate.
    NotAuthor,
    /// The message is deleted; a deletion is final.
    Deleted,
    /// An edit later than [`EDIT_LIMIT_MS`] after sending.
    TooOld,
    /// The revision is not newer than the one applied.
    StaleRevision,
    /// The edit adds or removes pictures, or leaves no text.
    Body,
    /// A second-hand edit: never replaces what the bot holds (MB-21.8).
    SecondHand,
}

/// What [`Store::apply_change`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Applied {
    /// Carried out on a stored message.
    Done,
    /// The message is not here: a deletion leaves its marker, an edit waits in the change log
    /// for the original to arrive (FR-21.16); a second-hand change leaves nothing.
    NotHeld,
    /// A second-hand deletion hid a message recorded live until the author confirms it.
    Hidden,
    Refused(Refusal),
}

/// One record of the change log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoggedChange {
    pub seq: u64,
    /// The newest body of an edit; `None` for a deletion.
    pub body: Option<String>,
    pub key: Key,
    pub sent_at: i64,
    pub at: i64,
    pub by: String,
    pub rev: u32,
    pub quote_keys: Vec<Key>,
}

/// An edit in the change log for a message not stored yet.
pub(super) struct LoggedEdit {
    pub body: String,
    pub at: i64,
    pub rev: u32,
}

/// The stored message a change means.
struct Target {
    id: i64,
    sender_name: String,
    sender_cert: Option<String>,
    sent_at: i64,
    body: String,
    rev: u32,
    backfilled: bool,
    original: Key,
}

fn key16(blob: Vec<u8>) -> rusqlite::Result<Key> {
    blob.try_into().map_err(|_| {
        rusqlite::Error::FromSqlConversionFailure(
            0,
            rusqlite::types::Type::Blob,
            "reference key of the wrong length".into(),
        )
    })
}

fn quote_blob(keys: &[Key]) -> Option<Vec<u8>> {
    (!keys.is_empty()).then(|| keys.concat())
}

fn quote_keys(blob: Option<Vec<u8>>) -> Vec<Key> {
    blob.map(|b| b.as_chunks::<REF_KEY_LEN>().0.to_vec())
        .unwrap_or_default()
}

/// Whether a deletion marker covers the message `key` sent at `sent_at` in `channel`.
pub(super) fn tombstoned(
    conn: &Connection,
    channel: &str,
    key: &Key,
    sent_at: i64,
) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM tombstone
             WHERE channel = ?1 AND ref_key = ?2 AND sent_at BETWEEN ?3 - ?4 AND ?3 + ?4)",
        params![channel, key.as_slice(), sent_at, SKEW_MS],
        |row| row.get(0),
    )?)
}

/// Whether an edited message whose original had the key `key` is stored.
pub(super) fn held_edited(
    conn: &Connection,
    channel: &str,
    key: &Key,
    sent_at: i64,
) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM message
             WHERE channel = ?1 AND orig_ref_key = ?2 AND sent_at BETWEEN ?3 - ?4 AND ?3 + ?4)",
        params![channel, key.as_slice(), sent_at, SKEW_MS],
        |row| row.get(0),
    )?)
}

/// The logged edit of the message `key` by `author`, nearest in time.
pub(super) fn logged_edit(
    conn: &Connection,
    channel: &str,
    key: &Key,
    sent_at: i64,
    author: Option<&str>,
) -> Result<Option<LoggedEdit>> {
    let Some(author) = author else {
        return Ok(None);
    };
    Ok(conn
        .query_row(
            "SELECT body, at, rev FROM change
             WHERE channel = ?1 AND kind = 'edit' AND ref_key = ?2 AND by_cert = ?5
               AND body IS NOT NULL AND sent_at BETWEEN ?3 - ?4 AND ?3 + ?4
             ORDER BY abs(sent_at - ?3), sent_at LIMIT 1",
            params![channel, key.as_slice(), sent_at, SKEW_MS, author],
            |row| {
                Ok(LoggedEdit {
                    body: row.get(0)?,
                    at: row.get(1)?,
                    rev: row.get(2)?,
                })
            },
        )
        .optional()?)
}

impl Store {
    /// The epoch of the change log (FR-7.60, FR-7.67).
    pub fn epoch(&self) -> Result<u64> {
        let epoch: i64 = self
            .conn
            .query_row("SELECT epoch FROM meta", [], |row| row.get(0))?;
        Ok(epoch.unsigned_abs())
    }

    /// Up to `limit` records of the change log of `channel` from sequence number `from` on,
    /// oldest first, and whether more follow.
    pub fn changes_from(
        &self,
        channel: &str,
        from: u64,
        limit: u32,
    ) -> Result<(Vec<LoggedChange>, bool)> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT seq, body, ref_key, sent_at, at, by_cert, rev, quote_keys FROM change
             WHERE channel = ?1 AND seq >= ?2 ORDER BY seq LIMIT ?3",
        )?;
        let from = i64::try_from(from).unwrap_or(i64::MAX);
        let mut rows = stmt
            .query_map(params![channel, from, i64::from(limit) + 1], |row| {
                Ok(LoggedChange {
                    seq: row.get::<_, i64>(0)?.unsigned_abs(),
                    body: row.get(1)?,
                    key: key16(row.get(2)?)?,
                    sent_at: row.get(3)?,
                    at: row.get(4)?,
                    by: row.get(5)?,
                    rev: row.get(6)?,
                    quote_keys: quote_keys(row.get(7)?),
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let more = rows.len() > limit as usize;
        rows.truncate(limit as usize);
        Ok((rows, more))
    }

    /// Carries out `change` in one transaction (FR-7.62): the only way a message is edited or
    /// deleted, a deletion marker is stored or a change is logged. Only author changes are
    /// logged; a deletion erases the text, its search entry and (through the retention run)
    /// its unused pictures, and keeps a marker without text or name; an edit keeps no earlier
    /// version.
    pub fn apply_change(&self, change: &Change, trust: Trust, now: i64) -> Result<Applied> {
        let tx = self.conn.unchecked_transaction()?;
        let applied = match (&change.kind, trust) {
            (ChangeKind::Delete, Trust::Author) => self.delete_verified(&tx, change, now)?,
            (ChangeKind::Delete, Trust::SecondHand) => self.delete_second_hand(&tx, change, now)?,
            (ChangeKind::Edit(body), Trust::Author) => {
                self.edit_verified(&tx, change, body, now)?
            }
            (ChangeKind::Edit(_), Trust::SecondHand) => Applied::Refused(Refusal::SecondHand),
        };
        tx.commit()?;
        Ok(applied)
    }

    fn delete_verified(&self, conn: &Connection, change: &Change, now: i64) -> Result<Applied> {
        let target = match find(conn, change)? {
            Found::Mine(target) => Some(target),
            Found::Other => return Ok(Applied::Refused(Refusal::NotAuthor)),
            Found::None => None,
        };
        // The author confirms a deletion someone else passed on: the hidden text goes now.
        let hidden = conn.execute(
            "DELETE FROM hidden_message
             WHERE channel = ?1 AND ref_key = ?2 AND sender_cert = ?3
               AND sent_at BETWEEN ?4 - ?5 AND ?4 + ?5",
            params![
                change.channel,
                change.key.as_slice(),
                change.by,
                change.sent_at,
                SKEW_MS
            ],
        )?;
        let (key, sent_at) = target
            .as_ref()
            .map_or((change.key, change.sent_at), |t| (t.original, t.sent_at));
        if let Some(target) = &target {
            conn.execute("DELETE FROM message WHERE id = ?1", [target.id])?;
        }
        add_tombstone(
            conn,
            &change.channel,
            &key,
            sent_at,
            now,
            &change.quote_keys,
            true,
        )?;
        // The edits of a deleted message go with it: their bodies are its text.
        conn.execute(
            "DELETE FROM change WHERE channel = ?1 AND kind = 'edit' AND ref_key = ?2
               AND sent_at BETWEEN ?3 - ?4 AND ?3 + ?4",
            params![change.channel, key.as_slice(), sent_at, SKEW_MS],
        )?;
        log(conn, change, &key, sent_at, None)?;
        Ok(if target.is_some() || hidden > 0 {
            Applied::Done
        } else {
            Applied::NotHeld
        })
    }

    fn delete_second_hand(&self, conn: &Connection, change: &Change, now: i64) -> Result<Applied> {
        let Found::Mine(target) = find(conn, change)? else {
            add_tombstone(
                conn,
                &change.channel,
                &change.key,
                change.sent_at,
                now,
                &change.quote_keys,
                false,
            )?;
            return Ok(Applied::NotHeld);
        };
        conn.execute("DELETE FROM message WHERE id = ?1", [target.id])?;
        add_tombstone(
            conn,
            &change.channel,
            &target.original,
            target.sent_at,
            now,
            &change.quote_keys,
            false,
        )?;
        // Hearsay may replace hearsay: a copy that came by backfill is erased at once; one the
        // bot recorded itself is only hidden until the author confirms (FR-21.19, MB-21.8).
        if target.backfilled {
            return Ok(Applied::Done);
        }
        conn.execute(
            "INSERT INTO hidden_message (channel, ref_key, sent_at, sender_cert, body, hidden_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                change.channel,
                target.original.as_slice(),
                target.sent_at,
                target.sender_cert,
                target.body,
                now
            ],
        )?;
        Ok(Applied::Hidden)
    }

    fn edit_verified(
        &self,
        conn: &Connection,
        change: &Change,
        body: &str,
        now: i64,
    ) -> Result<Applied> {
        if tombstoned(conn, &change.channel, &change.key, change.sent_at)? {
            return Ok(Applied::Refused(Refusal::Deleted));
        }
        let target = match find(conn, change)? {
            Found::Mine(target) => target,
            Found::Other => return Ok(Applied::Refused(Refusal::NotAuthor)),
            Found::None => {
                if now.saturating_sub(change.sent_at) >= EDIT_LIMIT_MS {
                    return Ok(Applied::Refused(Refusal::TooOld));
                }
                log(conn, change, &change.key, change.sent_at, Some(body))?;
                return Ok(Applied::NotHeld);
            }
        };
        if now.saturating_sub(target.sent_at) >= EDIT_LIMIT_MS {
            return Ok(Applied::Refused(Refusal::TooOld));
        }
        if change.rev <= target.rev {
            return Ok(Applied::Refused(Refusal::StaleRevision));
        }
        if images::references(body) != images::references(&target.body) {
            return Ok(Applied::Refused(Refusal::Body));
        }
        let current = ref_key(&Content {
            channel: &change.channel,
            sender_name: &target.sender_name,
            sender_cert_hash: target.sender_cert.as_deref(),
            sent_at: target.sent_at,
            body,
        });
        conn.execute(
            "UPDATE message SET body = ?2, ref_key = ?3, orig_ref_key = ?4, edited_at = ?5,
                 edit_rev = ?6
             WHERE id = ?1",
            params![
                target.id,
                body,
                current.as_slice(),
                target.original.as_slice(),
                change.at,
                change.rev
            ],
        )?;
        // The update dropped the old search entry (trigger), so search finds the new text only.
        self.index(conn, target.id, body)?;
        log(conn, change, &target.original, target.sent_at, Some(body))?;
        Ok(Applied::Done)
    }

    /// Prunes what the change log and its markers keep (FR-7.66, MB-21.5, MB-21.8): records
    /// 90 days after their change once their message is older than the retention
    /// (`retention_before`, `None` for unlimited); markers with the retention only; hidden
    /// messages after `unconfirmed_before`. Count limit and size cap never remove markers.
    pub fn prune_changes(
        &self,
        now: i64,
        retention_before: Option<i64>,
        unconfirmed_before: i64,
    ) -> Result<usize> {
        let mut removed = self.conn.execute(
            "DELETE FROM hidden_message WHERE hidden_at < ?1",
            [unconfirmed_before],
        )?;
        if let Some(before) = retention_before {
            removed += self.conn.execute(
                "DELETE FROM change WHERE at < ?1 AND sent_at < ?2",
                params![now - CHANGE_LOG_KEEP_MS, before],
            )?;
            removed += self
                .conn
                .execute("DELETE FROM tombstone WHERE sent_at < ?1", [before])?;
        }
        Ok(removed)
    }
}

enum Found {
    /// The author's copy.
    Mine(Target),
    /// Copies exist, none written with the author's certificate.
    Other,
    None,
}

/// The stored message `change` means: of the copies with its original key near its time, the
/// author's nearest one. Copies by someone else are never changed (FR-21.17).
fn find(conn: &Connection, change: &Change) -> Result<Found> {
    let mut stmt = conn.prepare_cached(
        "SELECT id, sender_name, sender_cert, sent_at, body, COALESCE(edit_rev, 0),
                origin_cert IS NOT NULL, COALESCE(orig_ref_key, ref_key)
         FROM message
         WHERE channel = ?1 AND COALESCE(orig_ref_key, ref_key) = ?2
           AND sent_at BETWEEN ?3 - ?4 AND ?3 + ?4
         ORDER BY abs(sent_at - ?3), sent_at, id",
    )?;
    let candidates = stmt
        .query_map(
            params![
                change.channel,
                change.key.as_slice(),
                change.sent_at,
                SKEW_MS
            ],
            |row| {
                Ok(Target {
                    id: row.get(0)?,
                    sender_name: row.get(1)?,
                    sender_cert: row.get(2)?,
                    sent_at: row.get(3)?,
                    body: row.get(4)?,
                    rev: row.get(5)?,
                    backfilled: row.get(6)?,
                    original: key16(row.get(7)?)?,
                })
            },
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if candidates.is_empty() {
        return Ok(Found::None);
    }
    Ok(candidates
        .into_iter()
        .find(|c| c.sender_cert.as_deref() == Some(change.by.as_str()))
        .map_or(Found::Other, Found::Mine))
}

/// Stores a deletion marker unless one covers the message already; an author's marker wins.
fn add_tombstone(
    conn: &Connection,
    channel: &str,
    key: &Key,
    sent_at: i64,
    now: i64,
    quote: &[Key],
    verified: bool,
) -> Result<()> {
    let updated = conn.execute(
        "UPDATE tombstone SET verified = max(verified, ?4)
         WHERE channel = ?1 AND ref_key = ?2 AND sent_at BETWEEN ?3 - ?5 AND ?3 + ?5",
        params![channel, key.as_slice(), sent_at, verified, SKEW_MS],
    )?;
    if updated == 0 {
        conn.execute(
            "INSERT INTO tombstone (channel, ref_key, sent_at, deleted_at, quote_keys, verified)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                channel,
                key.as_slice(),
                sent_at,
                now,
                quote_blob(quote),
                verified
            ],
        )?;
    }
    Ok(())
}

/// Writes an author change into the log with the next sequence number; an edit replaces the
/// older edit record of the same message, so the log holds its newest body only (FR-21.28).
fn log(
    conn: &Connection,
    change: &Change,
    key: &Key,
    sent_at: i64,
    body: Option<&str>,
) -> Result<()> {
    let seq: i64 = conn.query_row("SELECT next_seq FROM meta", [], |row| row.get(0))?;
    conn.execute("UPDATE meta SET next_seq = ?1", [seq + 1])?;
    if body.is_some() {
        conn.execute(
            "DELETE FROM change WHERE channel = ?1 AND kind = 'edit' AND ref_key = ?2
               AND sent_at BETWEEN ?3 - ?4 AND ?3 + ?4",
            params![change.channel, key.as_slice(), sent_at, SKEW_MS],
        )?;
    }
    conn.execute(
        "INSERT INTO change (seq, channel, kind, ref_key, sent_at, at, by_cert, body, rev,
                             quote_keys)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            seq,
            change.channel,
            if body.is_some() { "edit" } else { "del" },
            key.as_slice(),
            sent_at,
            change.at,
            change.by,
            body,
            change.rev,
            quote_blob(&change.quote_keys)
        ],
    )?;
    Ok(())
}
