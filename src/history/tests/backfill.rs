//! The requester side (spec 06, AC-6.8): the bot's core after downtime against a second core
//! that answers as the holder, and against scripted holders for what an honest one never sends.

use super::*;
use crate::history::core::{
    RETRY_PLAN_MS, ROUND_SPACING_MS, SKEW_MS, acceptable, is_due, open_gap,
};
use crate::history::store::{Gap, Origin};

const HOUR: i64 = 60 * 60 * 1000;
const DAY: i64 = 24 * HOUR;
/// The bot was last known live here ...
const LEFT: i64 = START + 60_000;
/// ... and receives its channels again here.
const BACK: i64 = START + HOUR;
const GAP_FROM: i64 = LEFT - SKEW_MS;

/// The server as `own` sees it; the bot and Alice have certificates.
fn state_of(own: u32) -> ServerState {
    let mut state = state();
    state.session = Some(own);
    if let Some(bot) = state.users.get_mut(&BOT) {
        bot.cert_hash = Some(BOT_CERT.to_owned());
    }
    state
}

fn plugin_data(sender: u32, data: &[u8]) -> Event {
    Event::PluginData(PluginData {
        sender: Some(sender),
        data_id: DATA_ID.to_owned(),
        data: Bytes::copy_from_slice(data),
    })
}

fn bodies(core: &Core, channel: &str) -> Vec<String> {
    core.store()
        .messages_between(channel, 0, i64::MAX, 10_000)
        .expect("rows")
        .into_iter()
        .map(|r| r.body)
        .collect()
}

fn gap_of(core: &Core, channel: &str) -> Option<Gap> {
    core.store()
        .channel_state(channel)
        .expect("state")
        .and_then(|(_, gap)| gap)
}

/// The bot and a second history bot ("Alice", in Lobby) that answers as the holder.
struct Pair {
    bot: Core,
    holder: Core,
    now: i64,
    /// How far the holder's clock is ahead of the bot's (negative: behind).
    holder_clock: i64,
    /// When the bot asked who has messages, and for which channel and range.
    areqs: Vec<(i64, u32, i64, i64)>,
}

impl Pair {
    /// Both are online from `START`.
    fn new(cfg: HistoryConfig) -> Self {
        Self::with_holder_clock(cfg, 0)
    }

    /// Like [`Pair::new`], with the holder's clock off by `holder_clock`.
    fn with_holder_clock(cfg: HistoryConfig, holder_clock: i64) -> Self {
        let mut bot = Core::new(cfg, Vec::new(), Store::in_memory().expect("store"), START);
        bot.resync(&state_of(BOT), START);
        let mut holder = Core::new(
            config(&["Lobby", "Raid"], &[]),
            Vec::new(),
            Store::in_memory().expect("store"),
            START + holder_clock,
        );
        holder.resync(&state_of(ALICE), START + holder_clock);
        Self {
            bot,
            holder,
            now: START,
            holder_clock,
            areqs: Vec::new(),
        }
    }

    fn bot_records(&mut self, at: i64, body: &str) {
        let message = text(ALICE, to_channels(&[LOBBY]), body);
        assert_eq!(self.bot.record(&message, &state_of(BOT), at), 1);
    }

    fn holder_records(&mut self, at: i64, body: &str) {
        let message = text(ALICE, to_channels(&[LOBBY]), body);
        assert_eq!(self.holder.record(&message, &state_of(ALICE), at), 1);
    }

    /// The server last answered the bot at `at`; then the connection ended.
    fn bot_leaves(&mut self, at: i64) {
        self.bot.alive(at);
        self.bot
            .on_event(Event::Disconnected(DisconnectReason::Requested), at);
        self.holder.on_event(
            Event::UserRemoved {
                user: state_of(ALICE).users[&BOT].clone(),
                actor: None,
                reason: None,
                ban: false,
            },
            at + self.holder_clock,
        );
    }

