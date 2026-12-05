//! The local message store: one SQLite file with the recorded channel messages.
//!
//! Every stored field is listed in `docs/history.md`. The file is created owner-only on Unix,
//! because it holds chat contents.
//!
//! From schema version 3 (spec 07, section 7) bodies are stored with their inline pictures in
//! reference form ([`super::images`]) and every picture once, keyed by its SHA-256, in the table
//! `picture`; reads for the v1 path and the backfill put the pictures back, so they see the
//! bodies exactly as received. Each message also stores its v2 reference key.

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, Transaction, params};

use super::hash::{Content, REF_KEY_LEN, ref_key};
use super::images::{self, ImageRef};

mod changes;
mod reactions;
mod search;

pub use changes::{Applied, Change, ChangeKind, LoggedChange, LoggedKind, Refusal, Trust};
pub use reactions::{
    MAX_EMOJI_PER_MESSAGE, MAX_EMOJI_PER_PERSON, Reacted, Reaction, ReactionRefusal,
};
pub use search::{Found, Searcher};

/// Schema version in `PRAGMA user_version`. Version 2 (spec 06) added the origin columns of
/// backfilled messages and the table `channel_state`; version 3 (spec 07) the reference keys,
/// the pictures and incremental auto-vacuum; version 4 the search index; version 5 the change
/// log, deletion markers and edited messages; version 6 the cursors into other holders' change
/// lists; version 7 the reactions (Mumcord spec 27).
const SCHEMA_VERSION: i64 = 7;
/// `PRAGMA auto_vacuum` value of incremental auto-vacuum.
const AUTO_VACUUM_INCREMENTAL: i64 = 2;
/// Free pages returned to the file system per step after a retention run (FR-7.6).
const VACUUM_STEP_PAGES: u32 = 256;

/// One recorded channel message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    /// Channel path below the root, joined with `/` (the root is the empty string).
    pub channel: String,
    pub sender_name: String,
    /// SHA-1 hex of the sender's certificate; `None` for users without one.
    pub sender_cert: Option<String>,
    /// Receive time at the bot (Unix milliseconds).
    pub sent_at: i64,
    /// Message HTML as received.
    pub body: String,
}

/// Count and time span of a channel's messages in a range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Summary {
    pub count: u64,
    pub oldest: Option<i64>,
    pub newest: Option<i64>,
}

/// Who supplied a backfilled message (spec 06, FR-6.16).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Origin {
    pub name: String,
    /// SHA-1 hex of the holder's certificate.
    pub cert: String,
}

/// The time span of a recorded channel the bot missed and still asks others for (FR-6.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Gap {
    pub from: i64,
    /// When the bot started receiving the channel again.
    pub to: i64,
    /// Attempts of the retry plan already made.
    pub attempts: u32,
}

/// A stored message as the v2 holder serves it: the body in reference form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stored {
    pub id: i64,
    pub sender_name: String,
    pub sender_cert: Option<String>,
    pub sent_at: i64,
    /// The body with its pictures in reference form, as stored.
    pub body: String,
    /// The bot got the message by backfill (FR-7.24).
    pub backfilled: bool,
    /// For an edited message: when, the reference key of its original text, and the
    /// revision (FR-7.65).
    pub edited: Option<(i64, [u8; REF_KEY_LEN], u32)>,
}

/// What became of a backfilled message ([`Store::insert_backfilled`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backfilled {
    Stored,
    /// A deletion marker covers it: never stored again (FR-7.64).
    Deleted,
    /// Its edited copy is already here.
    Duplicate,
}

/// A message's send time and, if it was backfilled, who supplied it and when.
#[cfg(test)]
pub type Sourced = (i64, Option<(Origin, i64)>);

pub struct Store {
    conn: Connection,
    /// Where the database is, for further connections ([`Store::searcher`]).
    source: Source,
    /// Messages are written to the search index ([`Store::set_search`]).
    search: Cell<bool>,
}

/// Where a store's database is.
enum Source {
    File(PathBuf),
    /// The URI of a shared in-memory database (tests).
    Memory(String),
}

