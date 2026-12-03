//! The holder side of history sync v2 (spec 07, AC-7.10, AC-7.11, AC-7.16): access rules equal
//! to v1, reference matching, pictures, password proofs and limits.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;

use super::*;
use crate::history::core::FastReply;
use crate::history::images;
use crate::history::store::Origin;
use crate::history::v2::{DenyReason, Dir, MessageRef, Request};

const DAY: i64 = 24 * 60 * 60 * 1000;

impl Holder {
    fn fast(&mut self, who: u32, stream: u64, request: Request) -> FastReply {
        self.core.fast_serve(who, stream, &request, self.now)
    }

    fn list(&mut self, who: u32, channel: u32) -> FastReply {
        self.fast(who, 1, list(channel))
    }

    fn refs(&mut self, who: u32, channel: u32) -> Vec<MessageRef> {
        match self.list(who, channel) {
            FastReply::Refs { refs, .. } => refs,
            other => panic!("expected references, got {other:?}"),
        }
    }

    fn get(&mut self, who: u32, channel: u32, refs: Vec<MessageRef>) -> FastReply {
        self.fast(who, 2, Request::Get { channel, refs })
    }

    fn hello(&mut self, who: u32, features: &[&str]) {
        let hello = serde_json::json!({"app": "mumcord", "v": 1, "features": features});
        self.core.on_event(
            Event::PluginData(PluginData {
                sender: Some(who),
                data_id: crate::peer::wire::HELLO_ID.to_owned(),
                data: Bytes::from(hello.to_string()),
            }),
            self.now,
        );
    }
}

fn list(channel: u32) -> Request {
    Request::List {
        channel,
        before: i64::MAX,
        after: None,
        limit: 500,
        dir: Dir::Back,
    }
}

fn deny(why: DenyReason) -> FastReply {
    FastReply::Deny(why)
}

fn bodies(reply: FastReply) -> Vec<String> {
    match reply {
        FastReply::Messages(messages) => messages.into_iter().map(|m| m.b).collect(),
        other => panic!("expected messages, got {other:?}"),
    }
}

/// Alice's Lobby messages, then Carol joins Lobby (with a certificate) and one more arrives.
fn lobby_holder(config: HistoryConfig) -> Holder {
    let mut bot = Holder::with(config);
    bot.record(START + 1_000, ALICE, LOBBY, "one");
    bot.record(START + 2_000, ALICE, LOBBY, "two");
    bot.advance(10_000);
    bot.carol(LOBBY, &[]);
    bot.advance(1_000);
    bot.record(bot.now, ALICE, LOBBY, "after Carol joined");
    bot.advance(1_000);
    bot
}

fn unlimited() -> HistoryConfig {
    let mut cfg = config(&["Lobby", "Raid"], &[]);
    cfg.retention_days = 0;
    cfg
}

#[test]
fn list_and_get_serve_only_what_came_before_the_requester_joined() {
    let mut bot = lobby_holder(unlimited());
    let FastReply::Refs { more, floor, refs } = bot.list(CAROL, LOBBY) else {
        panic!("references expected");
    };
    assert_eq!(
        (more, floor),
        (false, None),
        "no floor with unlimited settings"
    );
    assert_eq!(
        refs.iter().map(|r| r.ts).collect::<Vec<_>>(),
        [START + 1_000, START + 2_000]
    );
    assert_eq!(bodies(bot.get(CAROL, LOBBY, refs.clone())), ["one", "two"]);
    // Only what is asked, each copy once, and a reference to nothing is left out silently.
    let mut other = refs[1];
    other.k[0] ^= 1;
    assert_eq!(
        bodies(bot.get(CAROL, LOBBY, vec![refs[1], refs[1], other])),
        ["two"]
    );
    // A send time up to 5 s off still matches; more is a different message.
    let near = MessageRef {
        ts: refs[0].ts + 5_000,
        ..refs[0]
    };
    let far = MessageRef {
        ts: refs[0].ts + 5_001,
        ..refs[0]
    };
    assert_eq!(bodies(bot.get(CAROL, LOBBY, vec![near])), ["one"]);
    assert!(bodies(bot.get(CAROL, LOBBY, vec![far])).is_empty());
}

