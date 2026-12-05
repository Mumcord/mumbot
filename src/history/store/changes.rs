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

use super::{Origin, Store, reactions};
use crate::history::core::SKEW_MS;
use crate::history::hash::{Content, REF_KEY_LEN, ref_key};
use crate::history::images;

pub(super) type Key = [u8; REF_KEY_LEN];

/// How long an edit is accepted after the message was sent: 24 hours plus 5 minutes of
/// tolerance for clocks (Mumcord FR-21.3, FR-21.18).
pub const EDIT_LIMIT_MS: i64 = (24 * 60 + 5) * 60 * 1000;
/// Change records are kept at least this long after the change (MB-21.5); a holder's cursor
/// that was not used for this long is forgotten.
pub const CHANGE_LOG_KEEP_MS: i64 = 90 * 24 * 60 * 60 * 1000;
/// Marks a full-size picture offer in a Mumcord message (Mumcord `full_image::wire`).
const FULL_IMAGE_ATTRIBUTE: &str = "data-mumcord-full";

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
pub enum Trust<'a> {
    /// From the author: a live notice the bot verified, or a record whose holder is the author.
    Author,
    /// From the change list of someone else, this holder: never logged or passed on
    /// (FR-21.21).
    SecondHand(&'a Origin),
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
    /// A second-hand edit of a message the bot recorded live: never replaces its text
    /// (MB-21.8).
    SecondHand,
}

/// What [`Store::apply_change`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Applied {
    /// Carried out on a stored message.
    Done,
    /// The message is not here: a deletion leaves its marker, an author's edit waits in the
    /// change log for the original to arrive (FR-21.16); a second-hand edit leaves nothing.
    NotHeld,
    /// A second-hand deletion hid a message recorded live until the author confirms it.
    Hidden,
    Refused(Refusal),
}

/// What a record of the change log says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoggedKind {
    /// The newest body of an edit.
    Edit(String),
    Delete,
    /// A reaction's newest state (Mumcord spec 27 FR-27.54).
    React {
        emoji: String,
        on: bool,
    },
}

/// One record of the change log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoggedChange {
    pub seq: u64,
    pub kind: LoggedKind,
    pub key: Key,
    pub sent_at: i64,
    pub at: i64,
    /// The author's certificate hash; of a reaction, the reactor's.
    pub by: String,
    /// 0 for a reaction.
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

/// A holder's epoch or sequence number, any 64-bit value, in an SQLite integer and back.
fn to_sql(value: u64) -> i64 {
    i64::from_ne_bytes(value.to_ne_bytes())
}

fn from_sql(value: i64) -> u64 {
    u64::from_ne_bytes(value.to_ne_bytes())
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

/// Whether the author's own deletion of the message `key` sent at `sent_at` is recorded.
fn deleted_by_author(conn: &Connection, channel: &str, key: &Key, sent_at: i64) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM tombstone
             WHERE channel = ?1 AND ref_key = ?2 AND verified = 1
               AND sent_at BETWEEN ?3 - ?4 AND ?3 + ?4)",
        params![channel, key.as_slice(), sent_at, SKEW_MS],
        |row| row.get(0),
    )?)
}

/// Whether an edit keeps the attachments of `old`: an edit changes the text only (Mumcord
/// FR-21.5), so it may not add or remove a picture, a full-size picture marker or an image of
/// any other kind.
fn same_attachments(new: &str, old: &str) -> bool {
    let count = |body: &str, what: &str| body.to_ascii_lowercase().matches(what).count();
    images::references(new) == images::references(old)
        && count(new, "<img") == count(old, "<img")
        && count(new, FULL_IMAGE_ATTRIBUTE) == count(old, FULL_IMAGE_ATTRIBUTE)
}

