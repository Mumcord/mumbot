//! Retention up to unlimited, the read-back limit and the size cap (spec 07, phase A: AC-7.1 to
//! AC-7.4 as far as they need no server, AC-7.16).

use super::*;

const DAY: i64 = 24 * 60 * 60 * 1000;

fn old_message(core: &Core, channel: &str, at: i64, body: &str) {
    core.store()
        .insert(&Record {
            channel: channel.to_owned(),
            sender_name: "Alice".to_owned(),
            sender_cert: Some(ALICE_CERT.to_owned()),
            sent_at: at,
            body: body.to_owned(),
        })
        .expect("insert");
}

fn count(core: &Core, channel: &str) -> u64 {
    core.store()
        .range_summary(channel, 0, i64::MAX)
        .expect("summary")
        .count
}

fn limits(retention: u32, max: u32, read_back: u32) -> HistoryConfig {
    let mut cfg = config(&["Lobby", "Raid"], &[]);
    cfg.retention_days = retention;
    cfg.max_messages_per_channel = max;
    cfg.read_back_days = read_back;
    cfg
}

/// A bot whose database holds Lobby messages of `ages` (days before the returned time), and
/// Carol, who joined Lobby after all of them.
fn holder_with_old_messages(cfg: HistoryConfig, ages: &[i64]) -> (Holder, i64) {
    let mut bot = Holder::with(cfg);
    bot.advance(40 * DAY);
    let base = bot.now;
    for age in ages {
        old_message(
            &bot.core,
            "Lobby",
            bot.now - age * DAY,
            &format!("{age} days old"),
        );
    }
    bot.join(CAROL, "Carol", LOBBY, &[]);
    bot.advance(1_000);
    (bot, base)
}

fn areq(bot: &mut Holder, from: i64) -> Option<(u32, i64)> {
    let packet = wire::encode(&Packet::AvailabilityRequest {
        req: 1,
        channel: LOBBY,
        from,
        to: bot.now,
    });
    match bot.ask(CAROL, &packet).as_slice() {
        [] => None,
        [(_, Packet::Availability { count, oldest, .. })] => Some((*count, *oldest)),
        other => panic!("unexpected answer {other:?}"),
    }
}

/// Asks for the hashes of `[from, to)` and fetches every message of the answer.
fn page(bot: &mut Holder, req: u32, from: i64, to: i64) -> Vec<WireMessage> {
    let hreq = wire::encode(&Packet::HashRequest {
        req,
        channel: LOBBY,
        from,
        to,
    });
    // No longer wait than `ask` does: the bot drops an answer nobody fetches within a minute.
    let listed = bot.ask(CAROL, &hreq);
    let hashes = hashes_of(&listed).len();
    if hashes == 0 {
        return Vec::new();
    }
    let get = wire::encode(&Packet::Fetch {
        req,
        wanted: wire::bitmap(hashes, 0..hashes),
    });
    let mut parts = bot.ask(CAROL, &get);
    parts.extend(bot.drain_for(600_000));
    stream_of(&parts)
}

#[test]
fn unlimited_settings_lose_nothing_in_a_retention_run_and_the_defaults_cut() {
    let now = START + 40 * DAY;
    let filled = |cfg: HistoryConfig| {
        let core = Core::new(cfg, Vec::new(), Store::in_memory().expect("store"), now);
        // 6000 Lobby messages: 500 between 30 and 8 days old, 5500 from the last 6 days.
        for k in 0..500 {
            old_message(&core, "Lobby", now - 30 * DAY + k * (22 * DAY / 500), "old");
        }
        for k in 0..5500 {
            old_message(&core, "Lobby", now - 6 * DAY + k * 1000, "new");
        }
        old_message(&core, "Raid", now - 30 * DAY, "old");
        core
    };

    let mut unlimited = filled(limits(0, 0, 0));
    unlimited.prune(now);
    assert_eq!(count(&unlimited, "Lobby"), 6000);
    assert_eq!(count(&unlimited, "Raid"), 1);

    let mut defaults = filled(config(&["Lobby", "Raid"], &[]));
    defaults.prune(now);
    assert_eq!(count(&defaults, "Lobby"), 5000);
    assert_eq!(count(&defaults, "Raid"), 0);
    let oldest = defaults
        .store()
        .range_summary("Lobby", 0, i64::MAX)
        .expect("summary")
        .oldest
        .expect("oldest");
    assert!(oldest >= now - 7 * DAY);

    // Each limit works without the other.
    let mut days_only = filled(limits(7, 0, 0));
    days_only.prune(now);
    assert_eq!(count(&days_only, "Lobby"), 5500);
    let mut count_only = filled(limits(0, 5800, 0));
    count_only.prune(now);
    assert_eq!(count(&count_only, "Lobby"), 5800);
    assert_eq!(count(&count_only, "Raid"), 1);
}