#[test]
fn of_two_copies_the_nearest_in_time_is_sent_and_the_older_on_a_tie() {
    let mut bot = Holder::with(unlimited());
    bot.record(START + 1_000, ALICE, LOBBY, "same");
    bot.record(START + 3_000, ALICE, LOBBY, "same");
    bot.advance(10_000);
    bot.carol(LOBBY, &[]);
    bot.advance(1_000);
    let refs = bot.refs(CAROL, LOBBY);
    assert_eq!(refs[0].k, refs[1].k);
    let at = |reply: FastReply| match reply {
        FastReply::Messages(m) => m.iter().map(|m| m.ts).collect::<Vec<_>>(),
        other => panic!("{other:?}"),
    };
    let asked = |ts| MessageRef { ts, ..refs[0] };
    assert_eq!(
        at(bot.get(CAROL, LOBBY, vec![asked(START + 2_900)])),
        [START + 3_000]
    );
    assert_eq!(
        at(bot.get(CAROL, LOBBY, vec![asked(START + 2_000)])),
        [START + 1_000]
    );
    assert_eq!(
        at(bot.get(
            CAROL,
            LOBBY,
            vec![asked(START + 2_000), asked(START + 2_000)]
        )),
        [START + 1_000, START + 3_000]
    );
}

#[test]
fn the_floor_is_reported_and_applied() {
    let mut cfg = unlimited();
    cfg.read_back_days = 14;
    let mut bot = Holder::with(cfg);
    bot.record(START, ALICE, LOBBY, "30 days old");
    bot.advance(16 * DAY);
    bot.record(bot.now, ALICE, LOBBY, "14 days old");
    bot.advance(14 * DAY - 1_000);
    bot.carol(LOBBY, &[]);
    bot.advance(1_000);
    let FastReply::Refs { floor, refs, more } = bot.list(CAROL, LOBBY) else {
        panic!("references expected");
    };
    assert_eq!(floor, Some(bot.now - 14 * DAY));
    assert_eq!(refs.len(), 1);
    assert!(!more, "the 30-day-old row is below the floor");
    let old = MessageRef {
        k: refs[0].k,
        ts: START,
    };
    assert!(bodies(bot.get(CAROL, LOBBY, vec![old])).is_empty());
}

#[test]
fn pages_follow_the_direction_and_report_more() {
    let mut bot = Holder::with(unlimited());
    for i in 1..=5 {
        bot.record(START + i * 1_000, ALICE, LOBBY, &format!("m{i}"));
    }
    bot.advance(10_000);
    bot.carol(LOBBY, &[]);
    bot.advance(1_000);
    let page = |bot: &mut Holder, dir, after| match bot.fast(
        CAROL,
        1,
        Request::List {
            channel: LOBBY,
            before: START + 5_000,
            after,
            limit: 2,
            dir,
        },
    ) {
        FastReply::Refs { more, refs, .. } => {
            (more, refs.iter().map(|r| r.ts - START).collect::<Vec<_>>())
        }
        other => panic!("{other:?}"),
    };
    assert_eq!(page(&mut bot, Dir::Back, None), (true, vec![3_000, 4_000]));
    assert_eq!(page(&mut bot, Dir::Fwd, None), (true, vec![1_000, 2_000]));
    assert_eq!(
        page(&mut bot, Dir::Fwd, Some(START + 3_000)),
        (false, vec![3_000, 4_000])
    );
}

#[test]
fn backfilled_messages_are_marked_second_hand() {
    let mut bot = lobby_holder(unlimited());
    bot.core
        .store()
        .insert_backfilled(
            &Record {
                channel: "Lobby".to_owned(),
                sender_name: "Dave".to_owned(),
                sender_cert: None,
                sent_at: START + 1_500,
                body: "passed on".to_owned(),
            },
            &Origin {
                name: "Other bot".to_owned(),
                cert: "dd".to_owned(),
            },
            START + 5_000,
        )
        .expect("backfilled");
    let refs = bot.refs(CAROL, LOBBY);
    let FastReply::Messages(messages) = bot.get(CAROL, LOBBY, refs) else {
        panic!("messages expected");
    };
    let marks: Vec<(&str, bool)> = messages
        .iter()
        .map(|m| (m.b.as_str(), m.second_hand))
        .collect();
    assert_eq!(marks, [("one", false), ("passed on", true), ("two", false)]);
}

fn picture_body(png: &[u8]) -> String {
    format!(
        "<p>pic</p><img src=\"data:image/png;base64,{}\">",
        STANDARD.encode(png)
    )
}

