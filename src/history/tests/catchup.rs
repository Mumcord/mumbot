//! Catching up after downtime (Mumcord spec 21 MB-21.8): the bot reads the change lists of the
//! Mumcord clients on the slow carrier and carries out only what their authors confirm.

use super::*;
use crate::history::core::{CHANGES_EVERY_MS, MAX_CHANGE_PAGES, OWN_ID_BIT};
use crate::history::hash::ref_key;
use crate::history::slices::{Assembled, Slicing};
use crate::history::v2::{self, Answer, ChangeRecord, ChangeWhat, DenyReason, MessageRef, Request};

const SLOW: Slicing = Slicing {
    version: 2,
    max_document: 64 * 1024,
};
const DAY: i64 = 24 * 60 * 60 * 1000;

impl Holder {
    fn hello_from(&mut self, who: u32) {
        let hello = serde_json::json!({"app": "mumcord", "v": 1, "features": ["hist2", "msgedit"]});
        self.core.on_event(
            Event::PluginData(PluginData {
                sender: Some(who),
                data_id: crate::peer::wire::HELLO_ID.to_owned(),
                data: Bytes::from(hello.to_string()),
            }),
            self.now,
        );
    }

    /// The requests the bot sends on the slow carrier within 2 s: receiver, id, request.
    fn slow_requests(&mut self) -> Vec<(u32, u32, Request)> {
        let mut assembler = SLOW.assembler();
        let mut requests = Vec::new();
        for _ in 0..20 {
            self.now += 100;
            self.core.tick(self.now);
            for (to, data_id, data) in self.core.take_outgoing(self.now) {
                if data_id != "mumcord.history2" {
                    continue;
                }
                let [to] = to[..] else {
                    panic!("one receiver per request");
                };
                let slice = SLOW.decode_packet(&data).expect("slice");
                let id = slice.id;
                if let Assembled::Document(document) = assembler.push(to, slice) {
                    requests.push((to, id, v2::decode_request(&document).expect("request")));
                }
            }
        }
        requests
    }

    /// The one request the bot sends, to `to`; returns its id and request.
    fn one_request(&mut self, to: u32) -> (u32, Request) {
        let mut requests = self.slow_requests();
        assert_eq!(requests.len(), 1, "{requests:?}");
        let (receiver, id, request) = requests.remove(0);
        assert_eq!(receiver, to);
        assert_ne!(
            id & OWN_ID_BIT,
            0,
            "never one of a Mumcord client's own ids"
        );
        (id, request)
    }

    fn answer_from(&mut self, holder: u32, id: u32, answer: &Answer) {
        for packet in SLOW.packets(id, &v2::encode_answer(answer, true)) {
            self.core.on_event(
                Event::PluginData(PluginData {
                    sender: Some(holder),
                    data_id: "mumcord.history2".to_owned(),
                    data: Bytes::from(packet),
                }),
                self.now,
            );
        }
    }

    fn bodies(&self) -> Vec<String> {
        self.core
            .store()
            .messages_between("Lobby", 0, i64::MAX, 100)
            .expect("read")
            .into_iter()
            .map(|r| r.body)
            .collect()
    }

    fn hidden(&self) -> i64 {
        self.core
            .store()
            .conn()
            .query_row("SELECT COUNT(*) FROM hidden_message", [], |row| row.get(0))
            .expect("count")
    }

    fn own_log(&self) -> Vec<String> {
        let (log, _) = self
            .core
            .store()
            .changes_from("Lobby", 1, 100, true)
            .expect("log");
        log.into_iter().map(|r| r.by).collect()
    }
}

fn lobby_changes(since: Option<(u64, u64)>) -> Request {
    Request::Changes {
        channel: LOBBY,
        since,
        limit: 100,
    }
}

/// Alice's Lobby message as a change record names it.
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