impl Store {
    /// Opens or creates the database file.
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("cannot create {}", dir.display()))?;
        }
        create_private(path)?;
        let conn = Connection::open(path)
            .with_context(|| format!("cannot open history database {}", path.display()))?;
        Self::init(conn, Source::File(path.to_owned()))
    }

    /// A store that lives in memory (tests). It is shared, so a [`Searcher`] sees it too.
    pub fn in_memory() -> Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let uri = format!(
            "file:mumbot-history-{}-{}?mode=memory&cache=shared",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let conn = Connection::open_with_flags(
            &uri,
            rusqlite::OpenFlags::default() | rusqlite::OpenFlags::SQLITE_OPEN_URI,
        )?;
        Self::init(conn, Source::Memory(uri))
    }

    fn init(mut conn: Connection, source: Source) -> Result<Self> {
        conn.execute_batch("PRAGMA journal_mode = WAL;")?;
        let version: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if version > SCHEMA_VERSION {
            bail!(
                "the history database has schema version {version}, this mumbot knows up to \
                 {SCHEMA_VERSION}: it was written by a newer mumbot"
            );
        }
        // One transaction per step, so a migration runs completely or not at all.
        if version < 1 {
            let tx = conn.transaction()?;
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS message (
                     id INTEGER PRIMARY KEY,
                     channel TEXT NOT NULL,
                     sent_at INTEGER NOT NULL,
                     sender_name TEXT NOT NULL,
                     sender_cert TEXT,
                     body TEXT NOT NULL
                 );
                 CREATE INDEX IF NOT EXISTS message_channel_time ON message (channel, sent_at);
                 PRAGMA user_version = 1;",
            )?;
            tx.commit()?;
        }
        if version < 2 {
            let tx = conn.transaction()?;
            // An older mumbot that opened the file in between set the version back to 1 and
            // left the columns in place.
            let migrated: bool = tx.query_row(
                "SELECT COUNT(*) > 0 FROM pragma_table_info('message') WHERE name = 'origin_name'",
                [],
                |row| row.get(0),
            )?;
            if !migrated {
                tx.execute_batch(
                    "ALTER TABLE message ADD COLUMN origin_name TEXT;
                     ALTER TABLE message ADD COLUMN origin_cert TEXT;
                     ALTER TABLE message ADD COLUMN backfilled_at INTEGER;",
                )?;
            }
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS channel_state (
                     channel TEXT PRIMARY KEY,
                     live_until INTEGER NOT NULL,
                     gap_from INTEGER,
                     gap_to INTEGER,
                     gap_attempts INTEGER NOT NULL DEFAULT 0
                 );
                 PRAGMA user_version = 2;",
            )?;
            tx.commit()?;
        }
        if version < 3 {
            if version > 0 {
                let messages: i64 =
                    conn.query_row("SELECT COUNT(*) FROM message", [], |row| row.get(0))?;
                tracing::info!(
                    messages,
                    "history: upgrading the database to schema version 3 (reference keys and \
                     pictures stored once)"
                );
            }
            let tx = conn.transaction()?;
            // As in step 2, an older mumbot may have opened the file in between.
            let migrated: bool = tx.query_row(
                "SELECT COUNT(*) > 0 FROM pragma_table_info('message') WHERE name = 'ref_key'",
                [],
                |row| row.get(0),
            )?;
            if !migrated {
                tx.execute_batch("ALTER TABLE message ADD COLUMN ref_key BLOB;")?;
            }
            tx.execute_batch(
                "CREATE INDEX IF NOT EXISTS message_channel_ref ON message (channel, ref_key);
                 CREATE TABLE IF NOT EXISTS picture (
                     sha256 BLOB PRIMARY KEY,
                     size INTEGER NOT NULL,
                     type TEXT NOT NULL,
                     width INTEGER NOT NULL,
                     height INTEGER NOT NULL,
                     bytes BLOB NOT NULL
                 );
                 CREATE TABLE IF NOT EXISTS message_picture (
                     message INTEGER NOT NULL,
                     picture BLOB NOT NULL,
                     PRIMARY KEY (message, picture)
                 );
                 CREATE INDEX IF NOT EXISTS message_picture_picture ON message_picture (picture);
                 CREATE TRIGGER IF NOT EXISTS message_deleted AFTER DELETE ON message BEGIN
                     DELETE FROM message_picture WHERE message = old.id;
                 END;",
            )?;
            convert_rows(&tx)?;
            tx.execute_batch("PRAGMA user_version = 3;")?;
            tx.commit()?;
        }
        if version < 4 {
            let tx = conn.transaction()?;
            // Contentless: the index keeps no copy of the text, the excerpt is cut from the
            // message itself. Every row stored so far is below the fill marker and is indexed in the background,
            // newest first (FR-7.53); rows written from now on are indexed as they are stored.
            tx.execute_batch(
                "CREATE VIRTUAL TABLE IF NOT EXISTS message_fts USING fts5(
                     text, tokenize = 'trigram', content = '', contentless_delete = 1
                 );
                 CREATE TABLE IF NOT EXISTS search_fill (
                     id INTEGER PRIMARY KEY CHECK (id = 1),
                     below INTEGER
                 );
                 INSERT OR IGNORE INTO search_fill (id, below)
                     SELECT 1, COALESCE(MAX(id), 0) + 1 FROM message;
                 CREATE TRIGGER IF NOT EXISTS message_fts_deleted AFTER DELETE ON message BEGIN
                     DELETE FROM message_fts WHERE rowid = old.id;
                 END;
                 CREATE TRIGGER IF NOT EXISTS message_fts_edited AFTER UPDATE OF body ON message BEGIN
                     DELETE FROM message_fts WHERE rowid = old.id;
                 END;
                 PRAGMA user_version = 4;",
            )?;
            tx.commit()?;
        }
        if version < 5 {
            let tx = conn.transaction()?;
            let migrated: bool = tx.query_row(
                "SELECT COUNT(*) > 0 FROM pragma_table_info('message') WHERE name = 'orig_ref_key'",
                [],
                |row| row.get(0),
            )?;
            if !migrated {
                tx.execute_batch(
                    "ALTER TABLE message ADD COLUMN orig_ref_key BLOB;
                     ALTER TABLE message ADD COLUMN edited_at INTEGER;
                     ALTER TABLE message ADD COLUMN edit_rev INTEGER;",
                )?;
            }
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS meta (
                     id INTEGER PRIMARY KEY CHECK (id = 1),
                     epoch INTEGER NOT NULL,
                     next_seq INTEGER NOT NULL
                 );
                 CREATE TABLE IF NOT EXISTS change (
                     seq INTEGER PRIMARY KEY,
                     channel TEXT NOT NULL,
                     kind TEXT NOT NULL,
                     ref_key BLOB NOT NULL,
                     sent_at INTEGER NOT NULL,
                     at INTEGER NOT NULL,
                     by_cert TEXT NOT NULL,
                     body TEXT,
                     rev INTEGER NOT NULL,
                     quote_keys BLOB
                 );
                 CREATE INDEX IF NOT EXISTS change_channel ON change (channel, seq);
                 CREATE TABLE IF NOT EXISTS tombstone (
                     id INTEGER PRIMARY KEY,
                     channel TEXT NOT NULL,
                     ref_key BLOB NOT NULL,
                     sent_at INTEGER NOT NULL,
                     deleted_at INTEGER NOT NULL,
                     quote_keys BLOB,
                     verified INTEGER NOT NULL
                 );
                 CREATE INDEX IF NOT EXISTS tombstone_ref ON tombstone (channel, ref_key);
                 CREATE TABLE IF NOT EXISTS hidden_message (
                     id INTEGER PRIMARY KEY,
                     channel TEXT NOT NULL,
                     ref_key BLOB NOT NULL,
                     sent_at INTEGER NOT NULL,
                     sender_cert TEXT,
                     body TEXT NOT NULL,
                     hidden_at INTEGER NOT NULL
                 );",
            )?;
            tx.execute(
                "INSERT OR IGNORE INTO meta (id, epoch, next_seq) VALUES (1, ?1, 1)",
                [new_epoch()?],
            )?;
            tx.execute_batch("PRAGMA user_version = 5;")?;
            tx.commit()?;
        }
        if version < 6 {
            conn.execute_batch(
                "BEGIN;
                 CREATE TABLE IF NOT EXISTS holder_cursor (
                     holder_cert TEXT NOT NULL,
                     channel TEXT NOT NULL,
                     epoch INTEGER NOT NULL,
                     next INTEGER NOT NULL,
                     updated_at INTEGER NOT NULL,
                     PRIMARY KEY (holder_cert, channel)
                 );
                 PRAGMA user_version = 6;
                 COMMIT;",
            )?;
        }
        if version < 7 {
            // One row per message, reactor and emoji: the reaction's newest state and, with
            // `seq` from the change log's counter, its record in the change log (MB-27.3,
            // MB-27.5).
            conn.execute_batch(
                "BEGIN;
                 CREATE TABLE IF NOT EXISTS reaction (
                     seq INTEGER NOT NULL UNIQUE,
                     channel TEXT NOT NULL,
                     ref_key BLOB NOT NULL,
                     sent_at INTEGER NOT NULL,
                     reactor TEXT NOT NULL,
                     emoji TEXT NOT NULL,
                     added INTEGER NOT NULL,
                     at INTEGER NOT NULL
                 );
                 CREATE INDEX IF NOT EXISTS reaction_ref ON reaction (channel, ref_key);
                 CREATE INDEX IF NOT EXISTS reaction_seq ON reaction (channel, seq);
                 PRAGMA user_version = 7;
                 COMMIT;",
            )?;
        }
        let auto_vacuum: i64 = conn.query_row("PRAGMA auto_vacuum", [], |row| row.get(0))?;
        if auto_vacuum != AUTO_VACUUM_INCREMENTAL {
            // The mode of an existing file changes only with a full VACUUM (FR-7.6).
            conn.execute_batch("PRAGMA auto_vacuum = INCREMENTAL; VACUUM;")?;
        }
        Ok(Self {
            conn,
            source,
            search: Cell::new(true),
        })
    }

    /// The connection, for tests that look at the tables.
    #[cfg(test)]
    pub fn conn(&self) -> &Connection {
        &self.conn
    }

    pub fn insert(&self, record: &Record) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        let (body, pictures) = images::to_references(&record.body);
        tx.execute(
            "INSERT INTO message (channel, sent_at, sender_name, sender_cert, body, ref_key)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                record.channel,
                record.sent_at,
                record.sender_name,
                record.sender_cert,
                body,
                key_of(record, &body).as_slice()
            ],
        )?;
        let id = tx.last_insert_rowid();
        store_pictures(&tx, id, &pictures)?;
        self.index(&tx, id, &body)?;
        tx.commit()?;
        Ok(())
    }

    /// Stores a message `origin` supplied at `now`; `record.sent_at` is the holder's send time
    /// (FR-6.15, FR-6.16). This is the one place backfilled messages are stored, so the
    /// deletion markers and the change log are checked here (FR-7.64, FR-7.65, MB-21.7): a
    /// deleted message is dropped, an original whose edited copy is here is a duplicate, and an
    /// original whose edit is in the change log is stored in its edited form.
    pub fn insert_backfilled(
        &self,
        record: &Record,
        origin: &Origin,
        now: i64,
    ) -> Result<Backfilled> {
        let tx = self.conn.unchecked_transaction()?;
        let (body, pictures) = images::to_references(&record.body);
        let key = key_of(record, &body);
        if changes::tombstoned(&tx, &record.channel, &key, record.sent_at)? {
            return Ok(Backfilled::Deleted);
        }
        if changes::held_edited(&tx, &record.channel, &key, record.sent_at)? {
            return Ok(Backfilled::Duplicate);
        }
        let edit = changes::logged_edit(
            &tx,
            &record.channel,
            &key,
            record.sent_at,
            record.sender_cert.as_deref(),
        )?
        // An edit changes the text only: its pictures must be the original's (FR-21.5).
        .filter(|edit| images::references(&edit.body) == images::references(&body));
        let (stored, current, edited) = match &edit {
            Some(edit) => (edit.body.as_str(), key_of(record, &edit.body), Some(edit)),
            None => (&*body, key, None),
        };
        tx.execute(
            "INSERT INTO message
                 (channel, sent_at, sender_name, sender_cert, body,
                  origin_name, origin_cert, backfilled_at, ref_key,
                  orig_ref_key, edited_at, edit_rev)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                record.channel,
                record.sent_at,
                record.sender_name,
                record.sender_cert,
                stored,
                origin.name,
                origin.cert,
                now,
                current.as_slice(),
                edited.map(|_| key.as_slice()),
                edited.map(|e| e.at),
                edited.map(|e| e.rev),
            ],
        )?;
        let id = tx.last_insert_rowid();
        store_pictures(&tx, id, &pictures)?;
        self.index(&tx, id, stored)?;
        tx.commit()?;
        Ok(Backfilled::Stored)
    }

    /// Until when the bot received `channel` live, and its open gap (FR-6.3, FR-6.6). `None`
    /// for a channel never recorded before.
    pub fn channel_state(&self, channel: &str) -> Result<Option<(i64, Option<Gap>)>> {
        let row = self
            .conn
            .query_row(
                "SELECT live_until, gap_from, gap_to, gap_attempts FROM channel_state
                 WHERE channel = ?1",
                [channel],
                |row| {
                    let (from, to): (Option<i64>, Option<i64>) = (row.get(1)?, row.get(2)?);
                    let attempts: u32 = row.get(3)?;
                    let gap = from.zip(to).map(|(from, to)| Gap { from, to, attempts });
                    Ok((row.get(0)?, gap))
                },
            )
            .optional()?;
        Ok(row)
    }

    /// Stores that `channel` is received live at `now`, together with its open gap.
    pub fn set_channel_state(&self, channel: &str, now: i64, gap: Option<&Gap>) -> Result<()> {
        self.conn.execute(
            "INSERT INTO channel_state (channel, live_until, gap_from, gap_to, gap_attempts)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (channel) DO UPDATE SET
                 live_until = excluded.live_until, gap_from = excluded.gap_from,
                 gap_to = excluded.gap_to, gap_attempts = excluded.gap_attempts",
            params![
                channel,
                now,
                gap.map(|g| g.from),
                gap.map(|g| g.to),
                gap.map_or(0, |g| g.attempts)
            ],
        )?;
        Ok(())
    }

    /// Refreshes the "live until" time of a channel that already has one.
    pub fn set_live_until(&self, channel: &str, now: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE channel_state SET live_until = ?2 WHERE channel = ?1",
            params![channel, now],
        )?;
        Ok(())
    }

    /// Replaces or closes (`None`) the open gap of a channel.
    pub fn set_gap(&self, channel: &str, gap: Option<&Gap>) -> Result<()> {
        self.conn.execute(
            "UPDATE channel_state SET gap_from = ?2, gap_to = ?3, gap_attempts = ?4
             WHERE channel = ?1",
            params![
                channel,
                gap.map(|g| g.from),
                gap.map(|g| g.to),
                gap.map_or(0, |g| g.attempts)
            ],
        )?;
        Ok(())
    }

    /// Forgets the "live until" time and gap of every channel not in `recorded`: a channel
    /// that is recorded again later starts without a gap (FR-6.5, FR-6.6).
    pub fn forget_channels_except(&self, recorded: &[String]) -> Result<()> {
        let mut stmt = self.conn.prepare("SELECT channel FROM channel_state")?;
        let stored: Vec<String> = stmt
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for channel in stored.iter().filter(|c| !recorded.contains(c)) {
            self.conn
                .execute("DELETE FROM channel_state WHERE channel = ?1", [channel])?;
        }
        Ok(())
    }

    /// The send time of `channel`'s messages, oldest first, with origin and storing time for
    /// backfilled ones.
    #[cfg(test)]
    pub fn origins(&self, channel: &str) -> Result<Vec<Sourced>> {
        let mut stmt = self.conn.prepare(
            "SELECT sent_at, origin_name, origin_cert, backfilled_at FROM message
             WHERE channel = ?1 ORDER BY sent_at, id",
        )?;
        let rows = stmt.query_map([channel], |row| {
            let name: Option<String> = row.get(1)?;
            let cert: Option<String> = row.get(2)?;
            let at: Option<i64> = row.get(3)?;
            let origin = name
                .zip(cert)
                .zip(at)
                .map(|((name, cert), at)| (Origin { name, cert }, at));
            Ok((row.get(0)?, origin))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The newest `limit` messages of `channel` sent in `[from, to)`, oldest first (as
    /// Mumcord's `Store::messages_between`).
    pub fn messages_between(
        &self,
        channel: &str,
        from: i64,
        to: i64,
        limit: u32,
    ) -> Result<Vec<Record>> {
        let mut stmt = self.conn.prepare(
            "SELECT * FROM (
                 SELECT id, channel, sent_at, sender_name, sender_cert, body FROM message
                 WHERE channel = ?1 AND sent_at >= ?2 AND sent_at < ?3
                 ORDER BY sent_at DESC, id DESC
                 LIMIT ?4)
             ORDER BY sent_at, id",
        )?;
        let rows = stmt.query_map(params![channel, from, to, limit], |row| {
            Ok(Record {
                channel: row.get(1)?,
                sent_at: row.get(2)?,
                sender_name: row.get(3)?,
                sender_cert: row.get(4)?,
                body: row.get(5)?,
            })
        })?;
        let mut records = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        for record in &mut records {
            record.body = self.restore(&record.body)?;
        }
        Ok(records)
    }

    /// `body` with its pictures inline again, exactly as received.
    pub fn restore(&self, body: &str) -> Result<String> {
        let mut failed = None;
        let restored = images::restore(body, |image| match self.picture(&image.hash, image.size) {
            Ok(bytes) => bytes,
            Err(error) => {
                failed = Some(error);
                None
            }
        });
        match failed {
            Some(error) => Err(error),
            None => Ok(restored.into_owned()),
        }
    }

    /// The bytes of a stored picture, if it is there and has that size.
    pub fn picture(&self, hash: &[u8; 32], size: u32) -> Result<Option<Vec<u8>>> {
        let bytes: Option<Vec<u8>> = self
            .conn
            .query_row(
                "SELECT bytes FROM picture WHERE sha256 = ?1 AND size = ?2",
                params![hash.as_slice(), size],
                |row| row.get(0),
            )
            .optional()?;
        Ok(bytes)
    }

    /// The newest (`newest_first`) or oldest `limit` messages of `channel` sent in `[from, to)`
    /// with their reference keys, oldest first; only bodies of at most `max_body` bytes as
    /// stored.
    pub fn refs_between(
        &self,
        channel: &str,
        (from, to): (i64, i64),
        limit: u32,
        newest_first: bool,
        max_body: usize,
    ) -> Result<Vec<([u8; REF_KEY_LEN], i64)>> {
        let order = if newest_first { "DESC" } else { "ASC" };
        let mut stmt = self.conn.prepare(&format!(
            "SELECT * FROM (
                 SELECT ref_key, sent_at, id FROM message
                 WHERE channel = ?1 AND sent_at >= ?2 AND sent_at < ?3 AND length(body) <= ?5
                     AND ref_key IS NOT NULL
                 ORDER BY sent_at {order}, id {order}
                 LIMIT ?4)
             ORDER BY sent_at, id"
        ))?;
        let max_body = i64::try_from(max_body).unwrap_or(i64::MAX);
        let rows = stmt.query_map(params![channel, from, to, limit, max_body], |row| {
            Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, i64>(1)?))
        })?;
        let mut refs = Vec::new();
        for row in rows {
            let (key, sent_at) = row?;
            // Written by this store, always 16 bytes; anything else is not served.
            if let Ok(key) = key.try_into() {
                refs.push((key, sent_at));
            }
        }
        Ok(refs)
    }

    /// The messages of `channel` with reference key `key` sent in `[from, to)`.
    pub fn messages_by_ref(
        &self,
        channel: &str,
        key: &[u8; REF_KEY_LEN],
        from: i64,
        to: i64,
    ) -> Result<Vec<Stored>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, sender_name, sender_cert, sent_at, body, origin_cert IS NOT NULL,
                    edited_at, orig_ref_key, COALESCE(edit_rev, 1)
             FROM message
             WHERE channel = ?1 AND ref_key = ?2 AND sent_at >= ?3 AND sent_at < ?4
             ORDER BY sent_at, id",
        )?;
        let rows = stmt.query_map(params![channel, key.as_slice(), from, to], |row| {
            Ok(Stored {
                id: row.get(0)?,
                sender_name: row.get(1)?,
                sender_cert: row.get(2)?,
                sent_at: row.get(3)?,
                body: row.get(4)?,
                backfilled: row.get(5)?,
                edited: match (
                    row.get::<_, Option<i64>>(6)?,
                    row.get::<_, Option<Vec<u8>>>(7)?,
                ) {
                    (Some(at), Some(key)) => {
                        let rev: u32 = row.get(8)?;
                        key.try_into().ok().map(|k| (at, k, rev))
                    }
                    _ => None,
                },
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    fn remove_orphan_pictures(&self) -> Result<usize> {
        Ok(self.conn.execute(
            "DELETE FROM picture WHERE sha256 NOT IN (SELECT picture FROM message_picture)",
            [],
        )?)
    }

    /// Removes pictures no message references any more (FR-7.33) and returns free pages to the
    /// file system in small steps (FR-7.6). Returns how many pictures were removed.
    pub fn collect_garbage(&self) -> Result<usize> {
        let removed = self.remove_orphan_pictures()?;
        loop {
            let free: i64 = self
                .conn
                .query_row("PRAGMA freelist_count", [], |row| row.get(0))?;
            if free == 0 {
                break;
            }
            self.conn
                .execute_batch(&format!("PRAGMA incremental_vacuum({VACUUM_STEP_PAGES});"))?;
            let left: i64 = self
                .conn
                .query_row("PRAGMA freelist_count", [], |row| row.get(0))?;
            if left >= free {
                break;
            }
        }
        Ok(removed)
    }

    /// Count and time span of `channel`'s messages sent in `[from, to)`.
    pub fn range_summary(&self, channel: &str, from: i64, to: i64) -> Result<Summary> {
        let (count, oldest, newest): (i64, Option<i64>, Option<i64>) = self.conn.query_row(
            "SELECT COUNT(*), MIN(sent_at), MAX(sent_at) FROM message
             WHERE channel = ?1 AND sent_at >= ?2 AND sent_at < ?3",
            params![channel, from, to],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        Ok(Summary {
            count: count.unsigned_abs(),
            oldest,
            newest,
        })
    }

    /// Deletes messages sent before `before` and, per channel, all but the newest
    /// `max_per_channel`; `None` skips that part (FR-7.1). Returns how many were deleted.
    pub fn prune(&self, before: Option<i64>, max_per_channel: Option<u32>) -> Result<usize> {
        let old = match before {
            Some(before) => self
                .conn
                .execute("DELETE FROM message WHERE sent_at < ?1", [before])?,
            None => 0,
        };
        let excess = match max_per_channel {
            Some(max) => self.conn.execute(
                "DELETE FROM message WHERE id IN (
                     SELECT id FROM (
                         SELECT id, ROW_NUMBER() OVER (
                             PARTITION BY channel ORDER BY sent_at DESC, id DESC) AS newer
                         FROM message)
                     WHERE newer > ?1)",
                [max],
            )?,
            None => 0,
        };
        Ok(old + excess)
    }

    /// The size of the database's live data in bytes: pages in use times the page size. Pages
    /// freed by deletions do not count, although the file keeps them until a `VACUUM`.
    pub fn live_bytes(&self) -> Result<u64> {
        let pragma = |name: &str| -> Result<u64> {
            let value: i64 = self
                .conn
                .query_row(&format!("PRAGMA {name}"), [], |row| row.get(0))?;
            Ok(value.unsigned_abs())
        };
        let used = pragma("page_count")?.saturating_sub(pragma("freelist_count")?);
        Ok(used * pragma("page_size")?)
    }

    /// Applies the size cap (FR-7.5): when the live data exceeds `cap` bytes, deletes the
    /// oldest messages of the whole database, across all channels, until it is below 90 % of
    /// the cap. Returns how many were deleted.
    pub fn shrink_below(&self, cap: u64) -> Result<usize> {
        let mut size = self.live_bytes()?;
        if size <= cap {
            return Ok(0);
        }
        let target = cap / 10 * 9;
        let mut deleted = 0;
        while size >= target {
            let rows: i64 = self
                .conn
                .query_row("SELECT COUNT(*) FROM message", [], |row| row.get(0))?;
            if rows == 0 {
                break;
            }
            // Estimated from the average size of a message; the next round corrects it,
            // because messages differ in size and pages are freed only when they are empty.
            let share =
                u128::from(rows.unsigned_abs()) * u128::from(size - target) / u128::from(size);
            let batch = i64::try_from(share).unwrap_or(i64::MAX).max(1);
            deleted += self.conn.execute(
                "DELETE FROM message WHERE id IN (
                     SELECT id FROM message ORDER BY sent_at, id LIMIT ?1)",
                [batch],
            )?;
            // Pictures of the deleted messages free their space only once they are gone too,
            // and the search index only once its deleted entries are merged away.
            self.remove_orphan_pictures()?;
            self.optimize_index()?;
            size = self.live_bytes()?;
        }
        Ok(deleted)
    }

    /// Moves everything from the write-ahead log into the database file and empties the log,
    /// so a clean shutdown leaves one complete file (FR-7.9).
    pub fn checkpoint(&self) -> Result<()> {
        self.conn
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
        Ok(())
    }

    /// Deletes all but the newest `max` messages of `channel`.
    pub fn trim_channel(&self, channel: &str, max: u32) -> Result<usize> {
        Ok(self.conn.execute(
            "DELETE FROM message WHERE channel = ?1 AND id NOT IN (
                 SELECT id FROM message WHERE channel = ?1
                 ORDER BY sent_at DESC, id DESC LIMIT ?2)",
            params![channel, max],
        )?)
    }
}

/// The reference key of `record` with its body in reference form.
fn key_of(record: &Record, body: &str) -> [u8; REF_KEY_LEN] {
    ref_key(&Content {
        channel: &record.channel,
        sender_name: &record.sender_name,
        sender_cert_hash: record.sender_cert.as_deref(),
        sent_at: record.sent_at,
        body,
    })
}

/// A new change log epoch: random, positive as an SQLite integer (FR-7.60).
fn new_epoch() -> Result<i64> {
    let nonce = super::proof::nonce().context("no random numbers for the change log epoch")?;
    let mut bytes = [0; 8];
    bytes.copy_from_slice(&nonce[..8]);
    Ok(i64::from_be_bytes(bytes).checked_abs().unwrap_or(1).max(1))
}

/// Stores the pictures of message `id`, each picture once per database.
fn store_pictures(tx: &Transaction<'_>, id: i64, pictures: &[(ImageRef, Vec<u8>)]) -> Result<()> {
    for (image, bytes) in pictures {
        tx.execute(
            "INSERT OR IGNORE INTO picture (sha256, size, type, width, height, bytes)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                image.hash.as_slice(),
                image.size,
                image.kind.name(),
                image.width,
                image.height,
                bytes
            ],
        )?;
        tx.execute(
            "INSERT OR IGNORE INTO message_picture (message, picture) VALUES (?1, ?2)",
            params![id, image.hash.as_slice()],
        )?;
    }
    Ok(())
}

