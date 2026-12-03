//! History module against the local 1.5 test server. Start the server first
//! (`testenv/up.sh`), then:
//! `MUMBOT_LIVE=1 cargo test --features tester --test history_live -- --ignored --test-threads=1`
//!
//! A test bot posts channel and private messages, then a second test bot plays a Mumcord client
//! that joined later: it sends the history sync requests Mumcord sends (`areq`, `hreq`, `get`)
//! and checks the answers (spec 04, AC-4.1 to AC-4.4). A second test covers a password channel
//! (Mumcord issue #382): listeners get nothing, people inside get it after the password proof.
//!
//! The backfill tests (spec 06, AC-6.1 to AC-6.7) stop and restart a history bot while a second
//! history bot with its own database stays online as the holder; no Mumcord client is needed.

#![cfg(feature = "tester")]

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use mumbot::history::hash::{Content, content_hash};
use mumbot::history::proof;
use mumbot::history::store::Store;
use mumbot::history::wire::{self, DATA_ID, Hash, Packet};
use mumbot::history::{HistoryConfig, now_millis};
use mumbot::protocol::{Event, proto};
use mumbot::voice_settings::VoiceSettings;
use mumbot::webhook::{ChannelRef, ChannelToken, ModulesConfig, ServerConfig, WebhookConfig};
use mumbot::{Bot, BotConfig, Module, UserCheck, env, modules};
use tokio::sync::broadcast;
use tokio::task::JoinHandle;

const WEEK_MS: i64 = 7 * 24 * 60 * 60 * 1000;
const PASSWORD: &str = "h1story-token";

fn live() -> bool {
    let on = std::env::var("MUMBOT_LIVE").is_ok_and(|v| v == "1");
    if !on {
        eprintln!("skipped: set MUMBOT_LIVE=1 and start testenv/up.sh");
    }
    on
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
            channels: vec![
                ChannelRef::Name("Lobby".to_owned()),
                ChannelRef::Name("Raid".to_owned()),
            ],
            exclude: Vec::new(),
            retention_days: 7,
            max_messages_per_channel: 100,
            read_back_days: 0,
            max_database_mb: 0,
            database: Some(dir.join("history.sqlite3")),
            backfill: true,
        }),
        plugins: None,
        voice: Default::default(),
    })
}

fn session_of(bot: &Bot, name: &str) -> u32 {
    bot.state()
        .users
        .values()
        .find(|u| u.name == name)
        .map(|u| u.session)
        .expect("user is online")
}

/// History sync packets from `from` until `done` says the answer is complete.
async fn answer(
    events: &mut broadcast::Receiver<Event>,
    from: u32,
    done: impl Fn(&Packet) -> bool,
) -> Vec<Packet> {
    let mut packets = Vec::new();
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if let Ok(Event::PluginData(data)) = events.recv().await
                && data.sender == Some(from)
                && data.data_id == DATA_ID
            {
                let packet = wire::decode(&data.data).expect("valid packet");
                let finished = done(&packet);
                packets.push(packet);
                if finished {
                    return;
                }
            }
        }
    })
    .await
    .expect("answer within 15 s");
    packets
}

