//! Search and changes (spec 07 phases C and D, AC-7.12 … AC-7.16; Mumcord spec 21 MB-21.2 …
//! MB-21.9): access rules equal to `list`, query rules and limits, the change log with its
//! epoch and sequence numbers, live change notices, deletion markers and second-hand deletions.

use super::*;
use crate::history::core::FastReply;
use crate::history::msgedit::{self, Change as NoticeChange, Notice};
use crate::history::slices::Assembled;
use crate::history::store::{Applied, Backfilled, Change, ChangeKind, Origin, Refusal, Trust};
use crate::history::v2::{self, Answer, ChangeWhat, DenyReason, Dir, Hit, MessageRef, Request};

const DAY: i64 = 24 * 60 * 60 * 1000;

impl Holder {
    fn v2(&mut self, who: u32, request: Request) -> Answer {
        match self.core.fast_serve(who, 1, &request, self.now) {
            FastReply::Answer(answer) => answer,
            FastReply::Search(job) => job.run(),
            FastReply::Deny(why) => Answer::Deny { why },
            FastReply::Refs { more, floor, refs } => Answer::Refs { more, floor, refs },
            FastReply::Messages(messages) => Answer::Msgs { messages },
            other => panic!("unexpected {other:?}"),
        }
    }

    fn search(&mut self, who: u32, channel: u32, query: &str) -> Answer {
        self.v2(
            who,
            Request::Search {
                channel,
                query: query.into(),
                before: None,
                limit: 50,
            },
        )
    }

    fn hits(&mut self, who: u32, channel: u32, query: &str) -> Vec<Hit> {
        match self.search(who, channel, query) {
            Answer::Hits { hits, .. } => hits,
            other => panic!("expected hits, got {other:?}"),
        }
    }

    fn refs_of(&mut self, who: u32, channel: u32) -> Vec<MessageRef> {
        match self.v2(
            who,
            Request::List {
                channel,
                before: i64::MAX,
                after: None,
                limit: 500,
                dir: Dir::Back,
            },
        ) {
            Answer::Refs { refs, .. } => refs,
            other => panic!("expected references, got {other:?}"),
        }
    }

    fn texts(&mut self, who: u32, channel: u32) -> Vec<String> {
        let refs = self.refs_of(who, channel);
        match self.v2(who, Request::Get { channel, refs }) {
            Answer::Msgs { messages } => messages.into_iter().map(|m| m.b).collect(),
            other => panic!("expected messages, got {other:?}"),
        }
    }

    fn changes(&mut self, who: u32, channel: u32, since: Option<(u64, u64)>) -> Answer {
        self.v2(
            who,
            Request::Changes {
                channel,
                since,
                limit: 1000,
            },
        )
    }

    fn notice(&mut self, sender: u32, notice: &Notice) {
        let document = msgedit::encode(notice).expect("fits");
        for packet in msgedit::packets(1, &document) {
            self.core.on_event(
                Event::PluginData(PluginData {
                    sender: Some(sender),
                    data_id: msgedit::DATA_ID.to_owned(),
                    data: Bytes::from(packet),
                }),
                self.now,
            );
        }
    }

    fn hello2(&mut self, who: u32) {
        let hello = serde_json::json!({"app": "mumcord", "v": 1, "features": ["hist2"]});
        self.core.on_event(
            Event::PluginData(PluginData {
                sender: Some(who),
                data_id: crate::peer::wire::HELLO_ID.to_owned(),
                data: Bytes::from(hello.to_string()),
            }),
            self.now,
        );
    }

    /// Sends `request` on the slow carrier and returns the reassembled answer, if any.
    fn slow(&mut self, who: u32, request: &Request) -> Option<Answer> {
        let slicing = crate::history::slices::Slicing {
            version: 2,
            max_document: 64 * 1024,
        };
        for packet in slicing.packets(7, &v2::encode_request(request)) {
            self.core.on_event(
                Event::PluginData(PluginData {
                    sender: Some(who),
                    data_id: "mumcord.history2".to_owned(),
                    data: Bytes::from(packet),
                }),
                self.now,
            );
        }
        for search in self.core.take_searches() {
            let answer = search.job.run();
            self.core.slow_answer(search.requester, search.id, answer);
        }
        let mut assembler = slicing.assembler();
        for _ in 0..1000 {
            self.now += 100;
            for (to, data_id, data) in self.core.take_outgoing(self.now) {
                assert_eq!((to, data_id), (vec![who], "mumcord.history2"));
                let slice = slicing.decode_packet(&data).expect("slice");
                // The bot's own requests for Carol's change list are not the answer.
                if slice.id != 7 {
                    continue;
                }
                if let Assembled::Document(document) = assembler.push(BOT, slice) {
                    return Some(v2::decode_answer(&document).expect("answer").answer);
                }
            }
        }
        None
    }
}

