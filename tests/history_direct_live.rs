//! History sync v2 over a direct connection to the bot's own UDP port (spec 07, FR-7.14,
//! AC-7.9), against the local test server. Start the server first (`testenv/up.sh`), then:
//! `MUMBOT_LIVE=1 cargo test --features tester --test history_direct_live -- --ignored`
//!
//! The history bot runs in this process with `link = "both"`, the loopback address and one free
//! UDP port in `[history.direct]`, and no relay on the server. A scripted requester does what a
//! Mumcord 0.11 client in mode "direct first, relay as fallback" does with `mumcord-p2p` (hello
//! with `hist2` and `p2p`, an offer with its addresses and `rl`, the direct dial as the offering
//! side, v2 requests on a history stream). The port is checked by binding it from this process:
//! free before the offer, taken while the bot waits for a dial, free again after an unanswered
//! answer and after a dial with another certificate.

#![cfg(feature = "tester")]

use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use mumbot::history::config::{DirectConfig, Link};
use mumbot::history::hash::{Content, ref_key};
use mumbot::history::images;
use mumbot::history::store::{Record, Store};
use mumbot::history::v2::{self, Answer, Dir, MessageRef, Request, STREAM_KIND};
use mumbot::history::{HistoryConfig, now_millis};
use mumbot::protocol::Event;
use mumbot::voice_settings::VoiceSettings;
use mumbot::webhook::{ChannelRef, ModulesConfig, ServerConfig, WebhookConfig};
use mumbot::{Bot, BotConfig, Module, env, modules};
use mumcord_p2p::quinn::Connection;
use mumcord_p2p::{ConnectionPath, P2p, P2pConfig, PendingOffer, Reveal, Signal};
use tokio::sync::broadcast;

const DAY: i64 = 24 * 60 * 60 * 1000;
/// The crate's connect timeout, after which an unanswered port closes, plus slack.
const UNANSWERED: Duration = Duration::from_secs(12);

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

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A UDP port nobody holds right now.
fn free_port() -> u16 {
    UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))
        .and_then(|s| s.local_addr())
        .expect("free port")
        .port()
}

/// Whether something holds `port`: the bot's direct socket is dual-stack, so it blocks this.
fn open(port: u16) -> bool {
    UdpSocket::bind((Ipv4Addr::UNSPECIFIED, port)).is_err()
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

fn history_config(dir: &Path, name: &str, port: u16) -> Arc<WebhookConfig> {
    let direct: DirectConfig =
        toml::from_str(&format!("addresses = [\"127.0.0.1\"]\nports = {port}")).expect("direct");
    let history = HistoryConfig {
        channels: vec![ChannelRef::Name("*".to_owned())],
        exclude: Vec::new(),
        retention_days: 0,
        max_messages_per_channel: 0,
        read_back_days: 0,
        max_database_mb: 0,
        database: Some(dir.join("history.sqlite3")),
        backfill: false,
        link: Link::Both,
        max_requesters: 8,
        record_images: true,
        search: true,
        unconfirmed_deletion_days: 30,
        direct: Some(direct),
    };
    history.validate().expect("a valid direct config");
    Arc::new(WebhookConfig {
        modules: ModulesConfig {
            enabled: vec![Module::History],
        },
        server: ServerConfig {
            host: env::HOST.to_owned(),
            port: env::test_port(),
            name: name.to_owned(),
            data_dir: Some(dir.to_owned()),
            ..ServerConfig::default()
        },
        http: Default::default(),
        keys: Vec::new(),
        tokens: Vec::new(),
        peer: None,
        history: Some(history),
        plugins: None,
        voice: Default::default(),
        music: None,
    })
}

/// What the bot holds before it starts, in the root channel (key ""): a text message 2 days ago
/// and one with a 100 KB picture 1 day ago.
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
        record(2 * DAY, "<p>recorded live</p>".to_owned()),
        record(DAY, picture),
    ];
    let store = Store::open(path).expect("database");
    for record in &records {
        store.insert(record).expect("seeded");
    }
    records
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

/// A client as Mumcord runs it in tests: gathers its own addresses (loopback included) and
/// dials.
fn requester_p2p(config: &BotConfig) -> P2p {
    let identity = config.identity().expect("identity").expect("a certificate");
    P2p::new(
        &identity,
        P2pConfig {
            port_mapping: false,
            allow_loopback: true,
            ..P2pConfig::default()
        },
    )
}

struct Run {
    bot_session: u32,
    bot_cert: String,
    requester: Bot,
    events: broadcast::Receiver<Event>,
    p2p: P2p,
}

