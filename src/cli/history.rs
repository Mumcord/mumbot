//! History test commands: author a change notice like a Mumcord client, react and unreact live
//! (also floods and invalid emoji; Mumcord spec 27 MB-27.10), act as a dishonest history holder
//! that serves invented change and reaction records (Mumcord spec 21 MB-21.12, AC-21.19; spec
//! 27 MB-27.10), and carry out a change on a history bot's database file (spec 07 FR-7.62, for
//! AC-7.14 and Mumcord's AC-16.21). The main build has none of them.

use std::collections::HashSet;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::Subcommand;
use mumble_client_protocol::{Event, ServerState};
use mumbot::Bot;
use mumbot::checks::{find_user, resolve_channel};
use mumbot::history::core::{DATA_ID2, HIST2_FEATURE, channel_key};
use mumbot::history::hash::{Content, ref_key};
use mumbot::history::msgedit::{self, Change, MessageRef, Notice};
use mumbot::history::now_millis;
use mumbot::history::react::{self, Action};
use mumbot::history::slices::{Assembled, Slicing};
use mumbot::history::store::{Change as StoreChange, ChangeKind, Store, Trust};
use mumbot::history::v2::{self, Answer, ChangeRecord, ChangeWhat, DenyReason, Request};
use mumbot::history::wire::{self, Packet};
use mumbot::peer::wire::HELLO_ID;
use serde::Deserialize;

/// The slow carrier's envelope (Mumcord `mumcord.history2`).
const SLOW: Slicing = Slicing {
    version: 2,
    max_document: 64 * 1024,
};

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
    /// Send reaction notices (`mumcord.react`) for a channel message, to the named users only:
    /// one per emoji, `--count` times each, without pacing (floods) and without checking the
    /// emoji (invalid ones).
    React {
        /// The channel the message went to (default: the current one).
        #[arg(long)]
        channel: Option<String>,
        /// The message's author by user name (default: this bot); must be online.
        #[arg(long)]
        author: Option<String>,
        /// The HTML of the message as it was originally sent.
        #[arg(long)]
        text: String,
        /// When the message was sent, Unix milliseconds by this machine's clock.
        #[arg(long)]
        sent_at: i64,
        /// The emoji; repeat for several.
        #[arg(long = "emoji", required = true)]
        emoji: Vec<String>,
        /// Remove the reactions instead of adding them.
        #[arg(long)]
        remove: bool,
        /// How often each notice is sent.
        #[arg(long, default_value_t = 1)]
        count: u32,
        /// Receivers by name; repeat for several.
        #[arg(long, required = true)]
        to: Vec<String>,
    },
    /// Act as a dishonest history holder for a while: announce `hist2` (and `react` when a
    /// record is a reaction), offer nothing to history requests and answer every `changes`
    /// request for the channel with invented records of the author's messages. Prints
    /// `served changes to <name>` per answer.
    HistoryForge {
        /// The channel whose change list is invented (default: the current one).
        #[arg(long)]
        channel: Option<String>,
        /// The author the records name, by user name; must be online with a certificate.
        #[arg(long)]
        author: String,
        /// One invented record as JSON: `{"text": "<original HTML>", "sent_at": <ms>}` and
        /// optionally `"edit": "<new HTML>"` (without it a deletion), `"rev"` (default 1) and
        /// `"at"` (when the change was made, default now). With `"react": "<emoji>"` it is a
        /// reaction instead, by `"by": "<user name>"` (default the author, online with a
        /// certificate), added unless `"on": false`. Repeat for several.
        #[arg(long = "record", required = true)]
        records: Vec<String>,
        /// How long to serve, in seconds.
        #[arg(long, default_value_t = 60.0)]
        seconds: f64,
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

pub async fn run(bot: &Bot, command: Command) -> Result<()> {
    match command {
        Command::HistoryForge {
            channel,
            author,
            records,
            seconds,
        } => forge(bot, channel.as_deref(), &author, &records, seconds).await,
        command @ Command::React { .. } => react(bot, command),
        command => msg_edit(bot, command),
    }
}

/// One invented record as given on the command line.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Forged {
    text: String,
    sent_at: i64,
    edit: Option<String>,
    rev: Option<u32>,
    at: Option<i64>,
    react: Option<String>,
    by: Option<String>,
    on: Option<bool>,
}