fn deletion(reference: MessageRef, now: i64) -> Notice {
    Notice {
        change: NoticeChange::Delete,
        channel: Some("Lobby".into()),
        message: reference,
        now,
        at: now,
        rev: 1,
        quote_keys: vec![[9; 16]],
    }
}

fn edit(reference: MessageRef, now: i64, body: &str, rev: u32) -> Notice {
    Notice {
        change: NoticeChange::Edit { body: body.into() },
        rev,
        quote_keys: Vec::new(),
        ..deletion(reference, now)
    }
}

/// Lobby: two old zebra messages 20 and 19 days back, one in Raid; then Carol joins Lobby and
/// one more is sent.
fn zebra_holder(config: HistoryConfig) -> Holder {
    let mut bot = Holder::with(config);
    bot.record(START, ALICE, LOBBY, "<p>the <b>zebra</b> crossing</p>");
    bot.record(
        START + DAY,
        ALICE,
        LOBBY,
        "zebra again, say \"a\" OR b* here",
    );
    bot.record(START + DAY + 1_000, ALICE, RAID, "zebra in the raid");
    bot.advance(19 * DAY);
    bot.carol(LOBBY, &[]);
    bot.advance(1_000);
    bot.record(bot.now, ALICE, LOBBY, "zebra after Carol joined");
    bot.advance(1_000);
    bot
}

fn unlimited() -> HistoryConfig {
    let mut cfg = config(&["Lobby", "Raid"], &[]);
    cfg.retention_days = 0;
    cfg
}

fn times(hits: &[Hit]) -> Vec<i64> {
    hits.iter().map(|h| h.m.ts).collect()
}

#[test]
fn search_finds_every_term_newest_first_within_what_the_requester_may_read() {
    let mut bot = zebra_holder(unlimited());
    let hits = bot.hits(CAROL, LOBBY, "ZEBRA");
    assert_eq!(
        times(&hits),
        [START + DAY, START],
        "newest first, nothing after joining"
    );
    assert_eq!(hits[1].s, "the zebra crossing", "plain text, no HTML");
    assert_eq!(hits[1].h.as_deref(), Some(ALICE_CERT));
    assert_eq!(times(&bot.hits(CAROL, LOBBY, "crossing zebra")), [START]);
    assert!(
        bot.hits(CAROL, LOBBY, "ze br").is_empty(),
        "terms under 3 characters"
    );
    // Typed text is never query syntax: `"a"` is searched literally, `OR` and `b*` are too short.
    assert_eq!(times(&bot.hits(CAROL, LOBBY, "\"a\" OR b*")), [START + DAY]);
    // Past the search budget of the fast link (5 at once, one per 2 s).
    bot.now += 20_000;
    assert_eq!(
        bot.search(CAROL, LOBBY, "one two six ten red big old new hot"),
        Answer::Deny {
            why: DenyReason::TooLarge
        }
    );
    // Raid: not readable for Carol, refused like a `list`, nothing about its content.
    assert_eq!(
        bot.search(CAROL, RAID, "zebra"),
        Answer::Deny {
            why: DenyReason::NotAllowed
        }
    );
    // A page further back with `before`.
    let page = bot.v2(
        CAROL,
        Request::Search {
            channel: LOBBY,
            query: "zebra".into(),
            before: Some(START + DAY),
            limit: 1,
        },
    );
    assert_eq!(
        page,
        Answer::Hits {
            more: false,
            hits: vec![hits[1].clone()]
        }
    );
}

#[test]
fn search_stops_at_the_read_back_limit_and_can_be_turned_off() {
    let mut cfg = unlimited();
    cfg.read_back_days = 14;
    let mut bot = zebra_holder(cfg);
    assert!(bot.hits(CAROL, LOBBY, "zebra").is_empty());
    let mut cfg = unlimited();
    cfg.search = false;
    let mut bot = zebra_holder(cfg);
    assert_eq!(
        bot.search(CAROL, LOBBY, "zebra"),
        Answer::Deny {
            why: DenyReason::Unsupported
        }
    );
}