    fn bot_returns(&mut self, at: i64) {
        self.now = at;
        self.bot.resync(&state_of(BOT), at);
        self.holder.on_event(
            Event::UserUpdated(UserChange {
                user: state_of(ALICE).users[&BOT].clone(),
                joined: true,
                moved_from: None,
                actor: None,
                echoed_rights: 0,
            }),
            at + self.holder_clock,
        );
    }

    /// Lets `ms` pass in ticks of 100 ms and carries the packets between the two; returns
    /// what the bot sent.
    fn run(&mut self, ms: i64) -> Vec<(Vec<u32>, Packet)> {
        let mut sent = Vec::new();
        for _ in 0..ms / 100 {
            self.now += 100;
            let holder_now = self.now + self.holder_clock;
            self.bot.tick(self.now);
            self.holder.tick(holder_now);
            for (to, _, data) in self.bot.take_outgoing(self.now) {
                assert!(data.len() <= mumble_client_protocol::PLUGIN_DATA_MAX);
                let packet = wire::decode(&data).expect("valid packet");
                if let Packet::AvailabilityRequest {
                    channel, from, to, ..
                } = packet
                {
                    self.areqs.push((self.now, channel, from, to));
                }
                if to.contains(&ALICE) {
                    self.holder.on_event(plugin_data(BOT, &data), holder_now);
                }
                sent.push((to, packet));
            }
            for (to, _, data) in self.holder.take_outgoing(holder_now) {
                if to.contains(&BOT) {
                    self.bot.on_event(plugin_data(ALICE, &data), self.now);
                }
            }
        }
        sent
    }
}

#[test]
fn the_gap_starts_at_the_stored_live_time_and_is_clamped_to_the_retention() {
    let now = START;
    let week = 7 * DAY;
    assert_eq!(
        open_gap(now - HOUR, None, week, now),
        Some(Gap {
            from: now - HOUR - SKEW_MS,
            to: now,
            attempts: 0
        })
    );
    // Never further back than the retention, and never further than holders answer for.
    assert_eq!(
        open_gap(now - 3 * DAY, None, DAY, now).map(|g| g.from),
        Some(now - DAY)
    );
    assert_eq!(
        open_gap(now - 30 * DAY, None, 30 * DAY, now).map(|g| g.from),
        Some(now - MAX_AGE_MS)
    );
    // A gap that was still open keeps its start and begins its retries again.
    let open = Gap {
        from: now - 2 * HOUR,
        to: now - HOUR,
        attempts: 3,
    };
    assert_eq!(
        open_gap(now - 600_000, Some(open), week, now),
        Some(Gap {
            from: now - 2 * HOUR,
            to: now,
            attempts: 0
        })
    );
    // A clock that went backwards leaves nothing to ask for.
    assert_eq!(open_gap(now + HOUR, None, week, now), None);
}

#[test]
fn an_open_gap_is_due_along_the_retry_plan() {
    assert_eq!(
        RETRY_PLAN_MS,
        [10_000, 600_000, HOUR, 6 * HOUR, 24 * HOUR],
        "10 s after the return, then 10 min, 1 h, 6 h and 24 h"
    );
    for (attempts, after) in (0..).zip(RETRY_PLAN_MS) {
        let gap = Gap {
            from: START,
            to: BACK,
            attempts,
        };
        assert!(!is_due(&gap, BACK + after - 1), "attempt {attempts}");
        assert!(is_due(&gap, BACK + after), "attempt {attempts}");
    }
    let used_up = Gap {
        from: START,
        to: BACK,
        attempts: 5,
    };
    assert!(!is_due(&used_up, BACK + 30 * DAY));
}

