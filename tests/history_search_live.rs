//! Search and changes of the history bot (spec 07 phases C and D) against the local test server,
//! on the slow carrier `mumcord.history2`. Start the server first (`testenv/up.sh`), then:
//! `MUMBOT_LIVE=1 cargo test --features tester --test history_search_live -- --ignored`
//!
//! Alice posts in Lobby, then Carol joins, announces `hist2` and plays a Mumcord client: she
//! searches over plugin data and reads the context of a hit (AC-7.12, AC-7.13). Alice then
//! deletes and edits her messages with change notices, as her Mumcord would (Mumcord spec 21);
//! Carol finds the deleted text no more and reads both changes with `changes` (AC-7.14, AC-7.15).

#![cfg(feature = "tester")]

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use mumbot::history::hash::{Content, ref_key};
use mumbot::history::msgedit::{self, Change, Notice};
use mumbot::history::slices::{Assembled, Slicing};
use mumbot::history::v2::{self, Answer, ChangeWhat, DenyReason, Dir, MessageRef, Request};
use mumbot::history::{HistoryConfig, now_millis};
use mumbot::protocol::Event;
use mumbot::voice_settings::VoiceSettings;
use mumbot::webhook::{ChannelRef, ModulesConfig, ServerConfig, WebhookConfig};
use mumbot::{Bot, BotConfig, Module, UserCheck, env, modules};
use tokio::sync::broadcast;

const SLOW: Slicing = Slicing {
    version: 2,
    max_document: 64 * 1024,
};
const SLOW_ID: &str = "mumcord.history2";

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

/// Sends `request` to `holder` on the slow carrier and waits for the reassembled answer.
async fn ask(
    bot: &Bot,
    events: &mut broadcast::Receiver<Event>,
    holder: u32,
    id: u32,
    request: &Request,
) -> Answer {
    // Requests on plugin data share v1's budget: a burst of 6, then one per 5 s (FR-7.45).
    if id > 6 {
        tokio::time::sleep(Duration::from_millis(5_100)).await;
    }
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
                assert_eq!(slice.id, id, "the answer carries the request id");
                if let Assembled::Document(document) = assembler.push(holder, slice) {
                    return v2::decode_answer(&document).expect("answer").answer;
                }
            }
        }
    })
    .await
    .expect("answer within 20 s")
}

/// Alice's notice for her Lobby message `text` sent at `sent_at`, to the history bot only.
fn notice(alice: &Bot, holder: u32, text: &str, sent_at: i64, change: Change, rev: u32) {
    let state = alice.state();
    let own = state.own_user().expect("own user");
    let now = now_millis();
    let notice = Notice {
        change,
        channel: Some("Lobby".to_owned()),
        message: MessageRef {
            k: ref_key(&Content {
                channel: "Lobby",
                sender_name: &own.name,
                sender_cert_hash: own.cert_hash.as_deref(),
                sent_at,
                body: text,
            }),
            ts: sent_at,
        },
        now,
        at: now,
        rev,
        quote_keys: Vec::new(),
    };
    let document = msgedit::encode(&notice).expect("fits");
    for packet in msgedit::packets(1, &document) {
        alice
            .handle()
            .send_plugin_data(&[holder], msgedit::DATA_ID, packet)
            .expect("notice");
    }
}

fn search(query: &str, lobby: u32) -> Request {
    Request::Search {
        channel: lobby,
        query: query.to_owned(),
        before: None,
        limit: 50,
    }
}

