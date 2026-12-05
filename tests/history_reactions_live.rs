//! Reactions of the history bot (Mumcord spec 27 MB-27.1 … MB-27.10) against the local test
//! server. Start the server first (`testenv/up.sh`), then:
//! `MUMBOT_LIVE=1 cargo test --features tester --test history_reactions_live -- --ignored`
//!
//! Alice posts in Lobby; Carol joins and announces `hist2` and `react` like a Mumcord client. A
//! tester reacts to Alice's message with `react`, also with invalid emoji and a flood; Carol
//! reads the reactions with `changes`, a client without `react` gets none, and Alice's deletion
//! erases them. The log names no emoji and no certificate. A dishonest holder of the tester
//! serves invented reaction records.

#![cfg(feature = "tester")]

use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use mumbot::history::hash::{Content, ref_key};
use mumbot::history::msgedit::{self, Change, Notice};
use mumbot::history::slices::{Assembled, Slicing};
use mumbot::history::v2::{self, Answer, ChangeRecord, ChangeWhat, MessageRef, Request};
use mumbot::history::{HistoryConfig, now_millis};
use mumbot::protocol::Event;
use mumbot::voice_settings::VoiceSettings;
use mumbot::webhook::{ChannelRef, ModulesConfig, ServerConfig, WebhookConfig};
use mumbot::{Bot, BotConfig, Module, UserCheck, env, modules};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
use tokio::sync::broadcast;

const SLOW: Slicing = Slicing {
    version: 2,
    max_document: 64 * 1024,
};
const SLOW_ID: &str = "mumcord.history2";
/// Distinct emoji for the flood; removals of reactions never added hit no cap.
const FLOOD: [&str; 30] = [
    "😀", "😃", "😄", "😁", "😆", "😅", "🤣", "😂", "🙂", "🙃", "🫠", "😉", "😊", "😇", "🥰", "😍",
    "🤩", "😘", "😗", "😚", "😙", "🥲", "😋", "😛", "😜", "🤪", "😝", "🤑", "🤗", "🤭",
];

fn live() -> bool {
    let on = std::env::var("MUMBOT_LIVE").is_ok_and(|v| v == "1");
    if !on {
        eprintln!("skipped: set MUMBOT_LIVE=1 and start testenv/up.sh");
    }
    on
}

/// Everything this process logs at debug level from the first call on (MB-27.8).
fn captured_log() -> Arc<Mutex<Vec<u8>>> {
    static LOG: OnceLock<Arc<Mutex<Vec<u8>>>> = OnceLock::new();
    Arc::clone(LOG.get_or_init(|| {
        let log = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&log);
        tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::new("mumbot=debug"))
            .with_ansi(false)
            .with_writer(move || Sink(Arc::clone(&sink)))
            .init();
        log
    }))
}

struct Sink(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Sink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn unique(prefix: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() & 0xff_ffff)
        .unwrap_or(0);
    format!("{prefix}-{:06x}", std::process::id() ^ nanos)
}

fn client(dir: &Path, name: &str) -> BotConfig {
    BotConfig {
        data_dir: Some(dir.to_owned()),
        ..BotConfig::new(name, env::test_port())
    }
}

fn history_config(dir: &Path, name: &str) -> Arc<WebhookConfig> {
    Arc::new(WebhookConfig {
        modules: ModulesConfig {
            enabled: vec![Module::History],
        },
        server: ServerConfig {
            host: env::HOST.to_owned(),
            port: env::test_port(),
            name: name.to_owned(),
            channel: Some("Lobby".to_owned()),
            data_dir: Some(dir.to_owned()),
            ..ServerConfig::default()
        },
        http: Default::default(),
        keys: Vec::new(),
        tokens: Vec::new(),
        peer: None,
        music: None,
        history: Some(HistoryConfig {
            channels: vec![ChannelRef::Name("Lobby".to_owned())],
            exclude: Vec::new(),
            retention_days: 0,
            max_messages_per_channel: 0,
            read_back_days: 0,
            max_database_mb: 0,
            database: Some(dir.join("history.sqlite3")),
            backfill: false,
            link: mumbot::history::config::Link::Off,
            max_requesters: 8,
            record_images: true,
            search: true,
            unconfirmed_deletion_days: 30,
            direct: None,
        }),
        plugins: None,
        voice: Default::default(),
    })
}

fn user_of(bot: &Bot, name: &str) -> (u32, Option<String>) {
    bot.state()
        .users
        .values()
        .find(|u| u.name == name)
        .map(|u| (u.session, u.cert_hash.clone()))
        .expect("user is online")
}

fn hello(bot: &Bot, to: u32, features: &[&str]) {
    let hello = serde_json::json!({"app": "mumcord", "v": 1, "features": features});
    bot.handle()
        .send_plugin_data(
            &[to],
            mumbot::peer::wire::HELLO_ID,
            hello.to_string().into_bytes(),
        )
        .expect("hello");
}

