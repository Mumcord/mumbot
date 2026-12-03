//! History test commands: author a change notice like a Mumcord client (Mumcord spec 21,
//! MB-21.12), and carry out a change on a history bot's database file (spec 07 FR-7.62, for
//! AC-7.14 and Mumcord's AC-16.21). The main build has neither.

use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::Subcommand;
use mumble_client_protocol::ServerState;
use mumbot::Bot;
use mumbot::checks::{find_user, resolve_channel};
use mumbot::history::core::channel_key;
use mumbot::history::hash::{Content, ref_key};
use mumbot::history::msgedit::{self, Change, MessageRef, Notice};
use mumbot::history::now_millis;
use mumbot::history::store::{Change as StoreChange, ChangeKind, Store, Trust};

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Send an edit or deletion notice (`mumcord.msgedit`) for a channel message this bot sent,
    /// to the named users only.
    MsgEdit {
        /// The channel the message went to (default: the current one).
        #[arg(long)]
        channel: Option<String>,
        /// The HTML of the message as it was originally sent.
        #[arg(long)]
        text: String,
        /// When the message was sent, Unix milliseconds by this machine's clock.
        #[arg(long)]
        sent_at: i64,
        /// The new HTML; without it the notice is a deletion.
        #[arg(long)]
        edit: Option<String>,
        #[arg(long, default_value_t = 1)]
        rev: u32,
        /// Receivers by name; repeat for several.
        #[arg(long, required = true)]
        to: Vec<String>,
    },
    /// Carry out a change on a history database file as its author did it, without a server.
    /// Stop the bot that uses the file first.
    HistoryChange {
        #[arg(long)]
        database: PathBuf,
        /// The channel key: the channel's path below the root, joined with `/`.
        #[arg(long)]
        channel: String,
        /// The message's reference key as originally sent, 32 hex characters.
        #[arg(long)]
        key: String,
        /// The message's send time as the database holds it, Unix milliseconds.
        #[arg(long)]
        sent_at: i64,
        /// The author's certificate hash.
        #[arg(long)]
        by: String,
        /// The new body; without it the change is a deletion.
        #[arg(long)]
        edit: Option<String>,
        #[arg(long, default_value_t = 1)]
        rev: u32,
    },
}

impl Command {
    /// Whether the command works without a connection.
    pub fn offline(&self) -> bool {
        matches!(self, Command::HistoryChange { .. })
    }
}

/// Runs `history-change`, which needs no server; prints what it did.
pub fn run_offline(command: Command) -> Result<()> {
    let Command::HistoryChange {
        database,
        channel,
        key,
        sent_at,
        by,
        edit,
        rev,
    } = command
    else {
        bail!("this command needs a server");
    };
    let ref_key: [u8; 16] = (0..key.len())
        .step_by(2)
        .map(|i| {
            key.get(i..i + 2)
                .and_then(|pair| u8::from_str_radix(pair, 16).ok())
        })
        .collect::<Option<Vec<u8>>>()
        .and_then(|bytes| bytes.try_into().ok())
        .context("--key must be 32 hex characters")?;
    let store = Store::open(&database)?;
    let now = now_millis();
    let change = StoreChange {
        channel,
        key: ref_key,
        sent_at,
        at: now,
        by,
        rev,
        quote_keys: Vec::new(),
        kind: edit.map_or(ChangeKind::Delete, ChangeKind::Edit),
    };
    let applied = store.apply_change(&change, Trust::Author, now)?;
    store.checkpoint()?;
    println!("{applied:?}");
    Ok(())
}

pub fn run(bot: &Bot, command: Command) -> Result<()> {
    let Command::MsgEdit {
        channel,
        text,
        sent_at,
        edit,
        rev,
        to,
    } = command
    else {
        bail!("history-change runs without a server");
    };
    let state = bot.state();
    let own = state.own_user().context("not logged in")?;
    let channel_id = match &channel {
        Some(name) => resolve_channel(&state, name)?,
        None => own.channel_id,
    };
    let key = channel_key(&state, channel_id).context("unknown channel")?;
    let reference = MessageRef {
        k: ref_key(&Content {
            channel: &key,
            sender_name: &own.name,
            sender_cert_hash: own.cert_hash.as_deref(),
            sent_at,
            body: &text,
        }),
        ts: sent_at,
    };
    let now = now_millis();
    let notice = Notice {
        change: edit.map_or(Change::Delete, |body| Change::Edit { body }),
        channel: Some(key),
        message: reference,
        now,
        at: now,
        rev,
        quote_keys: Vec::new(),
    };
    let receivers = sessions(&state, &to)?;
    let document = msgedit::encode(&notice).context("the notice is too large")?;
    for packet in msgedit::packets(1, &document) {
        bot.handle()
            .send_plugin_data(&receivers, msgedit::DATA_ID, packet)?;
    }
    Ok(())
}

fn sessions(state: &ServerState, names: &[String]) -> Result<Vec<u32>> {
    names
        .iter()
        .map(|name| {
            find_user(state, name)
                .map(|user| user.session)
                .with_context(|| format!("no user {name:?} connected"))
        })
        .collect()
}