/// The change records `forged` describes, of messages of the author `name` with the
/// certificate `cert` in the channel `key`, numbered from 1. `reactor` gives the certificate of
/// a reactor named in a record.
fn forged_records(
    forged: &[String],
    key: &str,
    name: &str,
    cert: &str,
    now: i64,
    reactor: impl Fn(&str) -> Result<String>,
) -> Result<Vec<ChangeRecord>> {
    forged
        .iter()
        .zip(1..)
        .map(|(json, q)| {
            let forged: Forged =
                serde_json::from_str(json).with_context(|| format!("--record {json}"))?;
            let (what, by) = match forged.react {
                Some(emoji) => (
                    ChangeWhat::React {
                        emoji,
                        on: forged.on.unwrap_or(true),
                    },
                    match &forged.by {
                        Some(who) => reactor(who)?,
                        None => cert.to_owned(),
                    },
                ),
                None if forged.by.is_some() || forged.on.is_some() => {
                    bail!("--record {json}: \"by\" and \"on\" belong to a reaction")
                }
                None => (
                    match forged.edit {
                        Some(body) => ChangeWhat::Edit { body: Some(body) },
                        None => ChangeWhat::Delete,
                    },
                    cert.to_owned(),
                ),
            };
            Ok(ChangeRecord {
                q,
                rev: match what {
                    ChangeWhat::React { .. } => 0,
                    _ => forged.rev.unwrap_or(1).max(1),
                },
                what,
                m: MessageRef {
                    k: ref_key(&Content {
                        channel: key,
                        sender_name: name,
                        sender_cert_hash: Some(cert),
                        sent_at: forged.sent_at,
                        body: &forged.text,
                    }),
                    ts: forged.sent_at,
                },
                at: forged.at.unwrap_or(now),
                by,
                qk: Vec::new(),
            })
        })
        .collect()
}

/// The answer of the dishonest holder with the change log `records` and epoch `epoch` to a
/// slow-carrier request for `channel`: the records from the asked cursor on, as an honest
/// holder pages its log; anything else is not offered.
fn forged_answer(records: &[ChangeRecord], epoch: u64, channel: u32, request: &Request) -> Answer {
    match request {
        Request::Changes {
            channel: asked,
            since,
            ..
        } if *asked == channel => {
            let from = since.filter(|(e, _)| *e == epoch).map_or(1, |(_, q)| q);
            Answer::Changes {
                epoch,
                next: records.len() as u64 + 1,
                more: false,
                reset: since.is_some_and(|(e, _)| e != epoch),
                records: records.iter().filter(|r| r.q >= from).cloned().collect(),
            }
        }
        _ => Answer::Deny {
            why: DenyReason::Unsupported,
        },
    }
}