fn record(q: u64, what: ChangeWhat, m: MessageRef, at: i64) -> ChangeRecord {
    ChangeRecord {
        q,
        what,
        m,
        at,
        by: ALICE_CERT.into(),
        rev: 1,
        qk: Vec::new(),
    }
}

fn list(epoch: u64, next: u64, more: bool, records: Vec<ChangeRecord>) -> Answer {
    Answer::Changes {
        epoch,
        next,
        more,
        reset: false,
        records,
    }
}

fn edit(body: &str) -> ChangeWhat {
    ChangeWhat::Edit {
        body: Some(body.into()),
    }
}

/// Alice's two Lobby messages recorded live; a minute later Carol (with a certificate) is in
/// Lobby too.
fn after_downtime() -> Holder {
    let mut bot = Holder::with(config(&["Lobby", "Raid"], &[]));
    bot.record(START, ALICE, LOBBY, "secret");
    bot.record(START + 1_000, ALICE, LOBBY, "teh typo");
    bot.advance(60_000);
    bot.carol(LOBBY, &[]);
    bot
}

#[test]
fn passed_on_changes_only_hide_and_the_author_confirms_them() {
    let mut bot = after_downtime();
    bot.hello_from(CAROL);
    let (id, request) = bot.one_request(CAROL);
    assert_eq!(request, lobby_changes(None));
    // Carol passes on a deletion and an edit of Alice's messages: second-hand.
    let secret = alices("secret", START);
    let typo = alices("teh typo", START + 1_000);
    bot.answer_from(
        CAROL,
        id,
        &list(
            77,
            3,
            false,
            vec![
                record(1, ChangeWhat::Delete, secret, START + 5_000),
                record(2, edit("forged"), typo, START + 6_000),
            ],
        ),
    );
    assert_eq!(
        bot.bodies(),
        ["teh typo"],
        "hidden at once, and a live text keeps its words"
    );
    assert_eq!(bot.hidden(), 1);
    assert!(bot.own_log().is_empty(), "hearsay is never passed on");
    assert_eq!(
        bot.core
            .store()
            .holder_cursor(CAROL_CERT, "Lobby")
            .expect("cursor"),
        Some((77, 3))
    );
    // Alice's own list confirms the deletion: the hidden text goes, and now the bot logs it.
    bot.hello_from(ALICE);
    let (id, request) = bot.one_request(ALICE);
    assert_eq!(request, lobby_changes(None));
    bot.answer_from(
        ALICE,
        id,
        &list(
            5,
            2,
            false,
            vec![record(1, ChangeWhat::Delete, secret, START + 5_000)],
        ),
    );
    assert_eq!(bot.hidden(), 0);
    assert_eq!(bot.own_log(), [ALICE_CERT]);
    // Asked again only after 10 minutes, then from the cursor.
    bot.hello_from(CAROL);
    assert!(bot.slow_requests().is_empty());
    bot.advance(CHANGES_EVERY_MS);
    bot.hello_from(CAROL);
    assert_eq!(bot.one_request(CAROL).1, lobby_changes(Some((77, 3))));
}

#[test]
fn an_author_present_is_asked_again_at_once_when_a_deletion_was_passed_on() {
    let mut bot = after_downtime();
    bot.hello_from(ALICE);
    let (id, _) = bot.one_request(ALICE);
    bot.answer_from(ALICE, id, &list(5, 1, false, Vec::new()));
    bot.hello_from(CAROL);
    let (id, _) = bot.one_request(CAROL);
    let secret = alices("secret", START);
    bot.answer_from(
        CAROL,
        id,
        &list(
            77,
            2,
            false,
            vec![record(1, ChangeWhat::Delete, secret, START + 5_000)],
        ),
    );
    assert_eq!(bot.hidden(), 1);
    // Within the 10 minutes, but the hidden message needs its author's word.
    let (id, request) = bot.one_request(ALICE);
    assert_eq!(request, lobby_changes(Some((5, 1))));
    bot.answer_from(
        ALICE,
        id,
        &list(
            5,
            2,
            false,
            vec![record(1, ChangeWhat::Delete, secret, START + 5_000)],
        ),
    );
    assert_eq!(bot.hidden(), 0);
    assert_eq!(bot.bodies(), ["teh typo"]);
}