#[test]
fn nobody_answering_leaves_the_gap_open_for_the_retries_then_closes_it() {
    let mut pair = Pair::new(config(&["Lobby", "Raid"], &[]));
    pair.bot_leaves(LEFT);
    pair.bot_returns(BACK);
    assert_eq!(
        gap_of(&pair.bot, "Lobby"),
        Some(Gap {
            from: GAP_FROM,
            to: BACK,
            attempts: 0
        })
    );
    let sent = pair.run(25 * HOUR);
    // One packet to everyone else per channel and attempt, and nothing else.
    assert_eq!(sent.len(), 10);
    assert!(sent.iter().all(|(to, _)| to == &[ALICE, GUEST]));
    let times = |channel: u32| -> Vec<i64> {
        pair.areqs
            .iter()
            .filter(|a| a.1 == channel)
            .map(|a| a.0 - BACK)
            .collect()
    };
    assert_eq!(times(LOBBY), RETRY_PLAN_MS);
    // One channel after the other, a round at most every 20 seconds.
    assert_eq!(times(RAID), RETRY_PLAN_MS.map(|t| t + ROUND_SPACING_MS));
    assert!(
        pair.areqs
            .iter()
            .all(|&(_, _, from, to)| (from, to) == (GAP_FROM, BACK))
    );
    assert_eq!(
        gap_of(&pair.bot, "Lobby"),
        None,
        "closed after the last retry"
    );
    assert_eq!(gap_of(&pair.bot, "Raid"), None);
    assert!(bodies(&pair.bot, "Lobby").is_empty());
}

#[test]
fn a_gap_is_filled_from_a_holder_with_send_times_and_origin_and_never_twice() {
    let mut pair = Pair::new(config(&["Lobby", "Raid"], &[]));
    pair.bot_records(START + 1_000, "one");
    pair.holder_records(START + 1_040, "one");
    pair.bot_leaves(LEFT);
    let (two, three) = (LEFT + 600_000, LEFT + 1_200_000);
    pair.holder_records(two, "two");
    pair.holder_records(three, "three");
    pair.bot_returns(BACK);
    pair.run(30_000);

    assert_eq!(bodies(&pair.bot, "Lobby"), ["one", "two", "three"]);
    let origins = pair.bot.store().origins("Lobby").expect("origins");
    let alice = Origin {
        name: "Alice".to_owned(),
        cert: ALICE_CERT.to_owned(),
    };
    assert_eq!(origins[0], (START + 1_000, None), "recorded by the bot");
    for (row, sent_at) in origins[1..].iter().zip([two, three]) {
        let (origin, stored_at) = row.1.clone().expect("backfilled");
        assert_eq!(row.0, sent_at, "the holder's send time");
        assert_eq!(origin, alice);
        assert!(stored_at > BACK && stored_at <= BACK + 30_000);
    }

    // Two more restarts without new chat: the open gap is asked again, nothing is added.
    for _ in 0..2 {
        let left = pair.now;
        pair.bot_leaves(left);
        pair.bot_returns(left + 60_000);
        assert_eq!(
            gap_of(&pair.bot, "Lobby").map(|g| (g.from, g.attempts)),
            Some((GAP_FROM, 0)),
            "the gap keeps its start and its retries begin again"
        );
        let sent = pair.run(30_000);
        assert!(
            sent.iter()
                .any(|(_, p)| matches!(p, Packet::HashRequest { .. }))
        );
        assert!(
            !sent.iter().any(|(_, p)| matches!(p, Packet::Fetch { .. })),
            "messages already here are not transferred again"
        );
        assert_eq!(bodies(&pair.bot, "Lobby").len(), 3);
    }

    // Served onward like recorded messages, in send-time order.
    let carol = user(CAROL, "Carol", LOBBY, &[]);
    pair.bot.on_event(
        Event::UserUpdated(UserChange {
            user: carol,
            joined: true,
            moved_from: None,
            actor: None,
            echoed_rights: 0,
        }),
        pair.now,
    );
    let hreq = wire::encode(&Packet::HashRequest {
        req: 7,
        channel: LOBBY,
        from: START,
        to: pair.now,
    });
    pair.bot.on_event(plugin_data(CAROL, &hreq), pair.now);
    let listed = pair.run(5_000);
    assert_eq!(hashes_of(&listed).len(), 3);
    let get = wire::encode(&Packet::Fetch {
        req: 7,
        wanted: wire::bitmap(3, 0..3),
    });
    pair.bot.on_event(plugin_data(CAROL, &get), pair.now);
    let served: Vec<String> = stream_of(&pair.run(5_000))
        .into_iter()
        .map(|m| m.b)
        .collect();
    assert_eq!(served, ["one", "two", "three"]);
}