#[test]
fn searches_have_their_own_budget_on_the_fast_link() {
    let mut bot = zebra_holder(unlimited());
    for _ in 0..5 {
        assert!(matches!(
            bot.search(CAROL, LOBBY, "zebra"),
            Answer::Hits { .. }
        ));
    }
    assert_eq!(
        bot.search(CAROL, LOBBY, "zebra"),
        Answer::Deny {
            why: DenyReason::Rate
        }
    );
    bot.now += 2_000;
    assert!(matches!(
        bot.search(CAROL, LOBBY, "zebra"),
        Answer::Hits { .. }
    ));
}

#[test]
fn excerpts_stay_within_300_bytes_around_the_match() {
    let text = format!("{} needle {}", "ä".repeat(400), "b".repeat(400));
    let cut = crate::history::core::excerpt(&text, &["NEEDLE".to_owned()]);
    assert!(cut.len() <= 300 && cut.contains("needle"));
    assert!(cut.starts_with('…') && cut.ends_with('…'));
}

#[test]
fn the_slow_carrier_serves_search_and_hit_context_with_small_limits() {
    let mut bot = zebra_holder(unlimited());
    let search = Request::Search {
        channel: LOBBY,
        query: "zebra".into(),
        before: None,
        limit: 50,
    };
    assert_eq!(
        bot.slow(CAROL, &search),
        None,
        "only from sessions that announced hist2"
    );
    bot.hello2(CAROL);
    let Some(Answer::Hits { hits, .. }) = bot.slow(CAROL, &search) else {
        panic!("hits expected");
    };
    assert_eq!(times(&hits), [START + DAY, START]);
    let page = Request::List {
        channel: LOBBY,
        before: i64::MAX,
        after: None,
        limit: 500,
        dir: Dir::Back,
    };
    assert_eq!(
        bot.slow(CAROL, &page),
        Some(Answer::Deny {
            why: DenyReason::UseV1
        })
    );
    let context = Request::List {
        channel: LOBBY,
        before: START + 1,
        after: None,
        limit: 6,
        dir: Dir::Back,
    };
    let Some(Answer::Refs { refs, .. }) = bot.slow(CAROL, &context) else {
        panic!("references expected");
    };
    let Some(Answer::Msgs { messages }) = bot.slow(
        CAROL,
        &Request::Get {
            channel: LOBBY,
            refs,
        },
    ) else {
        panic!("messages expected");
    };
    assert_eq!(messages.len(), 1);
}

#[test]
fn a_verified_deletion_removes_the_message_everywhere_and_is_logged() {
    let mut bot = zebra_holder(unlimited());
    let refs = bot.refs_of(CAROL, LOBBY);
    let now = bot.now;
    // Someone else's notice for Alice's message changes nothing.
    bot.notice(CAROL, &deletion(refs[0], now));
    assert_eq!(bot.texts(CAROL, LOBBY).len(), 2);
    bot.notice(ALICE, &deletion(refs[0], now));
    assert_eq!(
        bot.texts(CAROL, LOBBY),
        ["zebra again, say \"a\" OR b* here"]
    );
    assert_eq!(
        times(&bot.hits(CAROL, LOBBY, "crossing")),
        Vec::<i64>::new()
    );
    let store = bot.core.store();
    let v1 = store
        .messages_between("Lobby", 0, i64::MAX, 500)
        .expect("v1");
    assert!(v1.iter().all(|m| !m.body.contains("crossing")), "nor on v1");
    let marker: (i64, Option<Vec<u8>>) = store
        .conn()
        .query_row("SELECT sent_at, quote_keys FROM tombstone", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .expect("one marker");
    assert_eq!(marker, (START, Some(vec![9; 16])));
    let Answer::Changes {
        epoch,
        next,
        reset,
        records,
        ..
    } = bot.changes(CAROL, LOBBY, None)
    else {
        panic!("changes expected");
    };
    assert!(!reset);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].what, ChangeWhat::Delete);
    assert_eq!(
        (records[0].m, records[0].by.as_str()),
        (refs[0], ALICE_CERT)
    );
    assert_eq!(records[0].qk, vec![[9; 16]]);
    assert_eq!(next, records[0].q + 1);
    // The same cursor again: nothing new. An unknown epoch: everything, with `reset`.
    let Answer::Changes { records, .. } = bot.changes(CAROL, LOBBY, Some((epoch, next))) else {
        panic!("changes expected");
    };
    assert!(records.is_empty());
    let Answer::Changes { records, reset, .. } = bot.changes(CAROL, LOBBY, Some((epoch ^ 1, next)))
    else {
        panic!("changes expected");
    };
    assert!(reset && records.len() == 1);
    // Raid is not readable for Carol.
    assert_eq!(
        bot.changes(CAROL, RAID, None),
        Answer::Deny {
            why: DenyReason::NotAllowed
        }
    );
}

