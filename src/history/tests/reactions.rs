//! Reactions (Mumcord spec 27 MB-27.1 … MB-27.9): live reaction notices verified like a
//! Mumcord client verifies them, stored with the recorded message, erased with it, and served
//! as `react` records in `changes` only to clients that announced `react`.

use super::*;
use crate::history::core::FastReply;
use crate::history::hash::ref_key;
use crate::history::msgedit;
use crate::history::react::{self, Action, Notice};
use crate::history::slices::{Assembled, Slicing};
use crate::history::store::{
    MAX_EMOJI_PER_MESSAGE, MAX_EMOJI_PER_PERSON, Reacted, Reaction, ReactionRefusal,
};
use crate::history::v2::{self, Answer, ChangeRecord, ChangeWhat, DenyReason, MessageRef, Request};

const DAY: i64 = 24 * 60 * 60 * 1000;
const DAVE: u32 = 5;
const DAVE_CERT: &str = "dddddddddddddddddddddddddddddddddddddddd";
const SLOW: Slicing = Slicing {
    version: 2,
    max_document: 64 * 1024,
};

impl Holder {
    fn react(&mut self, sender: u32, action: Action, message: MessageRef, emoji: &str) {
        let notice = Notice {
            action,
            channel: Some("Lobby".into()),
            message,
            now: self.now,
            at: self.now,
            emoji: emoji.into(),
        };
        self.react_with(sender, &notice);
    }

    fn react_with(&mut self, sender: u32, notice: &Notice) {
        let document = react::encode(notice).expect("fits");
        for packet in react::packets(1, &document) {
            self.core.on_event(
                Event::PluginData(PluginData {
                    sender: Some(sender),
                    data_id: react::DATA_ID.to_owned(),
                    data: Bytes::from(packet),
                }),
                self.now,
            );
        }
    }

