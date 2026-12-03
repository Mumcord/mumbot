//! History sync v2 through a real mumpeer relay (spec 07, AC-7.8, AC-7.11), against the Mumble
//! server of a mumpeer checkout's `testenv/` with its relay bot stopped. In a mumpeer checkout:
//!
//! ```sh
//! MUMPEER_PROFILE=all testenv/up.sh --no-bot
//! ```
//!
//! then here:
//!
//! ```sh
//! MUMBOT_LIVE=1 MUMBOT_PEER_RELAY=1 MUMBOT_TESTENV_DIR=<mumpeer>/testenv MUMBOT_PORT_BASE=44758 \
//!   cargo test --features tester --test history_v2_live -- --ignored --test-threads=1
//! ```
//!
//! The history bot runs in this process; the test plays the two other parties. A scripted
//! requester does what a Mumcord 0.11 client does with `mumcord-p2p` (hello with `hist2` and
//! `p2p`, an offer with the relay only, the relayed connection as the offering side, v2 requests
//! on a history stream), and a registered test bot plays the relay bot: it announces the relay
//! with the use `hist` and hands out the pair token. mumpeer does not know the use `history` yet
//! (spec 07, MP-1), so the pair is created without naming a use, as Mumcord's own phase B test
//! did.

#![cfg(feature = "tester")]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use mumbot::history::config::Link;
use mumbot::history::hash::{Content, ref_key};
use mumbot::history::images;
use mumbot::history::store::{Origin, Record, Store};
use mumbot::history::v2::{self, Answer, Dir, MessageRef, Request, STREAM_KIND};
use mumbot::history::{HistoryConfig, now_millis};
use mumbot::peer::{HttpRelay, PeerConfig, RelayApi, Secret};
use mumbot::protocol::Event;
use mumbot::voice_settings::VoiceSettings;
use mumbot::webhook::{ChannelRef, ModulesConfig, ServerConfig, WebhookConfig};
use mumbot::{Bot, BotConfig, Module, env, modules};
use mumcord_p2p::quinn::Connection;
use mumcord_p2p::{
    DeclineReason, P2p, P2pConfig, PeerMessage, RelayAnnouncement, RelayState, RelayToken,
    RelayUse, RequestId, Reveal, Side, Signal,
};
use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::broadcast;

const DAY: i64 = 24 * 60 * 60 * 1000;

fn live() -> bool {
    let on = std::env::var("MUMBOT_LIVE").is_ok_and(|v| v == "1")
        && std::env::var("MUMBOT_PEER_RELAY").is_ok_and(|v| v == "1");
    if !on {
        eprintln!(
            "skipped: set MUMBOT_LIVE=1, MUMBOT_PEER_RELAY=1, MUMBOT_TESTENV_DIR and \
             MUMBOT_PORT_BASE, and start the mumpeer testenv/up.sh --no-bot"
        );
    }
    on
}

fn testenv() -> PathBuf {
    PathBuf::from(std::env::var_os("MUMBOT_TESTENV_DIR").expect("MUMBOT_TESTENV_DIR"))
}

fn unique(prefix: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() & 0xff_ffff)
        .unwrap_or(0);
    format!("{prefix}-{:06x}", std::process::id() ^ nanos)
}