/// Why an edit of `target` is refused, measuring its age at `at`.
fn edit_refusal(change: &Change, target: &Target, body: &str, at: i64) -> Option<Refusal> {
    if at.saturating_sub(target.sent_at) >= EDIT_LIMIT_MS {
        Some(Refusal::TooOld)
    } else if change.rev <= target.rev {
        Some(Refusal::StaleRevision)
    } else if !same_attachments(body, &target.body) {
        Some(Refusal::Body)
    } else {
        None
    }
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
    /// oldest first, and whether more follow. Reaction records are listed only with
    /// `reactions`; edits, deletions and reactions share one sequence (FR-27.54).
    pub fn changes_from(
        &self,
        channel: &str,
        from: u64,
        limit: u32,
        reactions: bool,
    ) -> Result<(Vec<LoggedChange>, bool)> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT seq, kind, body, ref_key, sent_at, at, by_cert, rev, quote_keys, NULL, NULL
             FROM change WHERE channel = ?1 AND seq >= ?2
             UNION ALL
             SELECT seq, 'react', NULL, ref_key, sent_at, at, reactor, 0, NULL, emoji, added
             FROM reaction WHERE ?4 AND channel = ?1 AND seq >= ?2
             ORDER BY 1 LIMIT ?3",
        )?;
        let from = i64::try_from(from).unwrap_or(i64::MAX);
        let mut rows = stmt
            .query_map(
                params![channel, from, i64::from(limit) + 1, reactions],
                |row| {
                    let kind = match row.get::<_, String>(1)?.as_str() {
                        "react" => LoggedKind::React {
                            emoji: row.get(9)?,
                            on: row.get(10)?,
                        },
                        "edit" => LoggedKind::Edit(row.get(2)?),
                        _ => LoggedKind::Delete,
                    };
                    Ok(LoggedChange {
                        seq: row.get::<_, i64>(0)?.unsigned_abs(),
                        kind,
                        key: key16(row.get(3)?)?,
                        sent_at: row.get(4)?,
                        at: row.get(5)?,
                        by: row.get(6)?,
                        rev: row.get(7)?,
                        quote_keys: quote_keys(row.get(8)?),
                    })
                },
            )?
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
    pub fn apply_change(&self, change: &Change, trust: Trust<'_>, now: i64) -> Result<Applied> {
        let tx = self.conn.unchecked_transaction()?;
        let applied = match (&change.kind, trust) {
            (ChangeKind::Delete, Trust::Author) => self.delete_verified(&tx, change, now)?,
            (ChangeKind::Delete, Trust::SecondHand(_)) => {
                self.delete_second_hand(&tx, change, now)?
            }
            (ChangeKind::Edit(body), Trust::Author) => {
                self.edit_verified(&tx, change, body, now)?
            }
            (ChangeKind::Edit(body), Trust::SecondHand(holder)) => {
                self.edit_second_hand(&tx, change, body, holder)?
            }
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
        // A deletion is logged once: the same notice again, or the author's record of a
        // deletion the bot already carried out, changes nothing.
        if target.is_none()
            && hidden == 0
            && deleted_by_author(conn, &change.channel, &key, sent_at)?
        {
            return Ok(Applied::Refused(Refusal::Deleted));
        }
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
        // The edits of a deleted message go with it: their bodies are its text. So do its
        // reactions and their records (MB-27.4).
        conn.execute(
            "DELETE FROM change WHERE channel = ?1 AND kind = 'edit' AND ref_key = ?2
               AND sent_at BETWEEN ?3 - ?4 AND ?3 + ?4",
            params![change.channel, key.as_slice(), sent_at, SKEW_MS],
        )?;
        reactions::erase(conn, &change.channel, &key, sent_at)?;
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
                let logged = logged_edit(
                    conn,
                    &change.channel,
                    &change.key,
                    change.sent_at,
                    Some(&change.by),
                )?;
                if logged.is_some_and(|logged| logged.rev >= change.rev) {
                    return Ok(Applied::Refused(Refusal::StaleRevision));
                }
                log(conn, change, &change.key, change.sent_at, Some(body))?;
                return Ok(Applied::NotHeld);
            }
        };
        if let Some(refusal) = edit_refusal(change, &target, body, now) {
            return Ok(Applied::Refused(refusal));
        }
        self.replace_body(conn, change, &target, body)?;
        log(conn, change, &target.original, target.sent_at, Some(body))?;
        Ok(Applied::Done)
    }

    /// A passed-on edit (Mumcord FR-21.19): it never puts new words on a message the bot
    /// recorded live. A copy that came by backfill was hearsay already, so it takes the new
    /// text and from now on counts as coming from the holder that passed the edit on. Never
    /// logged (FR-21.21). Its age is measured at the change: an edit made in time counts
    /// however late it arrives.
    fn edit_second_hand(
        &self,
        conn: &Connection,
        change: &Change,
        body: &str,
        holder: &Origin,
    ) -> Result<Applied> {
        if tombstoned(conn, &change.channel, &change.key, change.sent_at)? {
            return Ok(Applied::Refused(Refusal::Deleted));
        }
        let Found::Mine(target) = find(conn, change)? else {
            return Ok(Applied::NotHeld);
        };
        if !target.backfilled {
            return Ok(Applied::Refused(Refusal::SecondHand));
        }
        if let Some(refusal) = edit_refusal(change, &target, body, change.at) {
            return Ok(Applied::Refused(refusal));
        }
        self.replace_body(conn, change, &target, body)?;
        conn.execute(
            "UPDATE message SET origin_name = ?2, origin_cert = ?3 WHERE id = ?1",
            params![target.id, holder.name, holder.cert],
        )?;
        Ok(Applied::Done)
    }

    /// Puts the edited `body` in place of the text of `target`; no earlier version is kept.
    fn replace_body(
        &self,
        conn: &Connection,
        change: &Change,
        target: &Target,
        body: &str,
    ) -> Result<()> {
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
        self.index(conn, target.id, body)
    }

    /// Where the change list of the holder with the certificate `holder` was read up to for
    /// `channel`: its epoch and the next sequence number (MB-21.8).
    pub fn holder_cursor(&self, holder: &str, channel: &str) -> Result<Option<(u64, u64)>> {
        Ok(self
            .conn
            .query_row(
                "SELECT epoch, next FROM holder_cursor WHERE holder_cert = ?1 AND channel = ?2",
                params![holder, channel],
                |row| Ok((from_sql(row.get(0)?), from_sql(row.get(1)?))),
            )
            .optional()?)
    }

    pub fn set_holder_cursor(
        &self,
        holder: &str,
        channel: &str,
        (epoch, next): (u64, u64),
        now: i64,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO holder_cursor (holder_cert, channel, epoch, next, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (holder_cert, channel)
             DO UPDATE SET epoch = ?3, next = ?4, updated_at = ?5",
            params![holder, channel, to_sql(epoch), to_sql(next), now],
        )?;
        Ok(())
    }

    /// The certificates of the authors whose messages in `channel` are hidden by a deletion
    /// someone else passed on, so their own client can be asked to confirm it.
    pub fn hidden_authors(&self, channel: &str) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT DISTINCT sender_cert FROM hidden_message
             WHERE channel = ?1 AND sender_cert IS NOT NULL",
        )?;
        let authors = stmt
            .query_map([channel], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(authors)
    }

    /// Prunes what the change log and its markers keep (FR-7.66, MB-21.5, MB-21.8): records
    /// 90 days after their change once their message is older than the retention
    /// (`retention_before`, `None` for unlimited); markers with the retention only; hidden
    /// messages after `unconfirmed_before`; reactions as [`Store::prune_reactions`] says.
    /// Count limit and size cap never remove markers.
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
        self.conn.execute(
            "DELETE FROM holder_cursor WHERE updated_at < ?1",
            [now - CHANGE_LOG_KEEP_MS],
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
        removed += self.prune_reactions(now, retention_before)?;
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
    let seq = next_seq(conn)?;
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

/// Takes the next sequence number of the change log, shared by every kind of record.
pub(super) fn next_seq(conn: &Connection) -> Result<i64> {
    let seq: i64 = conn.query_row("SELECT next_seq FROM meta", [], |row| row.get(0))?;
    conn.execute("UPDATE meta SET next_seq = ?1", [seq + 1])?;
    Ok(seq)
}
