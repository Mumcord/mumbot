# Epic 6 – History backfill after downtime · Specification

> Status: Draft for review · As of: 2026-12-02
> Sources: issue [#90](https://github.com/Mumcord/mumbot/issues/90) (recover missed chat history after Mumbot downtime)
> Builds on: `specs/04-history-specification.md` (history module, holder side of history sync); Mumcord's history sync, mumcord FR-1.60, with the requester reference implementation in mumcord `crates/engine/src/history_sync/` (`core.rs`, `wire.rs`, `hash.rs`, `proof.rs`) and the locked-channel contract in mumcord `docs/history-sync.md`
> Product decision (binding): the bot fills its gaps by asking for history the same way a Mumcord client asks another client. It becomes a requester in the existing `mumcord.history` plugin-data protocol, packet version 1. No new protocol, no new transport, nothing on the Mumble server, no change in Mumcord.

## 1. Goal & context

The history module records the chat of the channels an operator chose and hands it to Mumcord users who were offline (Epic 4). While the bot itself is offline (maintenance, crash, network loss), people keep chatting and those messages are missing from the bot's database for good. Everyone who asks the bot later gets a history with a hole in it.

Mumcord clients already solve the same problem among each other: a client that joins a channel asks the other clients for what it missed. Today the bot only answers such requests. Its code says so in one line: answers to requests are ignored because "the bot never asks" (`src/history/core.rs:354-359`), and Epic 4 lists the requester side as out of scope (`specs/04-history-specification.md`, section 2.2).

This epic adds the missing half. After the bot is back, it asks the Mumcord users on the server for the messages of its recorded channels from the time it was away, checks what comes back, and stores what it does not have yet, with the original send time and a note of who supplied it.

Plain summary for the product owner:

- The bot asks only for the time it was really offline, only for channels the operator already chose to record, and only people who have "Share my channel history" switched on answer.
- What comes back is second-hand: the bot did not see these messages itself and nothing in Mumble or Mumcord is signed. The bot therefore remembers who supplied each backfilled message, so an operator can trace and remove planted messages.
- Mumcord needs no change and the server is untouched.

## 2. Scope

### 2.1 In scope

- The requester side of Mumcord's history sync in the history module: `areq`, `hreq`, `get` going out; `avail`, `hashes`, `part`, `deny` and `chal` coming in.
- Remembering, per recorded channel, until when the bot was live, so the gap after a restart or reconnect is known.
- Asking after every login (start and reconnect), with a few later retries for holders who come online afterwards.
- De-duplication against the bot's own records with Mumcord's content hash, keeping the original send time.
- A stored origin for backfilled messages (schema migration) and documentation of how to inspect and remove them.
- A config switch `backfill` in `[history]`.
- Locked channels only for the channel the bot sits in (see FR-6.19).

### 2.2 Out of scope / later

- Edited or deleted messages (issue #91): a backfilled message is stored as the holder has it; nothing follows later edits or deletions.
- Unlimited or longer retention (issue #89): backfill reaches at most 7 days back, because holders never answer for older messages, and never further than `retention_days`.
- Filling a channel that the bot has never recorded before (first start, a channel newly added to `channels`, a renamed channel): there is no gap to measure, so nothing is asked. See open question OQ-3.
- Requiring two holders to agree on a message, or accepting messages only from registered users (see decision D5 and OQ-2).
- Any marker on the wire that tells a Mumcord client "this message is second-hand": the `part` format has no field for it and adding one would change Mumcord (OQ-4).
- Fetching full-size images by hash (mumcord 0.7.0 `histimg`): the bot does not announce that feature (`src/hello.rs:42`, `features: []`), so holders send complete bodies as before.
- Taking over a transfer from a holder that drops out in the middle (Mumcord re-lists another holder): the bot simply picks the rest up at its next retry.
- Private messages: never recorded, never asked for.

## 3. Functional requirements

### 3.1 Config

- **FR-6.1** New key in `[history]`:
  ```toml
  [history]
  backfill = true   # default true; false = the bot never asks others for history
  ```
  With `backfill = false` the bot behaves exactly as in Epic 4: it sends no history request and ignores every answer packet. Unknown keys stay errors.
- **FR-6.2** Backfill only ever concerns the recorded channels of FR-4.4: `channels` minus `exclude`, resolved against the live channel tree at login, and only those the bot receives live at that moment (its own channel or a channel it listens to). An excluded channel, an unlisted channel and a channel that did not resolve are never asked for, and no answer for them is accepted.

### 3.2 Knowing the gap

- **FR-6.3** For every recorded channel the bot stores a "live until" time (Unix milliseconds) in its database, under the channel key of FR-4.6. While the bot receives the channel live, the time is refreshed at least once a minute and at a clean shutdown. It is the last moment the bot knows its connection was alive (last traffic from the server, for example a ping answer), not the moment it noticed a broken connection: after a silent network loss the bot may notice only much later, and messages from that blind time belong to the gap.
- **FR-6.4** After every login, once the bot receives a recorded channel live again, the channel's gap is the time span from its stored "live until" time minus 5 seconds (Mumcord's clock tolerance, `SKEW_MS`) to the moment the bot started receiving the channel in this session. The start is never earlier than now minus `retention_days` and never earlier than now minus 7 days.
- **FR-6.5** A channel without a stored "live until" time (first start, new in the config, renamed, database deleted) has no gap: nothing is asked, and the time is stored from now on.
- **FR-6.6** One open gap is kept per channel and survives restarts. If the bot goes offline again while a gap is still open, the gap is extended to the new return moment (its start stays) and the retry plan of FR-6.10 starts again. A gap is closed when its retries are used up, when its end is older than the retention, or when the channel is no longer recorded.

### 3.3 Asking

The flow, timeouts and limits are Mumcord's requester side (mumcord `crates/engine/src/history_sync/core.rs`, "Requesting").

- **FR-6.7** The first attempt starts 10 seconds after the login is complete (channels joined and listened to, comment set), so that the other clients have seen the bot arrive. Channels are handled one after another, never in parallel.
- **FR-6.8** One attempt for one channel:
  1. `areq` for the gap to every other user on the server in one packet. Answers (`avail`) are collected for 1.5 seconds.
  2. The up to 3 holders with the most messages that have a client certificate are asked for their hash lists (`hreq`). A holder without a certificate is skipped, because its messages could not be attributed (FR-6.16).
  3. Hashes the bot already has (FR-6.12) are removed. Every remaining hash is assigned to exactly one holder that listed it, spread evenly, and fetched with `get`.
  4. Received messages are checked (FR-6.13) and stored (FR-6.14).
  A holder that sends `deny`, does not finish its hash list within 15 seconds or stops sending for 30 seconds is dropped for this attempt; what it still owed is left for the next retry.
- **FR-6.9** More than 500 messages: a holder lists at most its newest 500 messages of the range. When a list arrives full, the bot runs another round for the same channel that ends at the oldest send time of that round, at most 4 rounds (2000 messages) per attempt. Later retries continue where needed.
- **FR-6.10** Retries: an open gap is asked again 10 minutes, 1 hour, 6 hours and 24 hours after the bot returned, then it is closed. This reaches people who saw the missed messages but were not online when the bot came back. A retry costs every user one small packet per channel; messages the bot already has are not transferred again.
- **FR-6.11** Being gentle. Mumcord clients and other history bots allow each person about one request per 5 seconds with a burst of 6 and silently ignore more (`PEER_RATE`, `PEER_BURST`, `src/history/core.rs:49-50`). The bot therefore starts at most one round every 20 seconds: a round costs any single user at most 4 requests (`areq`, `hreq`, `proof`, `get`), which is what 20 seconds refill. All outgoing packets, answers to others included, share the existing pacing of 3 packets per second (FR-4.15), below the server's limit. Twenty recorded channels are thus asked within about seven minutes.
- **FR-6.12** Nobody answers, or nobody has anything: the attempt ends without an error, the gap stays open for the retries, and the bot logs one line with the channel count and zero added messages. Recording and answering others are never blocked by a running backfill.

### 3.4 Checking and storing

- **FR-6.13** A message from a holder is accepted only if all of the following hold; everything else is dropped silently and counted:
  - it answers an own open request to exactly that holder, and its content hash is one the bot asked that holder for (each hash at most once);
  - its send time lies inside the asked gap;
  - its body is at most 8 KB and contains no image reference the bot cannot resolve (`data-mumcord-image`);
  - its sender certificate hash, if present, is 40 hexadecimal characters, and its sender name is non-empty, at most 128 characters and free of control characters;
  - one answer is at most 256 KB in total.
- **FR-6.14** De-duplication uses Mumcord's rules (mumcord `hash.rs`, QA.48), which the bot ports: the content hash at the second before, of and after the send time (`variants`), and in addition the same channel, sender and text within 5 seconds (`text_key`), for clients whose clocks differ. A message the bot already has, recorded live or backfilled earlier, is never stored a second time. Two equal messages inside one holder's answer ("ok", "ok") are two messages, as in Mumcord.
- **FR-6.15** A backfilled message is stored with the holder's send time as `sent_at`, not the time the bot received the copy, so it sorts into its real place and keeps matching other clients' hashes. Sender name, sender certificate hash and body are stored as supplied. The body remains untrusted HTML exactly like a live message: the bot never renders it, and Mumcord sanitizes it on receipt.
- **FR-6.16** Origin (schema migration to version 2, `src/history/store.rs:12`): table `message` gets the nullable columns `origin_name`, `origin_cert` (name and certificate hash of the holder that supplied the message) and `backfilled_at` (when the bot stored it). All three are empty for messages the bot recorded itself, which includes every existing row. The migration reads the stored schema version first, runs once and keeps all data. The "live until" time and the open gap per channel are stored in the same database.
- **FR-6.17** Retention applies unchanged (FR-4.7): nothing older than `retention_days` is asked for or stored, and after a backfill the channel is trimmed to its newest `max_messages_per_channel` by send time.
- **FR-6.18** Serving onward: backfilled messages are served to requesters exactly like recorded ones, in send-time order, with the same hash. A Mumcord client labels everything it gets from the bot as coming from the bot's history; it cannot see which messages the bot witnessed and which it got second-hand. The origin stays in the bot's database for the operator. Another history bot on the same server is an ordinary holder and requester: two bots fill each other's gaps.

### 3.5 Locked channels

Holders answer a locked channel only to someone physically inside it, and holders with channel passwords first demand a password proof (mumcord `docs/history-sync.md`).

- **FR-6.19** The bot asks for a locked channel only when that channel is the one it sits in (`server.channel`). A locked channel it merely listens to is never asked for: holders would refuse anyway.
- **FR-6.20** On a `chal` for an own open `hreq`, the bot sends a `proof` (one HMAC per configured `[[token]]`, at most 16, computed with the existing `proof::prove`, `src/history/proof.rs:60`) only if it holds at least one token, knows its own certificate hash, and the challenging holder is physically in that channel. Otherwise it gives up on that holder for this attempt. The password itself never travels.

### 3.6 Transparency and privacy

- **FR-6.21** With `backfill = true` the comment notice (FR-4.17) gains one sentence: after downtime the bot asks Mumcord users who share their history for the messages it missed in the listed channels.
- **FR-6.22** Nobody is asked to reveal more than they chose to: only Mumcord users with history sharing on answer, only for channels the bot receives live, and only for the time before the bot's current session began (the holder's own rule, mumcord `core.rs`, `answer_range`).
- **FR-6.23** Logs carry counts and errors only: no message text, no sender or holder name, no certificate hash (FR-4.8).

## 4. Acceptance criteria (verifiable against `testenv/`)

Live tests in `tests/history_live.rs`, run with `MUMBOT_LIVE=1 cargo test --features tester -- --ignored --test-threads=1` against `testenv/up.sh`. The holder is a second history module instance with its own database and name, which recorded the messages live; this needs no Mumcord client.

- **AC-6.1** Gap filled: bot A records message 1 in Lobby and is stopped. Messages 2 and 3 are posted while holder H is online. A is started again. Within 30 seconds A's database holds messages 2 and 3 with H's send times (not A's receive time) and H's name and certificate hash as origin; message 1 is there once, with empty origin.
- **AC-6.2** Served onward: with H stopped, a test client that joins Lobby and sends the scripted request of AC-4.3 to A receives messages 1 to 3 in send-time order.
- **AC-6.3** No duplicates: A is restarted twice more without new chat. The message count in A's database does not change.
- **AC-6.4** Config respected: with Raid in `exclude`, a test client that logs every plugin data packet sees no `areq` from A for Raid. With `backfill = false`, A sends no `areq` at all and stores nothing from H.
- **AC-6.5** First start: a bot with a fresh database sends no `areq`, although H holds messages.
- **AC-6.6** Nobody there: A returns to a server without holders, keeps recording and answering, and logs a backfill result of zero messages.
- **AC-6.7** Locked channel: A sits in a password channel with the password as `[[token]]`, H too. After A's downtime the missed messages arrive through challenge and proof. With A sitting elsewhere and only listening to that channel, A sends no request for it.
- **AC-6.8** Unit tests (no server): the gap from the stored time, clamped to retention; the retry plan and the 20-second spacing; rejection of a message outside the gap, with a hash that was not asked for, with an oversized body, with a malformed certificate hash, and of answers nobody asked for; de-duplication across neighbouring seconds and across a 5-second clock difference; paging beyond 500 messages; a version 1 database migrated with all rows kept and empty origin; proof values against the existing test vector.

## 5. Decision log

| # | Question | Decision | Why |
| --- | --- | --- | --- |
| D1 | When does the bot ask? | 10 seconds after every login (start and reconnect), then 10 minutes, 1 hour, 6 hours and 24 hours later. | The people who chatted during a short outage are usually still there; the retries catch those who return later. Five small rounds are cheap and then it ends. |
| D2 | What is the gap? | From the bot's stored "live until" time (minus 5 seconds) to the moment it receives the channel again, capped by `retention_days` and 7 days. | The alternative, "since the last stored message", reaches far back in a quiet channel, into time the bot witnessed itself. A narrow gap is cheaper and leaves less room to plant messages. |
| D3 | Whom does it ask, and how many? | Everyone gets the availability question; the 3 largest holders with a certificate are used, as in Mumcord. | Same behaviour as a Mumcord client, so holders see nothing unusual. Three sources cover each other's holes. |
| D4 | How are duplicates avoided? | Mumcord's content hash with one second of tolerance, plus same sender and text within 5 seconds; the original send time is stored. | It is the rule every Mumcord client already uses, so the bot's copies match theirs. |
| D5 | Is one holder enough, or must two agree? | One holder is enough. | Demanding two would lose every gap that only one person witnessed, which is the common case on small servers. It would also protect little: one person can connect two clients that "agree". Mumcord itself accepts one holder. |
| D6 | How is trust handled? | Every backfilled message stores who supplied it; only the offline gap is accepted; holders need a certificate; at most 2000 messages per channel and attempt. | See "Abuse case" below. Honest limit: this makes planting traceable and removable, not impossible. |
| D7 | How are backfilled messages served onward? | Like recorded ones, with no marker. | The wire format has no origin field; adding one would change Mumcord, which the product decision rules out. Mumcord already shows everything from the bot as unverified history. |
| D8 | Locked channels? | Only the channel the bot sits in, with the password proof from the configured tokens when a holder asks for it. | Holders refuse everyone who is not inside, so listening can never work. Leaving locked channels out completely would break the documented way to keep a password channel's history (bot sits in it). |
| D9 | Switch and default? | `backfill`, default `true`. | The operator already chose which channels are recorded; a history with holes is the reported problem. One key turns it off. The upgrade note in the changelog says that the bot now asks. |
| D10 | Channels never recorded before? | No backfill. | Without a "live until" time the whole week would be second-hand, and the operator never saw the bot record that time. |

**Abuse case, stated plainly.** Anyone on the server can run a modified client that answers the bot's question with invented messages under any sender name and certificate hash. The bot cannot detect this, and afterwards it hands those messages to everyone who asks. The mitigations are: the window is only the time the bot was really offline; an attacker must be online and answering while the bot asks; the holder's certificate hash is stored with every such message; the amount per attempt is capped; and `docs/history.md` shows the operator how to list and delete everything a given holder supplied. Operators who do not accept the remaining risk set `backfill = false`.

## 6. Documentation to update (with the implementation)

- `docs/history.md`: new section "Filling gaps after downtime" (when, whom, limits, the abuse case and the SQL to list and delete by origin); the stored-fields table gains the origin columns and the changed meaning of `sent_at` for backfilled rows; "Locked channels" gains the requester rule.
- `docs/configuration.md`, section `[history]`: the `backfill` key.
- `docs/security.md`: second-hand messages and their origin.
- `examples/history/bot.example.toml` and `README.md` where the history module is described.
- `CHANGELOG.md` under Unreleased, including the note that existing bots start asking after the update.
- `specs/04-history-specification.md` section 2.2 and `specs/roadmap.md` already point here.

## 7. Impact on Mumcord

None. The bot sends and understands packet version 1 exactly as a Mumcord requester does. Mumcord holders apply their own rules to it: history sharing must be on, the bot must receive the channel live, and only messages from before the bot's current session are handed out.

## 8. Open questions

- **OQ-1** Default on: existing history bots start asking Mumcord users after the update without the operator changing anything. Recommended and specified as on (D9); confirm, or choose off for one release.
- **OQ-2** Should a later option accept backfill only from registered users (the server reports a registration id for them)? It would make planting harder on servers that register their regulars, at the price of losing gaps on servers that do not. Not specified here.
- **OQ-3** Should a first start or a newly added channel load the last days from holders? Specified as no (D10); a "seed" option could be added later if operators ask.
- **OQ-4** Should Mumcord one day show that a message from a bot is second-hand? That needs a new field in `part` and therefore a Mumcord spec; out of scope under the current product decision.
- **OQ-5** Is 24 hours of retries the right length? Longer reaches more returning people, at one small packet per user and channel for each retry.