#[test]
fn pictures_are_sent_as_references_and_fetched_with_blob_only_after_get() {
    let png = noise_png(100_000);
    let body = picture_body(&png);
    let mut bot = Holder::with(unlimited());
    bot.record(START + 1_000, ALICE, LOBBY, &body);
    bot.advance(10_000);
    bot.carol(LOBBY, &[]);
    bot.advance(1_000);
    let (referenced, pictures) = images::to_references(&body);
    let picture = pictures[0].0;
    let blob = Request::Blob {
        channel: LOBBY,
        hash: picture.hash,
        size: picture.size,
    };
    // Never sent to Carol: no access by hash alone.
    assert_eq!(
        bot.fast(CAROL, 3, blob.clone()),
        deny(DenyReason::NotAllowed)
    );
    let refs = bot.refs(CAROL, LOBBY);
    let FastReply::Messages(messages) = bot.get(CAROL, LOBBY, refs) else {
        panic!("messages expected");
    };
    assert_eq!(messages[0].b, referenced);
    let v1 = content_hash(&Content {
        channel: "Lobby",
        sender_name: "Alice",
        sender_cert_hash: Some(ALICE_CERT),
        sent_at: START + 1_000,
        body: &body,
    });
    assert_eq!(messages[0].k, Some(images::hex(&v1)));
    assert_eq!(bot.fast(CAROL, 3, blob.clone()), FastReply::Blob(png));
    // Another channel or another size is refused; so is everything once Carol left Lobby.
    let elsewhere = Request::Blob {
        channel: RAID,
        hash: picture.hash,
        size: picture.size,
    };
    assert_eq!(bot.fast(CAROL, 3, elsewhere), deny(DenyReason::NotAllowed));
    let resized = Request::Blob {
        channel: LOBBY,
        hash: picture.hash,
        size: picture.size - 1,
    };
    assert_eq!(bot.fast(CAROL, 3, resized), deny(DenyReason::NotAllowed));
    bot.carol(AFK, &[]);
    assert_eq!(bot.fast(CAROL, 3, blob), deny(DenyReason::NotAllowed));
}

#[test]
fn outsiders_are_refused_like_on_v1() {
    let mut bot = lobby_holder(unlimited());
    let refs = bot.refs(CAROL, LOBBY);
    // Guest is in AFK and does not listen to Lobby; v1 denies the hash list too.
    assert_eq!(bot.list(GUEST, LOBBY), deny(DenyReason::NotAllowed));
    assert_eq!(bot.get(GUEST, LOBBY, refs), deny(DenyReason::NotAllowed));
    assert_eq!(
        bot.fast(
            GUEST,
            3,
            Request::Blob {
                channel: LOBBY,
                hash: [1; 32],
                size: 10,
            }
        ),
        deny(DenyReason::NotAllowed)
    );
    assert_eq!(
        bot.hreq(GUEST, 1, LOBBY),
        [(vec![GUEST], Packet::Deny { req: 1 })]
    );
    // Someone the bot never saw, and the bot itself.
    assert_eq!(bot.list(42, LOBBY), deny(DenyReason::NotAllowed));
    assert_eq!(bot.list(BOT, LOBBY), deny(DenyReason::NotAllowed));
}

#[test]
fn v2_lists_exactly_what_v1_answers_for_every_position() {
    // Inside, listening, outside; open and locked channel.
    for locked in [false, true] {
        for (channel, listening) in [(LOBBY, vec![]), (AFK, vec![LOBBY]), (AFK, vec![])] {
            let mut bot = lobby_holder(unlimited());
            if locked {
                bot.lock(LOBBY);
            }
            bot.carol(channel, &listening);
            bot.advance(1_000);
            let v1 = hashes_of(&bot.hreq(CAROL, 9, LOBBY)).len();
            let v2 = match bot.list(CAROL, LOBBY) {
                FastReply::Refs { refs, .. } => refs.len(),
                FastReply::Deny(_) => 0,
                other => panic!("{other:?}"),
            };
            assert_eq!(
                v1, v2,
                "locked {locked}, in {channel}, listening {listening:?}"
            );
        }
    }
}

#[test]
fn a_listener_of_a_locked_channel_is_told_it_is_locked() {
    let mut bot = lobby_holder(unlimited());
    bot.lock(LOBBY);
    bot.carol(AFK, &[LOBBY]);
    assert_eq!(bot.list(CAROL, LOBBY), deny(DenyReason::Locked));
}