impl Run {
    /// Starts the history bot on a seeded database with direct mode on `port` and connects the
    /// requester (hello with `hist2` and `p2p`).
    async fn start(dir: &Path, port: u16) -> (Self, Vec<Record>, Vec<u8>) {
        let png = noise_png(100_000);
        let records = seed(&dir.join("history.sqlite3"), &png);
        let bot_name = unique("histdirect");
        tokio::spawn(modules::run(
            history_config(dir, &bot_name, port),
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
        let bot_session = requester
            .state()
            .users
            .values()
            .find(|u| u.name == bot_name)
            .map(|u| u.session)
            .expect("bot session");
        let bot_cert = requester.state().users[&bot_session]
            .cert_hash
            .clone()
            .expect("the bot has a certificate");
        let events = requester.subscribe();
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
        let p2p = requester_p2p(&requester_config);
        (
            Self {
                bot_session,
                bot_cert,
                requester,
                events,
                p2p,
            },
            records,
            png,
        )
    }

    /// Sends an offer with the requester's addresses and `rl`, returns the bot's reply.
    async fn offer(&mut self) -> (Signal, PendingOffer) {
        let reveal = Reveal {
            direct: true,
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
        let reply = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match self.events.recv().await {
                    Ok(Event::PluginData(data))
                        if data.sender == Some(self.bot_session)
                            && data.data_id == "mumcord.p2p" =>
                    {
                        return Signal::decode(&data.data).expect("signal");
                    }
                    Ok(_) => {}
                    Err(error) => panic!("events: {error}"),
                }
            }
        })
        .await
        .expect("a signalling answer within 10 s");
        (reply, pending)
    }
}

/// The addresses of an answer, and whether it offers the relay.
fn answered(reply: &Signal) -> (Vec<SocketAddr>, bool) {
    match reply {
        Signal::Answer {
            candidates, relay, ..
        } => (candidates.clone(), *relay),
        other => panic!("expected an answer, got {other:?}"),
    }
}

async fn closed_within(port: u16, wait: Duration) -> bool {
    let until = tokio::time::Instant::now() + wait;
    while tokio::time::Instant::now() < until {
        if !open(port) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    !open(port)
}

#[tokio::test]
#[ignore = "needs the local test server (testenv/up.sh)"]
async fn history_and_pictures_come_over_a_direct_connection_to_the_fixed_port() {
    if !live() {
        return;
    }
    let dir = tempfile::tempdir().expect("dir");
    let port = free_port();
    let (mut run, records, png) = Run::start(dir.path(), port).await;
    assert!(!open(port), "no port is open before an offer");

    let (reply, pending) = run.offer().await;
    let (candidates, relay) = answered(&reply);
    let fixed = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    assert_eq!(
        candidates,
        [fixed],
        "exactly the configured address and port"
    );
    assert!(!relay, "no relay is announced on the server");
    let link = pending.complete(&reply).await.expect("direct connection");
    assert_eq!(link.path(), ConnectionPath::Direct);
    assert_eq!(link.remote_address().port(), port, "the fixed port");
    assert_eq!(link.peer_hash(), run.bot_cert, "pinned to the bot");
    let connection = link.connection().clone();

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
    assert_eq!(*refs, expected);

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
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0].b, records[0].body);
    let pictures = images::references(&messages[1].b);
    assert_eq!(pictures.len(), 1, "the picture travels as a reference");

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
    link.close();
    drop(link);
    assert!(
        closed_within(port, Duration::from_secs(5)).await,
        "the port closes with the connection"
    );
}

#[tokio::test]
#[ignore = "needs the local test server (testenv/up.sh)"]
async fn an_unanswered_or_foreign_dial_leaves_no_open_port() {
    if !live() {
        return;
    }
    let dir = tempfile::tempdir().expect("dir");
    let port = free_port();
    let (mut run, _, _) = Run::start(dir.path(), port).await;
    assert!(!open(port), "no port is open before an offer");

    // The requester never dials: the port is open while the bot waits, then closed again.
    let (reply, pending) = run.offer().await;
    assert_eq!(answered(&reply).0.len(), 1);
    assert!(open(port), "the bot waits on its port");
    drop(pending);
    tokio::time::sleep(UNANSWERED).await;
    assert!(!open(port), "closed again after an unanswered answer");

    // Someone with another certificate dials the announced port: the handshake fails.
    let (reply, pending) = run.offer().await;
    let (candidates, _) = answered(&reply);
    drop(pending);
    let impostor_config = client(dir.path(), &unique("impostor"));
    let impostor = requester_p2p(&impostor_config);
    let attempt = impostor
        .offer_with(&run.bot_cert, Reveal::DIRECT)
        .await
        .expect("impostor attempt");
    let Signal::Offer { session, .. } = attempt.signal() else {
        panic!("an offer");
    };
    let forged = Signal::Answer {
        session: *session,
        candidates,
        relay: false,
    };
    if let Ok(link) = attempt.complete(&forged).await {
        // In TLS 1.3 the dialling side finishes its handshake before the bot has checked its
        // certificate, so the refusal arrives as the connection's end.
        let refused = tokio::time::timeout(Duration::from_secs(5), link.connection().closed())
            .await
            .expect("the bot ends a connection with another certificate");
        assert!(
            matches!(
                refused,
                mumcord_p2p::quinn::ConnectionError::TransportError(_)
                    | mumcord_p2p::quinn::ConnectionError::ConnectionClosed(_)
            ),
            "{refused:?}"
        );
    }
    assert!(
        closed_within(port, UNANSWERED).await,
        "closed again after the foreign dial"
    );
}
