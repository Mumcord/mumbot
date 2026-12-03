//! The local message store: one SQLite file with the recorded channel messages.
//!
//! Every stored field is listed in `docs/history.md`. The file is created owner-only on Unix,
//! because it holds chat contents.

use std::path::Path;

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};

/// Schema version in `PRAGMA user_version`. Version 2 (spec 06) added the origin columns of
/// backfilled messages and the table `channel_state`.
const SCHEMA_VERSION: i64 = 2;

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

/// A message's send time and, if it was backfilled, who supplied it and when.
#[cfg(test)]
pub type Sourced = (i64, Option<(Origin, i64)>);

pub struct Store {
    conn: Connection,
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
        Self::init(conn)
    }

    /// A store that lives in memory (tests).
    pub fn in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(mut conn: Connection) -> Result<Self> {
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
        Ok(Self { conn })
    }

    pub fn insert(&self, record: &Record) -> Result<()> {
        self.conn.execute(
            "INSERT INTO message (channel, sent_at, sender_name, sender_cert, body)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                record.channel,
                record.sent_at,
                record.sender_name,
                record.sender_cert,
                record.body
            ],
        )?;
        Ok(())
    }

    /// Stores a message `origin` supplied at `now`; `record.sent_at` is the holder's send time
    /// (FR-6.15, FR-6.16).
    pub fn insert_backfilled(&self, record: &Record, origin: &Origin, now: i64) -> Result<()> {
        self.conn.execute(
            "INSERT INTO message
                 (channel, sent_at, sender_name, sender_cert, body,
                  origin_name, origin_cert, backfilled_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                record.channel,
                record.sent_at,
                record.sender_name,
                record.sender_cert,
                record.body,
                origin.name,
                origin.cert,
                now
            ],
        )?;
        Ok(())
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
        Ok(rows.collect::<rusqlite::Result<_>>()?)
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
            assert_eq!(version, 2);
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
            .pragma_update(None, "user_version", 3)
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
}