#[test]
fn a_verified_edit_is_served_with_its_new_text_and_the_original_key() {
    let mut bot = Holder::with(unlimited());
    bot.record(START, ALICE, LOBBY, "teh typo");
    bot.advance(60_000);
    bot.carol(LOBBY, &[]);
    bot.advance(1_000);
    let original = bot.refs_of(CAROL, LOBBY)[0];
    let now = bot.now;
    bot.notice(ALICE, &edit(original, now, "the fix", 1));
    let refs = bot.refs_of(CAROL, LOBBY);
    let Answer::Msgs { messages } = bot.v2(
        CAROL,
        Request::Get {
            channel: LOBBY,
            refs,
        },
    ) else {
        panic!("messages expected");
    };
    assert_eq!(messages[0].b, "the fix");
    let edited = messages[0].edited.expect("edited");
    assert_eq!((edited.k, edited.rev), (original.k, 1));
    assert!(
        bot.hits(CAROL, LOBBY, "typo").is_empty(),
        "no earlier version is found"
    );
    assert_eq!(bot.hits(CAROL, LOBBY, "fix").len(), 1);
    // A revision that is not newer, and an edit after 24 hours, are refused.
    bot.notice(ALICE, &edit(original, now, "older", 1));
    bot.advance(DAY + 10 * 60_000);
    let now = bot.now;
    bot.notice(ALICE, &edit(original, now, "too late", 2));
    assert_eq!(bot.texts(CAROL, LOBBY), ["the fix"]);
    // The log holds the newest edit only.
    let Answer::Changes { records, .. } = bot.changes(CAROL, LOBBY, None) else {
        panic!("changes expected");
    };
    assert_eq!(records.len(), 1);
    assert_eq!(
        (records[0].what.clone(), records[0].m, records[0].rev),
        (
            ChangeWhat::Edit {
                body: Some("the fix".into())
            },
            original,
            1
        )
    );
}

/// Carol as the holder of a change list.
fn carols_history() -> Origin {
    Origin {
        name: "Carol".into(),
        cert: "fedcba9876543210fedcba9876543210fedcba98".into(),
    }
}

fn change(key: [u8; 16], sent_at: i64, kind: ChangeKind) -> Change {
    Change {
        channel: "Lobby".into(),
        key,
        sent_at,
        at: sent_at + 1,
        by: ALICE_CERT.into(),
        rev: 1,
        quote_keys: Vec::new(),
        kind,
    }
}

#[test]
fn edit_records_beyond_the_read_back_limit_go_without_their_body() {
    let mut cfg = unlimited();
    cfg.read_back_days = 14;
    let mut bot = Holder::with(cfg);
    bot.advance(30 * DAY);
    bot.carol(LOBBY, &[]);
    bot.advance(1_000);
    let now = bot.now;
    let store = bot.core.store();
    let old = change([1; 16], now - 20 * DAY, ChangeKind::Delete);
    assert_eq!(
        store.apply_change(&old, Trust::Author, now).expect("apply"),
        Applied::NotHeld
    );
    let late = change([2; 16], now - 20 * DAY, ChangeKind::Edit("x".into()));
    assert_eq!(
        store
            .apply_change(&late, Trust::Author, now)
            .expect("apply"),
        Applied::Refused(Refusal::TooOld)
    );
    let recent = change([3; 16], now - 500, ChangeKind::Edit("new".into()));
    store
        .apply_change(&recent, Trust::Author, now)
        .expect("apply");
    let Answer::Changes { records, .. } = bot.changes(CAROL, LOBBY, None) else {
        panic!("changes expected");
    };
    // The deletion is listed beyond the limit; the recent edit is of a message from after Carol
    // joined, which she may not read from the bot.
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].what, ChangeWhat::Delete);
    assert_eq!(records[1].what, ChangeWhat::Edit { body: None });
}