#[tokio::test]
#[ignore = "needs testenv and MUMBOT_LIVE=1"]
async fn a_late_mumcord_client_loads_the_recorded_channel_history() {
    if !live() {
        return;
    }
    let dir = tempfile::tempdir().expect("tempdir");
    let (alice_name, carol_name, bot_name) = (unique("alice"), unique("carol"), unique("history"));
    let alice = Bot::connect(client(dir.path(), &alice_name))
        .await
        .expect("alice");
    alice.join("Lobby").await.expect("alice joins Lobby");
    let running = tokio::spawn(modules::run(
        history_config(dir.path(), &bot_name),
        VoiceSettings::default(),
    ));

    // AC-4.1: in Lobby, listening to Raid, with the notice as its comment.
    alice
        .wait_user(
            &bot_name,
            &UserCheck {
                in_channel: Some("Lobby".to_owned()),
                listening: Some("Raid".to_owned()),
                comment_contains: Some("never recorded".to_owned()),
                ..UserCheck::default()
            },
        )
        .await
        .expect("the history bot sits in Lobby, listens to Raid and shows its notice");

    // AC-4.2: channel messages are recorded, a private message and an unlisted channel not.
    let before = now_millis();
    alice
        .send_channel(Some("Lobby"), "first <b>one</b>")
        .expect("Lobby");
    alice.send_channel(Some("Raid"), "raid news").expect("Raid");
    alice
        .send_channel(Some("AFK"), "not recorded")
        .expect("AFK");
    alice
        .send_private(&bot_name, "private, never recorded")
        .expect("private");
    alice.flush().await.expect("flush");
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let after = now_millis();
    let store = Store::open(&dir.path().join("history.sqlite3")).expect("database");
    for (channel, count) in [("Lobby", 1), ("Raid", 1), ("AFK", 0), ("", 0)] {
        let summary = store.range_summary(channel, 0, i64::MAX).expect("summary");
        assert_eq!(summary.count, count, "{channel:?}");
    }

    // A Mumcord client joins Lobby afterwards and asks for what it missed (AC-4.3).
    let carol = Bot::connect(client(dir.path(), &carol_name))
        .await
        .expect("carol");
    let mut events = carol.subscribe();
    carol.join("Lobby").await.expect("carol joins Lobby");
    let joined = now_millis();
    tokio::time::sleep(Duration::from_millis(500)).await;
    let bot = session_of(&carol, &bot_name);
    let lobby = carol.channel_id("Lobby").expect("Lobby");
    let send = |packet: &Packet| {
        carol
            .handle()
            .send_plugin_data(&[bot], DATA_ID, wire::encode(packet))
            .expect("plugin data");
    };

    send(&Packet::AvailabilityRequest {
        req: 1,
        channel: lobby,
        from: joined - WEEK_MS,
        to: joined,
    });
    let summary = answer(&mut events, bot, |_| true).await;
    let [
        Packet::Availability {
            req: 1,
            count: 1,
            oldest,
            ..
        },
    ] = summary.as_slice()
    else {
        panic!("one message on offer: {summary:?}");
    };
    assert!((before..=after).contains(oldest), "stamped at receipt");

    send(&Packet::HashRequest {
        req: 2,
        channel: lobby,
        from: joined - WEEK_MS,
        to: joined,
    });
    let list = answer(&mut events, bot, |p| {
        matches!(p, Packet::Hashes { last: true, .. })
    })
    .await;
    let hashes: Vec<Hash> = list
        .iter()
        .flat_map(|p| match p {
            Packet::Hashes { req: 2, hashes, .. } => hashes.clone(),
            other => panic!("unexpected {other:?}"),
        })
        .collect();
    assert_eq!(hashes.len(), 1);

    send(&Packet::Fetch {
        req: 2,
        wanted: wire::bitmap(1, [0]),
    });
    let parts = answer(&mut events, bot, |p| {
        matches!(p, Packet::Part { last: true, .. })
    })
    .await;
    let stream: Vec<u8> = parts
        .iter()
        .flat_map(|p| match p {
            Packet::Part { req: 2, data, .. } => data.clone(),
            other => panic!("unexpected {other:?}"),
        })
        .collect();
    let messages = wire::decode_messages(&stream).expect("messages");
    let [message] = messages.as_slice() else {
        panic!("one message: {messages:?}");
    };
    let alice_cert = alice.own_user().expect("alice").cert_hash;
    assert_eq!(message.n, alice_name);
    assert_eq!(message.h, alice_cert);
    assert_eq!(message.b, "first <b>one</b>");
    // The requester's check: the content hash recomputed from the message is the listed one.
    let recomputed = content_hash(&Content {
        channel: "Lobby",
        sender_name: &message.n,
        sender_cert_hash: message.h.as_deref(),
        sent_at: message.ts,
        body: &message.b,
    });
    assert_eq!(hashes, [recomputed]);

    // AC-4.4: Raid is recorded, but Carol neither is in it nor listens to it.
    send(&Packet::HashRequest {
        req: 3,
        channel: carol.channel_id("Raid").expect("Raid"),
        from: joined - WEEK_MS,
        to: joined,
    });
    assert_eq!(
        answer(&mut events, bot, |_| true).await,
        [Packet::Deny { req: 3 }]
    );

    running.abort();
    carol.disconnect().await.expect("carol leaves");
    alice.disconnect().await.expect("alice leaves");
}