#[test]
fn copies_stamped_a_second_or_a_few_seconds_apart_are_duplicates() {
    let mut pair = Pair::new(config(&["Lobby"], &[]));
    // Both saw these just before the bot's connection ended, on clocks that differ.
    pair.bot_records(START + 58_950, "neighbouring second");
    pair.holder_records(START + 59_020, "neighbouring second");
    pair.bot_records(START + 56_000, "skewed clock");
    pair.holder_records(START + 59_500, "skewed clock");
    pair.bot_leaves(LEFT);
    // One person's repeated message is two messages.
    pair.holder_records(LEFT + 60_000, "ok");
    pair.holder_records(LEFT + 62_000, "ok");
    pair.bot_returns(BACK);
    let sent = pair.run(30_000);
    assert!(
        sent.iter().any(|(_, p)| matches!(p, Packet::Fetch { .. })),
        "the skewed copy has another hash and is only recognized by its text"
    );
    assert_eq!(
        bodies(&pair.bot, "Lobby"),
        ["skewed clock", "neighbouring second", "ok", "ok"]
    );
}

#[test]
fn a_holder_whose_clock_runs_ahead_brings_no_duplicates_and_its_times_are_corrected() {
    // The holder's clock runs 20 s ahead: its copy of what both saw before the bot left falls
    // inside the gap, stamped far beyond `SKEW_MS` from the bot's copy.
    const FAST: i64 = 20_000;
    let mut pair = Pair::with_holder_clock(config(&["Lobby"], &[]), FAST);
    pair.bot_records(LEFT - 2_000, "seen by both");
    pair.holder_records(LEFT - 2_000 + FAST, "seen by both");
    pair.bot_leaves(LEFT);
    pair.holder_records(LEFT + 60_000 + FAST, "missed");
    pair.bot_returns(BACK);
    pair.run(30_000);

    let rows = pair
        .bot
        .store()
        .messages_between("Lobby", 0, i64::MAX, 10_000)
        .expect("rows");
    let got: Vec<(&str, i64)> = rows.iter().map(|r| (r.body.as_str(), r.sent_at)).collect();
    let [("seen by both", seen), ("missed", missed)] = got.as_slice() else {
        panic!("one copy each: {got:?}");
    };
    assert_eq!(*seen, LEFT - 2_000);
    // Stored by the bot's clock (give or take the summary's way through the server).
    assert!(
        (missed - (LEFT + 60_000)).abs() <= 1_000,
        "stored at {missed}"
    );
}

#[test]
fn a_holder_whose_clock_runs_behind_has_its_times_corrected() {
    // The holder's clock runs 20 s behind: what it holds from the gap would be stored 20 s
    // early, and its copy of what the bot saw before leaving falls before the gap.
    const SLOW: i64 = -20_000;
    let mut pair = Pair::with_holder_clock(config(&["Lobby"], &[]), SLOW);
    pair.bot_records(LEFT - 2_000, "seen by both");
    pair.holder_records(LEFT - 2_000 + SLOW, "seen by both");
    pair.bot_leaves(LEFT);
    pair.holder_records(LEFT + 60_000 + SLOW, "missed");
    pair.bot_returns(BACK);
    pair.run(30_000);

    let rows = pair
        .bot
        .store()
        .messages_between("Lobby", 0, i64::MAX, 10_000)
        .expect("rows");
    let got: Vec<(&str, i64)> = rows.iter().map(|r| (r.body.as_str(), r.sent_at)).collect();
    let [("seen by both", seen), ("missed", missed)] = got.as_slice() else {
        panic!("one copy each: {got:?}");
    };
    assert_eq!(*seen, LEFT - 2_000);
    // Stored by the bot's clock (give or take the summary's way through the server).
    assert!(
        (missed - (LEFT + 60_000)).abs() <= 1_000,
        "stored at {missed}"
    );
}