#[tokio::test]
#[ignore = "needs testenv and MUMBOT_LIVE=1"]
async fn search_and_changes_reach_a_mumcord_client_over_plugin_data() {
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
    alice
        .wait_user(
            &bot_name,
            &UserCheck {
                in_channel: Some("Lobby".to_owned()),
                comment_contains: Some("search the recorded messages".to_owned()),
                ..UserCheck::default()
            },
        )
        .await
        .expect("the history bot sits in Lobby and says that it can be searched");
    let holder = session_of(&alice, &bot_name);
    let mut sent = Vec::new();
    for text in [
        "the <b>zebra</b> crossing",
        "zebra again, \"a\" OR b*",
        "teh typo",
    ] {
        sent.push((text, now_millis()));
        alice.send_channel(Some("Lobby"), text).expect("Lobby");
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    alice.flush().await.expect("flush");
    tokio::time::sleep(Duration::from_millis(1000)).await;

    let carol = Bot::connect(client(dir.path(), &carol_name))
        .await
        .expect("carol");
    let mut events = carol.subscribe();
    carol.join("Lobby").await.expect("carol joins Lobby");
    tokio::time::sleep(Duration::from_millis(500)).await;
    let lobby = carol.channel_id("Lobby").expect("Lobby");
    // Without `hist2` in her hello the bot does not answer on the slow carrier.
    let hello = serde_json::json!({"app": "mumcord", "v": 1, "features": ["hist2", "msgedit"]});
    carol
        .handle()
        .send_plugin_data(
            &[holder],
            mumbot::peer::wire::HELLO_ID,
            hello.to_string().into_bytes(),
        )
        .expect("hello");
    tokio::time::sleep(Duration::from_millis(500)).await;

    // AC-7.12, AC-7.13: every term, newest first, plain-text excerpts, literal text.
    let Answer::Hits { hits, more } =
        ask(&carol, &mut events, holder, 1, &search("ZEBRA", lobby)).await
    else {
        panic!("hits expected");
    };
    assert!(!more);
    assert_eq!(hits.len(), 2);
    assert!(hits[0].m.ts > hits[1].m.ts, "newest first");
    assert_eq!(hits[1].s, "the zebra crossing", "no HTML in excerpts");
    let Answer::Hits { hits: both, .. } = ask(
        &carol,
        &mut events,
        holder,
        2,
        &search("crossing zebra", lobby),
    )
    .await
    else {
        panic!("hits expected");
    };
    assert_eq!(both.len(), 1);
    let Answer::Hits { hits: literal, .. } = ask(
        &carol,
        &mut events,
        holder,
        3,
        &search("\"a\" OR b*", lobby),
    )
    .await
    else {
        panic!("hits expected");
    };
    assert_eq!(literal.len(), 1);
    let Answer::Hits { hits: short, .. } =
        ask(&carol, &mut events, holder, 4, &search("ze", lobby)).await
    else {
        panic!("hits expected");
    };
    assert!(short.is_empty());
    // A page of 500 belongs on v1; the context of a hit comes with small limits.
    let page = Request::List {
        channel: lobby,
        before: i64::MAX,
        after: None,
        limit: 500,
        dir: Dir::Back,
    };
    assert_eq!(
        ask(&carol, &mut events, holder, 5, &page).await,
        Answer::Deny {
            why: DenyReason::UseV1
        }
    );
    let context = Request::List {
        channel: lobby,
        before: hits[1].m.ts + 1,
        after: None,
        limit: 6,
        dir: Dir::Back,
    };
    let Answer::Refs { refs, .. } = ask(&carol, &mut events, holder, 6, &context).await else {
        panic!("references expected");
    };
    let get = Request::Get {
        channel: lobby,
        refs,
    };
    let Answer::Msgs { messages } = ask(&carol, &mut events, holder, 7, &get).await else {
        panic!("messages expected");
    };
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].b, "the <b>zebra</b> crossing");

    // AC-7.14, AC-7.15: Alice deletes her first message and edits the third with notices.
    let (text, at) = sent[0];
    notice(&alice, holder, text, at, Change::Delete, 1);
    tokio::time::sleep(Duration::from_millis(1000)).await;
    let Answer::Hits { hits: gone, .. } =
        ask(&carol, &mut events, holder, 8, &search("crossing", lobby)).await
    else {
        panic!("hits expected");
    };
    assert!(gone.is_empty(), "a deleted message is never found again");
    let changes = |since| Request::Changes {
        channel: lobby,
        since,
        limit: 1000,
    };
    let Answer::Changes {
        epoch,
        next,
        records,
        ..
    } = ask(&carol, &mut events, holder, 9, &changes(None)).await
    else {
        panic!("changes expected");
    };
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].what, ChangeWhat::Delete);
    let alice_cert = alice
        .state()
        .own_user()
        .and_then(|u| u.cert_hash.clone())
        .expect("certificate");
    assert_eq!(records[0].by, alice_cert);
    let (text, at) = sent[2];
    notice(
        &alice,
        holder,
        text,
        at,
        Change::Edit {
            body: "the fix".to_owned(),
        },
        1,
    );
    tokio::time::sleep(Duration::from_millis(1000)).await;
    let Answer::Changes { records, reset, .. } = ask(
        &carol,
        &mut events,
        holder,
        10,
        &changes(Some((epoch, next))),
    )
    .await
    else {
        panic!("changes expected");
    };
    assert!(!reset);
    assert_eq!(records.len(), 1, "only what is new since the cursor");
    assert_eq!(
        records[0].what,
        ChangeWhat::Edit {
            body: Some("the fix".to_owned())
        }
    );
    let Answer::Changes { records, reset, .. } = ask(
        &carol,
        &mut events,
        holder,
        11,
        &changes(Some((epoch ^ 1, 1))),
    )
    .await
    else {
        panic!("changes expected");
    };
    assert!(
        reset && records.len() == 2,
        "an unknown epoch lists everything"
    );
    let Answer::Hits { hits: fixed, .. } =
        ask(&carol, &mut events, holder, 12, &search("fix", lobby)).await
    else {
        panic!("hits expected");
    };
    assert_eq!(fixed.len(), 1, "search follows the edit");

    running.abort();
    let _ = carol.disconnect().await;
    let _ = alice.disconnect().await;
}