    fn hello_with(&mut self, who: u32, features: &[&str]) {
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

    fn ask_v2(&mut self, who: u32, request: Request) -> Answer {
        match self.core.fast_serve(who, 1, &request, self.now) {
            FastReply::Answer(answer) => answer,
            FastReply::Deny(why) => Answer::Deny { why },
            FastReply::Messages(messages) => Answer::Msgs { messages },
            FastReply::Refs { more, floor, refs } => Answer::Refs { more, floor, refs },
            other => panic!("unexpected {other:?}"),
        }
    }

    fn log_of(&mut self, who: u32, channel: u32) -> Vec<ChangeRecord> {
        match self.ask_v2(
            who,
            Request::Changes {
                channel,
                since: None,
                limit: 1000,
            },
        ) {
            Answer::Changes { records, .. } => records,
            other => panic!("changes expected, got {other:?}"),
        }
    }

    /// The reactions `who` is served for Lobby: reactor, emoji, added.
    fn reactions_for(&mut self, who: u32) -> Vec<(String, String, bool)> {
        self.log_of(who, LOBBY)
            .into_iter()
            .filter_map(|r| match r.what {
                ChangeWhat::React { emoji, on } => Some((r.by, emoji, on)),
                _ => None,
            })
            .collect()
    }

    fn stored_reactions(&self) -> i64 {
        self.core
            .store()
            .conn()
            .query_row("SELECT COUNT(*) FROM reaction", [], |row| row.get(0))
            .expect("count")
    }

    fn person(&mut self, session: u32, name: &str, cert: &str) {
        let mut person = user(session, name, LOBBY, &[]);
        person.cert_hash = Some(cert.to_owned());
        self.core.on_event(
            Event::UserUpdated(UserChange {
                user: person,
                joined: true,
                moved_from: None,
                actor: None,
                echoed_rights: 0,
            }),
            self.now,
        );
    }
}

/// Alice's Lobby message as a reaction names it.
fn alices(body: &str, sent_at: i64) -> MessageRef {
    MessageRef {
        k: ref_key(&Content {
            channel: "Lobby",
            sender_name: "Alice",
            sender_cert_hash: Some(ALICE_CERT),
            sent_at,
            body,
        }),
        ts: sent_at,
    }
}

fn unlimited() -> HistoryConfig {
    let mut cfg = config(&["Lobby", "Raid"], &[]);
    cfg.retention_days = 0;
    cfg
}

/// Alice's Lobby message at START; a minute later Carol (with a certificate, announcing
/// `react`) is in Lobby too.
fn with_message(config: HistoryConfig) -> (Holder, MessageRef) {
    let mut bot = Holder::with(config);
    bot.record(START, ALICE, LOBBY, "hello");
    bot.advance(60_000);
    bot.carol(LOBBY, &[]);
    bot.hello_with(CAROL, &["hist2", "react"]);
    (bot, alices("hello", START))
}

fn own(emoji: &str, on: bool) -> (String, String, bool) {
    (ALICE_CERT.to_owned(), emoji.to_owned(), on)
}

#[test]
fn a_live_reaction_is_the_senders_own_and_goes_to_react_clients_only() {
    let (mut bot, hello) = with_message(unlimited());
    let before = bot.ask_v2(
        CAROL,
        Request::Get {
            channel: LOBBY,
            refs: vec![hello],
        },
    );
    bot.react(ALICE, Action::Add, hello, "👍🏽");
    assert_eq!(bot.reactions_for(CAROL), [own("👍🏽", true)]);
    let records = bot.log_of(CAROL, LOBBY);
    assert_eq!((records[0].m, records[0].rev), (hello, 0));
    // The message itself is served unchanged: reactions travel in `changes` only (MB-27.9).
    let after = bot.ask_v2(
        CAROL,
        Request::Get {
            channel: LOBBY,
            refs: vec![hello],
        },
    );
    assert_eq!(before, after);
    // A client that did not announce `react` never sees the new kind.
    bot.hello_with(CAROL, &["hist2", "msgedit"]);
    assert!(bot.log_of(CAROL, LOBBY).is_empty());
}

#[test]
fn guests_private_chats_unrecorded_channels_and_bad_emoji_are_refused() {
    let (mut bot, hello) = with_message(unlimited());
    // A guest without a certificate is never recorded (FR-27.35).
    bot.react(GUEST, Action::Add, hello, "👍");
    // Private chats never reach the bot; Raid is recorded, AFK is not.
    let private = Notice {
        action: Action::Add,
        channel: None,
        message: hello,
        now: bot.now,
        at: bot.now,
        emoji: "👍".into(),
    };
    bot.react_with(ALICE, &private);
    bot.react_with(
        ALICE,
        &Notice {
            channel: Some("AFK".into()),
            ..private.clone()
        },
    );
    // Not one fully-qualified emoji (FR-27.27).
    for bad in ["❤", "👍👍", "ok", "🏽", ""] {
        bot.react(ALICE, Action::Add, hello, bad);
    }
    assert_eq!(bot.stored_reactions(), 0);
    bot.react(ALICE, Action::Add, hello, "❤️");
    assert_eq!(bot.reactions_for(CAROL), [own("❤️", true)]);
}

#[test]
fn ten_emoji_per_person_and_twenty_per_message() {
    let (mut bot, hello) = with_message(unlimited());
    bot.person(DAVE, "Dave", DAVE_CERT);
    let emoji: Vec<&str> = react::all_emoji().take(25).collect();
    for e in &emoji[..11] {
        bot.react(ALICE, Action::Add, hello, e);
    }
    assert_eq!(bot.stored_reactions(), MAX_EMOJI_PER_PERSON);
    for e in &emoji[10..21] {
        bot.react(CAROL, Action::Add, hello, e);
    }
    // Alice's 10 and Carol's first 10 fill the 20 slots; Carol's 11th is over both caps.
    assert_eq!(bot.stored_reactions(), MAX_EMOJI_PER_MESSAGE);
    // A 21st different emoji is refused, one already on the message is not.
    bot.react(DAVE, Action::Add, hello, emoji[22]);
    assert_eq!(bot.stored_reactions(), MAX_EMOJI_PER_MESSAGE);
    bot.react(DAVE, Action::Add, hello, emoji[0]);
    assert_eq!(bot.stored_reactions(), MAX_EMOJI_PER_MESSAGE + 1);
    // Removing one frees a slot for someone else.
    bot.advance(1_000);
    bot.react(ALICE, Action::Remove, hello, emoji[1]);
    bot.react(DAVE, Action::Add, hello, emoji[22]);
    let served = bot.reactions_for(CAROL);
    assert!(served.contains(&(DAVE_CERT.into(), emoji[22].into(), true)));
}

#[test]
fn notices_beyond_two_per_second_with_a_burst_of_twenty_are_dropped() {
    let (mut bot, hello) = with_message(unlimited());
    // Removals of reactions never added are stored as "removed" (no cap applies), so every
    // notice that gets through leaves a row.
    let emoji: Vec<&str> = react::all_emoji().take(30).collect();
    for e in &emoji {
        bot.react(ALICE, Action::Remove, hello, e);
    }
    assert_eq!(bot.stored_reactions(), 20);
    bot.now += 1_000;
    for e in &emoji[20..] {
        bot.react(ALICE, Action::Remove, hello, e);
    }
    assert_eq!(bot.stored_reactions(), 22, "two more after a second");
    // Each sender has its own budget.
    bot.react(CAROL, Action::Remove, hello, emoji[0]);
    assert_eq!(bot.stored_reactions(), 23);
}

#[test]
fn the_later_change_wins_and_removed_wins_a_tie() {
    let (bot, hello) = with_message(unlimited());
    let store = bot.core.store();
    let reaction = |at: i64, on: bool| Reaction {
        channel: "Lobby".into(),
        key: hello.k,
        sent_at: START,
        at,
        by: ALICE_CERT.into(),
        emoji: "🎉".into(),
        on,
    };
    let apply = |r: Reaction| store.apply_reaction(&r).expect("apply");
    assert_eq!(apply(reaction(START + 10, true)), Reacted::Done);
    assert_eq!(apply(reaction(START + 20, false)), Reacted::Done);
    // An older addition cannot bring it back; the same time with "added" loses too.
    assert_eq!(
        apply(reaction(START + 15, true)),
        Reacted::Refused(ReactionRefusal::Stale)
    );
    assert_eq!(
        apply(reaction(START + 20, true)),
        Reacted::Refused(ReactionRefusal::Stale)
    );
    assert_eq!(apply(reaction(START + 30, true)), Reacted::Done);
    assert_eq!(apply(reaction(START + 30, false)), Reacted::Done);
    let (log, _) = store.changes_from("Lobby", 1, 10, true).expect("log");
    assert_eq!(log.len(), 1, "one record per message, reactor and emoji");
    assert_eq!(log[0].at, START + 30);
}

#[test]
fn edits_keep_reactions_and_the_authors_deletion_erases_them_for_good() {
    let (mut bot, hello) = with_message(unlimited());
    let edit = msgedit::Notice {
        change: msgedit::Change::Edit {
            body: "hello there".into(),
        },
        channel: Some("Lobby".into()),
        message: hello,
        now: bot.now,
        at: bot.now,
        rev: 1,
        quote_keys: Vec::new(),
    };
    send_msgedit(&mut bot, &edit);
    // Reactions name the message as originally sent, also after the edit (FR-27.30).
    bot.react(CAROL, Action::Add, hello, "😂");
    bot.react(ALICE, Action::Add, hello, "🎉");
    assert_eq!(bot.reactions_for(CAROL).len(), 2);
    let deletion = msgedit::Notice {
        change: msgedit::Change::Delete,
        rev: 2,
        ..edit
    };
    send_msgedit(&mut bot, &deletion);
    assert_eq!(bot.stored_reactions(), 0, "erased with their log records");
    assert!(bot.reactions_for(CAROL).is_empty());
    // A reaction that arrives later for the deleted message is dropped.
    bot.advance(1_000);
    bot.react(CAROL, Action::Add, hello, "😢");
    assert_eq!(bot.stored_reactions(), 0);
}

fn send_msgedit(bot: &mut Holder, notice: &msgedit::Notice) {
    let document = msgedit::encode(notice).expect("fits");
    for packet in msgedit::packets(1, &document) {
        bot.core.on_event(
            Event::PluginData(PluginData {
                sender: Some(ALICE),
                data_id: msgedit::DATA_ID.to_owned(),
                data: Bytes::from(packet),
            }),
            bot.now,
        );
    }
}

#[test]
fn reaction_records_follow_the_messages_visibility() {
    let mut cfg = unlimited();
    cfg.read_back_days = 14;
    let mut bot = Holder::with(cfg);
    bot.record(START, ALICE, LOBBY, "old");
    bot.record(START + 20 * DAY, ALICE, LOBBY, "recent");
    bot.advance(60_000);
    bot.carol(LOBBY, &[]);
    bot.hello_with(CAROL, &["hist2", "react"]);
    bot.advance(1_000);
    bot.react(ALICE, Action::Add, alices("old", START), "👍");
    bot.react(ALICE, Action::Add, alices("recent", START + 20 * DAY), "👍");
    bot.record(bot.now, ALICE, LOBBY, "live");
    bot.react(ALICE, Action::Add, alices("live", bot.now), "👍");
    // Only the message inside Carol's read-back range: not the old one, not the one she saw
    // live herself. The cursor still moves past the others.
    let Answer::Changes { records, next, .. } = bot.ask_v2(
        CAROL,
        Request::Changes {
            channel: LOBBY,
            since: None,
            limit: 1000,
        },
    ) else {
        panic!("changes expected");
    };
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].m, alices("recent", START + 20 * DAY));
    assert!(next > records[0].q + 1);
    // Raid is not readable for Carol at all.
    assert_eq!(
        bot.ask_v2(
            CAROL,
            Request::Changes {
                channel: RAID,
                since: None,
                limit: 10,
            },
        ),
        Answer::Deny {
            why: DenyReason::NotAllowed
        }
    );
}