#[test]
fn sequence_numbers_are_never_reused_after_pruning() {
    let bot = Holder::with(config(&["Lobby"], &[]));
    let store = bot.core.store();
    let now = START + 200 * DAY;
    store
        .apply_change(
            &change([1; 16], START, ChangeKind::Delete),
            Trust::Author,
            START,
        )
        .expect("apply");
    let first = store.changes_from("Lobby", 1, 10, true).expect("log").0[0].seq;
    assert!(store.prune_changes(now, Some(now), now).expect("prune") > 0);
    assert!(
        store
            .changes_from("Lobby", 1, 10, true)
            .expect("log")
            .0
            .is_empty()
    );
    let epoch = store.epoch().expect("epoch");
    store
        .apply_change(
            &change([2; 16], now, ChangeKind::Delete),
            Trust::Author,
            now,
        )
        .expect("apply");
    let (log, _) = store.changes_from("Lobby", 1, 10, true).expect("log");
    assert!(log[0].seq > first);
    assert_eq!(
        store.epoch().expect("epoch"),
        epoch,
        "pruning keeps the epoch"
    );
}

#[test]
fn a_second_hand_deletion_hides_at_once_and_is_erased_on_confirmation_or_in_time() {
    let mut bot = zebra_holder(unlimited());
    let refs = bot.refs_of(CAROL, LOBBY);
    let now = bot.now;
    let store = bot.core.store();
    let holder = carols_history();
    let hearsay = Change {
        sent_at: refs[0].ts,
        ..change(refs[0].k, 0, ChangeKind::Delete)
    };
    assert_eq!(
        store
            .apply_change(&hearsay, Trust::SecondHand(&holder), now)
            .expect("apply"),
        Applied::Hidden
    );
    let edit = Change {
        kind: ChangeKind::Edit("forged".into()),
        ..hearsay.clone()
    };
    assert_eq!(
        store
            .apply_change(&edit, Trust::SecondHand(&holder), now)
            .expect("apply"),
        Applied::Refused(Refusal::Deleted)
    );
    let hidden = |bot: &Holder| -> i64 {
        bot.core
            .store()
            .conn()
            .query_row("SELECT COUNT(*) FROM hidden_message", [], |row| row.get(0))
            .expect("count")
    };
    assert_eq!(hidden(&bot), 1);
    assert_eq!(bot.refs_of(CAROL, LOBBY).len(), 1, "no longer served");
    assert!(bot.hits(CAROL, LOBBY, "crossing").is_empty());
    let Answer::Changes { records, .. } = bot.changes(CAROL, LOBBY, None) else {
        panic!("changes expected");
    };
    assert!(
        records.is_empty(),
        "second-hand changes are never passed on"
    );
    // The author confirms: the hidden text goes.
    bot.notice(ALICE, &deletion(refs[0], now));
    assert_eq!(hidden(&bot), 0);
    // Without confirmation the text goes after `unconfirmed_deletion_days`.
    let store = bot.core.store();
    let other = Change {
        sent_at: refs[1].ts,
        ..change(refs[1].k, 0, ChangeKind::Delete)
    };
    store
        .apply_change(&other, Trust::SecondHand(&holder), now)
        .expect("apply");
    assert_eq!(hidden(&bot), 1);
    bot.core.prune(now + 31 * DAY);
    assert_eq!(hidden(&bot), 0);
}