/// Sends `request` to `holder` on the slow carrier and waits for the reassembled answer.
async fn ask(
    bot: &Bot,
    events: &mut broadcast::Receiver<Event>,
    holder: u32,
    id: u32,
    request: &Request,
) -> Answer {
    for packet in SLOW.packets(id, &v2::encode_request(request)) {
        bot.handle()
            .send_plugin_data(&[holder], SLOW_ID, packet)
            .expect("send");
    }
    let mut assembler = SLOW.assembler();
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            if let Ok(Event::PluginData(data)) = events.recv().await
                && data.sender == Some(holder)
                && data.data_id == SLOW_ID
            {
                let slice = SLOW.decode_packet(&data.data).expect("slice");
                // Other ids are the bot's own requests (its change-list catch-up).
                if slice.id != id {
                    continue;
                }
                if let Assembled::Document(document) = assembler.push(holder, slice) {
                    return v2::decode_answer(&document).expect("answer").answer;
                }
            }
        }
    })
    .await
    .expect("answer within 20 s")
}

async fn changes(
    bot: &Bot,
    events: &mut broadcast::Receiver<Event>,
    holder: u32,
    id: u32,
    lobby: u32,
) -> Vec<ChangeRecord> {
    let request = Request::Changes {
        channel: lobby,
        since: None,
        limit: 100,
    };
    match ask(bot, events, holder, id, &request).await {
        Answer::Changes { records, .. } => records,
        other => panic!("changes expected, got {other:?}"),
    }
}