fn server_pin() -> String {
    let der = CertificateDer::from_pem_file(testenv().join("certs/cert.pem"))
        .expect("<mumpeer>/testenv/certs/cert.pem");
    hex(ring::digest::digest(&ring::digest::SHA256, der.as_ref()).as_ref())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn api_port() -> u16 {
    env::test_port() + 2
}

fn api_secret() -> String {
    env::testenv_var("MUMPEER_API_SECRET").expect("MUMPEER_API_SECRET in <mumpeer>/testenv/.env")
}

fn client(dir: &Path, name: &str) -> BotConfig {
    BotConfig {
        data_dir: Some(dir.to_owned()),
        ..BotConfig::new(name, env::test_port())
    }
}

/// A PNG of about `bytes` bytes: noise does not compress.
fn noise_png(bytes: usize) -> Vec<u8> {
    let side = ((bytes / 3) as f64).sqrt() as u32;
    let mut seed = 0x2545_f491_u32;
    let picture = image::RgbImage::from_fn(side, side, |_, _| {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        let [r, g, b, _] = seed.to_le_bytes();
        image::Rgb([r, g, b])
    });
    let mut out = std::io::Cursor::new(Vec::new());
    picture
        .write_to(&mut out, image::ImageFormat::Png)
        .expect("png");
    out.into_inner()
}

fn history_config(dir: &Path, name: &str, read_back_days: u32) -> Arc<WebhookConfig> {
    Arc::new(WebhookConfig {
        modules: ModulesConfig {
            enabled: vec![Module::History],
        },
        server: ServerConfig {
            host: env::HOST.to_owned(),
            port: env::test_port(),
            name: name.to_owned(),
            data_dir: Some(dir.to_owned()),
            server_cert_sha256: Some(server_pin()),
            ..ServerConfig::default()
        },
        http: Default::default(),
        keys: Vec::new(),
        tokens: Vec::new(),
        peer: None,
        history: Some(HistoryConfig {
            channels: vec![ChannelRef::Name("*".to_owned())],
            exclude: Vec::new(),
            retention_days: 0,
            max_messages_per_channel: 0,
            read_back_days,
            max_database_mb: 0,
            database: Some(dir.join("history.sqlite3")),
            backfill: false,
            link: Link::Relay,
            max_requesters: 8,
            record_images: true,
            search: true,
            unconfirmed_deletion_days: 30,
            direct: None,
        }),
        plugins: None,
        voice: Default::default(),
        music: None,
    })
}

/// What the bot holds before it starts, in the root channel (key ""): a message it recorded
/// 3 days ago, one it got by backfill 2 days ago and one with a 100 KB picture 1 day ago.
fn seed(path: &Path, png: &[u8]) -> Vec<Record> {
    let now = now_millis();
    let record = |age: i64, body: String| Record {
        channel: String::new(),
        sender_name: "Alice".to_owned(),
        sender_cert: Some("0123456789abcdef0123456789abcdef01234567".to_owned()),
        sent_at: now - age,
        body,
    };
    let picture = format!(
        "<p>screenshot</p><img src=\"data:image/png;base64,{}\">",
        base64::engine::general_purpose::STANDARD.encode(png)
    );
    let records = vec![
        record(3 * DAY, "<p>recorded live</p>".to_owned()),
        record(2 * DAY, "<p>passed on</p>".to_owned()),
        record(DAY, picture),
    ];
    let store = Store::open(path).expect("database");
    store.insert(&records[0]).expect("recorded");
    store
        .insert_backfilled(
            &records[1],
            &Origin {
                name: "Other bot".to_owned(),
                cert: "dd".repeat(20),
            },
            now - DAY,
        )
        .expect("backfilled");
    store.insert(&records[2]).expect("picture");
    records
}

fn session_of(bot: &Bot, name: &str) -> u32 {
    bot.state()
        .users
        .values()
        .find(|u| u.name == name)
        .map(|u| u.session)
        .expect("user is online")
}

fn cert_of_session(bot: &Bot, session: u32) -> String {
    bot.state().users[&session]
        .cert_hash
        .clone()
        .expect("a certificate")
}

/// The next signalling message from `from`.
async fn next_signal(events: &mut broadcast::Receiver<Event>, from: u32) -> Signal {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match events.recv().await {
                Ok(Event::PluginData(data))
                    if data.sender == Some(from) && data.data_id == "mumcord.p2p" =>
                {
                    return Signal::decode(&data.data).expect("signal");
                }
                Ok(_) => {}
                Err(error) => panic!("events: {error}"),
            }
        }
    })
    .await
    .expect("a signalling answer within 10 s")
}