/// The history bot sitting in the password channel `room` with its password in the config.
fn locked_history_config(dir: &Path, name: &str, room: &str) -> Arc<WebhookConfig> {
    let mut config = (*history_config(dir, name)).clone();
    config.server.channel = Some(room.to_owned());
    config.tokens = vec![ChannelToken {
        channel: ChannelRef::Name(room.to_owned()),
        password: PASSWORD.to_owned(),
    }];
    if let Some(history) = config.history.as_mut() {
        history.channels = vec![ChannelRef::Name(room.to_owned())];
    }
    Arc::new(config)
}

async fn wait_channel(bot: &Bot, room: &str) -> u32 {
    for _ in 0..200 {
        if let Ok(id) = bot.channel_id(room) {
            return id;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("channel {room:?} was not created");
}

#[tokio::test]
#[ignore = "needs testenv and MUMBOT_LIVE=1"]
async fn a_password_channel_is_shared_only_after_the_password_proof() {
    if !live() {
        return;
    }
    let dir = tempfile::tempdir().expect("tempdir");
    let room = unique("mc-history-lock");
    let (alice_name, carol_name, eve_name, bot_name) = (
        unique("alice"),
        unique("carol"),
        unique("eve"),
        unique("history"),
    );
    let admin = Bot::connect(BotConfig::superuser(env::test_port()))
        .await
        .expect("SuperUser bot (SUPERUSER_PASSWORD in testenv/.env)");
    admin
        .handle()
        .send_channel_state(proto::ChannelState {
            parent: Some(0),
            name: Some(room.clone()),
            temporary: Some(false),
            ..Default::default()
        })
        .expect("create channel");
    let id = wait_channel(&admin, &room).await;
    admin.require_token(&room, PASSWORD).await.expect("ACL");
    let with_token = |name: &str| BotConfig {
        tokens: vec![PASSWORD.to_owned()],
        ..client(dir.path(), name)
    };

    let running = tokio::spawn(modules::run(
        locked_history_config(dir.path(), &bot_name, &room),
        VoiceSettings::default(),
    ));
    admin
        .wait_user(
            &bot_name,
            &UserCheck {
                in_channel: Some(room.clone()),
                ..UserCheck::default()
            },
        )
        .await
        .expect("the history bot is inside the password channel");
    let alice = Bot::connect(with_token(&alice_name)).await.expect("alice");
    alice
        .join(&room)
        .await
        .expect("alice enters with the password");
    alice
        .send_channel(Some(&room), "locked secret")
        .expect("message");
    alice.flush().await.expect("flush");
    tokio::time::sleep(Duration::from_millis(1500)).await;

    // Eve has no password and only listens: Listen is granted to everyone, Enter is not.
    let eve = Bot::connect(client(dir.path(), &eve_name))
        .await
        .expect("eve");
    let mut eve_events = eve.subscribe();
    eve.listen(&[room.as_str()]).expect("listen");
    tokio::time::sleep(Duration::from_millis(500)).await;
    let bot = session_of(&eve, &bot_name);
    let now = now_millis();
    eve.handle()
        .send_plugin_data(
            &[bot],
            DATA_ID,
            wire::encode(&Packet::HashRequest {
                req: 1,
                channel: id,
                from: now - WEEK_MS,
                to: now,
            }),
        )
        .expect("plugin data");
    assert_eq!(
        answer(&mut eve_events, bot, |_| true).await,
        [Packet::Deny { req: 1 }],
        "a listener without the password gets nothing"
    );

    // Carol enters with the password and proves it.
    let carol = Bot::connect(with_token(&carol_name)).await.expect("carol");
    let mut events = carol.subscribe();
    carol
        .join(&room)
        .await
        .expect("carol enters with the password");
    tokio::time::sleep(Duration::from_millis(500)).await;
    let carol_cert = carol
        .own_user()
        .expect("carol")
        .cert_hash
        .expect("carol cert");
    let bot_cert = carol.state().users[&bot]
        .cert_hash
        .clone()
        .expect("bot cert");
    let send = |packet: &Packet| {
        carol
            .handle()
            .send_plugin_data(&[bot], DATA_ID, wire::encode(packet))
            .expect("plugin data");
    };
    let mut ask = async |req: u32, token: &str| {
        let now = now_millis();
        send(&Packet::HashRequest {
            req,
            channel: id,
            from: now - WEEK_MS,
            to: now,
        });
        let challenge = answer(&mut events, bot, |_| true).await;
        let [Packet::Challenge { nonce, channel, .. }] = challenge.as_slice() else {
            panic!("expected a challenge: {challenge:?}");
        };
        assert_eq!(*channel, id);
        let macs = proof::prove(&[token.to_owned()], nonce, id, &carol_cert, &bot_cert);
        send(&Packet::Proof { req, macs });
        answer(&mut events, bot, |p| {
            matches!(p, Packet::Hashes { last: true, .. } | Packet::Deny { .. })
        })
        .await
    };
    assert_eq!(
        ask(2, "wrong").await,
        [Packet::Deny { req: 2 }],
        "a wrong password is denied"
    );
    let list = ask(3, PASSWORD).await;
    let hashes: usize = list
        .iter()
        .map(|p| match p {
            Packet::Hashes { req: 3, hashes, .. } => hashes.len(),
            other => panic!("unexpected {other:?}"),
        })
        .sum();
    assert_eq!(hashes, 1);
    send(&Packet::Fetch {
        req: 3,
        wanted: wire::bitmap(1, [0]),
    });
    let parts = answer(&mut events, bot, |p| {
        matches!(p, Packet::Part { last: true, .. })
    })
    .await;
    let stream: Vec<u8> = parts
        .iter()
        .flat_map(|p| match p {
            Packet::Part { req: 3, data, .. } => data.clone(),
            other => panic!("unexpected {other:?}"),
        })
        .collect();
    let messages = wire::decode_messages(&stream).expect("messages");
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].b, "locked secret");

    running.abort();
    for user in [carol, eve, alice, admin] {
        user.disconnect().await.expect("leave");
    }
}