#[test]
fn locked_channels_with_tokens_need_a_proof_that_lasts_60_seconds() {
    let mut bot = token_holder();
    let FastReply::Challenge(nonce) = bot.fast(CAROL, 7, list(RAID)) else {
        panic!("challenge expected");
    };
    assert_eq!(bot.core.take_permission_queries(), [RAID]);
    bot.core.own_permissions(RAID, true, bot.now);
    let proof = |tokens: &[&str], nonce| Request::Proof {
        macs: proof::prove(
            &tokens.iter().map(|t| (*t).to_owned()).collect::<Vec<_>>(),
            &nonce,
            RAID,
            CAROL_CERT,
            BOT_CERT,
        ),
    };
    // A proof on another stream answers nothing.
    assert_eq!(
        bot.fast(CAROL, 8, proof(&[TOKEN], nonce)),
        deny(DenyReason::NotAllowed)
    );
    let FastReply::Refs { refs, .. } = bot.fast(CAROL, 7, proof(&["wrong", TOKEN], nonce)) else {
        panic!("references expected");
    };
    assert_eq!(
        bodies(bot.get(CAROL, RAID, refs.clone())),
        ["locked secret"]
    );
    bot.advance(60_000);
    assert_eq!(bot.get(CAROL, RAID, refs.clone()), deny(DenyReason::Locked));
    // A wrong proof is refused and uses the nonce up.
    let FastReply::Challenge(nonce) = bot.fast(CAROL, 9, list(RAID)) else {
        panic!("challenge expected");
    };
    bot.core.own_permissions(RAID, true, bot.now);
    assert_eq!(
        bot.fast(CAROL, 9, proof(&["wrong"], nonce)),
        deny(DenyReason::Locked)
    );
    assert_eq!(
        bot.fast(CAROL, 9, proof(&[TOKEN], nonce)),
        deny(DenyReason::NotAllowed)
    );
    assert_eq!(bot.get(CAROL, RAID, refs), deny(DenyReason::Locked));
}

#[test]
fn leaving_the_channel_ends_the_proof() {
    let mut bot = token_holder();
    let FastReply::Challenge(nonce) = bot.fast(CAROL, 7, list(RAID)) else {
        panic!("challenge expected");
    };
    bot.core.own_permissions(RAID, true, bot.now);
    let macs = proof::prove(&[TOKEN.to_owned()], &nonce, RAID, CAROL_CERT, BOT_CERT);
    let FastReply::Refs { refs, .. } = bot.fast(CAROL, 7, Request::Proof { macs }) else {
        panic!("references expected");
    };
    bot.carol(AFK, &[]);
    bot.carol(RAID, &[]);
    assert_eq!(bot.get(CAROL, RAID, refs), deny(DenyReason::Locked));
}

#[test]
fn streams_requesters_and_requests_are_limited() {
    let mut cfg = unlimited();
    cfg.max_requesters = 2;
    let mut bot = lobby_holder(cfg);
    for stream in 1..=4 {
        assert_eq!(bot.core.fast_opened(CAROL, stream), Ok(()));
    }
    assert_eq!(bot.core.fast_opened(CAROL, 5), Err(DenyReason::Busy));
    bot.core.fast_closed(CAROL, 1);
    assert_eq!(bot.core.fast_opened(CAROL, 5), Ok(()));
    assert_eq!(bot.core.fast_opened(ALICE, 6), Ok(()));
    assert_eq!(bot.core.fast_opened(GUEST, 7), Err(DenyReason::Busy));
    // Leaving frees the slot.
    bot.core.on_event(
        Event::UserRemoved {
            user: user(ALICE, "Alice", LOBBY, &[]),
            actor: None,
            reason: None,
            ban: false,
        },
        bot.now,
    );
    assert_eq!(bot.core.fast_opened(GUEST, 7), Ok(()));
    // 20 at once, then 5 per second.
    for _ in 0..20 {
        assert!(matches!(bot.list(CAROL, LOBBY), FastReply::Refs { .. }));
    }
    assert_eq!(bot.list(CAROL, LOBBY), deny(DenyReason::Rate));
    bot.now += 200;
    assert!(matches!(bot.list(CAROL, LOBBY), FastReply::Refs { .. }));
    assert_eq!(
        bot.fast(CAROL, 1, Request::Unsupported),
        deny(DenyReason::Rate)
    );
    bot.now += 1_000;
    assert_eq!(
        bot.fast(CAROL, 1, Request::Unsupported),
        deny(DenyReason::Unsupported)
    );
}

#[test]
fn only_mumcord_clients_with_hist2_and_p2p_in_a_recorded_channel_may_connect() {
    let mut bot = lobby_holder(unlimited());
    assert!(
        bot.core.fast_requester_cert(CAROL).is_none(),
        "no hello yet"
    );
    bot.hello(CAROL, &["p2p"]);
    assert!(bot.core.fast_requester_cert(CAROL).is_none());
    bot.hello(CAROL, &["hist2", "p2p"]);
    assert_eq!(
        bot.core.fast_requester_cert(CAROL).as_deref(),
        Some(CAROL_CERT)
    );
    bot.carol(AFK, &[]);
    assert!(
        bot.core.fast_requester_cert(CAROL).is_none(),
        "AFK is not recorded"
    );
    // Without a certificate the link cannot be pinned.
    bot.join(GUEST, "Guest", LOBBY, &[]);
    bot.hello(GUEST, &["hist2", "p2p"]);
    assert!(bot.core.fast_requester_cert(GUEST).is_none());
}
