//! The search index (spec 07 FR-7.52, FR-7.53): SQLite FTS5 with the trigram tokenizer over the
//! plain text of every stored message ([`plain_text`]), written in the transaction that writes
//! the message and dropped with it by triggers. The index is contentless: it holds no copy of
//! the text, so a deleted message leaves nothing readable behind in it. Rows stored before schema version 4 are indexed
//! in the background, newest first, below the marker in `search_fill`.
//!
//! Searches run on a [`Searcher`]: a read-only connection of their own, so a long search never
//! holds up recording and answering on the store's connection (write-ahead log: readers and
//! the writer do not wait for each other).

use std::time::{Duration, Instant};

use anyhow::Result;
use rusqlite::{Connection, ErrorCode, OpenFlags, OptionalExtension, params};

use super::{Source, Store};
use crate::history::hash::{REF_KEY_LEN, plain_text};

/// SQLite virtual machine steps between two looks at the clock of a running search.
const PROGRESS_STEPS: i32 = 10_000;

/// One search hit: the message and its plain text, from which the excerpt is cut.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub key: [u8; REF_KEY_LEN],
    pub sent_at: i64,
    pub sender_name: String,
    pub sender_cert: Option<String>,
    pub text: String,
}

/// Adds the plain text of message `id` unless it has none or is indexed already.
fn index_text(conn: &Connection, id: i64, body: &str) -> rusqlite::Result<()> {
    let text = plain_text(body);
    if text.is_empty() {
        return Ok(());
    }
    conn.prepare_cached(
        "INSERT INTO message_fts (rowid, text)
         SELECT ?1, ?2 WHERE NOT EXISTS (SELECT 1 FROM message_fts WHERE rowid = ?1)",
    )?
    .execute(params![id, text])?;
    Ok(())
}