/// Creates a pair at the relay without naming a use (mumpeer has no `history` use yet).
async fn create_pair(a: &str, b: &str) -> RelayToken {
    let body = format!(r#"{{"a":"{a}","b":"{b}"}}"#);
    let request = format!(
        "POST /v1/pairs HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {}\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        api_secret(),
        body.len()
    );
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", api_port()))
        .await
        .expect("relay API");
    stream.write_all(request.as_bytes()).await.expect("send");
    let mut answer = String::new();
    stream.read_to_string(&mut answer).await.expect("answer");
    assert!(
        answer.starts_with("HTTP/1.1 200") || answer.starts_with("HTTP/1.1 201"),
        "{answer}"
    );
    let json = answer.split("\r\n\r\n").nth(1).expect("body");
    let json: serde_json::Value = serde_json::from_str(json).expect("json");
    RelayToken::parse(json["tok"].as_str().expect("tok")).expect("token")
}

async fn announcement() -> RelayAnnouncement {
    let relay = HttpRelay::new(
        &PeerConfig::new(format!("http://127.0.0.1:{}", api_port())),
        Secret::new(api_secret()),
    )
    .expect("relay API");
    let status = relay.status().await.expect("relay status");
    let mut fingerprint = [0u8; 32];
    for (i, byte) in fingerprint.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&status.fp[2 * i..2 * i + 2], 16).expect("fp");
    }
    RelayAnnouncement {
        host: status.host,
        udp: status.udp,
        tcp: status.tcp,
        fingerprint,
        state: RelayState::Up,
        seq: 1,
        uses: Some(vec![RelayUse::History]),
        broadcast: None,
        plugin_data_kbps: None,
        registered_only: true,
        media: false,
    }
}

/// One request on its own history stream; the answer frames until the last one.
async fn ask(connection: &Connection, request: &Request) -> Vec<Answer> {
    let (mut send, mut recv) = connection.open_bi().await.expect("stream");
    send.write_all(&[STREAM_KIND]).await.expect("kind");
    send.write_all(&v2::frame(&v2::encode_request(request)))
        .await
        .expect("request");
    let mut answers = Vec::new();
    loop {
        let mut header = [0u8; 4];
        recv.read_exact(&mut header).await.expect("frame header");
        let mut document = vec![0u8; v2::frame_len(header).expect("length")];
        recv.read_exact(&mut document).await.expect("frame");
        let frame = v2::decode_answer(&document).expect("answer");
        answers.push(frame.answer);
        if frame.last {
            let _ = send.finish();
            return answers;
        }
    }
}

struct Run {
    bot_session: u32,
    bot_cert: String,
    requester: Bot,
    announcer: Bot,
    events: broadcast::Receiver<Event>,
    announcer_events: broadcast::Receiver<Event>,
    p2p: P2p,
}

/// Starts the history bot on a seeded database, connects the requester (hello with `hist2`
/// and `p2p`) and the registered announcer.
async fn start(dir: &Path, read_back_days: u32) -> (Run, Vec<Record>, Vec<u8>) {
    let png = noise_png(100_000);
    let records = seed(&dir.join("history.sqlite3"), &png);
    let bot_name = unique("histv2");
    let announcer = Bot::connect(client(dir, &unique("relaybot")))
        .await
        .expect("announcer");
    announcer
        .register()
        .await
        .expect("the relay bot is registered");
    tokio::spawn(modules::run(
        history_config(dir, &bot_name, read_back_days),
        VoiceSettings::default(),
    ));
    let requester_config = client(dir, &unique("mumcord"));
    let requester = Bot::connect(requester_config.clone())
        .await
        .expect("requester");
    requester
        .wait_user(&bot_name, &mumbot::UserCheck::default())
        .await
        .expect("history bot online");
    let bot_session = session_of(&requester, &bot_name);
    let bot_cert = cert_of_session(&requester, bot_session);
    let events = requester.subscribe();
    let announcer_events = announcer.subscribe();
    // Let the bot take its login over before the hello arrives.
    tokio::time::sleep(Duration::from_secs(2)).await;
    requester
        .handle()
        .send_plugin_data(
            &[bot_session],
            "mumcord.hello",
            br#"{"app":"mumcord","v":1,"features":["hist2","p2p","histimg"]}"#.to_vec(),
        )
        .expect("hello");
    tokio::time::sleep(Duration::from_secs(1)).await;
    let identity = requester_config
        .identity()
        .expect("identity")
        .expect("a certificate");
    let p2p = P2p::new(
        &identity,
        P2pConfig {
            port_mapping: false,
            allow_loopback: true,
            ..P2pConfig::default()
        },
    );
    (
        Run {
            bot_session,
            bot_cert,
            requester,
            announcer,
            events,
            announcer_events,
            p2p,
        },
        records,
        png,
    )
}