/// Migration to version 3: bodies into reference form with their pictures stored once, and the
/// reference key of every row that has none yet. Every row is kept.
fn convert_rows(tx: &Transaction<'_>) -> Result<()> {
    let rows: Vec<(i64, Record)> = {
        let mut stmt = tx.prepare(
            "SELECT id, channel, sent_at, sender_name, sender_cert, body FROM message
             WHERE ref_key IS NULL OR body LIKE '%data:image/%'",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get(0)?,
                Record {
                    channel: row.get(1)?,
                    sent_at: row.get(2)?,
                    sender_name: row.get(3)?,
                    sender_cert: row.get(4)?,
                    body: row.get(5)?,
                },
            ))
        })?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    for (id, record) in rows {
        let (body, pictures) = images::to_references(&record.body);
        tx.execute(
            "UPDATE message SET body = ?2, ref_key = ?3 WHERE id = ?1",
            params![id, body, key_of(&record, &body).as_slice()],
        )?;
        store_pictures(tx, id, &pictures)?;
    }
    Ok(())
}

/// Creates the file owner-only if it does not exist yet; SQLite would create it with the
/// default permissions.
fn create_private(path: &Path) -> Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(false);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options
        .open(path)
        .with_context(|| format!("cannot create history database {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(channel: &str, sent_at: i64, body: &str) -> Record {
        Record {
            channel: channel.to_owned(),
            sender_name: "Alice".to_owned(),
            sender_cert: Some("aa".to_owned()),
            sent_at,
            body: body.to_owned(),
        }
    }

    fn bodies(records: &[Record]) -> Vec<&str> {
        records.iter().map(|r| r.body.as_str()).collect()
    }

    #[test]
    fn ranges_return_the_newest_messages_oldest_first() {
        let store = Store::in_memory().expect("store");
        for (at, body) in [(10, "a"), (20, "b"), (30, "c"), (40, "d")] {
            store.insert(&record("Lobby", at, body)).expect("insert");
        }
        store.insert(&record("Raid", 25, "other")).expect("insert");
        let rows = store.messages_between("Lobby", 10, 40, 2).expect("rows");
        assert_eq!(
            bodies(&rows),
            ["b", "c"],
            "newest 2 in [10, 40), oldest first"
        );
        assert_eq!(rows[0], record("Lobby", 20, "b"));
        assert_eq!(
            store.range_summary("Lobby", 0, 100).expect("summary"),
            Summary {
                count: 4,
                oldest: Some(10),
                newest: Some(40)
            }
        );
        assert_eq!(
            store.range_summary("AFK", 0, 100).expect("summary"),
            Summary {
                count: 0,
                oldest: None,
                newest: None
            }
        );
    }

    #[test]
    fn retention_deletes_by_age_and_by_count_per_channel() {
        let store = Store::in_memory().expect("store");
        for at in 1..=5 {
            store
                .insert(&record("Lobby", at * 10, "x"))
                .expect("insert");
            store.insert(&record("Raid", at * 10, "y")).expect("insert");
        }
        // Age: 10 goes in both channels; count: Lobby and Raid keep their newest 3.
        assert_eq!(store.prune(Some(20), Some(3)).expect("prune"), 2 + 2);
        for channel in ["Lobby", "Raid"] {
            let left: Vec<i64> = store
                .messages_between(channel, 0, 100, 100)
                .expect("rows")
                .iter()
                .map(|r| r.sent_at)
                .collect();
            assert_eq!(left, [30, 40, 50], "{channel}");
        }
        assert_eq!(store.trim_channel("Lobby", 1).expect("trim"), 2);
        assert_eq!(store.range_summary("Lobby", 0, 100).expect("s").count, 1);
        assert_eq!(store.range_summary("Raid", 0, 100).expect("s").count, 3);
    }

    #[test]
    fn unlimited_retention_skips_the_matching_part() {
        let filled = || {
            let store = Store::in_memory().expect("store");
            for at in 1..=5 {
                store
                    .insert(&record("Lobby", at * 10, "x"))
                    .expect("insert");
            }
            store
        };
        let left = |store: &Store| store.range_summary("Lobby", 0, 100).expect("s").count;
        let store = filled();
        assert_eq!(store.prune(None, None).expect("prune"), 0);
        assert_eq!(left(&store), 5);
        // No time limit: only the count applies, however old the messages are.
        assert_eq!(store.prune(None, Some(2)).expect("prune"), 3);
        assert_eq!(left(&store), 2);
        // No count limit: only the age applies.
        let store = filled();
        assert_eq!(store.prune(Some(30), None).expect("prune"), 2);
        assert_eq!(left(&store), 3);
    }

    #[test]
    fn the_size_cap_removes_the_oldest_messages_across_channels() {
        let store = Store::in_memory().expect("store");
        let body = "x".repeat(1024);
        // Raid holds the oldest half, Lobby the newest: the cap must not spare a channel.
        for at in 1..=2000 {
            let channel = if at <= 1000 { "Raid" } else { "Lobby" };
            store.insert(&record(channel, at, &body)).expect("insert");
        }
        let before = store.live_bytes().expect("size");
        assert!(before > 2 * 1024 * 1024, "{before}");
        assert_eq!(store.shrink_below(before).expect("under the cap"), 0);

        let cap = 1024 * 1024;
        let deleted = store.shrink_below(cap).expect("shrink");
        let after = store.live_bytes().expect("size");
        assert!(after < cap / 10 * 9, "{after} is below 90 % of the cap");
        let raid = store.range_summary("Raid", 0, i64::MAX).expect("s");
        let lobby = store.range_summary("Lobby", 0, i64::MAX).expect("s");
        assert_eq!(raid.count, 0, "the older channel went first");
        assert_eq!(lobby.newest, Some(2000), "the newest messages stay");
        assert_eq!(deleted as u64 + lobby.count, 2000);
        // Exactly the oldest went: what is left is one unbroken run up to the newest.
        assert_eq!(
            lobby.oldest,
            Some(2001 - i64::try_from(lobby.count).expect("count"))
        );
        assert!(
            lobby.count > 300,
            "no more than needed: {} left",
            lobby.count
        );
        assert_eq!(store.shrink_below(cap).expect("again"), 0);
    }

    #[test]
    fn a_cap_nothing_can_reach_ends_with_an_empty_table() {
        let store = Store::in_memory().expect("store");
        store.insert(&record("Lobby", 1, "x")).expect("insert");
        assert_eq!(store.shrink_below(1).expect("shrink"), 1);
    }

    #[test]
    fn range_reads_use_the_index_however_far_back_they_reach() {
        let store = Store::in_memory().expect("store");
        let plan = |sql: &str| -> String {
            let mut stmt = store
                .conn
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .expect("plan");
            let rows = stmt
                .query_map([], |row| row.get::<_, String>(3))
                .expect("rows");
            rows.map(|r| r.expect("row")).collect::<Vec<_>>().join("; ")
        };
        // A page of a request from 0: walks the index from the newest end and stops at the
        // limit, without a sort.
        let page = plan(
            "SELECT id FROM message WHERE channel = 'Lobby' AND sent_at >= 0 AND sent_at < 9
             ORDER BY sent_at DESC, id DESC LIMIT 500",
        );
        assert!(page.contains("INDEX message_channel_time"), "{page}");
        assert!(!page.contains("TEMP B-TREE"), "{page}");
        // The summary never touches the message rows.
        let summary = plan(
            "SELECT COUNT(*), MIN(sent_at), MAX(sent_at) FROM message
             WHERE channel = 'Lobby' AND sent_at >= 0 AND sent_at < 9",
        );
        assert!(
            summary.contains("COVERING INDEX message_channel_time"),
            "{summary}"
        );
    }

    #[test]
    fn a_checkpoint_empties_the_write_ahead_log() {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("history.sqlite3");
        let store = Store::open(&path).expect("open");
        store.insert(&record("Lobby", 1, "hi")).expect("insert");
        let wal = dir.path().join("history.sqlite3-wal");
        assert!(std::fs::metadata(&wal).expect("wal").len() > 0);
        store.checkpoint().expect("checkpoint");
        assert_eq!(std::fs::metadata(&wal).expect("wal").len(), 0);
        // The file alone holds the message.
        let copy = dir.path().join("copy.sqlite3");
        std::fs::copy(&path, &copy).expect("copy");
        let reopened = Store::open(&copy).expect("reopen");
        assert_eq!(reopened.range_summary("Lobby", 0, 10).expect("s").count, 1);
    }

    #[cfg(unix)]
    #[test]
    fn the_database_file_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("sub/history.sqlite3");
        let store = Store::open(&path).expect("open");
        store.insert(&record("Lobby", 1, "hi")).expect("insert");
        drop(store);
        let mode = std::fs::metadata(&path).expect("meta").permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let reopened = Store::open(&path).expect("reopen");
        assert_eq!(reopened.range_summary("Lobby", 0, 10).expect("s").count, 1);
    }

    #[test]
    fn a_version_1_database_is_migrated_once_and_keeps_its_rows() {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("history.sqlite3");
        // The schema exactly as mumbot 0.6 wrote it.
        let old = Connection::open(&path).expect("open");
        old.execute_batch(
            "CREATE TABLE message (
                 id INTEGER PRIMARY KEY,
                 channel TEXT NOT NULL,
                 sent_at INTEGER NOT NULL,
                 sender_name TEXT NOT NULL,
                 sender_cert TEXT,
                 body TEXT NOT NULL
             );
             CREATE INDEX message_channel_time ON message (channel, sent_at);
             INSERT INTO message (channel, sent_at, sender_name, sender_cert, body)
                 VALUES ('Lobby', 10, 'Alice', 'aa', 'one'), ('Lobby', 20, 'Bob', NULL, 'two');
             PRAGMA user_version = 1;",
        )
        .expect("version 1");
        drop(old);

        for _ in 0..2 {
            let store = Store::open(&path).expect("migrate, then reopen");
            let rows = store.messages_between("Lobby", 0, 100, 10).expect("rows");
            assert_eq!(rows[0], record("Lobby", 10, "one"));
            assert_eq!(bodies(&rows), ["one", "two"]);
            assert_eq!(rows[1].sender_cert, None);
            assert_eq!(
                store.origins("Lobby").expect("origins"),
                [(10, None), (20, None)],
                "existing rows have no origin"
            );
            assert_eq!(store.channel_state("Lobby").expect("state"), None);
            let version: i64 = store
                .conn
                .query_row("PRAGMA user_version", [], |row| row.get(0))
                .expect("version");
            assert_eq!(version, SCHEMA_VERSION);
        }

        // A downgrade in between sets the version back; the next upgrade must still work.
        let downgraded = Connection::open(&path).expect("open");
        downgraded
            .pragma_update(None, "user_version", 1)
            .expect("version");
        drop(downgraded);
        let store = Store::open(&path).expect("upgrade again");
        assert_eq!(store.origins("Lobby").expect("origins").len(), 2);
    }

    #[test]
    fn a_database_of_a_newer_mumbot_is_refused() {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("history.sqlite3");
        let newer = Connection::open(&path).expect("open");
        newer
            .pragma_update(None, "user_version", SCHEMA_VERSION + 1)
            .expect("version");
        drop(newer);
        assert!(Store::open(&path).is_err());
    }

    #[test]
    fn backfilled_messages_keep_their_origin_and_sort_by_send_time() {
        let store = Store::in_memory().expect("store");
        store.insert(&record("Lobby", 30, "live")).expect("insert");
        let origin = Origin {
            name: "Holder".to_owned(),
            cert: "bb".to_owned(),
        };
        store
            .insert_backfilled(&record("Lobby", 20, "missed"), &origin, 99)
            .expect("insert");
        let rows = store.messages_between("Lobby", 0, 100, 10).expect("rows");
        assert_eq!(bodies(&rows), ["missed", "live"]);
        assert_eq!(
            store.origins("Lobby").expect("origins"),
            [(20, Some((origin, 99))), (30, None)]
        );
    }

    #[test]
    fn live_until_and_the_open_gap_are_kept_per_channel() {
        let store = Store::in_memory().expect("store");
        assert_eq!(store.channel_state("Lobby").expect("state"), None);
        // Refreshing a channel never stored changes nothing: it has no gap to measure.
        store.set_live_until("Lobby", 5).expect("refresh");
        assert_eq!(store.channel_state("Lobby").expect("state"), None);

        store.set_channel_state("Lobby", 10, None).expect("set");
        store.set_live_until("Lobby", 20).expect("refresh");
        assert_eq!(
            store.channel_state("Lobby").expect("state"),
            Some((20, None))
        );
        let gap = Gap {
            from: 15,
            to: 40,
            attempts: 2,
        };
        store
            .set_channel_state("Lobby", 40, Some(&gap))
            .expect("set");
        store
            .set_channel_state("Raid", 40, Some(&gap))
            .expect("set");
        assert_eq!(
            store.channel_state("Lobby").expect("state"),
            Some((40, Some(gap)))
        );
        store.set_gap("Lobby", None).expect("close");
        assert_eq!(
            store.channel_state("Lobby").expect("state"),
            Some((40, None))
        );
        store
            .forget_channels_except(&["Lobby".to_owned()])
            .expect("forget");
        assert_eq!(store.channel_state("Raid").expect("state"), None);
        assert!(store.channel_state("Lobby").expect("state").is_some());
    }

    fn with_picture(text: &str) -> String {
        let png = crate::history::images::tests::TEST_PNG;
        format!("<p>{text} <img src=\"data:image/png;base64,{png}\"></p>")
    }

    fn count(store: &Store, table: &str) -> i64 {
        store
            .conn
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .expect("count")
    }

    fn stored_keys(store: &Store) -> Vec<(String, Vec<u8>)> {
        let mut stmt = store
            .conn
            .prepare("SELECT body, ref_key FROM message ORDER BY id")
            .expect("query");
        stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .expect("rows")
            .collect::<rusqlite::Result<_>>()
            .expect("rows")
    }

    #[test]
    fn a_version_2_database_is_migrated_to_3_once_and_v1_reads_are_unchanged() {
        use crate::history::hash::{content_hash, ref_key};
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("history.sqlite3");
        // The schema exactly as mumbot 0.7 (spec 06) wrote it.
        let old = Connection::open(&path).expect("open");
        old.execute_batch(
            "CREATE TABLE message (
                 id INTEGER PRIMARY KEY,
                 channel TEXT NOT NULL,
                 sent_at INTEGER NOT NULL,
                 sender_name TEXT NOT NULL,
                 sender_cert TEXT,
                 body TEXT NOT NULL,
                 origin_name TEXT,
                 origin_cert TEXT,
                 backfilled_at INTEGER
             );
             CREATE INDEX message_channel_time ON message (channel, sent_at);
             CREATE TABLE channel_state (
                 channel TEXT PRIMARY KEY,
                 live_until INTEGER NOT NULL,
                 gap_from INTEGER,
                 gap_to INTEGER,
                 gap_attempts INTEGER NOT NULL DEFAULT 0
             );
             INSERT INTO channel_state (channel, live_until) VALUES ('Lobby', 99);
             PRAGMA user_version = 2;",
        )
        .expect("version 2");
        let originals = [
            record("Lobby", 10, "<p>plain</p>"),
            record("Lobby", 20, &with_picture("first")),
            record("Lobby", 30, &with_picture("same picture again")),
            Record {
                sender_cert: None,
                ..record("Raid/Team", 40, "guest")
            },
        ];
        for r in &originals {
            old.execute(
                "INSERT INTO message (channel, sent_at, sender_name, sender_cert, body)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![r.channel, r.sent_at, r.sender_name, r.sender_cert, r.body],
            )
            .expect("row");
        }
        old.execute(
            "UPDATE message SET origin_name = 'Bot', origin_cert = 'cc', backfilled_at = 50
             WHERE sent_at = 40",
            [],
        )
        .expect("origin");
        drop(old);
        fn content(r: &Record) -> Content<'_> {
            Content {
                channel: &r.channel,
                sender_name: &r.sender_name,
                sender_cert_hash: r.sender_cert.as_deref(),
                sent_at: r.sent_at,
                body: &r.body,
            }
        }
        for _ in 0..2 {
            let store = Store::open(&path).expect("migrate, then reopen");
            let mut read = store.messages_between("Lobby", 0, 100, 10).expect("rows");
            read.extend(
                store
                    .messages_between("Raid/Team", 0, 100, 10)
                    .expect("rows"),
            );
            // The v1 path sees every row exactly as received, so its hashes are unchanged.
            assert_eq!(read, originals);
            for (now, before) in read.iter().zip(&originals) {
                assert_eq!(content_hash(&content(now)), content_hash(&content(before)));
            }
            let keys = stored_keys(&store);
            assert_eq!(keys.len(), 4, "every row is kept");
            for ((body, key), original) in keys.iter().zip(&originals) {
                assert_eq!(*key, ref_key(&content(original)).to_vec());
                assert!(!body.contains("data:image/"), "stored in reference form");
            }
            assert_eq!(
                count(&store, "picture"),
                1,
                "the shared picture is stored once"
            );
            assert_eq!(count(&store, "message_picture"), 2);
            assert_eq!(store.origins("Raid/Team").expect("o")[0].0, 40);
            assert_eq!(
                store.channel_state("Lobby").expect("s").map(|s| s.0),
                Some(99)
            );
            let pragma = |name: &str| -> i64 {
                store
                    .conn
                    .query_row(&format!("PRAGMA {name}"), [], |row| row.get(0))
                    .expect("pragma")
            };
            assert_eq!(pragma("user_version"), SCHEMA_VERSION);
            assert_eq!(pragma("auto_vacuum"), AUTO_VACUUM_INCREMENTAL);
        }
    }

    #[test]
    fn pictures_are_stored_once_and_removed_when_no_message_uses_them() {
        let store = Store::in_memory().expect("store");
        store
            .insert(&record("Lobby", 10, &with_picture("a")))
            .expect("insert");
        store
            .insert(&record("Raid", 20, &with_picture("b")))
            .expect("insert");
        store.insert(&record("Lobby", 30, "text")).expect("insert");
        assert_eq!(count(&store, "picture"), 1);
        let image = crate::history::images::references(&stored_keys(&store)[0].0)[0];
        assert_eq!(
            store
                .picture(&image.hash, image.size)
                .expect("picture")
                .map(|b| b.len()),
            Some(image.size as usize)
        );
        assert_eq!(
            store.picture(&image.hash, image.size + 1).expect("picture"),
            None
        );
        // One user left: the picture stays.
        store.prune(Some(15), None).expect("prune");
        assert_eq!(store.collect_garbage().expect("gc"), 0);
        assert_eq!(count(&store, "picture"), 1);
        // None left: it goes at the next retention run.
        store.prune(Some(25), None).expect("prune");
        assert_eq!(count(&store, "message_picture"), 0);
        assert_eq!(store.collect_garbage().expect("gc"), 1);
        assert_eq!(count(&store, "picture"), 0);
        assert_eq!(count(&store, "message"), 1);
    }

    #[test]
    fn references_are_listed_by_range_and_found_by_key() {
        use crate::history::hash::ref_key;
        let store = Store::in_memory().expect("store");
        for at in [10, 20, 30, 40] {
            store
                .insert(&record("Lobby", at, &format!("m{at}")))
                .expect("insert");
        }
        store
            .insert_backfilled(
                &record("Lobby", 50, "late"),
                &Origin {
                    name: "Bot".to_owned(),
                    cert: "cc".to_owned(),
                },
                60,
            )
            .expect("backfilled");
        let times = |refs: Vec<([u8; REF_KEY_LEN], i64)>| -> Vec<i64> {
            refs.into_iter().map(|r| r.1).collect()
        };
        let back = store
            .refs_between("Lobby", (10, 50), 2, true, 8192)
            .expect("refs");
        assert_eq!(times(back), [30, 40], "newest two, oldest first");
        let fwd = store
            .refs_between("Lobby", (10, 50), 2, false, 8192)
            .expect("refs");
        assert_eq!(times(fwd), [10, 20], "oldest two");
        assert_eq!(
            times(
                store
                    .refs_between("Lobby", (0, 100), 10, true, 2)
                    .expect("refs")
            ),
            Vec::<i64>::new(),
            "bodies over the limit are not listed"
        );
        let late = record("Lobby", 50, "late");
        let key = ref_key(&Content {
            channel: "Lobby",
            sender_name: &late.sender_name,
            sender_cert_hash: late.sender_cert.as_deref(),
            sent_at: 50,
            body: "late",
        });
        let found = store.messages_by_ref("Lobby", &key, 45, 56).expect("found");
        assert_eq!(found.len(), 1);
        assert!(found[0].backfilled);
        assert_eq!(found[0].body, "late");
        assert!(
            store
                .messages_by_ref("Lobby", &key, 0, 50)
                .expect("none")
                .is_empty()
        );
        assert!(
            store
                .messages_by_ref("Raid", &key, 0, 100)
                .expect("none")
                .is_empty()
        );
    }

    #[test]
    fn a_search_runs_on_its_own_connection_and_never_waits_for_a_write() {
        let dir = tempfile::tempdir().expect("dir");
        let store = Store::open(&dir.path().join("history.sqlite3")).expect("open");
        store
            .insert(&record("Lobby", 1000, "first zebra"))
            .expect("insert");
        let mut searcher = store.searcher().expect("searcher");
        let hits = |searcher: &mut Searcher| {
            searcher
                .search(
                    "Lobby",
                    &["zebra".to_owned()],
                    (0, i64::MAX),
                    50,
                    std::time::Duration::from_secs(2),
                )
                .expect("search")
                .expect("in time")
                .0
                .len()
        };
        // A write transaction is open on the store: the search does not wait for it.
        store
            .conn
            .execute_batch("BEGIN IMMEDIATE; UPDATE meta SET next_seq = next_seq;")
            .expect("write");
        assert_eq!(hits(&mut searcher), 1);
        store.conn.execute_batch("COMMIT").expect("commit");
        store
            .insert(&record("Lobby", 2000, "second zebra"))
            .expect("insert");
        assert_eq!(hits(&mut searcher), 2, "it sees what was stored since");
    }

    #[test]
    fn the_bundled_sqlite_has_fts5_with_the_trigram_tokenizer() {
        let conn = Connection::open_in_memory().expect("db");
        conn.execute_batch(
            "CREATE VIRTUAL TABLE t USING fts5(text, tokenize = 'trigram');
             INSERT INTO t (rowid, text) VALUES (1, 'Hello Wörld'), (2, 'other');",
        )
        .expect("fts5 trigram");
        let found: i64 = conn
            .query_row("SELECT rowid FROM t WHERE t MATCH '\"LLO W\"'", [], |row| {
                row.get(0)
            })
            .expect("match");
        assert_eq!(found, 1);
    }

    #[test]
    fn a_version_3_database_gets_the_index_and_the_change_log_and_keeps_its_rows() {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("history.sqlite3");
        {
            let store = Store::open(&path).expect("open");
            for (i, body) in ["first zebra", "second zebra", "<img src=\"x\">"]
                .iter()
                .enumerate()
            {
                store
                    .insert(&record("Lobby", i64::try_from(i).expect("i") * 1000, body))
                    .expect("insert");
            }
            // Back to what schema version 3 had.
            store
                .conn
                .execute_batch(
                    "DROP TRIGGER message_fts_deleted; DROP TRIGGER message_fts_edited;
                     DROP TABLE message_fts; DROP TABLE search_fill; DROP TABLE meta;
                     DROP TABLE change; DROP TABLE tombstone; DROP TABLE hidden_message;
                     ALTER TABLE message DROP COLUMN orig_ref_key;
                     ALTER TABLE message DROP COLUMN edited_at;
                     ALTER TABLE message DROP COLUMN edit_rev;
                     PRAGMA user_version = 3;",
                )
                .expect("downgrade");
        }
        let terms = ["zebra".to_owned()];
        let search = |store: &Store| {
            store
                .searcher()
                .expect("searcher")
                .search(
                    "Lobby",
                    &terms,
                    (0, i64::MAX),
                    50,
                    std::time::Duration::from_secs(2),
                )
                .expect("search")
                .expect("in time")
                .0
                .len()
        };
        let store = Store::open(&path).expect("migrate");
        let version: i64 = store
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .expect("version");
        assert_eq!(version, SCHEMA_VERSION);
        assert_eq!(count(&store, "message"), 3, "every row kept");
        assert_eq!(search(&store), 0, "the index starts empty");
        store
            .insert(&record("Lobby", 5000, "new zebra"))
            .expect("insert");
        assert_eq!(search(&store), 1, "new rows are indexed at once");
        assert_eq!(store.fill_search_index(2).expect("fill"), 2);
        assert_eq!(store.fill_search_index(2).expect("fill"), 1);
        assert_eq!(store.fill_search_index(2).expect("fill"), 0);
        assert_eq!(search(&store), 3);
        let epoch = store.epoch().expect("epoch");
        drop(store);
        let store = Store::open(&path).expect("reopen");
        assert_eq!(store.epoch().expect("epoch"), epoch, "the epoch is kept");
        assert_eq!(
            store.fill_search_index(500).expect("fill"),
            0,
            "progress is kept"
        );
    }
}