/// Starts the tester build with `script` on stdin; its stdout lines.
fn tester(
    dir: &Path,
    name: &str,
    script: String,
) -> (
    tokio::process::Child,
    tokio::io::Lines<tokio::io::BufReader<tokio::process::ChildStdout>>,
) {
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_mumbot"))
        .env("MUMBOT_DATA", dir)
        .args(["--port", &env::test_port().to_string()])
        .args(["--name", name, "script"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn the tester");
    let mut stdin = child.stdin.take().expect("stdin");
    tokio::spawn(async move {
        stdin.write_all(script.as_bytes()).await.expect("script");
    });
    let lines = tokio::io::BufReader::new(child.stdout.take().expect("stdout")).lines();
    (child, lines)
}

#[tokio::test]
#[ignore = "needs testenv and MUMBOT_LIVE=1"]
async fn reactions_are_recorded_live_served_to_react_clients_and_erased_with_the_message() {
    if !live() {
        return;
    }
    let log = captured_log();
    let dir = tempfile::tempdir().expect("tempdir");
    let (alice_name, carol_name, bot_name, reactor_name) = (
        unique("alice"),
        unique("carol"),
        unique("history"),
        unique("reactor"),
    );
    let alice = Bot::connect(client(dir.path(), &alice_name))
        .await
        .expect("alice");
    alice.join("Lobby").await.expect("alice joins Lobby");
    let running = tokio::spawn(modules::run(
        history_config(dir.path(), &bot_name),
        VoiceSettings::default(),
    ));
    alice
        .wait_user(
            &bot_name,
            &UserCheck {
                in_channel: Some("Lobby".to_owned()),
                comment_contains: Some("reactions to messages".to_owned()),
                ..UserCheck::default()
            },
        )
        .await
        .expect("the history bot sits in Lobby and says that it records reactions");
    let (holder, _) = user_of(&alice, &bot_name);
    let sent_at = now_millis();
    alice.send_channel(Some("Lobby"), "hello").expect("Lobby");
    alice.flush().await.expect("flush");
    tokio::time::sleep(Duration::from_millis(1000)).await;

    let carol = Bot::connect(client(dir.path(), &carol_name))
        .await
        .expect("carol");
    let mut events = carol.subscribe();
    carol.join("Lobby").await.expect("carol joins Lobby");
    hello(&carol, holder, &["hist2", "msgedit", "react"]);
    let lobby = carol.channel_id("Lobby").expect("Lobby");

    // One reaction and two that are not one fully-qualified emoji; then a flood of 30 notices
    // in two bursts of 15, 4 s apart, each within what the server forwards (its plugin-message
    // limit is a burst of 15 and 4 per second). The bot takes a burst of 20 and 2 per second:
    // 15 of the first, 13 of the second.
    let common = format!("--author {alice_name} --text hello --sent-at {sent_at} --to {bot_name}");
    let flood =
        |emoji: &[&str]| -> String { emoji.iter().map(|e| format!(" --emoji {e}")).collect() };
    let script = format!(
        "join Lobby\nreact {common} --emoji 👍 --emoji ❤ --emoji ok\nsleep 4\n\
         react {common} --remove{}\nsleep 4\nreact {common} --remove{}\n",
        flood(&FLOOD[..15]),
        flood(&FLOOD[15..]),
    );
    let (mut child, mut lines) = tester(dir.path(), &reactor_name, script);
    tokio::time::timeout(Duration::from_secs(40), async {
        let mut done = 0;
        while let Ok(Some(line)) = lines.next_line().await {
            done += usize::from(line.starts_with("ok react"));
            if done == 3 {
                return;
            }
        }
        panic!("the tester stopped");
    })
    .await
    .expect("the reactions are sent");
    tokio::time::sleep(Duration::from_millis(1000)).await;
    let (_, reactor_cert) = user_of(&carol, &reactor_name);
    let reactor_cert = reactor_cert.expect("the tester has a certificate");

    let records = changes(&carol, &mut events, holder, 1, lobby).await;
    let reactions: Vec<(String, bool)> = records
        .iter()
        .filter_map(|r| match &r.what {
            ChangeWhat::React { emoji, on } => {
                assert_eq!(r.by, reactor_cert, "the sender is the reactor");
                Some((emoji.clone(), *on))
            }
            _ => None,
        })
        .collect();
    assert!(
        reactions.contains(&("👍".to_owned(), true)),
        "{reactions:?}"
    );
    let removed = reactions.iter().filter(|(_, on)| !on).count();
    assert!((26..30).contains(&removed), "{removed} removals stored");
    assert_eq!(reactions.len(), removed + 1, "no invalid emoji");

    // A client without `react` never sees the new kind.
    hello(&carol, holder, &["hist2", "msgedit"]);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        changes(&carol, &mut events, holder, 2, lobby)
            .await
            .is_empty()
    );

    // Alice deletes her message: its reactions and their records go with it.
    hello(&carol, holder, &["hist2", "msgedit", "react"]);
    let alice_cert = alice
        .state()
        .own_user()
        .and_then(|u| u.cert_hash.clone())
        .expect("certificate");
    let now = now_millis();
    let deletion = Notice {
        change: Change::Delete,
        channel: Some("Lobby".to_owned()),
        message: MessageRef {
            k: ref_key(&Content {
                channel: "Lobby",
                sender_name: &alice_name,
                sender_cert_hash: Some(&alice_cert),
                sent_at,
                body: "hello",
            }),
            ts: sent_at,
        },
        now,
        at: now,
        rev: 1,
        quote_keys: Vec::new(),
    };
    for packet in msgedit::packets(1, &msgedit::encode(&deletion).expect("fits")) {
        alice
            .handle()
            .send_plugin_data(&[holder], msgedit::DATA_ID, packet)
            .expect("notice");
    }
    tokio::time::sleep(Duration::from_millis(1000)).await;
    let records = changes(&carol, &mut events, holder, 3, lobby).await;
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(records[0].what, ChangeWhat::Delete);

    let _ = child.kill().await;
    let _ = carol.disconnect().await;
    let _ = alice.disconnect().await;
    running.abort();
    let log =
        String::from_utf8_lossy(&log.lock().unwrap_or_else(PoisonError::into_inner)).to_lowercase();
    assert!(log.contains("reaction stored"), "the log was captured");
    for secret in ["👍", "😀", &reactor_cert.to_lowercase(), &reactor_name] {
        assert!(!log.contains(secret), "{secret:?} is in the log");
    }
}

#[tokio::test]
#[ignore = "needs testenv and MUMBOT_LIVE=1"]
async fn the_dishonest_holder_of_the_tester_serves_invented_reactions() {
    if !live() {
        return;
    }
    let dir = tempfile::tempdir().expect("tempdir");
    let (alice_name, carol_name, forger) = (unique("alice"), unique("carol"), unique("forger"));
    let alice = Bot::connect(client(dir.path(), &alice_name))
        .await
        .expect("alice");
    alice.join("Lobby").await.expect("alice joins Lobby");
    let carol = Bot::connect(client(dir.path(), &carol_name))
        .await
        .expect("carol");
    carol.join("Lobby").await.expect("carol joins Lobby");
    let mut events = carol.subscribe();
    let lobby = carol.channel_id("Lobby").expect("Lobby");
    let sent_at = now_millis();
    let script = format!(
        "join Lobby\nhistory-forge --author {alice_name} --seconds 30 \
         --record '{{\"text\": \"hello\", \"sent_at\": {sent_at}, \"react\": \"👎\"}}'\n"
    );
    let (mut child, _lines) = tester(dir.path(), &forger, script);
    // The forger greets everyone with `hist2` and `react` once it serves.
    let holder = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            if let Ok(Event::PluginData(data)) = events.recv().await
                && data.data_id == mumbot::peer::wire::HELLO_ID
                && String::from_utf8_lossy(&data.data).contains("react")
                && let Some(sender) = data.sender
            {
                return sender;
            }
        }
    })
    .await
    .expect("the forger says hello");
    let records = changes(&carol, &mut events, holder, 1, lobby).await;
    let alice_cert = alice
        .state()
        .own_user()
        .and_then(|u| u.cert_hash.clone())
        .expect("certificate");
    assert_eq!(records.len(), 1);
    assert_eq!(
        (records[0].what.clone(), records[0].by.clone()),
        (
            ChangeWhat::React {
                emoji: "👎".to_owned(),
                on: true
            },
            alice_cert
        )
    );
    let _ = child.kill().await;
    let _ = carol.disconnect().await;
    let _ = alice.disconnect().await;
}