/// `history-forge`: serves the invented change list for `seconds`.
async fn forge(
    bot: &Bot,
    channel: Option<&str>,
    author: &str,
    records: &[String],
    seconds: f64,
) -> Result<()> {
    let mut events = bot.subscribe();
    let state = bot.state();
    let channel_id = match channel {
        Some(name) => resolve_channel(&state, name)?,
        None => state.own_user().context("not logged in")?.channel_id,
    };
    let key = channel_key(&state, channel_id).context("unknown channel")?;
    let author = find_user(&state, author).with_context(|| format!("no user {author:?}"))?;
    let cert = author
        .cert_hash
        .clone()
        .context("the author has no certificate")?;
    let reactor = |name: &str| {
        find_user(&state, name)
            .and_then(|user| user.cert_hash.clone())
            .with_context(|| format!("no user {name:?} with a certificate"))
    };
    let records = forged_records(records, &key, &author.name, &cert, now_millis(), reactor)?;
    // Any number that is not the epoch of a real log; the time is good enough for a test.
    let epoch = now_millis().unsigned_abs() ^ u64::from(std::process::id());
    let features: &[&str] = if records
        .iter()
        .any(|r| matches!(r.what, ChangeWhat::React { .. }))
    {
        &[HIST2_FEATURE, react::FEATURE]
    } else {
        &[HIST2_FEATURE]
    };
    let hello = serde_json::json!({"app": "mumcord", "v": 1, "features": features})
        .to_string()
        .into_bytes();
    let own = state.session;
    let others: Vec<u32> = state
        .users
        .keys()
        .copied()
        .filter(|&s| Some(s) != own)
        .collect();
    bot.handle()
        .send_plugin_data(&others, HELLO_ID, hello.clone())?;
    let mut greeted: HashSet<u32> = others.into_iter().collect();
    let mut assembler = SLOW.assembler();
    let deadline = tokio::time::Instant::now()
        + Duration::try_from_secs_f64(seconds).context("bad duration")?;
    loop {
        let event = tokio::select! {
            () = tokio::time::sleep_until(deadline) => return Ok(()),
            event = events.recv() => event,
        };
        let data = match event {
            Ok(Event::PluginData(data)) => data,
            Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
            Err(tokio::sync::broadcast::error::RecvError::Closed) => bail!("disconnected"),
        };
        let Some(sender) = data.sender.filter(|&s| Some(s) != own) else {
            continue;
        };
        if data.data_id == HELLO_ID {
            // Newcomers greet first; they learn about `hist2` from the answer.
            if greeted.insert(sender) {
                bot.handle()
                    .send_plugin_data(&[sender], HELLO_ID, hello.clone())?;
            }
        } else if data.data_id == wire::DATA_ID {
            // A holder of the round, with nothing to offer: it is then asked for its changes.
            if let Ok(Packet::AvailabilityRequest { req, channel, .. }) = wire::decode(&data.data) {
                let offer = Packet::Availability {
                    req,
                    channel,
                    count: 0,
                    oldest: 0,
                    newest: 0,
                    now: Some(now_millis()),
                };
                bot.handle()
                    .send_plugin_data(&[sender], wire::DATA_ID, wire::encode(&offer))?;
            }
        } else if data.data_id == DATA_ID2 {
            let Ok(slice) = SLOW.decode_packet(&data.data) else {
                continue;
            };
            let id = slice.id;
            let Assembled::Document(document) = assembler.push(sender, slice) else {
                continue;
            };
            let answer = match v2::decode_request(&document) {
                Ok(request) => forged_answer(&records, epoch, channel_id, &request),
                Err(_) => Answer::Deny {
                    why: DenyReason::Unsupported,
                },
            };
            if matches!(answer, Answer::Changes { .. }) {
                let name = bot.state().users.get(&sender).map(|u| u.name.clone());
                println!("served changes to {}", name.unwrap_or_default());
            }
            for packet in SLOW.packets(id, &v2::encode_answer(&answer, true)) {
                bot.handle().send_plugin_data(&[sender], DATA_ID2, packet)?;
            }
        }
    }
}