#[test]
fn removed_states_go_after_90_days_and_added_ones_with_their_message() {
    let mut cfg = config(&["Lobby", "Raid"], &[]);
    cfg.retention_days = 200;
    let (mut bot, hello) = with_message(cfg);
    bot.react(ALICE, Action::Add, hello, "👍");
    bot.react(ALICE, Action::Remove, hello, "👎");
    // A reaction to a message the bot never got waits for it.
    bot.react(ALICE, Action::Add, alices("missed", START + 30_000), "🎉");
    assert_eq!(bot.stored_reactions(), 3);
    let start = bot.now;
    bot.core.prune(start + 89 * DAY);
    assert_eq!(bot.stored_reactions(), 3);
    bot.core.prune(start + 91 * DAY);
    assert_eq!(
        bot.reactions_for_store(),
        [("👍".to_owned(), true)],
        "the removal and the reaction without message are gone"
    );
    // The message goes with the retention, its reaction with it.
    bot.core.prune(START + 201 * DAY);
    assert_eq!(bot.stored_reactions(), 0);
}

impl Holder {
    fn reactions_for_store(&self) -> Vec<(String, bool)> {
        let (log, _) = self
            .core
            .store()
            .changes_from("Lobby", 1, 100, true)
            .expect("log");
        log.into_iter()
            .filter_map(|r| match r.kind {
                crate::history::store::LoggedKind::React { emoji, on } => Some((emoji, on)),
                _ => None,
            })
            .collect()
    }
}