#[test]
fn recording_trims_a_channel_only_with_a_count_limit() {
    for (max, kept) in [(2, 2), (0, 3)] {
        let mut bot = Holder::with(limits(0, max, 0));
        for k in 1..=3 {
            bot.record(START + k * 1000, ALICE, LOBBY, "hello");
        }
        assert_eq!(count(&bot.core, "Lobby"), kept, "max {max}");
    }
}

#[test]
fn a_request_from_zero_pages_through_everything_kept() {
    let mut bot = Holder::with(limits(0, 0, 0));
    bot.advance(40 * DAY);
    let newest = bot.now - 1000;
    let step = 30 * DAY / 1200;
    for k in 0..1200 {
        old_message(
            &bot.core,
            "Lobby",
            newest - k * step,
            &format!("message {k}"),
        );
    }
    bot.join(CAROL, "Carol", LOBBY, &[]);
    let joined = bot.now;
    bot.advance(1_000);

    assert_eq!(areq(&mut bot, 0), Some((1200, newest - 1199 * step)));

    // Pages of at most 500, each asked with the oldest time of the page before as `to`.
    let mut to = joined;
    let mut sizes = Vec::new();
    let mut seen = BTreeSet::new();
    for req in 2.. {
        let messages = page(&mut bot, req, 0, to);
        let Some(oldest) = messages.first() else {
            break;
        };
        to = oldest.ts;
        sizes.push(messages.len());
        for message in messages {
            assert!(seen.insert(message.b), "every message exactly once");
        }
    }
    assert_eq!(sizes, [500, 500, 200]);
    assert_eq!(seen.len(), 1200);

    // A requester that asks for the last 7 days, as Mumcord before 0.11.0, gets those only.
    bot.advance(60_000);
    let week = areq(&mut bot, joined - MAX_AGE_MS).expect("a week");
    assert!(week.1 >= joined - MAX_AGE_MS);
    assert_eq!(i64::from(week.0), (MAX_AGE_MS - 1000) / step + 1);
}

#[test]
fn a_limited_retention_is_the_floor_without_a_read_back_limit() {
    // The defaults answer 7 days, also for a row the hourly retention has not removed yet.
    let (mut week, base) = holder_with_old_messages(limits(7, 0, 0), &[8, 6, 1]);
    assert_eq!(areq(&mut week, 0), Some((2, base - 6 * DAY)));
    assert_eq!(page(&mut week, 2, 0, i64::MAX).len(), 2);

    // A longer retention is readable to its end.
    let (mut month, base) = holder_with_old_messages(limits(30, 0, 0), &[31, 29, 8, 1]);
    assert_eq!(areq(&mut month, 0), Some((3, base - 29 * DAY)));
    assert_eq!(page(&mut month, 2, 0, i64::MAX).len(), 3);
}

#[test]
fn the_read_back_limit_ends_every_answer_and_keeps_the_rows() {
    let (mut bot, base) = holder_with_old_messages(limits(0, 0, 14), &[30, 20, 10, 1]);
    bot.core.prune(bot.now);
    assert_eq!(
        count(&bot.core, "Lobby"),
        4,
        "a limit on reading, not on keeping"
    );

    assert_eq!(areq(&mut bot, 0), Some((2, base - 10 * DAY)));
    let bodies: Vec<String> = page(&mut bot, 2, 0, i64::MAX)
        .into_iter()
        .map(|m| m.b)
        .collect();
    assert_eq!(bodies, ["10 days old", "1 days old"]);

    // A range that lies completely before the floor: silence for `areq`, `deny` for `hreq`.
    bot.advance(60_000);
    let (from, to) = (bot.now - 40 * DAY, bot.now - 15 * DAY);
    let old_areq = wire::encode(&Packet::AvailabilityRequest {
        req: 3,
        channel: LOBBY,
        from,
        to,
    });
    assert!(bot.ask(CAROL, &old_areq).is_empty());
    let old_hreq = wire::encode(&Packet::HashRequest {
        req: 4,
        channel: LOBBY,
        from,
        to,
    });
    assert_eq!(
        bot.ask(CAROL, &old_hreq),
        [(vec![CAROL], Packet::Deny { req: 4 })]
    );
}