#[test]
fn more_than_500_messages_are_loaded_in_further_rounds() {
    let mut pair = Pair::new(config(&["Lobby"], &[]));
    pair.bot_leaves(LEFT);
    for k in 1..=1200 {
        pair.holder_records(LEFT + k * 1_000, &format!("m{k}"));
    }
    pair.bot_returns(BACK);
    pair.run(120_000);
    assert_eq!(bodies(&pair.bot, "Lobby").len(), 1200);
    // Every further round ends at the oldest send time of the one before.
    let rounds: Vec<(i64, i64)> = pair.areqs.iter().map(|a| (a.2, a.3)).collect();
    assert_eq!(
        rounds,
        [
            (GAP_FROM, BACK),
            (GAP_FROM, LEFT + 701_000),
            (GAP_FROM, LEFT + 201_000)
        ]
    );
    for pair_of in pair.areqs.windows(2) {
        assert!(pair_of[1].0 - pair_of[0].0 >= ROUND_SPACING_MS);
    }
    assert_eq!(
        gap_of(&pair.bot, "Lobby").map(|g| g.attempts),
        Some(1),
        "all rounds are one attempt"
    );
}

#[test]
fn a_first_start_asks_for_nothing() {
    let mut pair = Pair::new(config(&["Lobby", "Raid"], &[]));
    pair.holder_records(START + 1_000, "before the bot ever recorded");
    assert!(pair.run(60_000).is_empty());
    assert_eq!(gap_of(&pair.bot, "Lobby"), None);
    assert!(
        pair.bot
            .store()
            .channel_state("Lobby")
            .expect("state")
            .is_some(),
        "the live time is stored from now on"
    );
}

#[test]
fn the_config_limits_what_is_asked_for() {
    // An excluded channel is never asked for.
    let mut pair = Pair::new(config(&["Lobby", "Raid"], &["Raid"]));
    pair.bot_leaves(LEFT);
    pair.bot_returns(BACK);
    pair.run(60_000);
    assert_eq!(pair.areqs.iter().map(|a| a.1).collect::<Vec<_>>(), [LOBBY]);

    // A channel taken out of the config loses its stored time: recorded again later, it
    // starts without a gap.
    let mut cfg = config(&["Lobby", "Raid"], &[]);
    let mut bot = Core::new(
        cfg.clone(),
        Vec::new(),
        Store::in_memory().expect("s"),
        START,
    );
    bot.resync(&state_of(BOT), START);
    assert!(bot.store().channel_state("Raid").expect("state").is_some());
    cfg.exclude = vec![ChannelRef::Name("Raid".to_owned())];
    let store = Store::in_memory().expect("store");
    store.set_channel_state("Raid", START, None).expect("set");
    let mut bot = Core::new(cfg, Vec::new(), store, START);
    bot.resync(&state_of(BOT), START);
    assert_eq!(bot.store().channel_state("Raid").expect("state"), None);

    // Switched off: no request, and answers are ignored.
    let mut off = config(&["Lobby", "Raid"], &[]);
    off.backfill = false;
    let mut pair = Pair::new(off);
    pair.bot_leaves(LEFT);
    pair.holder_records(LEFT + 1_000, "missed");
    pair.bot_returns(BACK);
    assert_eq!(gap_of(&pair.bot, "Lobby"), None);
    assert!(pair.run(60_000).is_empty());
    let part = wire::chunk_stream(
        1,
        &wire::encode_messages(&[WireMessage {
            ts: LEFT + 1_000,
            n: "Alice".to_owned(),
            h: Some(ALICE_CERT.to_owned()),
            b: "missed".to_owned(),
        }]),
    );
    pair.bot
        .on_event(plugin_data(ALICE, &wire::encode(&part[0])), pair.now);
    assert!(bodies(&pair.bot, "Lobby").is_empty());
}

fn wire_message(ts: i64, cert: Option<&str>, body: &str) -> WireMessage {
    WireMessage {
        ts,
        n: "Alice".to_owned(),
        h: cert.map(str::to_owned),
        b: body.to_owned(),
    }
}

fn wire_hash(m: &WireMessage) -> Hash {
    hash("Lobby", &m.n, m.h.as_deref(), m.ts, &m.b)
}