#[test]
fn backfill_never_brings_back_a_deleted_message_and_stores_originals_edited() {
    let bot = Holder::with(unlimited());
    let store = bot.core.store();
    let origin = Origin {
        name: "Dave".into(),
        cert: "dd".repeat(20),
    };
    let record = |body: &str, sent_at: i64| Record {
        channel: "Lobby".into(),
        sender_name: "Alice".into(),
        sender_cert: Some(ALICE_CERT.into()),
        sent_at,
        body: body.into(),
    };
    let key = |r: &Record| {
        crate::history::hash::ref_key(&crate::history::hash::Content {
            channel: &r.channel,
            sender_name: &r.sender_name,
            sender_cert_hash: r.sender_cert.as_deref(),
            sent_at: r.sent_at,
            body: &r.body,
        })
    };
    let now = START + 60_000;
    let gone = record("gone", START);
    store
        .apply_change(
            &change(key(&gone), START, ChangeKind::Delete),
            Trust::Author,
            now,
        )
        .expect("apply");
    let near = Record {
        sent_at: START + 4_000,
        ..gone.clone()
    };
    assert_eq!(
        store
            .insert_backfilled(&near, &origin, now)
            .expect("insert"),
        Backfilled::Deleted
    );
    let original = record("teh", START + 10_000);
    store
        .apply_change(
            &change(
                key(&original),
                original.sent_at,
                ChangeKind::Edit("the".into()),
            ),
            Trust::Author,
            now,
        )
        .expect("apply");
    assert_eq!(
        store
            .insert_backfilled(&original, &origin, now)
            .expect("insert"),
        Backfilled::Stored
    );
    let stored = store
        .messages_between("Lobby", 0, i64::MAX, 10)
        .expect("read");
    assert_eq!(
        stored.iter().map(|r| r.body.as_str()).collect::<Vec<_>>(),
        ["the"]
    );
    // The original again, from another holder: its edited copy is here already.
    assert_eq!(
        store
            .insert_backfilled(&original, &origin, now)
            .expect("insert"),
        Backfilled::Duplicate
    );
}

/// Alice's Lobby message as a backfilled or recorded row, and its reference key.
fn alices(body: &str, sent_at: i64) -> (Record, [u8; 16]) {
    let record = Record {
        channel: "Lobby".into(),
        sender_name: "Alice".into(),
        sender_cert: Some(ALICE_CERT.into()),
        sent_at,
        body: body.into(),
    };
    let key = crate::history::hash::ref_key(&crate::history::hash::Content {
        channel: &record.channel,
        sender_name: &record.sender_name,
        sender_cert_hash: record.sender_cert.as_deref(),
        sent_at,
        body,
    });
    (record, key)
}

#[test]
fn an_authors_deletion_and_edit_are_logged_once() {
    let bot = Holder::with(unlimited());
    let store = bot.core.store();
    let now = START + 60_000;
    let gone = change([1; 16], START, ChangeKind::Delete);
    assert_eq!(
        store
            .apply_change(&gone, Trust::Author, now)
            .expect("apply"),
        Applied::NotHeld
    );
    // The same notice again, or the author's own record of it read later.
    assert_eq!(
        store
            .apply_change(&gone, Trust::Author, now)
            .expect("apply"),
        Applied::Refused(Refusal::Deleted)
    );
    let fixed = change([2; 16], START, ChangeKind::Edit("fix".into()));
    store
        .apply_change(&fixed, Trust::Author, now)
        .expect("apply");
    assert_eq!(
        store
            .apply_change(&fixed, Trust::Author, now)
            .expect("apply"),
        Applied::Refused(Refusal::StaleRevision)
    );
    let (log, _) = store.changes_from("Lobby", 1, 10, true).expect("log");
    assert_eq!(log.len(), 2, "one record per change");
}

#[test]
fn an_edit_never_adds_or_removes_an_image_or_a_full_size_picture() {
    let mut bot = Holder::with(unlimited());
    let body = "look <a data-mumcord-full=\"1\">here</a>";
    bot.record(START, ALICE, LOBBY, body);
    let (_, key) = alices(body, START);
    let store = bot.core.store();
    let now = START + 1_000;
    for new in [
        "look here",
        "look <a data-mumcord-full=\"1\">here</a> <img src=\"https://example.invalid/a.png\">",
    ] {
        assert_eq!(
            store
                .apply_change(
                    &change(key, START, ChangeKind::Edit(new.into())),
                    Trust::Author,
                    now
                )
                .expect("apply"),
            Applied::Refused(Refusal::Body),
            "{new}"
        );
    }
    assert_eq!(
        store
            .apply_change(
                &change(
                    key,
                    START,
                    ChangeKind::Edit("see <a data-mumcord-full=\"1\">there</a>".into())
                ),
                Trust::Author,
                now
            )
            .expect("apply"),
        Applied::Done
    );
}