#[test]
fn the_other_access_rules_hold_for_requests_from_zero() {
    let (mut bot, _) = holder_with_old_messages(limits(0, 0, 0), &[30, 1]);
    // Recorded after Carol joined: she received it live, the bot never hands it out.
    bot.record(bot.now + 1000, ALICE, LOBBY, "live");
    old_message(&bot.core, "Raid", bot.now - 20 * DAY, "raid");
    bot.advance(5_000);
    assert_eq!(page(&mut bot, 2, 0, i64::MAX).len(), 2);

    // Raid is not received by Carol: nothing, however far back the bot keeps it.
    let raid = |req| {
        wire::encode(&Packet::HashRequest {
            req,
            channel: RAID,
            from: 0,
            to: i64::MAX,
        })
    };
    bot.advance(60_000);
    assert_eq!(
        bot.ask(CAROL, &raid(5)),
        [(vec![CAROL], Packet::Deny { req: 5 })]
    );
    // Someone outside Lobby gets nothing from it either.
    let lobby = wire::encode(&Packet::HashRequest {
        req: 6,
        channel: LOBBY,
        from: 0,
        to: i64::MAX,
    });
    assert_eq!(
        bot.ask(GUEST, &lobby),
        [(vec![GUEST], Packet::Deny { req: 6 })]
    );
}

#[test]
fn a_locked_channel_stays_locked_and_gets_no_challenge_before_the_floor() {
    // Listening to a locked channel is not enough, with any retention.
    let mut bot = Holder::with(limits(0, 0, 0));
    bot.lock(RAID);
    bot.advance(40 * DAY);
    old_message(&bot.core, "Raid", bot.now - 30 * DAY, "locked");
    bot.join(CAROL, "Carol", LOBBY, &[RAID]);
    bot.advance(1_000);
    let hreq = |req, from| {
        wire::encode(&Packet::HashRequest {
            req,
            channel: RAID,
            from,
            to: i64::MAX,
        })
    };
    assert_eq!(
        bot.ask(CAROL, &hreq(1, 0)),
        [(vec![CAROL], Packet::Deny { req: 1 })]
    );

    // Inside it, a bot with tokens challenges only for a range it would answer.
    let mut bot = token_holder_with(limits(0, 0, 1));
    assert_eq!(bot.challenge(2).len(), proof::NONCE_LEN);
    bot.advance(2 * DAY);
    // The unanswered challenge is denied first.
    assert_eq!(bot.drain(), [(vec![CAROL], Packet::Deny { req: 2 })]);
    assert_eq!(
        bot.ask(CAROL, &hreq(3, 0)),
        [(vec![CAROL], Packet::Deny { req: 3 })]
    );
    assert!(bot.core.take_permission_queries().is_empty());
}

#[test]
fn the_size_cap_removes_the_oldest_messages_of_the_whole_database() {
    let mut cfg = limits(0, 0, 0);
    cfg.max_database_mb = 16;
    // The counts below assume the message size without a search index, which roughly
    // doubles it for these bodies.
    cfg.search = false;
    let cap = cfg.max_database_bytes().expect("cap");
    let now = START + 40 * DAY;
    let mut core = Core::new(cfg, Vec::new(), Store::in_memory().expect("store"), now);
    let body = "x".repeat(MAX_BODY);
    // About 21 MB; Raid holds the oldest messages.
    for k in 0..2600 {
        let channel = if k < 600 { "Raid" } else { "Lobby" };
        old_message(&core, channel, now - 30 * DAY + k * 1000, &body);
    }
    assert!(core.store().live_bytes().expect("size") > cap);
    core.prune(now);
    let size = core.store().live_bytes().expect("size");
    assert!(size < cap / 10 * 9, "{size}");
    assert_eq!(count(&core, "Raid"), 0);
    let lobby = core
        .store()
        .range_summary("Lobby", 0, i64::MAX)
        .expect("summary");
    assert_eq!(lobby.newest, Some(now - 30 * DAY + 2599 * 1000));
    assert!(
        lobby.count > 1500,
        "only what the cap needs: {}",
        lobby.count
    );
    // Below the cap nothing more goes.
    core.prune(now);
    assert_eq!(count(&core, "Lobby"), lobby.count);
}

#[test]
fn without_a_size_cap_the_database_grows_freely() {
    let now = START + 40 * DAY;
    let mut core = Core::new(
        limits(0, 0, 0),
        Vec::new(),
        Store::in_memory().expect("store"),
        now,
    );
    let body = "x".repeat(MAX_BODY);
    for k in 0..2600 {
        old_message(&core, "Lobby", now - 30 * DAY + k * 1000, &body);
    }
    core.prune(now);
    assert_eq!(count(&core, "Lobby"), 2600);
}