/// The FTS5 query for `terms`: every term one quoted phrase, so it is matched as literal text
/// and nothing a user types is read as query syntax, and all of them required.
fn match_query(terms: &[String]) -> String {
    terms
        .iter()
        .map(|term| format!("\"{}\"", term.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(" AND ")
}

impl Store {
    /// Turns the index on or off (config key `search`, FR-7.57). Off empties it, so nothing
    /// searchable is kept; turned on again, every stored message is indexed anew in the
    /// background.
    pub fn set_search(&self, on: bool) -> Result<()> {
        self.search.set(on);
        if on {
            self.conn.execute(
                "UPDATE search_fill SET below = (SELECT COALESCE(MAX(id), 0) + 1 FROM message)
                 WHERE below IS NULL",
                [],
            )?;
        } else {
            self.conn
                .execute_batch("DELETE FROM message_fts; UPDATE search_fill SET below = NULL;")?;
        }
        Ok(())
    }

    /// Merges the index so the entries of deleted messages give their space back: FTS5 only
    /// marks them deleted until its segments are merged.
    pub fn optimize_index(&self) -> Result<()> {
        self.conn.execute(
            "INSERT INTO message_fts (message_fts) VALUES ('optimize')",
            [],
        )?;
        Ok(())
    }

    /// Indexes the stored body of message `id` inside the caller's transaction.
    pub(super) fn index(&self, conn: &Connection, id: i64, body: &str) -> Result<()> {
        if self.search.get() {
            index_text(conn, id, body)?;
        }
        Ok(())
    }

    /// Indexes up to `batch` of the messages stored before the index existed, newest first,
    /// and returns how many it went through; 0 once all are indexed (FR-7.53). The progress is
    /// kept in the database, so a restart goes on from there.
    pub fn fill_search_index(&self, batch: u32) -> Result<usize> {
        let below: Option<i64> = self
            .conn
            .query_row("SELECT below FROM search_fill", [], |row| row.get(0))
            .optional()?
            .flatten();
        let Some(below) = below.filter(|&b| b > 1 && self.search.get()) else {
            return Ok(0);
        };
        let rows: Vec<(i64, String)> = self
            .conn
            .prepare("SELECT id, body FROM message WHERE id < ?1 ORDER BY id DESC LIMIT ?2")?
            .query_map(params![below, batch], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let tx = self.conn.unchecked_transaction()?;
        for (id, body) in &rows {
            index_text(&tx, *id, body)?;
        }
        let next = rows.last().map_or(1, |(id, _)| *id);
        tx.execute("UPDATE search_fill SET below = ?1", [next])?;
        tx.commit()?;
        Ok(rows.len())
    }

    /// A read-only connection to this store's database for searches.
    pub fn searcher(&self) -> Result<Searcher> {
        let conn = match &self.source {
            Source::File(path) => Connection::open_with_flags(
                path,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?,
            Source::Memory(uri) => Connection::open_with_flags(
                uri,
                OpenFlags::SQLITE_OPEN_READ_ONLY
                    | OpenFlags::SQLITE_OPEN_URI
                    | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?,
        };
        conn.execute_batch("PRAGMA query_only = ON;")?;
        Ok(Searcher { conn })
    }
}

/// A read-only connection for searches ([`Store::searcher`]).
pub struct Searcher {
    conn: Connection,
}

impl Searcher {
    /// The messages of `channel` sent in `[from, to)` whose plain text contains every term
    /// (case folded by the index), newest first: at most `limit`, and whether more exist.
    /// Gives up with `Ok(None)` after `timeout` (FR-7.55).
    pub fn search(
        &mut self,
        channel: &str,
        terms: &[String],
        (from, to): (i64, i64),
        limit: u32,
        timeout: Duration,
    ) -> Result<Option<(Vec<Found>, bool)>> {
        if terms.is_empty() || limit == 0 || from >= to {
            return Ok(Some((Vec::new(), false)));
        }
        let deadline = Instant::now() + timeout;
        self.conn
            .progress_handler(PROGRESS_STEPS, Some(move || Instant::now() > deadline))?;
        let found = self.search_rows(channel, terms, (from, to), limit);
        self.conn
            .progress_handler(PROGRESS_STEPS, None::<fn() -> bool>)?;
        let mut found = match found {
            Ok(found) => found,
            Err(rusqlite::Error::SqliteFailure(error, _))
                if error.code == ErrorCode::OperationInterrupted =>
            {
                return Ok(None);
            }
            Err(error) => return Err(error.into()),
        };
        let more = found.len() > limit as usize;
        found.truncate(limit as usize);
        Ok(Some((found, more)))
    }

    fn search_rows(
        &self,
        channel: &str,
        terms: &[String],
        (from, to): (i64, i64),
        limit: u32,
    ) -> rusqlite::Result<Vec<Found>> {
        // CROSS JOIN keeps the index first, so a common term never makes SQLite walk the
        // channel by time and run the match once per message (as Mumcord's search).
        let mut stmt = self.conn.prepare_cached(
            "SELECT m.ref_key, m.sent_at, m.sender_name, m.sender_cert, m.body
             FROM message_fts f
             CROSS JOIN message m ON m.id = f.rowid
             WHERE message_fts MATCH ?1 AND m.channel = ?2
               AND m.sent_at >= ?3 AND m.sent_at < ?4 AND m.ref_key IS NOT NULL
             ORDER BY m.sent_at DESC, m.id DESC
             LIMIT ?5",
        )?;
        let rows = stmt.query_map(
            params![match_query(terms), channel, from, to, i64::from(limit) + 1],
            |row| {
                Ok((
                    row.get::<_, Vec<u8>>(0)?,
                    Found {
                        key: [0; REF_KEY_LEN],
                        sent_at: row.get(1)?,
                        sender_name: row.get(2)?,
                        sender_cert: row.get(3)?,
                        text: plain_text(&row.get::<_, String>(4)?),
                    },
                ))
            },
        )?;
        let mut found = Vec::new();
        for row in rows {
            let (key, hit) = row?;
            // Written by this store, always 16 bytes; anything else is not served.
            if let Ok(key) = key.try_into() {
                found.push(Found { key, ..hit });
            }
        }
        Ok(found)
    }
}