#[test]
fn a_passed_on_edit_replaces_only_a_backfilled_copy() {
    let mut bot = Holder::with(unlimited());
    bot.record(START, ALICE, LOBBY, "live text");
    let (_, live_key) = alices("live text", START);
    let (copy, copy_key) = alices("teh copy", START + 10_000);
    let dave = Origin {
        name: "Dave".into(),
        cert: "dd".repeat(20),
    };
    let store = bot.core.store();
    store
        .insert_backfilled(&copy, &dave, START + 20_000)
        .expect("insert");
    let carol = carols_history();
    // Made within 24 hours of sending, read two days later.
    let late = START + 2 * DAY;
    let edit = |key, sent_at, body: &str| Change {
        at: sent_at + 60_000,
        ..change(key, sent_at, ChangeKind::Edit(body.into()))
    };
    assert_eq!(
        store
            .apply_change(
                &edit(live_key, START, "forged"),
                Trust::SecondHand(&carol),
                late
            )
            .expect("apply"),
        Applied::Refused(Refusal::SecondHand),
        "never new words on a message recorded live"
    );
    assert_eq!(
        store
            .apply_change(
                &edit(copy_key, copy.sent_at, "the copy"),
                Trust::SecondHand(&carol),
                late
            )
            .expect("apply"),
        Applied::Done,
        "hearsay replaces hearsay"
    );
    assert_eq!(
        store
            .apply_change(
                &edit([7; 16], START, "nothing here"),
                Trust::SecondHand(&carol),
                late
            )
            .expect("apply"),
        Applied::NotHeld
    );
    let bodies: Vec<String> = store
        .messages_between("Lobby", 0, i64::MAX, 10)
        .expect("read")
        .into_iter()
        .map(|r| r.body)
        .collect();
    assert_eq!(bodies, ["live text", "the copy"]);
    let origin: String = store
        .conn()
        .query_row(
            "SELECT origin_name FROM message WHERE body = 'the copy'",
            [],
            |row| row.get(0),
        )
        .expect("origin");
    assert_eq!(origin, "Carol", "the copy now comes from Carol's history");
    let (log, _) = store.changes_from("Lobby", 1, 10, true).expect("log");
    assert!(log.is_empty(), "second-hand changes are never logged");
}

#[test]
fn cursors_of_other_holders_are_kept_per_channel_and_forgotten_unused() {
    let bot = Holder::with(unlimited());
    let store = bot.core.store();
    assert_eq!(store.holder_cursor("aa", "Lobby").expect("read"), None);
    store
        .set_holder_cursor("aa", "Lobby", (u64::MAX, 7), START)
        .expect("write");
    store
        .set_holder_cursor("aa", "Lobby", (u64::MAX, 9), START)
        .expect("write");
    assert_eq!(
        store.holder_cursor("aa", "Lobby").expect("read"),
        Some((u64::MAX, 9))
    );
    assert_eq!(store.holder_cursor("aa", "Raid").expect("read"), None);
    store
        .prune_changes(START + 91 * DAY, None, START)
        .expect("prune");
    assert_eq!(store.holder_cursor("aa", "Lobby").expect("read"), None);
}

#[test]
fn the_core_only_prepares_a_search_and_runs_none_itself() {
    let mut bot = zebra_holder(unlimited());
    let search = Request::Search {
        channel: LOBBY,
        query: "zebra".into(),
        before: None,
        limit: 50,
    };
    assert!(matches!(
        bot.core.fast_serve(CAROL, 1, &search, bot.now),
        FastReply::Search(_)
    ));
    bot.hello2(CAROL);
    let slicing = crate::history::slices::Slicing {
        version: 2,
        max_document: 64 * 1024,
    };
    for packet in slicing.packets(3, &v2::encode_request(&search)) {
        bot.core.on_event(
            Event::PluginData(PluginData {
                sender: Some(CAROL),
                data_id: "mumcord.history2".to_owned(),
                data: Bytes::from(packet),
            }),
            bot.now,
        );
    }
    let searches = bot.core.take_searches();
    assert_eq!(searches.len(), 1);
    assert_eq!((searches[0].requester, searches[0].id), (CAROL, 3));
    // Meanwhile the core records and answers as usual.
    let now = bot.now;
    bot.record(now, ALICE, LOBBY, "recorded during the search");
    assert_eq!(bot.refs_of(CAROL, LOBBY).len(), 2);
}