#[test]
fn a_message_removed_by_the_count_limit_takes_its_reactions() {
    let mut cfg = unlimited();
    cfg.max_messages_per_channel = 1;
    let (mut bot, hello) = with_message(cfg);
    bot.react(ALICE, Action::Add, hello, "👍");
    bot.record(bot.now + 1_000, ALICE, LOBBY, "newer");
    bot.core.prune(bot.now);
    assert_eq!(bot.stored_reactions(), 0);
}

/// The requests the bot sends on the slow carrier within 2 s, with their ids.
fn change_requests(bot: &mut Holder) -> Vec<(u32, u32)> {
    let mut assembler = SLOW.assembler();
    let mut requests = Vec::new();
    for _ in 0..20 {
        bot.now += 100;
        bot.core.tick(bot.now);
        for (to, data_id, data) in bot.core.take_outgoing(bot.now) {
            if data_id != "mumcord.history2" {
                continue;
            }
            let slice = SLOW.decode_packet(&data).expect("slice");
            let id = slice.id;
            if let Assembled::Document(document) = assembler.push(to[0], slice)
                && matches!(v2::decode_request(&document), Ok(Request::Changes { .. }))
            {
                requests.push((to[0], id));
            }
        }
    }
    requests
}

#[test]
fn after_downtime_only_the_reactors_own_records_count_and_hearsay_is_never_served() {
    let (mut bot, hello) = with_message(unlimited());
    let requests = change_requests(&mut bot);
    let (holder, id) = *requests
        .iter()
        .find(|(to, _)| *to == CAROL)
        .expect("Carol is asked for her changes");
    let record = |q, by: &str, emoji: &str| ChangeRecord {
        q,
        what: ChangeWhat::React {
            emoji: emoji.into(),
            on: true,
        },
        m: hello,
        at: START + 5_000,
        by: by.into(),
        rev: 0,
        qk: Vec::new(),
    };
    let answer = Answer::Changes {
        epoch: 77,
        next: 3,
        more: false,
        reset: false,
        records: vec![record(1, CAROL_CERT, "😂"), record(2, ALICE_CERT, "👎")],
    };
    for packet in SLOW.packets(id, &v2::encode_answer(&answer, true)) {
        bot.core.on_event(
            Event::PluginData(PluginData {
                sender: Some(holder),
                data_id: "mumcord.history2".to_owned(),
                data: Bytes::from(packet),
            }),
            bot.now,
        );
    }
    // Carol's own reaction is first-hand; what she says about Alice is used for nothing.
    assert_eq!(
        bot.reactions_for(CAROL),
        [(CAROL_CERT.into(), "😂".into(), true)]
    );
    assert_eq!(bot.stored_reactions(), 1);
}