impl Run {
    async fn offer(&mut self) -> (Signal, mumcord_p2p::PendingOffer) {
        let reveal = Reveal {
            direct: false,
            relay: true,
        };
        let pending = self
            .p2p
            .offer_with(&self.bot_cert, reveal)
            .await
            .expect("offer");
        self.requester
            .handle()
            .send_plugin_data(
                &[self.bot_session],
                "mumcord.p2p",
                pending.signal().encode().expect("encode"),
            )
            .expect("offer sent");
        let reply = next_signal(&mut self.events, self.bot_session).await;
        (reply, pending)
    }

    fn announce(&self, relay: &RelayAnnouncement) {
        let data = PeerMessage::Relay(relay.clone()).encode().expect("encode");
        self.announcer
            .handle()
            .send_plugin_data(&[self.bot_session], "mumcord.peer", data)
            .expect("announcement");
    }

    /// The relay bot's part: a pair token for the requester and the history bot, sent to the
    /// bot; then the requester's relayed connection.
    async fn connect(&self, relay: &RelayAnnouncement) -> mumcord_p2p::PeerConnection {
        let requester_session = self.requester.own_user().expect("own").session;
        let requester_cert = cert_of_session(&self.requester, requester_session);
        let token = create_pair(&requester_cert, &self.bot_cert).await;
        let message = PeerMessage::Token {
            rid: RequestId::random(),
            a: requester_session,
            b: self.bot_session,
            token: token.clone(),
            ttl: 120,
        };
        self.announcer
            .handle()
            .send_plugin_data(
                &[self.bot_session],
                "mumcord.peer",
                message.encode().expect("encode"),
            )
            .expect("token");
        self.p2p
            .connect_via_relay(relay, &token, &self.bot_cert, Side::Offering)
            .await
            .expect("relayed connection to the history bot")
    }

    /// No `mumcord.history` plugin data reached the other clients.
    fn no_slow_path_traffic(&mut self) {
        for events in [&mut self.events, &mut self.announcer_events] {
            while let Ok(event) = events.try_recv() {
                if let Event::PluginData(data) = event {
                    assert_ne!(data.data_id, "mumcord.history", "no v1 packets for v2");
                }
            }
        }
    }
}

fn reference(record: &Record) -> MessageRef {
    let (body, _) = images::to_references(&record.body);
    MessageRef {
        k: ref_key(&Content {
            channel: &record.channel,
            sender_name: &record.sender_name,
            sender_cert_hash: record.sender_cert.as_deref(),
            sent_at: record.sent_at,
            body: &body,
        }),
        ts: record.sent_at,
    }
}

