# Epic 7 – History v2 holder: unlimited retention, fast link, search, changes · Specification

> Status: Draft for review (open questions in section 16, each with a default so building can start) · As of: 2026-12-03
> Sources: issue [#89](https://github.com/Mumcord/mumbot/issues/89) (configurable unlimited server-side chat history; load and search older messages); related [#90](https://github.com/Mumcord/mumbot/issues/90) (backfill, built) and [#91](https://github.com/Mumcord/mumbot/issues/91) (edit and delete)
> Builds on: `specs/04-history-specification.md` (history module, v1 holder), `specs/06-history-backfill-specification.md` (v1 requester, origin columns), the peer module (roadmap epic 2, `docs/peer.md`)
> Binding contract: Mumcord `specs/16-history-sync-v2-specification.md` (branch `train/0.11.0`, state of 2026-12-02), its requirement list MB-1 … MB-9 and MP-1, MP-2, and the code Mumcord built for its phases A and B on that branch: `crates/engine/src/history_sync/v2/wire.rs`, `history_sync/core/fast.rs`, `history_sync/link.rs`, `history_sync/hash.rs` (`ref_key`), `crates/p2p/` (`mumcord-p2p`), `docs/history-sync.md`. **Where the built code differs from the spec text, the code wins**; every difference found is listed in section 12.
> Numbering: requirements `FR-7.x`, acceptance criteria `AC-7.x`, decisions `D-x`, open questions `OQ-x`. Mumcord's requirements are quoted as `FR-16.x`, `MB-x`, `MP-x`.

## 1. Goal & context

Issue #89 asks for a chat history that does not end after 7 days: an operator who uses Mumcord "as a Discord alternative" wants the bot to keep the chat for as long as they choose, and people to load and search it.

Today the history module cannot do that, for three reasons:

- **It keeps at most 7 days.** The config refuses anything else: `retention_days` must be 1 to 7 and `max_messages_per_channel` 1 to 100 000, so `0` is an error (`src/history/config.rs:11-13`, `:66-74`). The answering code also cuts every request to the last 7 days (`MAX_AGE_MS`, `src/history/core.rs:44`, applied at `:422`).
- **It only speaks the slow path.** History travels as Mumble plugin data: packets of at most 1000 bytes, 3 per second (`src/history/core.rs:58-59`), 500 messages and 256 KiB per answer (`src/history/wire.rs:37`, `src/history/core.rs:52`). That is about 3 KB per second, far too slow for months of chat.
- **It cannot search, cannot serve pictures and knows nothing about edited or deleted messages.** Messages over 8 KiB (inline pictures) are not even recorded (`src/history/core.rs:50`, `:789`).

Mumcord 0.11.0 adds history sync **v2** (Mumcord spec 16): a fast path over the encrypted peer-to-peer link that pictures and files already use, paging without a time limit, search, and a "changes since" list. In that design Mumcord clients keep sharing at most their last 7 days, and **the history bot is the only holder of anything older and the only program that answers searches**. This epic makes the bot that full holder.

Plain summary for the product owner:

- The operator can keep the chat as long as they like, up to forever. The old limits stay the defaults, so nothing changes for a bot whose config is not touched.
- One number decides how far back a newly joined person may read from the bot. It is the same for everyone.
- Mumcord loads old messages from the bot quickly, either straight from the bot or through the relay, whichever the Mumcord user's connection setting allows. When neither is possible, the slow path of today keeps working, also for older Mumcord versions.
- People can search the bot's history of a channel they are allowed to read.
- The bot can remember that a message was deleted or edited and tell clients. A deleted message is never handed out again and never comes back through the backfill. Who may delete or edit is decided in Mumcord's spec 21; this epic only builds the storage and the list.
- Nothing is installed or changed on the Mumble server. The bot stays an ordinary Mumble client.

### 1.1 What exists today (verified on `origin/main`, 2026-12-03)

| Topic | Today | Where |
| --- | --- | --- |
| Storage | SQLite file `history.sqlite3`, table `message` (channel, sent_at, sender_name, sender_cert, body, origin columns), table `channel_state`, schema version 2, WAL mode | `src/history/store.rs:13`, `:82`, `:94-131`; `src/history/config.rs:84-91` |
| Retention | By age and by count per channel, at start, hourly and after inserts; `0` rejected | `src/history/store.rs:319-345`, `src/history/config.rs:66-74` |
| 7-day clamp when answering | `from.max(now - MAX_AGE_MS)` | `src/history/core.rs:44`, `:422` |
| Bodies | At most 8 KiB, stored exactly as received (inline pictures included when they fit); larger messages are skipped at recording and filtered again when answering | `src/history/core.rs:50`, `:606`, `:789`; `docs/history.md` "What is recorded" |
| Hello | The bot announces no features: `features: [&str; 0]` | `src/hello.rs:42`, `:67` |
| Peer-to-peer | The bot has no QUIC endpoint. The `peer` module only brokers relay tokens over plugin data `mumcord.peer` and "never relays anything itself" | `src/peer/mod.rs:6`, `docs/peer.md:8` |
| `mumcord-p2p` | **Already a dependency**, version range `>=0.9, <0.10`, used only for the `mumcord.peer` message types. Through it `quinn` 0.11 and `bovnar` 2.1 are already in `Cargo.lock` and in every build, although no code path uses them | `Cargo.toml:35`, `src/peer/wire.rs:12`, `Cargo.lock` |
| Shutdown | No signal handling: there is no `tokio::signal`, `ctrl_c` or `SIGTERM` anywhere in `src/` | search over `src/` |
| Comment notice | Fixed text with the channel list, days and count | `src/history/mod.rs:229-254` |
| Licence | `AGPL-3.0-only`, the same as `mumcord-p2p` | `Cargo.toml:7`; Mumcord `Cargo.toml` workspace licence |

## 2. Scope

### 2.1 In scope

- Retention up to unlimited, a read-back limit, an optional size cap, disk space handling (MB-1, MB-2).
- The v1 holder answers beyond 7 days, within the operator's limits (MB-1).
- A peer-to-peer endpoint for history only: through the relay (mumpeer) and, when the operator turns it on, directly (MB-4, MB-5, MB-6).
- Hello features `p2p` and `hist2`; the v2 holder: `list`, `get`, `blob`, `proof`, `deny` on the fast link (MB-3, MB-7).
- Storing inline pictures so that they can be served with `blob`.
- Search with a full-text index, on the fast link and on plugin data `mumcord.history2` (MB-3, MB-7).
- Change log, tombstones and the `changes` request; the tombstone check in the backfill (MB-7, MB-8).
- Limits, logging rules, the comment notice and operator documentation (MB-9).
- A clean shutdown on `SIGTERM` / `SIGINT`.
- The requirement list for mumpeer (section 10).

### 2.2 Out of scope / later

- **Who may edit or delete a message**, how a change is authenticated, and live notices to people who are online: Mumcord spec 21 (issue #91), still being written. This epic stores and serves change records and offers one internal function to add them; nothing in the main build calls it yet (FR-7.62).
- The bot using v2 as a **requester**. Its backfill stays on v1 with the 7-day reach of spec 06 (Mumcord spec 16, section 2.2).
- Full-size originals of pictures. The bot holds what it saw on the wire; the original stays with its sender (mumcord FR-1.60c).
- Shared files (Mumcord spec 07). A file card is message text; the bot never stores file contents.
- An HTTP API for reading or exporting the history (still open from spec 04, Q5).
- Purging one person's messages on request. Operators use SQL on the database file, as documented.
- Searching several channels at once, filters by person or date (not in Mumcord's v2).
- Private messages: never recorded, never searched, never served.
- Anything on the Mumble server.

## 3. Roles

| Role | Decides | How |
| --- | --- | --- |
| Bot operator | What is recorded, how long it is kept, how far back people may read, whether the bot accepts relay or direct connections, how many people it serves at once | `[history]` in `bot.toml` |
| Mumcord user | Which link their client may use (direct, relay, none) | Mumcord's connection setting; the bot only answers |
| Relay operator | Whether the relay carries history (`hist`) and with which limit | mumpeer configuration (section 10) |
| Mumble server admin | Nothing new. Channel ACLs and passwords decide who is in a channel, which is what the bot checks | Standard server |

## 4. Functional requirements

### 4.1 Retention, read-back limit and disk space (phase A)

- **FR-7.1** `retention_days`: `0` means unlimited, otherwise 1 to 36 500 days. Default stays `7`. `max_messages_per_channel`: `0` means unlimited, otherwise 1 to 100 000 000. Default stays `5000`. With `0` the matching part of the retention (`src/history/store.rs:319-345`) is skipped. Replaces FR-4.2 and FR-4.7 where they say "1 to 7" and "1 to 100000".
- **FR-7.2** New key `read_back_days`: how far back a requester may read from the bot, one number for everyone. `0` (default) means "everything the bot keeps". Otherwise 1 to 36 500. It is a limit on reading, not on keeping: messages older than it stay in the database and become readable again if the operator raises the number.
- **FR-7.3** The **floor** of a request is the oldest send time the bot gives anyone at that moment: `now − read_back_days` when that key is set, else `now − retention_days` when retention is limited, else none. It replaces the fixed 7 days at `src/history/core.rs:422` and applies to every answer of every protocol version: v1 `areq`/`hreq`/`get`, v2 `list`/`get`/`blob`/`search`/`changes`. It is reported as `floor` in v2 `refs` (FR-16.27, FR-16.40). All other access rules stay (section 4.6).
- **FR-7.4** v1 beyond 7 days: the v1 holder answers any `from`, down to the floor. Requesters before Mumcord 0.11.0 ask for 7 days only and get what they got before. New requesters send `from = 0` and page backwards in pages of 500 (`MAX_MESSAGES`, unchanged) by asking again with a lower `to`; the bot needs nothing new for that.
- **FR-7.5** New key `max_database_mb`: `0` (default) means no cap, otherwise at least 16. When the live data of the database (pages in use × page size, including pictures and the search index) exceeds the cap, the retention run deletes the oldest messages of the whole database, oldest first across all channels, until the size is below 90 % of the cap, and logs one warning with the count. *Why oldest first across channels:* the cap is a safety net against a full disk; it should take what people need least.
- **FR-7.6** Free space: from schema version 3 the database uses incremental auto-vacuum, and each retention run that deleted something returns free pages to the file system in small steps, so the file shrinks without blocking the bot. The migration to version 3 runs one full `VACUUM` to switch the mode. Until then (phase A alone) freed space is reused by SQLite but the file does not shrink; `docs/history.md` says how to run `VACUUM` by hand with the bot stopped.
- **FR-7.7** With unlimited retention the retention task still runs hourly for the size cap, the change log (FR-7.60) and pictures nobody references any more (FR-7.33).
- **FR-7.8** Backfill (spec 06) is unchanged in reach: its gap never starts earlier than 7 days ago and never earlier than the retention. `retention_days = 0` counts as "no retention limit" in FR-6.4 and FR-6.17.
- **FR-7.9** Clean shutdown: on `SIGTERM` or `SIGINT` (Ctrl+C; on Windows Ctrl+C only) the bot stops accepting requests, closes open peer-to-peer connections, stores the "live until" time (FR-6.3), checkpoints the database and exits with code 0 within 5 seconds. *Why now:* a database that grows for years should be closed properly, and a container whose main process ignores `SIGTERM` is killed hard after Docker's 10-second wait. A hard kill stays safe (SQLite's write-ahead log), it is only less tidy.

### 4.2 The link: choosing a library (decision D2)

The fast link is QUIC with mutual TLS: each side presents its Mumble client certificate and accepts the other only if the certificate hash equals the one the Mumble server reports for that session. Through the relay the same inner connection runs inside an outer link to mumpeer.

**Recommendation: reuse the published crate `mumcord-p2p`.** In plain words: the bot should use the same building block Mumcord uses, not a second home-made one.

| Criterion | Reuse `mumcord-p2p` | Own minimal implementation |
| --- | --- | --- |
| Licence | `AGPL-3.0-only`, identical to mumbot's. No conflict | No question |
| Dependency weight | **None added.** The crate, `quinn`, `bovnar` and the port-mapping libraries are already compiled into every mumbot build because the peer module uses the crate's message types (`Cargo.toml:35`) | `quinn` directly; the unused parts of `mumcord-p2p` stay anyway because of the peer module |
| Security | The certificate pinning, the relay handshake and the address filtering are written and tested once, in Mumcord | The most security-critical code of the feature would exist twice and drift |
| Fit: relay | Fits as it is: `P2p::connect_via_relay(relay, token, peer_hash, Side::Answering)` | The relay's outer link (QUIC datagrams, TLS-over-TCP fallback, `bind`/`ready`) would have to be rebuilt |
| Fit: signalling | Fits: `Signal` offer / answer / decline, `RelayAnnouncement::allows`, `RelayUse::History` | Rebuilt |
| Fit: direct | **Gap.** The crate binds a random UDP port per attempt and offers the machine's own interface addresses and a home-router port mapping (`crates/p2p/src/lib.rs`, `prepare`; `gather.rs`); the answering side also dials the addresses the other side named. A server needs fixed ports, an address the operator names, and must not dial | Free to design |
| Upkeep | A version bump when Mumcord changes the link, checked by the live tests | Every Mumcord change to the link must be followed by hand |

The gap for direct connections is closed by a small addition to `mumcord-p2p`, proposed to Mumcord first (the rule of `CLAUDE.md`: what is missing in a shared crate is discussed there, not patched around): options on `P2pConfig` for (a) a UDP port range to bind from, (b) a fixed list of addresses to announce instead of gathered ones, and (c) answering without dialling. Relay mode needs none of them, so it is built first (section 13).

Required version changes, in phase B: `mumcord-p2p` to the 0.11 line (the first with `RelayUse::History`; crates.io has 0.10.1 today, so this waits for Mumcord's 0.11.0 publish or uses a pre-release), and `mumble-client-protocol` from 0.1 to the version that crate uses (0.2.x), because the client identity type must be the same on both sides. Both bumps must pass the live tests.

### 4.3 The endpoint (phase B)

- **FR-7.10** New key `link` in `[history]`: `"off"`, `"relay"` (default), `"direct"` or `"both"`. It says which fast links the bot accepts. The Mumcord user's connection setting still decides what their client asks for; the bot never starts a connection.
- **FR-7.11** Hello: with `link` other than `"off"` the bot's hello lists the features `p2p` and `hist2` (`src/hello.rs:42` becomes a list). `hist2` is announced only while the history module runs, because only then the bot answers v1 as a holder (FR-16.2). From phase C on, `hist2` is announced also with `link = "off"`, because search then works on plugin data; `p2p` is not. Mumcord uses the fast link only with holders that announce both.
- **FR-7.12** Signalling: the bot reads plugin data `mumcord.p2p` (`Signal`, version 1). It answers an `offer` only when all of these hold, and otherwise sends `decline` with reason `unavailable`:
  - the sender has a certificate hash and sent a hello with `hist2` and `p2p`;
  - the sender receives at least one recorded channel live (in it or listening);
  - the bot has a free requester slot (FR-7.42) and the sender has no other attempt running;
  - at least one way is possible: direct (FR-7.14) or relay (FR-7.13).
  The answer carries the bot's direct addresses when direct is on, and `rl: 1` when the relay can be used. The way is then chosen by Mumcord's rule (mumcord FR-4.14): direct when both sides sent addresses, else the relay when both can use it. The bot never sends an offer; an `answer` or `decline` that reaches it is ignored.
- **FR-7.13** **Relay mode** (`link = "relay"` or `"both"`): usable while a relay is announced on the server (`mumcord.peer` `relay` message, accepted by the same rules Mumcord applies to an announcement) whose use list contains `hist`. An announcement without a use list comes from an older relay and is not used for history (as Mumcord does). The requester's client asks the peer bot for the pair token; the bot waits up to 15 s for the `token` message naming its own session, checks that it comes from the session that announced the relay, and connects with `connect_via_relay` as the answering side (QUIC to the relay, TLS over TCP when UDP is blocked). The bot needs **no open port** for this: both links to the relay are outgoing.
- **FR-7.14** **Direct mode** (`link = "direct"` or `"both"`): requires the section
  ```toml
  [history.direct]
  addresses = ["203.0.113.5", "2001:db8::5"]   # the public addresses people reach the bot at
  ports = "40000-40007"                        # UDP port or range on those addresses
  ```
  The bot refuses to start with direct mode on and this section missing; the operator's explicit configuration replaces the consent question a Mumcord user gets (MB-5). Per accepted offer the bot binds one free port of the range, announces every configured address with that port, waits for the requester's connection for the crate's connect timeout (10 s) and closes the port again if none came. It never announces addresses it found itself, never asks a router for a port mapping and **never dials** the addresses in an offer. A port is therefore open only while a person who is logged in on the Mumble server has asked for a connection, and only that person's certificate is accepted on it. With all ports of the range busy, the answer carries no addresses (relay only) or the offer is declined.
- **FR-7.15** Same process as the peer module (`mumbot run --modules peer,history`): plugin data is not delivered back to the sender's own session, so the peer module hands relay announcements and pair tokens for the bot's own session to the history module inside the process, through a narrow interface. Two separate bots (one `peer`, one `history`) work over plugin data like two clients.
- **FR-7.16** Peer module follow-ups, needed for relay mode:
  - `token-req` with use `hist` is passed to mumpeer (`POST /v1/pairs`, API name `history`) and `hist` appears in the announced use list when the relay's status lists it (`src/peer/relay.rs:108-124`).
  - A history bot pairs with many people. Pairs with use `hist` count against the requesting person only, not against the bot, in `max_pairs_per_cert` (`src/peer/config.rs:57`).
  - The eligibility rules stay: with `registered_only` or `allowed_groups` the history bot must be registered, or a member of an allowed group, like any user (MB-6). `docs/history.md` says so.
- **FR-7.17** Connection use: one connection per requester, shared by all its history streams. The bot accepts bidirectional streams whose first byte is `6` and resets every other stream kind and every unidirectional stream. A connection without an open stream is closed after 60 s. On a Mumble reconnect, and when the person leaves the server, their connection is closed.
- **FR-7.18** Neither relay nor direct possible (`link = "off"`, no relay with `hist` on the server, relay refuses the bot, or the requester's setting forbids it): the offer is declined or never made, and Mumcord uses v1 over plugin data after at most 5 s (FR-16.10). Nothing is lost, it is only slow. Mumcord before 0.11.0 never sends an offer for history and uses v1 as today.

**Operator guidance (goes into `docs/history.md`):**

- *Easiest and recommended:* run the peer module with a mumpeer relay that allows history. The bot then needs no open port and no public address, and it works behind any home router or container network.
- *Direct:* choose it when the bot's machine has a public address. Open the UDP port range in the firewall for incoming traffic. Behind a home router, forward the same UDP ports to the bot's machine and name the router's public address; a changing home address needs the config updated, so the relay is the better choice there. In Docker, publish the range as UDP (`-p 40000-40007:40000-40007/udp`). The range size is the number of people who can *start* a direct connection in the same 10 seconds, not the number who can be connected; 8 ports are plenty for a community server.
- *Both:* people whose setting prefers the relay use the relay, people who allow direct connections reach the bot directly.
- Direct mode shows the bot's address to the people who connect to it. That is the address of a server the operator runs on purpose, so nothing private is revealed; the users' own addresses are shown to the bot only when their own Mumcord setting allows direct connections.

### 4.4 Serving v2 on the fast link (phase B)

Framing and messages are Mumcord's (`v2/wire.rs`, `docs/history-sync.md` "Framing"); the bot ports the encoder, the decoder and the holder logic of `core/fast.rs`, with the bot's floor in place of the client's 7 days.

- **FR-7.20** One request and its answer per stream. A frame is a 4-byte big-endian length and one Bovnar document of at most 1 MiB; the length is checked before anything is decoded. Every document has `v` (layout version, `1`) and `t`. Unknown entries are ignored; a higher `v` and every unknown `t` are answered with `deny` `unsupported`; a malformed document closes the stream. The last answer frame has `last` = true. In lists of sets every set carries all its entries and an absent optional one is written as `null` (section 12, difference 1).
- **FR-7.21** `list` (`c`, `before`, optional `after`, `limit` 1 to 500 with default 500, `dir` `back` or `fwd`): answered with `refs`: `n`, `more`, `floor` (FR-7.3, absent when the bot has no floor), and `m`, the references oldest first. `more` says that the bot has more messages in the asked range beyond the listed ones that this requester may read.
- **FR-7.22** Message reference `{k, ts}`: `k` is the first 16 bytes of SHA-256 over `mumcord-history-ref-v2`, the channel key, the sender (`cert:<hash>`, or `name:<name>`) and the normalized body with pictures in reference form, each followed by a zero byte, ported from Mumcord's `hash.rs` `ref_key` and proven with Mumcord's test vectors. `ts` is the stored send time. `k` is stored per message (section 7).
- **FR-7.23** `get` (`c`, `m` with at most 500 references): answered with `msgs`, records `{ts, n, h, b, k, src, e}`, split into frames of at most 1 MiB and 8 MiB in all. A reference matches a stored message when the channel is the same, `k` is equal and the times differ by at most 5 s; of several copies the nearest in time, the older one on a tie. References that match nothing the requester may read at that moment are left out silently. The bot keeps no answer between `list` and `get`.
- **FR-7.24** `src` is `1` for a message the bot got by backfill (its origin columns are set, FR-6.16) and `0` for one it recorded live. This closes OQ-4 of spec 06: Mumcord labels such messages "passed on by ‹bot›".
- **FR-7.25** `b` is the body with every inline picture in reference form (`data-mumcord-image="<sha256>:<size>:<type>:<width>x<height>"` in place of `src`), and `k` is the v1 content hash of the body with the pictures inline, as Mumcord sends it. A body is at most 8 KiB as sent.
- **FR-7.26** `blob` (`c`, `h` SHA-256 as hex text, `n` size): answered with `blob`, entry `d` = the bytes, at most 512 KiB. Mumcord's grant rule applies unchanged: only a picture of a message this requester was sent by the bot, for one hour after last use, in the channel it was sent for, and only while that message may still be read. Anything else is `deny` `not-allowed`.
- **FR-7.27** `deny` reasons: `not-allowed`, `locked`, `rate`, `busy`, `too-large`, `use-v1`, `unsupported`. A locked channel a requester only listens to is named `locked`; every other refusal by the access rules is `not-allowed`, so nothing else can be learned from the reason.
- **FR-7.28** Stream priority: the bot sends nothing but history, so no priority is set.

### 4.5 Pictures in stored messages (phase B)

Today the bot stores a body only when it is at most 8 KiB, pictures included, exactly as received. A message with a normal screenshot is therefore missing from the bot's history altogether. A full holder has to keep them.

- **FR-7.30** New key `record_images` (default `true`). When on, a message is recorded when its body **without** the picture data is at most 8 KiB and every inline picture (`<img src="data:image/…;base64,…">`) is at most 512 KiB decoded, of a type Mumcord's reference form names, with a readable pixel size. The whole message is at most 1 MiB. A message that fails one of these is skipped and counted, as oversized messages are today. With `record_images = false` the rule of FR-4.6 stays: bodies over 8 KiB are not recorded.
- **FR-7.31** Each picture is stored once per database, keyed by its SHA-256, with size, type and pixel size; the message body is stored in reference form. Pixel size is read from the picture's header without decoding the picture.
- **FR-7.32** v1 answers still carry complete bodies: the bot puts the pictures back inline and serves a message on v1 only when that body is at most 8 KiB, exactly as today. Messages with larger pictures are served on v2 only. Rows recorded before this epic keep working on both paths; their bodies are converted to reference form by the migration (section 7).
- **FR-7.33** A picture no stored message references any more (retention, size cap, deletion) is removed by the next retention run.
- **FR-7.34** The bot never fetches pictures from anyone: no link is followed, no full-size original is requested. Backfilled bodies arrive complete (the bot does not announce `histimg`) and follow the 8 KiB rule of FR-6.13.

### 4.6 Access rules and limits (all phases)

- **FR-7.40** Every v2 request, on both carriers, is checked on its own and again before content is sent, with exactly the rules of v1 (`answer_range`, `src/history/core.rs:414-426`, FR-4.13) and the floor of FR-7.3 in place of the 7 days:
  - the channel is a recorded channel;
  - channel messages only;
  - the requester receives the channel live right now and gets only messages from before the moment the bot saw it start to;
  - a locked channel only for a requester physically inside it;
  - an open answer ends when the requester leaves the channel or the server.
  The fast link can never give more than plugin data does.
- **FR-7.41** Identity: the requester is its Mumble session. The connection's client certificate must be the one the server reports for that session (the crate's pinning); without a match no connection exists. Requests for a channel are evaluated for the session the connection belongs to, never for a session named inside a request.
- **FR-7.42** New key `max_requesters` (default `8`, 1 to 64): how many people the bot serves over the fast link at the same time (MB-9; a Mumcord client serves 3). Per requester: 5 requests per second with a burst of 20, at most 4 open history streams, a stream without progress for 30 s is closed. Over a limit: `deny` `rate` or `busy`.
- **FR-7.43** Locked channels with channel passwords configured (`[[token]]`): `list`, `search` and `changes` are first answered with `chal` (`nonce`, 16 bytes, not the last frame); the requester sends `proof` (`macs`, at most 16 values of 32 bytes) on the same stream, computed and checked as in v1 (`src/history/proof.rs`, single-use nonce valid 10 s, the bot's own Enter permission confirmed). Because `get` and `blob` come on their own streams, a valid proof is remembered per requester and channel for 60 s and ends when the requester leaves the channel; without a fresh proof they are refused with `locked`. Without configured tokens the bot answers on presence only, as in v1.
- **FR-7.44** Size limits enforced by the bot on the fast link: frame 1 MiB, `list` 500 references, `get` 500 messages and 8 MiB, `blob` 512 KiB, `search` 50 hits, `changes` 1000 records (FR-16.43).
- **FR-7.45** v1 limits are unchanged (FR-4.15): one request per person per 5 s with a burst of 6, 3 open answers, 3 packets per second out. v2 requests on plugin data draw from the same per-person budget (FR-16.46).
- **FR-7.46** Logs carry counts, sizes, durations and errors only: no message text, no search query, no excerpt, no name, no certificate hash, no IP address of a requester.

### 4.7 Search (phase C)

- **FR-7.50** Request `search` (`c`, `q`, optional `before`, `limit` 1 to 50): answered with `hits`: `n`, `more`, and records `{m: {k, ts}, n, h, s}`, newest first. `s` is a plain-text excerpt of at most 300 bytes around the first match, cut at character boundaries, without HTML or pictures.
- **FR-7.51** Query rules, identical to Mumcord's local search (FR-16.32): the query is at most 128 bytes and is split at whitespace into at most 8 terms of at least 3 characters each. A message matches when its plain text (the normalization of `hash.rs`, case folded) contains **every** term as a substring. No operators, wildcards or regular expressions: every term is passed to the index as literal text, so nothing a user types is interpreted as query syntax. A query that breaks a rule gets `deny` `too-large` (too long, too many terms) or an empty `hits` (a term that is too short).
- **FR-7.52** Index: SQLite FTS5 with the trigram tokenizer over the normalized plain text of every stored message, written and deleted together with the message. A unit test proves that the bundled SQLite has FTS5 with the trigram tokenizer on every release target. Every candidate the index returns is checked again against the substring rule before it is sent, so the result is the same on every holder.
- **FR-7.53** Existing databases: the migration creates the empty index; the bot then fills it in the background, newest messages first, in batches of 500 messages with a pause between batches, without blocking recording or answering. Until it is complete, search answers from what is indexed and reports `more` only for what it has indexed; `docs/history.md` says that search is complete a few minutes after the first start of the new version. Progress is kept in the database so a restart continues.
- **FR-7.54** Privacy and access: the rules of FR-7.40 are applied **before** the search runs, and only the time range the requester may read is searched (from the floor to the moment it started receiving the channel). A search in a channel the requester may not read is refused exactly like a `list` there; it returns no hits, no excerpt and no count. The query is never logged and never stored.
- **FR-7.55** Limits: on the fast link a requester may search once per 2 s with a burst of 5, on top of FR-7.42. A search that runs longer than 2 s is cancelled and answered with `deny` `busy`. Searches run off the async runtime (blocking database work never stalls voice or protocol handling).
- **FR-7.56** Slow carrier: plugin data with data id `mumcord.history2`, envelope `{"v":2,"r":<request id>,"i":<chunk>,"last":<bool>}\n<slice>`, the reassembled payload being the same Bovnar document, at most 64 KiB per answer, paced with v1's 3 packets per second. Allowed there: `search` (20 hits), `list` (50 references) and `get` (20 messages) for the context of a hit, and from phase D `changes` (100 records). Everything else gets `deny` `use-v1`. Requests are accepted only from sessions that announced `hist2`.
- **FR-7.57** New key `search` (default `true`): `false` builds no index and answers `search` with `deny` `unsupported`. For operators who want a pure archive without lookup.

### 4.8 Changes: storage and serving (phase D)

Plumbing only. Who may author a change and how a client trusts it is Mumcord spec 21.

- **FR-7.60** Change log: one table of change records per database with an **epoch** (a random 64-bit value created with the database, stored once) and a **sequence number per channel** that rises by one per change and is never reused, also after records were removed (the next number is stored with the channel, not derived from the rows).
  - deleted: `{q, t: "del", m: {k, ts}, at, by}`
  - edited: `{q, t: "edit", m: {k, ts}, at, by, b: <new body>}`
  `m` always references the message as originally sent, also after several edits. `by` is the certificate hash of who did it, when known.
- **FR-7.61** Request `changes` (`c`, optional `since` `{e, q}`, `limit` 1 to 1000): answered with `changes`: `e`, `next`, `more`, `reset` and the records with a sequence number of at least `since.q`, oldest change first. `since` absent, or an `e` that is not the bot's epoch, lists from the start with `reset` = true. Only changes whose referenced message lies in the time range the requester may read are listed (FR-7.40, FR-16.42); `next` still moves past the ones left out.
- **FR-7.62** One internal function "apply change" is the only way a record is created. It takes the channel, the reference, the kind, the time, the optional author and, for an edit, the new body, and does everything below in one database transaction. In the main build nothing calls it until spec 21 defines the caller and its checks. The tester build (`mumbot-tester`) gets a subcommand that calls it on a database file, for the acceptance tests here and Mumcord's AC-16.21; the main build has no such command.
- **FR-7.63** Deleting: the message row is removed (its text is gone from the database, from the search index and, when nothing else references them, its pictures), and a **tombstone** is stored: channel, reference key, send time, deletion time. No text, no sender name. If the bot holds no such message, the tombstone is stored all the same.
- **FR-7.64** A deleted message is never served again: it is in no `list`, `get`, `search` or v1 answer, because the row no longer exists. And it **never comes back**: every message the backfill of spec 06 is about to store is first compared with the tombstones of its channel (same key, send times at most 5 s apart) and dropped and counted on a match. The check sits in the one place that stores backfilled messages (FR-6.14), so it holds for every path that could re-import. Live recording is not checked: a message somebody sends again is a new message.
- **FR-7.65** Editing: the stored message gets the new body, the edit time, and keeps the reference key of its original text; `list` and `get` serve the edited text with `e` = `{at, k: <original key>}`. A backfilled copy of the original text matches the kept original key and is dropped. The search index follows the new text.
- **FR-7.66** Pruning: a change record and a tombstone are removed when the send time of their message is older than `retention_days`. With unlimited retention they are kept for good (a tombstone is about 60 bytes). The count limit and the size cap never remove tombstones, so a message removed by count cannot be re-imported after it was deleted. Removing records never changes the epoch; a requester with an old cursor simply gets the later records.
- **FR-7.67** The epoch changes only when the database file is recreated. A requester then gets `reset`.

### 4.9 Transparency

- **FR-7.70** The comment notice (FR-4.17, FR-6.21) states the real limits. Fixed text, built from the config; channel names stay HTML-escaped:

  > **History bot**
  > This bot records the chat of ‹channels›, so Mumcord users can load messages from before they joined (history sync). ‹Kept› ‹Read› ‹Search› Private messages and voice are never recorded. ‹Backfill›

  | Part | Text |
  | --- | --- |
  | ‹Kept›, both limits | "Messages are kept for ‹N› day(s) (at most ‹M› per channel)." |
  | ‹Kept›, days only | "Messages are kept for ‹N› day(s)." |
  | ‹Kept›, count only | "The newest ‹M› messages per channel are kept, without a time limit." |
  | ‹Kept›, no limit | "Messages are kept without a time limit." |
  | ‹Read›, when `read_back_days` is set | "People who join can read the last ‹R› day(s)." |
  | ‹Search›, from phase C, when `search` is on | "Mumcord users can search the recorded messages of channels they are in." |
  | Pictures, from phase B, when `record_images` is on | "Pictures posted in the chat are stored with the messages." (placed after ‹Kept›) |
  | ‹Backfill› | unchanged from FR-6.21 |

- **FR-7.71** Nothing else is announced: the bot posts no chat messages about its work.

## 5. Config keys and defaults

```toml
[history]
channels = ["Lobby"]              # unchanged
exclude = []                      # unchanged
retention_days = 7                # 0 = unlimited; default 7              (phase A)
max_messages_per_channel = 5000   # 0 = unlimited; default 5000           (phase A)
read_back_days = 0                # 0 = everything kept; default 0        (phase A)
max_database_mb = 0               # 0 = no cap; default 0                 (phase A)
backfill = true                   # unchanged
link = "relay"                    # "off" | "relay" | "direct" | "both"   (phase B)
max_requesters = 8                # people served at once on the fast link (phase B)
record_images = true              # store inline pictures                  (phase B)
search = true                     # full-text index and search             (phase C)

[history.direct]                  # required when link is "direct" or "both"
addresses = ["203.0.113.5"]
ports = "40000-40007"
```

Unknown keys stay errors. A bot whose config is not changed keeps 7 days and 5000 messages; what changes for it without any edit is listed in section 11 ("Upgrade notes").

## 6. Storage growth

Honest numbers for operators, to be measured again during the build and written into `docs/history.md` (these are estimates):

| What | Rough size |
| --- | --- |
| One text message, with its indexes | 0.3 to 0.5 KB |
| The search index for it | about three times its text, 0.2 to 0.4 KB |
| One million text messages, searchable | about 1 GB |
| One picture | as large as it was sent: up to 128 KB on a server with default limits, never more than 512 KB |
| One tombstone | about 60 bytes |

Text alone will not fill a disk for years on a community server; pictures decide the size. The controls are `retention_days`, `max_messages_per_channel`, `max_database_mb`, `record_images` and `search`. `docs/history.md` gets a section "Disk usage" with these numbers, the SQL to see the size per channel and the picture count, how the size cap behaves, and how to compact by hand.

## 7. Data model and migration

Schema version 3 arrives with phase B, version 4 with phase C, version 5 with phase D. Each step follows the existing pattern (`src/history/store.rs:81-136`): the stored version is read first, each step runs once in one transaction, and **every existing row is kept**. A database written by a newer mumbot is still refused.

| Version | Change |
| --- | --- |
| 3 (phase B) | `message.ref_key` BLOB(16) with an index on (channel, ref_key); table `picture` (sha256 primary key, size, type, width, height, bytes); stored bodies converted to reference form; one `VACUUM` to switch to incremental auto-vacuum. `ref_key` of existing rows is filled in the same step (a database of the old limits holds at most 7 days) |
| 4 (phase C) | FTS5 table (trigram) keyed by message id; a progress marker for the background fill |
| 5 (phase D) | Table `meta` with the epoch; `channel_state.next_seq`; table `change` (channel, seq, kind, ref_key, sent_at, at, by_cert, body); table `tombstone` (channel, ref_key, sent_at, deleted_at); `message.edited_at`, `message.orig_ref_key` |

The second-hand marker needs no column: it is "origin columns set" (FR-7.24). Pictures follow the private file permissions of the database, because they are inside it. Before the migration to version 3 the bot logs one line that it is upgrading and how many messages it converts; `docs/history.md` recommends a copy of the file before the first start of the new version.

## 8. Security

- **Who can talk to the endpoint.** Relay mode opens nothing. In direct mode a UDP port is bound only after an offer that came through the Mumble server from a logged-in person with a certificate who receives a recorded channel, stays open for at most 10 s without a connection, and accepts exactly that person's certificate. A stranger on the internet cannot make the bot open a port and cannot complete a handshake on an open one.
- **Amplification and reflection.** The bot never sends packets to an address named in an offer (FR-7.14), so it cannot be used to aim traffic at a third party. On an open port QUIC itself answers an unverified address with at most three times what it received. Offers are limited to one running attempt per person and by the requester slots.
- **Resource exhaustion.** Bounded by design: requester slots, streams per requester, request and search budgets, frame and answer sizes, idle timeouts (FR-7.42 … FR-7.45, FR-7.55), the frame length checked before decoding, Bovnar nesting limited to 32 levels, every field validated for type, length and range before use. Search cannot be made to scan: terms have at least 3 characters, the index answers them, and a search is cancelled after 2 s. Database work for the fast link runs on its own connection so a long answer never blocks recording.
- **Untrusted input.** Everything from requesters (documents, references, queries, proofs, signalling, tokens) and from the relay is untrusted. Queries are passed to the index as literal text and to SQL as parameters only. Stored bodies stay untrusted HTML; the bot never renders them and Mumcord sanitizes on receipt. Excerpts are plain text.
- **What the fast link guarantees.** The data goes to the program that holds the certificate the Mumble server reports for that session, and nobody in between, the relay included, can read or change it. On the slow path the Mumble server forwards the data and could read it, search queries and excerpts included, exactly as with v1 today.
- **What stays true about trust.** The bot is not a notary. Backfilled messages are second-hand (spec 06, abuse case) and are now marked so (`src: 1`). A deletion removes the message from the bot; it cannot remove it from devices that already have it. A change record is only as trustworthy as the rule spec 21 will define; until then the bot creates none.
- **Privacy.** Longer retention means more personal data in one file. The notice states the retention and that the history can be searched; the database and its pictures are owner-only; logs never carry content (FR-7.46). Operators are reminded in `docs/security.md` that the file is the archive of their community and belongs in their backup and access rules.
- **Secrets.** No new secret. The bot's certificate is used for the link as it is used for the server; channel passwords never travel (proof only).

## 9. Impact on Mumcord

No change is needed in Mumcord beyond its own spec 16. Dependencies in the other direction:

- Phase B needs Mumcord's phase B code published (`mumcord-p2p` 0.11 with `RelayUse::History`) and the small `P2pConfig` addition for direct mode (section 4.2).
- Phases C and D follow Mumcord's phases D and E, which are **not built yet** (`docs/history-sync.md`: "`search` and `changes` … are answered with `deny` `unsupported` by a Mumcord client"; "the plugin-data carrier of v2 … is not built yet"). The bot is built against the spec text and Mumcord's test fixtures once they exist; where Mumcord's code then differs, the code wins and this spec is corrected.
- Alpha rule (FR-16.56): v2 may change incompatibly between Mumcord, mumbot and mumpeer by agreement. v1 and everything a standard Mumble server or the official client sees stay untouched.

## 10. Requirements for mumpeer (for that repository)

- **MP-1** A relay use `history` (wire name `hist`): accepted by `POST /v1/pairs`, listed in the status `uses` when allowed, switchable by the operator like the other uses, with its own limit (bandwidth or bytes per pair). History is bursty: a page is up to 8 MiB, then silence.
- **MP-2** A bot may be one end of a relay session: nothing in pairing or binding may assume both ends are Mumcord clients. The bot binds with its Mumble certificate like any user, and only as the answering side.
- **MP-3 (follows from MP-2, to confirm there)** Limits counted per certificate must not make one history bot, which pairs with many people, the bottleneck: count `history` pairs against the person who asked, or give the use its own per-certificate limit.

## 11. Documentation to update (with each phase)

- `docs/history.md`: "How long it is kept" (new ranges, read-back limit, size cap), new sections "Disk usage", "Fast link: relay and direct" (the guidance of section 4.3), "Pictures", "Search", "Edited and deleted messages"; the stored-fields table; the notice text; a pointer that Mumcord before 0.11.0 keeps working with 7 days.
- `docs/configuration.md` (`[history]`, `[history.direct]`), `docs/peer.md` (use `hist`, the pair limit, eligibility of the bot), `docs/security.md` (the endpoint, the archive, trust), `docs/modules.md` (peer and history in one process), `examples/history/` (an unlimited example and a relay example), `README.md`, `Dockerfile` comment on publishing UDP ports.
- `CHANGELOG.md` under Unreleased, with **upgrade notes**: (A) nothing changes without a config edit, except that the bot now answers `from = 0` within its own window; (B) the database is upgraded once, pictures are stored from now on (`record_images = false` turns it off), and the bot accepts relay connections when a relay offers history (`link = "off"` turns it off); (C) a search index is built in the background (`search = false` turns it off).
- `specs/04-history-specification.md` FR-4.2, FR-4.6, FR-4.7, FR-4.13, Q2, Q3 and `specs/06-history-backfill-specification.md` OQ-4 get pointers to this spec when the phases land.

## 12. Differences between Mumcord's spec 16 and its built code

Found on `train/0.11.0`; the code is what the bot follows.

1. **Optional entries in lists of sets.** Spec: a missing optional entry is absent. Code (`v2/wire.rs` module comment): Bovnar reads a list of sets only when every set has the same entries in the same order, so a message record always carries all entries and an absent one is written as `null`; decoders treat `null` and missing alike.
2. **Proof memory.** Spec FR-16.28: the holder is stateless between `list` and `get`. Code (`core/fast.rs`, `PROVEN_TTL_MS`): a password proof is remembered per requester and channel for 60 s, because `get` and `blob` arrive on their own streams; without it they get `deny` `locked`.
3. **`chal` and `proof` layout.** The spec only says "same computation". Code: `chal` carries `nonce` (16 bytes) and is not the last frame; `proof` carries `macs`, a list of at most 16 values of 32 bytes.
4. **`refs.more`.** Spec: "older messages exist that this requester may read". Code and `docs/history-sync.md`: more messages exist *in the asked range* beyond the listed ones (older for `back`, newer for `fwd`).
5. **`list.limit`.** Spec: `limit` ≤ 500. Code: optional, default 500, `0` is malformed, a larger value is cut to 500.
6. **`blob`.** Spec table: answer "`blob`". Code: the bytes are in entry `d`; `h` in the request is hex text (the general rule "binary fields are byte values" does not apply to it); a size of `0` is malformed and one over 512 KiB is refused as too large.
7. **Unreadable references in `get`.** Spec: served "only if the access rules allow it". Code: such references are left out silently; the requester counts a listed but undelivered reference as dealt with.
8. **Old relays.** Spec FR-16.8: a relay that does not list `hist` is treated like one that does not list another use. Code (`peer.rs`, `RelayAnnouncement::allows`): an announcement without any use list (older bot) allows the old uses but never `hist`.
9. **Stream priority.** Spec FR-16.47: "lower priority than media". Code (`link.rs`): QUIC stream priority `−1`.
10. **Who is asked fast.** Spec FR-16.7: `hist2` in the hello. Code and docs: the holder must announce `hist2` **and** `p2p`.
11. **Field caps.** Not in the spec. Code: sender name at most 512 bytes, certificate hash at most 128 hex characters, type name at most 32 bytes.
12. **Unknown deny reasons** read as `unsupported` (code); the spec does not say.
13. **Not built yet:** `search`, `changes`, the plugin-data carrier `mumcord.history2`, the change log, tombstones and the search index (Mumcord phases D and E). The spec text is the only source for them.
14. **A statement about mumbot in spec 16, section 1.1:** "No QUIC endpoint (no `quinn` dependency)". The first half is right. `quinn` is not a direct dependency, but it is already in every mumbot build through `mumcord-p2p` (`Cargo.toml:35`), which makes reuse cheaper than that sentence suggests.

## 13. Phases

One fresh agent per step. Each step is verifiable on its own against `testenv/`; documentation and changelog go with each.

| Phase | Step | Content | Verified by |
| --- | --- | --- | --- |
| **A** | A1 | Config: `0` = unlimited, new ranges, `read_back_days`, `max_database_mb`; retention and size cap (FR-7.1, 7.2, 7.5, 7.7, 7.8) | AC-7.1, AC-7.3, unit tests |
| | A2 | Floor in the v1 holder in place of the 7-day clamp; notice text (FR-7.3, 7.4, 7.70) | AC-7.2, AC-7.4 |
| | A3 | Clean shutdown (FR-7.9) | AC-7.5 |
| **B** | B1 | Dependency bumps; schema version 3: `ref_key`, pictures, auto-vacuum (FR-7.6, 7.22, 7.30 … 7.34, section 7) | AC-7.6, AC-7.7 |
| | B2 | v2 wire format and holder logic as pure code, with Mumcord's fixtures (FR-7.20 … 7.27, 7.40 … 7.45) | unit tests of AC-7.16 |
| | B3 | Endpoint in relay mode, hello features, peer module follow-ups (FR-7.10 … 7.13, 7.15 … 7.18) | AC-7.8, AC-7.10, AC-7.11 |
| | B4 | Direct mode, after the `mumcord-p2p` addition (FR-7.14) | AC-7.9 |
| **C** | C1 | Schema version 4, index and background fill, `search` on the fast link (FR-7.50 … 7.55, 7.57) | AC-7.12 |
| | C2 | Slow carrier `mumcord.history2` for search and its context (FR-7.56) | AC-7.13 |
| **D** | D1 | Schema version 5, change log, tombstones, "apply change", tester subcommand, backfill check (FR-7.60, 7.62 … 7.67) | AC-7.14 |
| | D2 | `changes` on both carriers (FR-7.61) | AC-7.15 |

Order: A first; it needs nothing from Mumcord and already answers issue #89's first half (with Mumcord 0.11.0 requesters paging over v1). B1 and B2 can run in parallel. C and D need B; D can run beside C. B4, C and D wait for their Mumcord counterparts (section 9).

## 14. Acceptance criteria (verifiable against `testenv/`)

Live tests in `tests/history_live.rs` (and a new `tests/history_v2_live.rs`), run with `MUMBOT_LIVE=1 cargo test --features tester -- --ignored --test-threads=1` against `testenv/up.sh`. As in the existing tests, the requester is a scripted test client that plays a Mumcord client; for v2 it uses `mumcord-p2p` as the offering side (loopback addresses allowed, as the crate offers for tests). Old messages are created by writing back-dated rows into the bot's database before it starts. The relay criteria need a local mumpeer next to the test server (an optional `testenv` profile; nothing changes on the Mumble server) with the bot's peer module. Never a public server.

**Phase A**
- **AC-7.1** `retention_days = 0` and `max_messages_per_channel = 0` are accepted; a database with messages 30 days old and 6000 messages in one channel loses nothing in a retention run. With the defaults, the same database is cut to 7 days and 5000.
- **AC-7.2** With unlimited retention and 30 days of Lobby messages, a test client that joins Lobby and sends `areq` with `from = 0` gets an `avail` covering all 30 days, and pages back through all of them with `hreq`/`get` in pages of 500 by lowering `to`, each message exactly once. A client that asks for the last 7 days gets what it got before this epic.
- **AC-7.3** `max_database_mb = 16` with more data than that: after a retention run the oldest messages across channels are gone, the size is below the cap, and one warning with a count (no content) is logged.
- **AC-7.4** `read_back_days = 14` with 30 days stored: `avail` and the pages end at 14 days; the 30-day-old rows are still in the database. The bot's comment shows the texts of FR-7.70 for this config.
- **AC-7.5** `SIGTERM` to a running bot: it exits with code 0 within 5 seconds and the database has no leftover `-wal` content; a restart finds the "live until" time of that moment.

**Phase B**
- **AC-7.6** A version 2 database with messages, some with small inline pictures, is opened by the new version: every row is still there, has a `ref_key` equal to the value Mumcord's `ref_key` gives, v1 answers for it are byte for byte what they were, and the schema version is 3. A second start changes nothing.
- **AC-7.7** A message with a 100 KB inline picture posted to Lobby is recorded; with `record_images = false` it is not.
- **AC-7.8** Relay: with the peer module and the local mumpeer allowing `hist`, the scripted client offers with `rl` only, both sides receive the token, and over the relayed link `list` returns the references (with `floor` absent for unlimited settings and present with `read_back_days = 14`), `get` returns exactly the asked messages with `src` 0 for recorded and 1 for backfilled ones, and `blob` returns the picture of AC-7.7 with matching hash and size. A plugin-data log on a third client shows no `mumcord.history` `part` packets for it.
- **AC-7.9** Direct: with `link = "direct"` and a loopback address and port range configured, the same exchange works over a direct connection; a UDP probe to the range before the offer and 15 s after an unanswered one finds no open port; a connection attempt with another certificate fails.
- **AC-7.10** Access rules on the fast link: a client that neither is in Lobby nor listens to it gets `deny` `not-allowed` for `list`, `get` and `blob`; messages from after the client joined are never listed; a `blob` for a picture the client was never sent is refused; a client that only listens to a password channel gets `deny` `locked`; inside it, `list` gets `chal` and continues after a valid `proof`, a wrong proof gets `deny`, and a `get` without a proof in the last 60 s gets `deny` `locked`.
- **AC-7.11** Fallback and compatibility: with `link = "off"` the bot announces neither `p2p` nor `hist2`, declines nothing because no offer is made, and AC-7.2 still passes; with `link = "relay"` and no relay on the server an offer is declined with `unavailable` and v1 still works; an offer from a client without `hist2` in its hello is declined; a 5th stream and requests beyond the budget get `deny` `busy` or `rate`.

**Phase C**
- **AC-7.12** Search on the fast link: a word that occurs only in 20-day-old Lobby messages is found, newest first, with excerpts of at most 300 bytes that contain no HTML; two terms must both occur; a 2-character term finds nothing; a word that occurs only in a channel the client may not read, or only in messages older than `read_back_days`, returns no hit, no excerpt and no count; text such as `"a" OR b*` is searched literally. On a database migrated from version 3, the same search succeeds once the background fill has finished, and recording kept working during the fill.
- **AC-7.13** The same search over plugin data `mumcord.history2` returns at most 20 hits in reassembled slices; `list`/`get` for the context of a hit work with their small limits; a page `list` with `limit` 500 there gets `deny` `use-v1`. The bot's log of the whole run contains neither the query nor any message text.

**Phase D**
- **AC-7.14** With the tester subcommand a deletion is applied to one recorded Lobby message: it is gone from the `message` table and the search index, a tombstone without text exists, and `list`, `get`, `search` and the v1 flow no longer return it. A second history bot that still holds the message stays online while the first bot is restarted with a gap covering it: the backfill does not store it again (count unchanged, one dropped message counted). An edit applied the same way is served with the new text and `e`, and a backfilled copy of the original text is dropped.
- **AC-7.15** `changes` without `since` returns both records in order with the bot's epoch and `next`; asked again with that cursor it returns nothing new; after one more change only that one; with an unknown epoch it returns everything with `reset`. A client that may not read the channel gets `deny`; a change whose message is older than the client's floor is not listed. The same over plugin data with at most 100 records.

**General**
- **AC-7.16** Unit tests (no server): config ranges and `0`; the floor from every combination of the three keys; the size cap; encoding and decoding of every v2 message against Mumcord's fixtures, including `null` entries, a higher `v`, an unknown `t`, an oversized frame and nesting beyond 32 levels; `ref_key` against Mumcord's vectors; reference matching with the 5 s rule and the nearest-copy rule; the query rules; sequence numbers that are never reused after pruning; the migrations 2 → 3 → 4 → 5 with all rows kept; rate and stream limits; the notice texts.
- **AC-7.17** An official Mumble client in the same channel sees no stray text or errors during any of the above, and the server log shows no rejected messages. `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and `cargo test` pass without and with `--features tester`, and the static musl builds still link.

## 15. Decision log

| # | Question | Decision | Why |
| --- | --- | --- | --- |
| D1 | How is "unlimited" written? | `0` for `retention_days` and for `max_messages_per_channel`; the old values stay the defaults. | Product owner; the wording of issue #89. |
| D2 | Link: reuse `mumcord-p2p` or write our own? | Reuse, with a small addition to the crate for direct mode. | Same licence, already a dependency, the security-critical code exists once (section 4.2). |
| D3 | How far back may people read? | One number, `read_back_days`, for everyone; default `0` = everything kept. | Product owner (one number). An operator who extends the retention expects people to see it; a second key that silently hides it would look like a bug. See OQ-1. |
| D4 | Which link is on by default? | `"relay"`: used when a relay on the server offers history, otherwise nothing happens. Direct is off until the operator names address and ports. | MB-5 (direct off by default). The relay needs no open port and reveals nothing. |
| D5 | One fixed UDP port or a range? | A small range, one port per connection attempt. | It needs only a small option in the shared crate, and a port is open only while a known person connects. One shared port would need a new listener mode in the crate. See OQ-3. |
| D6 | Does the bot dial requesters? | Never. | MB-4; it cannot be used to send traffic to third parties. |
| D7 | Pictures? | Stored once by hash inside the database, served with `blob`; default on. | Without them a history "forever" has a hole wherever someone posted a screenshot. See OQ-2. |
| D8 | Search engine? | SQLite FTS5 with the trigram tokenizer, every hit re-checked as a substring. | Mumcord QA-16.18; same results on every holder, every language, no new dependency. |
| D9 | Sequence numbers for changes? | Per channel, counter stored with the channel; one epoch per database. | Never reused after pruning; independent of clocks (Mumcord QA-16.16). |
| D10 | What does "deleted" mean in the bot? | The row and its text are removed; a text-free tombstone stays and blocks re-import. | #91: must not reappear through sync or backfill. Keeping the text would not be a deletion. |
| D11 | Who creates changes? | Nobody in the main build until Mumcord spec 21; one internal function and a tester-only command. | Product owner: plumbing only. An unverified source must not be able to erase the archive. |
| D12 | Size cap? | Optional `max_database_mb`, off by default, oldest messages first across channels. | A safety net for "unlimited"; off keeps the promise of unlimited. |
| D13 | Schema steps? | One schema version per phase (3, 4, 5). | Each phase is verifiable alone and no table exists before the code that uses it. |
| D14 | Shutdown? | Handle `SIGTERM` / `SIGINT` in phase A. | A long-lived archive and open connections should close properly; containers stop faster. |

## 16. Open questions (each with the default that is built unless decided otherwise)

- **OQ-1 Default of the read-back limit.** Default built: `0`, people may read everything the bot keeps. Alternative: `7`, so a longer retention shows only after a second, deliberate key. Affects only operators who raise the retention.
- **OQ-2 Pictures on by default.** Default built: `record_images = true` from phase B, announced in the notice and the upgrade notes. Alternative: off by default, which keeps existing bots' disk use unchanged but leaves picture messages out of the history.
- **OQ-3 Port range or one port for direct mode.** Default built: a range (`ports = "40000-40007"`). One fixed port is nicer for firewalls but needs a larger change in `mumcord-p2p`; it can follow without a config break (a range of one port is already valid).
- **OQ-4 Messages with pictures on v1.** Default built: served on v1 only when the complete body is at most 8 KiB, as today; larger ones need v2. Alternative: send reference-form bodies to v1 requesters that announce `histimg` and `hist2` and let them fetch pictures with `blob`. Needs confirmation from Mumcord that its grant rule covers messages sent over v1.
- **OQ-5 Who authors changes (Mumcord OQ-16.4, spec 21).** Default built: nobody; "apply change" has no caller in the main build. Phase D can ship as plumbing or wait and ship together with spec 21; default: ship the plumbing.
- **OQ-6 Backfill reach beyond 7 days.** Another history bot could now fill a gap older than 7 days. Default built: unchanged (7 days, spec 06), because the bot's requester stays on v1 and a longer reach widens the room for planted messages.
- **OQ-7 Number of people served at once.** Default built: `max_requesters = 8`. Raise the default if a community of several hundred shows queues in practice.
- **OQ-8 mumpeer limits for a bot (MP-3).** Default assumed: the relay counts history pairs against the asking person. To be confirmed in the mumpeer repository before B3 is tested against a real relay.
- **OQ-9 Timing against Mumcord.** Phases C and D are specified from Mumcord's spec text because its code for search and changes does not exist yet. Default: build A and B now, start C and D when Mumcord's fixtures for them exist, and correct this spec where the code differs.