#[test]
fn an_edit_the_author_made_in_time_counts_however_late_it_is_read() {
    let mut bot = after_downtime();
    bot.advance(2 * DAY);
    bot.hello_from(ALICE);
    let (id, _) = bot.one_request(ALICE);
    let typo = alices("teh typo", START + 1_000);
    let mut late = record(2, edit("the typo"), typo, START + DAY + 10 * 60_000);
    late.rev = 2;
    bot.answer_from(
        ALICE,
        id,
        &list(
            5,
            3,
            false,
            vec![record(1, edit("the typo"), typo, START + 60_000), late],
        ),
    );
    assert_eq!(bot.bodies(), ["secret", "the typo"]);
    assert_eq!(
        bot.own_log(),
        [ALICE_CERT],
        "the edit made too late is refused"
    );
}

#[test]
fn a_long_list_is_read_page_by_page_and_a_busy_holder_is_asked_again() {
    let mut bot = after_downtime();
    bot.hello_from(CAROL);
    for page in 0..u64::from(MAX_CHANGE_PAGES) {
        let (id, request) = bot.one_request(CAROL);
        let since = (page > 0).then_some((9, page));
        assert_eq!(request, lobby_changes(since));
        bot.answer_from(CAROL, id, &list(9, page + 1, true, Vec::new()));
    }
    assert!(
        bot.slow_requests().is_empty(),
        "the rest waits for the next ask"
    );
    bot.advance(CHANGES_EVERY_MS);
    bot.hello_from(CAROL);
    let (id, _) = bot.one_request(CAROL);
    bot.answer_from(
        CAROL,
        id,
        &Answer::Deny {
            why: DenyReason::Rate,
        },
    );
    assert!(bot.slow_requests().is_empty());
    bot.advance(30_000);
    let (_, request) = bot.one_request(CAROL);
    assert_eq!(request, lobby_changes(Some((9, 10))));
}

#[test]
fn only_people_with_a_certificate_and_hist2_are_asked_and_answers_are_checked() {
    let mut bot = after_downtime();
    // Carol is in Lobby but said no hello with `hist2`.
    assert!(bot.slow_requests().is_empty());
    // A guest without a certificate.
    bot.join(GUEST, "Guest", LOBBY, &[]);
    bot.hello_from(GUEST);
    assert!(bot.slow_requests().is_empty());
    // An answer nobody asked for is a request, not a change list.
    bot.answer_from(
        CAROL,
        99,
        &list(
            1,
            2,
            false,
            vec![record(
                1,
                ChangeWhat::Delete,
                alices("secret", START),
                START,
            )],
        ),
    );
    bot.slow_requests();
    assert_eq!(bot.bodies(), ["secret", "teh typo"]);
}

#[test]
fn when_the_bot_starts_receiving_a_channel_the_people_there_are_asked() {
    let mut bot = Holder::with(config(&["Lobby", "Raid", "AFK"], &[]));
    bot.carol(AFK, &[]);
    bot.hello_from(CAROL);
    assert!(
        bot.slow_requests().is_empty(),
        "the bot does not receive AFK"
    );
    bot.core.on_event(
        Event::UserUpdated(UserChange {
            user: user(BOT, "History", LOBBY, &[RAID, AFK]),
            joined: false,
            moved_from: None,
            actor: None,
            echoed_rights: 0,
        }),
        bot.now,
    );
    let (_, request) = bot.one_request(CAROL);
    assert_eq!(
        request,
        Request::Changes {
            channel: AFK,
            since: None,
            limit: 100,
        }
    );
}