#[test]
fn only_well_formed_messages_inside_the_gap_are_acceptable() {
    let ok = wire_message(LEFT, Some(ALICE_CERT), "hi");
    assert!(acceptable(&ok, GAP_FROM, BACK));
    assert!(acceptable(&wire_message(LEFT, None, "hi"), GAP_FROM, BACK));
    let edit = |change: &dyn Fn(&mut WireMessage)| {
        let mut m = wire_message(LEFT, Some(ALICE_CERT), "hi");
        change(&mut m);
        m
    };
    let rejected = [
        ("before the gap", edit(&|m| m.ts = GAP_FROM - 1)),
        ("at the gap's end", edit(&|m| m.ts = BACK)),
        ("oversized body", edit(&|m| m.b = "x".repeat(MAX_BODY + 1))),
        (
            "image reference",
            edit(&|m| m.b = r#"<img data-mumcord-image="ab:1:image/png:1x1">"#.to_owned()),
        ),
        (
            "short certificate hash",
            edit(&|m| m.h = Some("abc".into())),
        ),
        (
            "certificate hash that is not hex",
            edit(&|m| m.h = Some("z".repeat(40))),
        ),
        ("empty name", edit(&|m| m.n = String::new())),
        ("long name", edit(&|m| m.n = "n".repeat(129))),
        ("control character", edit(&|m| m.n = "Al\nice".to_owned())),
    ];
    for (what, message) in &rejected {
        assert!(!acceptable(message, GAP_FROM, BACK), "{what}");
    }
}

/// The bot alone, back after downtime, for holders played by the test.
struct Scripted {
    bot: Core,
    now: i64,
}

impl Scripted {
    fn new(tokens: &[&str], prepare: impl Fn(&mut Core)) -> Self {
        let tokens = tokens.iter().map(|t| (*t).to_owned()).collect();
        let cfg = config(&["Lobby", "Raid"], &[]);
        let mut bot = Core::new(cfg, tokens, Store::in_memory().expect("store"), START);
        bot.resync(&state_of(BOT), START);
        prepare(&mut bot);
        bot.alive(LEFT);
        bot.on_event(Event::Disconnected(DisconnectReason::Requested), LEFT);
        bot.resync(&state_of(BOT), BACK);
        prepare(&mut bot);
        Self { bot, now: BACK }
    }

    fn run(&mut self, ms: i64) -> Vec<(Vec<u32>, Packet)> {
        let mut sent = Vec::new();
        for _ in 0..ms / 100 {
            self.now += 100;
            self.bot.tick(self.now);
            for (to, _, data) in self.bot.take_outgoing(self.now) {
                sent.push((to, wire::decode(&data).expect("valid packet")));
            }
        }
        sent
    }

    fn feed(&mut self, sender: u32, packet: &Packet) {
        self.bot
            .on_event(plugin_data(sender, &wire::encode(packet)), self.now);
    }

    /// Waits for the Lobby `areq`, offers `count` messages as `holders` and returns the
    /// `hreq` packets the bot sends after the discovery window.
    fn offer(&mut self, holders: &[(u32, u32)]) -> Vec<(Vec<u32>, Packet)> {
        let areq = self.run(10_000);
        let [(_, Packet::AvailabilityRequest { req, channel, .. })] = areq.as_slice() else {
            panic!("expected one areq, got {areq:?}");
        };
        assert_eq!(*channel, LOBBY);
        for &(session, count) in holders {
            self.feed(
                session,
                &Packet::Availability {
                    req: *req,
                    channel: LOBBY,
                    count,
                    oldest: LEFT,
                    newest: BACK - 1,
                    now: None,
                },
            );
        }
        self.run(2_000)
    }
}

fn req_of(packets: &[(Vec<u32>, Packet)]) -> u32 {
    match packets {
        [(_, Packet::HashRequest { req, .. } | Packet::Fetch { req, .. })] => *req,
        other => panic!("expected one request, got {other:?}"),
    }
}

#[test]
fn what_a_holder_was_not_asked_for_is_dropped() {
    let mut test = Scripted::new(&[], |_| {});
    // Guest has no certificate: its messages could not be attributed, so it is not used.
    let hreq = test.offer(&[(GUEST, 100), (ALICE, 5)]);
    assert_eq!(hreq.len(), 1);
    assert_eq!(hreq[0].0, [ALICE]);
    let req = req_of(&hreq);

    let good = wire_message(LEFT + 1_000, Some(ALICE_CERT), "good");
    let early = wire_message(GAP_FROM - 60_000, Some(ALICE_CERT), "outside the gap");
    let listed = wire_message(LEFT + 2_000, Some(ALICE_CERT), "listed");
    let swapped = wire_message(LEFT + 2_000, Some(ALICE_CERT), "sent instead");
    let big = wire_message(LEFT + 3_000, Some(ALICE_CERT), &"x".repeat(MAX_BODY + 1));
    let forged = wire_message(LEFT + 4_000, Some("not-a-hash"), "malformed sender");
    let hashes: Vec<Hash> = [&good, &early, &listed, &big, &forged]
        .map(wire_hash)
        .to_vec();
    for packet in wire::chunk_hashes(req, &hashes) {
        test.feed(ALICE, &packet);
    }
    let get = test.run(1_000);
    assert_eq!(req_of(&get), req);
    assert!(matches!(&get[0].1, Packet::Fetch { wanted, .. }
        if wire::selected(wanted, 5) == [0, 1, 2, 3, 4]));

    let stream = wire::encode_messages(&[good.clone(), early, swapped, big, forged]);
    let parts = wire::chunk_stream(req, &stream);
    // From somebody who was not asked, and under a request number never used: ignored.
    for packet in &parts {
        test.feed(GUEST, packet);
    }
    test.feed(
        ALICE,
        &Packet::Part {
            req: req + 100,
            index: 0,
            last: true,
            data: wire::encode_messages(std::slice::from_ref(&good)),
        },
    );
    assert!(bodies(&test.bot, "Lobby").is_empty());
    for packet in &parts {
        test.feed(ALICE, packet);
    }
    assert_eq!(bodies(&test.bot, "Lobby"), ["good"]);
    // The request is used up: the same answer again adds nothing.
    for packet in &parts {
        test.feed(ALICE, packet);
    }
    test.run(30_000);
    assert_eq!(bodies(&test.bot, "Lobby"), ["good"]);
}

#[test]
fn an_answer_larger_than_256_kb_or_a_denial_drops_the_holder() {
    let mut test = Scripted::new(&[], |_| {});
    let req = req_of(&test.offer(&[(ALICE, 1)]));
    let good = wire_message(LEFT + 1_000, Some(ALICE_CERT), "good");
    for packet in wire::chunk_hashes(req, &[wire_hash(&good)]) {
        test.feed(ALICE, &packet);
    }
    assert_eq!(req_of(&test.run(1_000)), req);
    // 300 chunks of 900 bytes exceed the cap before the stream ends.
    for index in 0..300 {
        test.feed(
            ALICE,
            &Packet::Part {
                req,
                index,
                last: false,
                data: vec![b' '; 900],
            },
        );
    }
    for packet in wire::chunk_stream(req, &wire::encode_messages(&[good])) {
        test.feed(ALICE, &packet);
    }
    assert!(bodies(&test.bot, "Lobby").is_empty());
    assert_eq!(
        gap_of(&test.bot, "Lobby").map(|g| g.attempts),
        Some(1),
        "the attempt ended; the gap stays open for the next retry"
    );

    let mut test = Scripted::new(&[], |_| {});
    let req = req_of(&test.offer(&[(ALICE, 1)]));
    test.feed(ALICE, &Packet::Deny { req });
    assert_eq!(gap_of(&test.bot, "Lobby").map(|g| g.attempts), Some(1));
}

fn lock(core: &mut Core, id: u32) {
    let mut locked = state().channels[&id].clone();
    locked.is_enter_restricted = true;
    core.on_event(Event::ChannelUpdated(locked), START);
}

#[test]
fn a_locked_channel_is_asked_for_only_from_inside_and_with_the_password_proof() {
    // The bot sits in Lobby and only listens to Raid; both are locked.
    let locked = |core: &mut Core| {
        lock(core, LOBBY);
        lock(core, RAID);
    };
    let mut test = Scripted::new(&[TOKEN], locked);
    let req = req_of(&test.offer(&[(ALICE, 1)]));
    let nonce = [7; proof::NONCE_LEN];
    let challenge = Packet::Challenge {
        req,
        channel: LOBBY,
        nonce,
    };
    test.feed(ALICE, &challenge);
    let answer = test.run(1_000);
    let [(to, Packet::Proof { req: r, macs })] = answer.as_slice() else {
        panic!("expected a proof, got {answer:?}");
    };
    assert_eq!((to.as_slice(), *r), (&[ALICE][..], req));
    assert_eq!(
        macs,
        &proof::prove(&[TOKEN.to_owned()], &nonce, LOBBY, BOT_CERT, ALICE_CERT)
    );
    assert!(proof::verify(
        &[TOKEN.to_owned()],
        macs,
        &nonce,
        LOBBY,
        BOT_CERT,
        ALICE_CERT
    ));
    // One proof per request: a repeated challenge ends the transfer instead.
    test.feed(ALICE, &challenge);
    let later = test.run(DAY + HOUR);
    assert!(!later.iter().any(|(_, p)| matches!(p, Packet::Proof { .. })));
    assert!(
        !later.iter().any(|(_, p)| matches!(
            p,
            Packet::AvailabilityRequest { channel, .. } if *channel == RAID
        )),
        "a locked channel the bot only listens to is never asked for"
    );

    // Without a token there is no proof to give, and none goes to a holder outside.
    let mut test = Scripted::new(&[], locked);
    let req = req_of(&test.offer(&[(ALICE, 1)]));
    test.feed(ALICE, &challenge_for(req));
    assert!(test.run(1_000).is_empty());

    let mut test = Scripted::new(&[TOKEN], locked);
    let req = req_of(&test.offer(&[(ALICE, 1)]));
    test.bot.on_event(
        Event::UserUpdated(UserChange {
            user: user(ALICE, "Alice", AFK, &[LOBBY]),
            joined: false,
            moved_from: Some(LOBBY),
            actor: None,
            echoed_rights: 0,
        }),
        test.now,
    );
    test.feed(ALICE, &challenge_for(req));
    assert!(test.run(1_000).is_empty());
}

fn challenge_for(req: u32) -> Packet {
    Packet::Challenge {
        req,
        channel: LOBBY,
        nonce: [9; proof::NONCE_LEN],
    }
}

#[test]
fn the_notice_says_that_the_bot_asks_for_missed_messages() {
    let mut cfg = config(&["Lobby"], &[]);
    let sentence = "asks Mumcord users who share their history";
    assert!(notice(&cfg, &["Lobby"]).contains(sentence));
    cfg.backfill = false;
    assert!(!notice(&cfg, &["Lobby"]).contains(sentence));
}

#[test]
fn unlimited_retention_keeps_the_seven_day_reach_and_fills_gaps() {
    let unlimited = || {
        let mut cfg = config(&["Lobby", "Raid"], &[]);
        cfg.retention_days = 0;
        cfg.max_messages_per_channel = 0;
        cfg
    };
    // A gap is filled, and what the bot already has is recognised without a count limit.
    let mut pair = Pair::new(unlimited());
    pair.bot_records(START + 1_000, "one");
    pair.holder_records(START + 1_040, "one");
    pair.bot_leaves(LEFT);
    pair.holder_records(LEFT + 600_000, "two");
    pair.bot_returns(BACK);
    pair.run(30_000);
    assert_eq!(bodies(&pair.bot, "Lobby"), ["one", "two"]);

    // Away for 10 days: the gap still starts 7 days back (FR-7.8).
    let mut pair = Pair::new(unlimited());
    pair.bot_leaves(LEFT);
    let back = LEFT + 10 * DAY;
    pair.bot_returns(back);
    assert_eq!(
        gap_of(&pair.bot, "Lobby").map(|g| (g.from, g.to)),
        Some((back - MAX_AGE_MS, back))
    );
}