fn msg_edit(bot: &Bot, command: Command) -> Result<()> {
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

/// `react`: sends the reaction notices; the reactor is this bot, as the server reports it.
fn react(bot: &Bot, command: Command) -> Result<()> {
    let Command::React {
        channel,
        author,
        text,
        sent_at,
        emoji,
        remove,
        count,
        to,
    } = command
    else {
        bail!("not a reaction");
    };
    let state = bot.state();
    let own = state.own_user().context("not logged in")?;
    let channel_id = match &channel {
        Some(name) => resolve_channel(&state, name)?,
        None => own.channel_id,
    };
    let key = channel_key(&state, channel_id).context("unknown channel")?;
    let author = match &author {
        Some(name) => find_user(&state, name).with_context(|| format!("no user {name:?}"))?,
        None => own,
    };
    let message = MessageRef {
        k: ref_key(&Content {
            channel: &key,
            sender_name: &author.name,
            sender_cert_hash: author.cert_hash.as_deref(),
            sent_at,
            body: &text,
        }),
        ts: sent_at,
    };
    let receivers = sessions(&state, &to)?;
    let mut id = 1;
    for _ in 0..count {
        for emoji in &emoji {
            let now = now_millis();
            let notice = react::Notice {
                action: if remove { Action::Remove } else { Action::Add },
                channel: Some(key.clone()),
                message,
                now,
                at: now,
                emoji: emoji.clone(),
            };
            let document = react::encode(&notice).context("the notice is too large")?;
            for packet in react::packets(id, &document) {
                bot.handle()
                    .send_plugin_data(&receivers, react::DATA_ID, packet)?;
            }
            id = id.wrapping_add(1);
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    const CERT: &str = "0123456789abcdef0123456789abcdef01234567";

    #[test]
    fn invented_records_name_the_authors_messages_and_page_like_a_log() {
        let records = forged_records(
            &[
                r#"{"text": "hello", "sent_at": 1000}"#.to_owned(),
                r#"{"text": "teh", "sent_at": 2000, "edit": "the", "rev": 2, "at": 2500}"#
                    .to_owned(),
            ],
            "Lobby",
            "Alice",
            CERT,
            9000,
            no_reactor,
        )
        .expect("records");
        assert_eq!(records[0].what, ChangeWhat::Delete);
        assert_eq!((records[0].q, records[0].at, records[0].rev), (1, 9000, 1));
        assert_eq!(
            records[0].m.k,
            ref_key(&Content {
                channel: "Lobby",
                sender_name: "Alice",
                sender_cert_hash: Some(CERT),
                sent_at: 1000,
                body: "hello",
            })
        );
        assert_eq!(
            (records[1].what.clone(), records[1].at, records[1].rev),
            (
                ChangeWhat::Edit {
                    body: Some("the".into())
                },
                2500,
                2
            )
        );
        let changes = |since| Request::Changes {
            channel: 1,
            since,
            limit: 100,
        };
        let Answer::Changes {
            next,
            reset,
            records: all,
            ..
        } = forged_answer(&records, 7, 1, &changes(None))
        else {
            panic!("changes expected");
        };
        assert_eq!((next, reset, all.len()), (3, false, 2));
        let Answer::Changes { records: rest, .. } =
            forged_answer(&records, 7, 1, &changes(Some((7, 2))))
        else {
            panic!("changes expected");
        };
        assert_eq!(rest.len(), 1);
        let Answer::Changes { reset, .. } = forged_answer(&records, 7, 1, &changes(Some((8, 2))))
        else {
            panic!("changes expected");
        };
        assert!(reset);
        assert_eq!(
            forged_answer(&records, 7, 2, &changes(None)),
            Answer::Deny {
                why: DenyReason::Unsupported
            }
        );
        assert!(forged_records(&["{}".to_owned()], "Lobby", "Alice", CERT, 0, no_reactor).is_err());
    }

    fn no_reactor(name: &str) -> Result<String> {
        bail!("no user {name:?}")
    }

    #[test]
    fn invented_reactions_name_the_reactor_and_read_back_as_reactions() {
        const DAVE: &str = "dddddddddddddddddddddddddddddddddddddddd";
        let reactor = |name: &str| match name {
            "Dave" => Ok(DAVE.to_owned()),
            _ => no_reactor(name),
        };
        let records = forged_records(
            &[
                r#"{"text": "hello", "sent_at": 1000, "react": "👎", "by": "Dave"}"#.to_owned(),
                r#"{"text": "hello", "sent_at": 1000, "react": "👍", "on": false}"#.to_owned(),
                r#"{"text": "hello", "sent_at": 1000}"#.to_owned(),
            ],
            "Lobby",
            "Alice",
            CERT,
            9000,
            reactor,
        )
        .expect("records");
        assert_eq!(
            (
                records[0].what.clone(),
                records[0].by.as_str(),
                records[0].rev
            ),
            (
                ChangeWhat::React {
                    emoji: "👎".into(),
                    on: true
                },
                DAVE,
                0
            )
        );
        assert_eq!(
            (records[1].what.clone(), records[1].by.as_str()),
            (
                ChangeWhat::React {
                    emoji: "👍".into(),
                    on: false
                },
                CERT
            )
        );
        assert_eq!(records[0].m, records[2].m, "the same message");
        let answer = forged_answer(
            &records,
            7,
            1,
            &Request::Changes {
                channel: 1,
                since: None,
                limit: 100,
            },
        );
        let document = v2::encode_answer(&answer, true);
        assert_eq!(v2::decode_answer(&document).expect("answer").answer, answer);
        let unknown = r#"{"text": "x", "sent_at": 1, "react": "👍", "by": "Eve"}"#.to_owned();
        assert!(forged_records(&[unknown], "Lobby", "Alice", CERT, 0, reactor).is_err());
        let stray = r#"{"text": "x", "sent_at": 1, "on": false}"#.to_owned();
        assert!(forged_records(&[stray], "Lobby", "Alice", CERT, 0, reactor).is_err());
    }
}