#[tokio::test]
#[ignore = "needs the mumpeer testenv (see the module documentation)"]
async fn history_and_pictures_come_through_the_relay() {
    if !live() {
        return;
    }
    let dir = tempfile::tempdir().expect("dir");
    let (mut run, records, png) = start(dir.path(), 0).await;

    // No relay announced yet: the offer is declined and v1 stays the way (AC-7.11).
    let (reply, _) = run.offer().await;
    assert!(
        matches!(
            reply,
            Signal::Decline {
                reason: DeclineReason::Unavailable,
                ..
            }
        ),
        "{reply:?}"
    );

    let relay = announcement().await;
    run.announce(&relay);
    tokio::time::sleep(Duration::from_secs(1)).await;
    let (reply, pending) = run.offer().await;
    let Signal::Answer {
        candidates,
        relay: answered_relay,
        ..
    } = &reply
    else {
        panic!("expected an answer, got {reply:?}");
    };
    assert!(candidates.is_empty(), "the bot names no address");
    assert!(*answered_relay);
    drop(pending);
    let link = run.connect(&relay).await;
    let connection = link.connection().clone();

    // list: every seeded message, oldest first, no floor with unlimited settings.
    let list = Request::List {
        channel: 0,
        before: now_millis(),
        after: None,
        limit: 500,
        dir: Dir::Back,
    };
    let answers = ask(&connection, &list).await;
    let [Answer::Refs { more, floor, refs }] = answers.as_slice() else {
        panic!("{answers:?}");
    };
    assert_eq!((*more, *floor), (false, None));
    let expected: Vec<MessageRef> = records.iter().map(reference).collect();
    assert_eq!(*refs, expected, "the references match Mumcord's ref_key");

    // get: exactly the asked messages, the backfilled one marked second-hand.
    let answers = ask(
        &connection,
        &Request::Get {
            channel: 0,
            refs: refs.clone(),
        },
    )
    .await;
    let messages: Vec<_> = answers
        .into_iter()
        .flat_map(|a| match a {
            Answer::Msgs { messages } => messages,
            other => panic!("{other:?}"),
        })
        .collect();
    let marks: Vec<bool> = messages.iter().map(|m| m.second_hand).collect();
    assert_eq!(marks, [false, true, false]);
    assert_eq!(messages[0].b, records[0].body);
    let pictures = images::references(&messages[2].b);
    assert_eq!(pictures.len(), 1, "the picture travels as a reference");

    // blob: the picture's bytes, matching hash and size.
    let picture = pictures[0];
    let answers = ask(
        &connection,
        &Request::Blob {
            channel: 0,
            hash: picture.hash,
            size: picture.size,
        },
    )
    .await;
    let [Answer::Blob { bytes }] = answers.as_slice() else {
        panic!("{answers:?}");
    };
    assert_eq!(*bytes, png);
    assert_eq!(
        hex(ring::digest::digest(&ring::digest::SHA256, bytes).as_ref()),
        picture.hash_hex()
    );
    // A picture the requester was never sent is refused.
    let answers = ask(
        &connection,
        &Request::Blob {
            channel: 0,
            hash: [7; 32],
            size: 10,
        },
    )
    .await;
    assert!(
        matches!(answers.as_slice(), [Answer::Deny { .. }]),
        "{answers:?}"
    );
    // search: run on the bot's own read-only connection, answered on the same stream.
    let answers = ask(
        &connection,
        &Request::Search {
            channel: 0,
            query: "screenshot".to_owned(),
            before: None,
            limit: 50,
        },
    )
    .await;
    let [Answer::Hits { more: false, hits }] = answers.as_slice() else {
        panic!("{answers:?}");
    };
    assert_eq!(hits.iter().map(|h| h.m).collect::<Vec<_>>(), [expected[2]]);
    run.no_slow_path_traffic();
    link.close();
}

#[tokio::test]
#[ignore = "needs the mumpeer testenv (see the module documentation)"]
async fn the_read_back_limit_is_reported_as_the_floor() {
    if !live() {
        return;
    }
    let dir = tempfile::tempdir().expect("dir");
    let (mut run, records, _) = start(dir.path(), 2).await;
    let relay = announcement().await;
    run.announce(&relay);
    tokio::time::sleep(Duration::from_secs(1)).await;
    let (reply, _pending) = run.offer().await;
    assert!(matches!(reply, Signal::Answer { .. }), "{reply:?}");
    let link = run.connect(&relay).await;
    let list = Request::List {
        channel: 0,
        before: now_millis(),
        after: None,
        limit: 500,
        dir: Dir::Back,
    };
    let answers = ask(link.connection(), &list).await;
    let [Answer::Refs { floor, refs, .. }] = answers.as_slice() else {
        panic!("{answers:?}");
    };
    let floor = floor.expect("a floor with read_back_days");
    assert!((now_millis() - 2 * DAY - floor).abs() < 60_000);
    assert_eq!(*refs, vec![reference(&records[2])], "only the last 2 days");
    link.close();
}