/// A history bot with its own database file, so two can run from one directory.
fn backfill_config(dir: &Path, name: &str) -> WebhookConfig {
    let mut config = (*history_config(dir, name)).clone();
    if let Some(history) = config.history.as_mut() {
        history.database = Some(dir.join(format!("{name}.sqlite3")));
    }
    config
}

async fn start(
    observer: &Bot,
    config: &WebhookConfig,
    channel: &str,
) -> JoinHandle<anyhow::Result<()>> {
    let running = tokio::spawn(modules::run(
        Arc::new(config.clone()),
        VoiceSettings::default(),
    ));
    observer
        .wait_user(
            &config.server.name,
            &UserCheck {
                in_channel: Some(channel.to_owned()),
                comment_contains: Some("History bot".to_owned()),
                ..UserCheck::default()
            },
        )
        .await
        .expect("the history bot is online");
    running
}

/// Ends the bot like a crash: no clean shutdown.
async fn stop(observer: &Bot, config: &WebhookConfig, running: JoinHandle<anyhow::Result<()>>) {
    running.abort();
    let _ = running.await;
    observer
        .wait_user_gone(&config.server.name)
        .await
        .expect("the history bot left");
}

async fn post(bot: &Bot, channel: &str, body: &str) {
    bot.send_channel(Some(channel), body).expect("message");
    bot.flush().await.expect("flush");
    tokio::time::sleep(Duration::from_millis(1500)).await;
}

/// One stored message: body, send time, and the holder that supplied it (name, certificate).
type Row = (String, i64, Option<String>, Option<String>);

/// The messages of `channel` in a bot's database, in send-time order.
fn rows(config: &WebhookConfig, channel: &str) -> Vec<Row> {
    let path = config
        .history
        .as_ref()
        .and_then(|h| h.database.clone())
        .expect("database path");
    let db =
        rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .expect("database");
    let mut stmt = db
        .prepare(
            "SELECT body, sent_at, origin_name, origin_cert FROM message
             WHERE channel = ?1 ORDER BY sent_at, id",
        )
        .expect("query");
    stmt.query_map([channel], |row| {
        Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
    })
    .expect("rows")
    .collect::<rusqlite::Result<_>>()
    .expect("rows")
}

fn bodies(rows: &[Row]) -> Vec<&str> {
    rows.iter().map(|r| r.0.as_str()).collect()
}