#[test]
fn a_mixed_change_list_keeps_one_layout_and_reads_back() {
    let reference = MessageRef {
        k: [4; 16],
        ts: START,
    };
    let records = vec![
        ChangeRecord {
            q: 1,
            what: ChangeWhat::Delete,
            m: reference,
            at: START + 1,
            by: ALICE_CERT.into(),
            rev: 1,
            qk: vec![[9; 16]],
        },
        ChangeRecord {
            q: 2,
            what: ChangeWhat::React {
                emoji: "👍🏽".into(),
                on: false,
            },
            m: reference,
            at: START + 2,
            by: CAROL_CERT.into(),
            rev: 0,
            qk: Vec::new(),
        },
        ChangeRecord {
            q: 3,
            what: ChangeWhat::Edit {
                body: Some("new".into()),
            },
            m: reference,
            at: START + 3,
            by: ALICE_CERT.into(),
            rev: 2,
            qk: Vec::new(),
        },
    ];
    let answer = Answer::Changes {
        epoch: 5,
        next: 4,
        more: false,
        reset: false,
        records,
    };
    let document = v2::encode_answer(&answer, true);
    assert_eq!(v2::decode_answer(&document).expect("answer").answer, answer);
    // Without a reaction record the list keeps the layout older clients read: no `e`, no `on`.
    let Answer::Changes { mut records, .. } = answer else {
        unreachable!()
    };
    records.remove(1);
    let plain = Answer::Changes {
        epoch: 5,
        next: 4,
        more: false,
        reset: false,
        records,
    };
    let document = v2::encode_answer(&plain, true);
    let doc = bovnar::DomDoc::parse(&document[..]).expect("document");
    let first = doc.get("m").and_then(|m| m.at(0)).expect("a record");
    assert!(first.get("e").is_none() && first.get("on").is_none());
    assert_eq!(v2::decode_answer(&document).expect("answer").answer, plain);
}

#[test]
fn the_notice_says_reactions_are_recorded_too() {
    assert!(notice(&config(&["Lobby"], &[]), &["Lobby"]).contains("reactions"));
}