/// Waits until the bot's database holds `count` messages of `channel`.
async fn wait_rows(config: &WebhookConfig, channel: &str, count: usize) -> Vec<Row> {
    for _ in 0..60 {
        let rows = rows(config, channel);
        if rows.len() >= count {
            return rows;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    panic!("no {count} messages in {channel:?} within 30 s");
}

/// Every history sync packet `observer` receives within `time`, with its sender.
async fn packets(events: &mut broadcast::Receiver<Event>, time: Duration) -> Vec<(u32, Packet)> {
    let mut seen = Vec::new();
    let _ = tokio::time::timeout(time, async {
        loop {
            if let Ok(Event::PluginData(data)) = events.recv().await
                && data.data_id == DATA_ID
                && let (Some(sender), Ok(packet)) = (data.sender, wire::decode(&data.data))
            {
                seen.push((sender, packet));
            }
        }
    })
    .await;
    seen
}

/// The channels `sender` asked everyone about.
fn asked(seen: &[(u32, Packet)], sender: u32) -> Vec<u32> {
    seen.iter()
        .filter(|(from, _)| *from == sender)
        .filter_map(|(_, packet)| match packet {
            Packet::AvailabilityRequest { channel, .. } => Some(*channel),
            _ => None,
        })
        .collect()
}

/// Longer than the bot waits after its login before it asks, plus one round.
const FIRST_ATTEMPT: Duration = Duration::from_secs(14);

#[tokio::test]
#[ignore = "needs testenv and MUMBOT_LIVE=1"]
async fn a_restarted_bot_loads_what_it_missed_from_another_history_bot() {
    if !live() {
        return;
    }
    let dir = tempfile::tempdir().expect("tempdir");
    let (alice_name, carol_name) = (unique("alice"), unique("carol"));
    let a = backfill_config(dir.path(), &unique("history-a"));
    let h = backfill_config(dir.path(), &unique("history-h"));
    let alice = Bot::connect(client(dir.path(), &alice_name))
        .await
        .expect("alice");
    alice.join("Lobby").await.expect("alice joins Lobby");
    let mut events = alice.subscribe();
    let holder = start(&alice, &h, "Lobby").await;
    post(&alice, "Lobby", "zero, before A ever ran").await;
    // A later gap starts 5 s (the clock tolerance) before A was last live: keep clear of it.
    tokio::time::sleep(Duration::from_secs(6)).await;

    // AC-6.5: a first start asks for nothing, although H holds a message.
    let mut running = start(&alice, &a, "Lobby").await;
    let seen = packets(&mut events, FIRST_ATTEMPT).await;
    assert!(asked(&seen, session_of(&alice, &a.server.name)).is_empty());
    assert!(rows(&a, "Lobby").is_empty());

    // AC-6.1: A records message 1, is away for 2 and 3, and loads them from H.
    post(&alice, "Lobby", "one").await;
    stop(&alice, &a, running).await;
    post(&alice, "Lobby", "two").await;
    post(&alice, "Lobby", "three").await;
    let returned = now_millis();
    running = start(&alice, &a, "Lobby").await;
    let filled = wait_rows(&a, "Lobby", 3).await;
    assert_eq!(bodies(&filled), ["one", "two", "three"]);
    assert_eq!(
        (&filled[0].2, &filled[0].3),
        (&None, &None),
        "recorded live"
    );
    let holder_user = alice
        .state()
        .users
        .values()
        .find(|u| u.name == h.server.name)
        .cloned()
        .expect("H is online");
    let at_holder = rows(&h, "Lobby");
    for row in &filled[1..] {
        let original = at_holder
            .iter()
            .find(|r| r.0 == row.0)
            .expect("H has the message");
        assert_eq!(row.1, original.1, "H's send time, not A's receive time");
        assert!(row.1 < returned);
        assert_eq!(row.2.as_deref(), Some(h.server.name.as_str()));
        assert_eq!(row.3, holder_user.cert_hash);
        assert!(row.3.is_some());
    }

    // AC-6.3: two more restarts without new chat add nothing.
    for _ in 0..2 {
        stop(&alice, &a, running).await;
        running = start(&alice, &a, "Lobby").await;
        let seen = packets(&mut events, FIRST_ATTEMPT).await;
        let session = session_of(&alice, &a.server.name);
        assert!(
            asked(&seen, session).contains(&alice.channel_id("Lobby").expect("Lobby")),
            "the open gap is asked for again"
        );
        assert_eq!(rows(&a, "Lobby").len(), 3);
    }

    // AC-6.2: with H gone, a late client gets all three from A in send-time order.
    stop(&alice, &h, holder).await;
    let carol = Bot::connect(client(dir.path(), &carol_name))
        .await
        .expect("carol");
    let mut carol_events = carol.subscribe();
    carol.join("Lobby").await.expect("carol joins Lobby");
    let joined = now_millis();
    tokio::time::sleep(Duration::from_millis(500)).await;
    let bot = session_of(&carol, &a.server.name);
    let lobby = carol.channel_id("Lobby").expect("Lobby");
    let send = |packet: &Packet| {
        carol
            .handle()
            .send_plugin_data(&[bot], DATA_ID, wire::encode(packet))
            .expect("plugin data");
    };
    send(&Packet::HashRequest {
        req: 2,
        channel: lobby,
        from: joined - WEEK_MS,
        to: joined,
    });
    let listed = answer(
        &mut carol_events,
        bot,
        |p| matches!(p, Packet::Hashes { last, .. } if *last),
    )
    .await;
    let count: usize = listed
        .iter()
        .map(|p| match p {
            Packet::Hashes { hashes, .. } => hashes.len(),
            other => panic!("unexpected {other:?}"),
        })
        .sum();
    assert_eq!(count, 3);
    send(&Packet::Fetch {
        req: 2,
        wanted: wire::bitmap(count, 0..count),
    });
    let parts = answer(
        &mut carol_events,
        bot,
        |p| matches!(p, Packet::Part { last, .. } if *last),
    )
    .await;
    let stream: Vec<u8> = parts
        .into_iter()
        .flat_map(|p| match p {
            Packet::Part { data, .. } => data,
            other => panic!("unexpected {other:?}"),
        })
        .collect();
    let served = wire::decode_messages(&stream).expect("messages");
    assert_eq!(
        served.iter().map(|m| m.b.as_str()).collect::<Vec<_>>(),
        ["one", "two", "three"]
    );
    assert!(served.windows(2).all(|w| w[0].ts <= w[1].ts));

    running.abort();
    for user in [carol, alice] {
        user.disconnect().await.expect("leave");
    }
}

#[tokio::test]
#[ignore = "needs testenv and MUMBOT_LIVE=1"]
async fn exclude_and_the_backfill_switch_limit_what_a_restarted_bot_asks_for() {
    if !live() {
        return;
    }
    let dir = tempfile::tempdir().expect("tempdir");
    let alice = Bot::connect(client(dir.path(), &unique("alice")))
        .await
        .expect("alice");
    alice.join("Lobby").await.expect("alice joins Lobby");
    let mut events = alice.subscribe();
    let (lobby, raid) = (
        alice.channel_id("Lobby").expect("Lobby"),
        alice.channel_id("Raid").expect("Raid"),
    );

    // AC-6.4 and AC-6.6: Raid is excluded, and nobody on the server holds any history.
    let mut a = backfill_config(dir.path(), &unique("history-a"));
    if let Some(history) = a.history.as_mut() {
        history.channels = vec![ChannelRef::Name("*".to_owned())];
        history.exclude = vec![ChannelRef::Name("Raid".to_owned())];
    }
    let mut running = start(&alice, &a, "Lobby").await;
    stop(&alice, &a, running).await;
    running = start(&alice, &a, "Lobby").await;
    let returned = now_millis();
    let seen = packets(&mut events, Duration::from_secs(40)).await;
    // FR-6.3: while the server answers, the stored "live until" time moves on.
    let live_until: i64 = rusqlite::Connection::open(
        a.history
            .as_ref()
            .and_then(|h| h.database.clone())
            .expect("path"),
    )
    .expect("database")
    .query_row(
        "SELECT live_until FROM channel_state WHERE channel = 'Lobby'",
        [],
        |row| row.get(0),
    )
    .expect("live until");
    assert!(
        live_until >= returned + 20_000,
        "refreshed at least once a minute"
    );
    let channels = asked(&seen, session_of(&alice, &a.server.name));
    assert!(channels.contains(&lobby), "the gap in Lobby is asked for");
    assert!(!channels.contains(&raid), "an excluded channel never is");
    // Nobody answered: the bot keeps recording and answering.
    post(&alice, "Lobby", "still recording").await;
    assert_eq!(bodies(&rows(&a, "Lobby")), ["still recording"]);
    let bot = session_of(&alice, &a.server.name);
    let now = now_millis();
    alice
        .handle()
        .send_plugin_data(
            &[bot],
            DATA_ID,
            wire::encode(&Packet::AvailabilityRequest {
                req: 1,
                channel: lobby,
                from: now - WEEK_MS,
                to: now,
            }),
        )
        .expect("plugin data");
    // Alice was there when the message was sent, so there is nothing from before she came:
    // silence is the bot's answer, and it must still be connected to give it.
    let seen = packets(&mut events, Duration::from_secs(2)).await;
    assert!(seen.iter().all(|(from, _)| *from != bot));
    assert!(
        alice
            .state()
            .users
            .values()
            .any(|u| u.name == a.server.name)
    );
    stop(&alice, &a, running).await;

    // AC-6.4: switched off, the bot asks nobody and stores nothing from H.
    let h = backfill_config(dir.path(), &unique("history-h"));
    let holder = start(&alice, &h, "Lobby").await;
    let mut off = backfill_config(dir.path(), &unique("history-off"));
    if let Some(history) = off.history.as_mut() {
        history.backfill = false;
    }
    running = start(&alice, &off, "Lobby").await;
    stop(&alice, &off, running).await;
    post(&alice, "Lobby", "missed for good").await;
    running = start(&alice, &off, "Lobby").await;
    let seen = packets(&mut events, FIRST_ATTEMPT).await;
    assert!(asked(&seen, session_of(&alice, &off.server.name)).is_empty());
    assert!(rows(&off, "Lobby").is_empty());
    assert_eq!(bodies(&rows(&h, "Lobby")), ["missed for good"]);

    running.abort();
    holder.abort();
    alice.disconnect().await.expect("leave");
}

#[tokio::test]
#[ignore = "needs testenv and MUMBOT_LIVE=1"]
async fn a_password_channel_is_backfilled_only_from_inside_with_the_password_proof() {
    if !live() {
        return;
    }
    let dir = tempfile::tempdir().expect("tempdir");
    let room = unique("mc-backfill-lock");
    let admin = Bot::connect(BotConfig::superuser(env::test_port()))
        .await
        .expect("SuperUser bot (SUPERUSER_PASSWORD in testenv/.env)");
    admin
        .handle()
        .send_channel_state(proto::ChannelState {
            parent: Some(0),
            name: Some(room.clone()),
            temporary: Some(false),
            ..Default::default()
        })
        .expect("create channel");
    let id = wait_channel(&admin, &room).await;
    admin.require_token(&room, PASSWORD).await.expect("ACL");
    let inside = |name: &str| {
        let mut config = (*locked_history_config(dir.path(), name, &room)).clone();
        if let Some(history) = config.history.as_mut() {
            history.database = Some(dir.path().join(format!("{name}.sqlite3")));
        }
        config
    };
    let alice = Bot::connect(BotConfig {
        tokens: vec![PASSWORD.to_owned()],
        ..client(dir.path(), &unique("alice"))
    })
    .await
    .expect("alice");
    alice
        .join(&room)
        .await
        .expect("alice enters with the password");
    let mut events = alice.subscribe();

    // AC-6.7: A and H both sit in the password channel with the password.
    let (a, h) = (inside(&unique("history-a")), inside(&unique("history-h")));
    let holder = start(&alice, &h, &room).await;
    let mut running = start(&alice, &a, &room).await;
    post(&alice, &room, "locked one").await;
    stop(&alice, &a, running).await;
    post(&alice, &room, "locked two").await;
    running = start(&alice, &a, &room).await;
    let filled = wait_rows(&a, &room, 2).await;
    assert_eq!(bodies(&filled), ["locked one", "locked two"]);
    assert_eq!(filled[1].2.as_deref(), Some(h.server.name.as_str()));
    stop(&alice, &a, running).await;

    // A bot that sits elsewhere and only listens never asks for the locked channel.
    let mut outside = inside(&unique("history-out"));
    outside.server.channel = Some("Lobby".to_owned());
    running = start(&alice, &outside, "Lobby").await;
    stop(&alice, &outside, running).await;
    post(&alice, &room, "locked three").await;
    running = start(&alice, &outside, "Lobby").await;
    let seen = packets(&mut events, FIRST_ATTEMPT).await;
    assert!(!asked(&seen, session_of(&alice, &outside.server.name)).contains(&id));
    assert!(rows(&outside, &room).is_empty());

    running.abort();
    holder.abort();
    alice.disconnect().await.expect("leave");
    admin
        .handle()
        .send_channel_remove(id)
        .expect("remove channel");
    admin.flush().await.expect("flush");
    admin.disconnect().await.expect("leave");
}
