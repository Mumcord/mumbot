# History bot

Mumble servers keep no chat history: whoever was offline misses what was said. Mumcord clients
fill those gaps among each other with **history sync**: a Mumcord user who joins or follows a
channel asks the other Mumcord users on the server for the messages from before they arrived.
That only works while someone who saw the messages is online.

The history module is that someone, around the clock. It sits on the server as an ordinary
Mumble client, records the chat of the channels you choose and answers Mumcord's history sync
requests exactly like a Mumcord client with "Share my channel history" switched on. Mumcord needs
no change and nothing is installed or changed on the server. Spec:
[`specs/04-history-specification.md`](../specs/04-history-specification.md).

How long the bot keeps the chat is your choice, up to forever
([How long it is kept](#how-long-it-is-kept), spec:
[`specs/07-history-v2-specification.md`](../specs/07-history-v2-specification.md)). Mumcord
before 0.11.0 asks for at most 7 days and keeps working as before; newer versions load older
messages page by page, and quickly over the [fast link](#fast-link-relay-and-direct) when the
server has a relay that allows it or the operator opened a UDP port for direct connections.

## Run it

```toml
[server]
host = "mumble.example.org"
name = "History"          # shown to everyone; pick a name that says what the bot does
channel = "Lobby"         # where the bot sits

[history]
channels = ["Lobby", "Raid"]
```

```bash
mumbot history --config bot.toml               # alone
mumbot run --config bot.toml --modules history,webhook   # with other modules, one bot user
```

- The server must be Mumble 1.4 or newer (plugin data and channel listeners).
- The bot sits in `server.channel` and **listens** to every other recorded channel (Mumble's
  channel listeners), so it receives their chat without moving. It needs the "Listen"
  permission there (granted to everyone by default) and, if the server limits listeners per
  user, enough of them.
- The channel list is resolved at every login. A channel created later is picked up at the next
  login (restart the bot).
- Every key is described in [configuration.md](configuration.md#history-the-history-bot).

## What is recorded

Only channel messages of the recorded channels: `channels` minus `exclude` (`"*"` in `channels`
means every channel). For each message the bot stores one row in its SQLite file:

| Field | Content |
| --- | --- |
| channel | The channel's path below the root, for example `Lobby` or `Lobby/Sub`. |
| sent_at | When the bot received the message (Unix milliseconds); Mumble has no server timestamps. For a [backfilled](#filling-gaps-after-downtime) message: the send time the holder supplied, corrected for the holder's clock, so the message sorts into its real place. |
| sender_name | The sender's name at that moment. |
| sender_cert | The SHA-1 hash of the sender's client certificate, if they have one. |
| body | The message HTML as received: text, formatting, links, quotes and replies, and image references (`<img src="…">`). Inline pictures are stored once each in the table `picture` and replaced in the body by a reference (`data-mumcord-image="<sha256>:<size>:<type>:<width>x<height>"`); the bot puts them back before it sends a body over plugin data, so that path sees the body exactly as received. |
| ref_key | The message's reference key of history sync v2 (16 bytes over channel, sender and text), computed exactly as Mumcord does. |
| origin_name | Empty for messages the bot recorded itself. For a backfilled message: the name of the person whose client supplied it. |
| origin_cert | Empty for recorded messages. For a backfilled message: the SHA-1 hash of that person's client certificate. |
| backfilled_at | Empty for recorded messages. For a backfilled message: when the bot stored it (Unix milliseconds). |

Next to the messages the bot keeps one row per recorded channel in the table `channel_state`:
until when it received the channel live (`live_until`) and the gap it still asks others for
(`gap_from`, `gap_to`, `gap_attempts`). The table `picture` holds each stored picture once: its
SHA-256, size, type (png, jpeg, gif or webp), pixel size and bytes; `message_picture` links the
messages to them. A picture no message uses any more is removed by the next retention run.
The table `holder_cursor` keeps, per certificate of a person whose change list the bot read and
per channel, where it stopped reading (that list's epoch and next sequence number) and when; no
names, no texts.

An older database is upgraded at the first start of the new version; all messages are kept. The
upgrade to schema version 3 (this version) converts every stored picture to the form above,
computes the reference keys and compacts the file once, which can take a moment on a large
database; the bot logs one line before it starts. Make a copy of the file before the first start
of a new version. A database written by a newer mumbot is refused.

Never recorded:

- **Private messages**, whatever the channel list says.
- **Voice**: the bot stores no audio.
- Messages from the server itself and channels outside the list.
- Messages whose text without the pictures is larger than 8 KB, pictures larger than 512 KB, and
  messages larger than 1 MB in all. With `record_images = false`, every message larger than 8 KB
  (as before this version, which leaves messages with a screenshot out).

**Pictures** (`record_images`, on by default): a message with inline pictures is recorded and
each picture is stored once per database, however often it was posted. Over plugin data (v1) a
message is sent only when its complete body, pictures included, is at most 8 KB, as before;
larger ones reach Mumcord 0.11 and newer over the fast link, the picture fetched separately and
only by someone who was sent that message. The bot never follows a link and never asks anyone
for a picture; it keeps what it saw in the chat.

The bot logs no message texts, names or certificate hashes, only counts and errors.

## How long it is kept

| Key | Default | Range | Meaning |
| --- | --- | --- | --- |
| `retention_days` | 7 | 0, or 1 to 36500 | Days a message is kept. `0` = no time limit. |
| `max_messages_per_channel` | 5000 | 0, or 1 to 100000000 | Newest messages kept per channel. `0` = any number. |
| `read_back_days` | 0 | 0, or 1 to 36500 | How many days back people may read. `0` = everything the bot keeps. |
| `max_database_mb` | 0 | 0, or 16 and more | Size cap of the database in MiB. `0` = no cap. |

A bot whose config is not touched keeps 7 days and 5000 messages per channel, as before. For a
chat history without an end, set both `retention_days = 0` and `max_messages_per_channel = 0`
and read [Disk usage](#disk-usage) first.

**Keeping.** Messages older than `retention_days` and, per channel, all but the newest
`max_messages_per_channel` are deleted at start, every hour and right after a new message
exceeds the count. With `0` that part of the retention is skipped.

**Reading.** `read_back_days` is one number for everyone: nobody gets a message older than it
from the bot, whatever they ask for. It limits reading, not keeping: older messages stay in the
database and become readable again when you raise the number or set it back to `0`. Without it,
people can read everything the bot keeps (within the rules of
[Who gets the history](#who-gets-the-history)). A value longer than `retention_days` adds
nothing, because the older messages are deleted anyway.

**Size cap.** `max_database_mb` is a safety net against a full disk for a bot that keeps
everything. When the data in the database is larger than the cap, the hourly retention deletes
the oldest messages of the whole database, oldest first across all channels, until the size is
below 90 % of the cap, and logs one warning with the number of deleted messages. Without the
cap nothing is ever deleted for size.

To delete everything at once, stop the bot and delete the database file (and its `-wal` and
`-shm` files next to it). Taking a channel off the list stops recording it; its rows are deleted
by the retention within `retention_days` (with `retention_days = 0` they stay until you delete
them, see [Disk usage](#disk-usage)).

## Disk usage

Rough numbers, measured with the bot's database format:

| What | Size |
| --- | --- |
| One text message with its index | 0.2 to 0.5 KB (0.16 KB for a short line, 0.45 KB for 300 characters) |
| One million text messages | 0.2 to 0.5 GB |
| A message with a small inline picture | as large as it was sent, at most 8 KB (larger messages are not recorded) |

Text alone does not fill a disk for years on a community server. What you can turn:
`retention_days`, `max_messages_per_channel` and `max_database_mb`.

How much each channel holds (stop the bot first, or work on a copy of the file):

```bash
sqlite3 history.sqlite3 "SELECT channel, COUNT(*) AS messages, SUM(LENGTH(body)) / 1024 AS text_kb,
  date(MIN(sent_at) / 1000, 'unixepoch') AS oldest FROM message GROUP BY channel ORDER BY text_kb DESC"
```

The size the cap compares against is the data in use, not the file size:

```bash
sqlite3 history.sqlite3 "SELECT (page_count - freelist_count) * page_size / 1048576 AS used_mb,
  page_count * page_size / 1048576 AS file_mb FROM pragma_page_count(), pragma_freelist_count(), pragma_page_size()"
```

Deleted messages free space inside the file: the bot reuses it for new messages, but the file
itself does not shrink. To hand the space back to the disk, compact the file by hand with the
bot stopped (it needs about the file's size as free space while it runs):

```bash
docker compose stop mumbot
sqlite3 history.sqlite3 "VACUUM"
docker compose start mumbot
```

To remove one channel's messages, for example after taking it off the list with unlimited
retention: `sqlite3 history.sqlite3 "DELETE FROM message WHERE channel = 'Lobby/Old'"`, again
with the bot stopped.

**Stopping the bot.** On `SIGTERM` (what `docker stop` and systemd send) or Ctrl+C the bot stops
answering, stores until when it received its channels, writes everything into the database file
and exits with code 0 within 5 seconds. A hard kill or a power cut stays safe (SQLite's
write-ahead log), it only leaves the `-wal` file to be folded in at the next start.

## Search

Mumcord 0.11.0 and newer can search what the bot recorded. The bot keeps a full-text index of
the plain text of every message (SQLite FTS5 with the trigram tokenizer; markup and pictures are
never indexed) and answers a `search` on the fast link (at most 50 hits) and over plugin data
(`mumcord.history2`, at most 20 hits, for Mumcord clients without a fast link). The rules are
Mumcord's own, so every holder finds the same:

- A query is split at spaces into at most 8 terms of at least 3 characters (at most 128 bytes in
  all); shorter words are left out. A message matches when its text contains every term,
  ignoring case. Nothing is query syntax: quotes, `OR` or `*` are searched as typed.
- Hits come newest first, with the sender and an excerpt of at most 300 bytes of plain text
  around the first match. The context of a hit is read with small `list` and `get` requests.
- Only what the person may read is searched: a channel they receive, a locked one only from
  inside (with a recent password proof when the bot holds channel passwords), only messages from
  before they joined, and nothing older than `read_back_days`. A search in a channel they may not
  read is refused like a `list` there, without hits or counts.
- A search runs at most 2 seconds; one person may search 5 times at once and then once every
  2 seconds on the fast link; over plugin data searches share the request budget of history
  sync. The query is never logged or stored.
- Searches run on a read-only database connection of their own, so recording and answering
  never wait for a search.

After the update the index of the messages stored so far is built in the background, newest
first, 500 messages every quarter of a second; recording and answering go on meanwhile. Search
is complete a few minutes after the first start of the new version and finds what is indexed
until then. `search = false` keeps no index (it is emptied) and refuses every search.

The index adds roughly as much as the text itself to the file (the trigram positions of every
character; it keeps no copy of the text). One million searchable text messages need about 0.5
to 1 GB.

## Edited and deleted messages

Mumcord 0.11.0 lets people edit (within 24 hours) and delete their own messages. Their Mumcord
tells the bot with a change notice (plugin data `mumcord.msgedit`; the bot's hello lists
`msgedit`). The bot carries a notice out only when the certificate the server reports for the
sender is the certificate the message was recorded with, so nobody can change another person's
messages. A guest without a certificate cannot be told apart from someone who took their name
later; their notices are ignored. Notices beyond one every 2 seconds per person (a burst of 10),
revisions that are not newer, edits after 24 hours and edits that add or remove pictures are
dropped and counted, never shown.

- **Deleted**: the message, its search entry and (with the next retention run) its pictures are
  removed from the database. A deletion marker without text or name stays (channel, reference
  key, send time, deletion time). The message is never served again, on any path, and never comes
  back: a backfill offering it again is dropped and counted.
- **Edited**: the stored text is replaced, no earlier version is kept, and the search index
  follows the new text. Mumcord users get the new text with the time of the edit and the key of
  the original text. A backfilled copy of the original text is stored in its edited form, or
  dropped when the edited message is already there.
- **Change log**: every change the bot verified itself is written to its change log and served
  with `changes` (on the fast link up to 1000 records, over plugin data up to 100), so Mumcord
  users who were away learn of it. Each database has a random epoch and one rising sequence
  number that is never reused; a requester with an old cursor gets the newer records, one with an
  unknown epoch the whole log with `reset`. Deletion records are listed whatever the read-back
  limit (they carry no text), edit records outside what the requester may read without their
  text. Records are kept at least 90 days after the change; with unlimited retention for good.
  Deletion markers go with the retention, never with the count limit or the size cap.
- **Catching up after downtime**: notices sent while the bot was away never reached it, but the
  Mumcord clients that saw them keep them in their own change lists. The bot asks every person
  with a certificate whose hello lists `hist2` for their list (`changes` over plugin data
  `mumcord.history2`), for each recorded channel both receive: when the bot starts receiving the
  channel (after its login, a move or a new listen) and when the person says hello, at most every
  10 minutes per person and channel. It reads on from where it stopped last time (a cursor per
  certificate and channel, forgotten after 90 days unused), up to 10 answers in a row.
- **Only the author's word counts**: a record whose author is the person asked comes from the
  author's own Mumcord and is carried out like a notice; an edit counts when it was made within
  24 hours of sending, however late the bot learns of it. Every other record is passed on by
  someone else and is treated with care:
  - a passed-on deletion of a message the bot recorded itself hides it at once (it is no longer
    served or found) and erases its text when the author's own list confirms the deletion, or
    after `unconfirmed_deletion_days` (default 30). When a deletion hid something, the authors
    present are asked for their own lists at once;
  - a passed-on edit never replaces a text the bot recorded itself;
  - a backfilled copy was passed on already: a deletion erases it, an edit replaces its text and
    it then counts as coming from the person who passed the edit on;
  - nothing passed on enters the bot's change log or is served to others.

People who already saw a message keep it: those on other Mumble clients, older Mumcord versions,
and anyone who copied it. The bot's comment says so.

For tests, the tester build carries a change out on a database file without a server
(`mumbot history-change --database FILE --channel Lobby --key <32 hex> --sent-at <ms> --by
<certificate hash> [--edit BODY]`, with the bot stopped) and sends a notice for a message it
sent itself (`mumbot msg-edit --text HTML --sent-at <ms> [--edit HTML] --to NAME`). It also
plays a dishonest history holder that serves invented change records of someone's messages
(`mumbot history-forge --author NAME --record JSON …`, see [cli.md](cli.md)).

## Reactions

Mumcord lets people react to messages with emoji. Their Mumcord tells the others with a
reaction notice (plugin data `mumcord.react`; the bot's hello lists `react`), and the bot
records the reactions in the channels it records, so Mumcord users who were away see them later.

- **Only the sender's own reaction**: a notice never names who reacted; it is always the person
  whose certificate the server reports for the sender. So nobody can add or remove a reaction in
  someone else's name. Guests without a certificate are never recorded. Private chats never
  reach the bot.
- **Checks**: a reaction must be exactly one emoji in its fully-qualified form (the emoji list
  of Unicode's Emoji 18.0, as in Mumcord). A message takes at most 20 different emoji, one person
  at most 10 on one message. Notices beyond 2 per second per person (a burst of 20) are dropped.
  Everything refused is counted, never shown; the log names only the kind of refusal, never an
  emoji, a message, a name or a certificate.
- **Kept with the message**: a reaction names its message as originally sent, so it stays when
  the message is edited. Reactions go with their message (retention, count limit, size cap), and
  after 90 days if their message never reached the bot. A removed reaction is remembered for 90
  days, so an older "added" that arrives late cannot bring it back; of two changes the later
  wins, on a tie "removed".
- **Deleted messages**: when the author deletes a message, its reactions and their records go
  with it, and reactions that arrive later for it are dropped.
- **Served with `changes`**: every reaction state the bot stores is a `react` record in its
  change log, sharing the sequence numbers of edits and deletions. Reaction records go only to
  people whose hello lists `react` (older Mumcord versions never see them) and, like messages,
  only for messages they may read from the bot (the read-back limit and the access rules of
  [Who gets the history](#who-gets-the-history)). In an answer that holds reaction records,
  every record carries the same entries (`q, t, m, at, by, rev, qk, b, e, on`; `null` where one
  does not apply), as Bovnar lists need.
- **Only first-hand**: after downtime the bot takes a reaction from someone's change list only
  when it is their own; what they pass on about other people's reactions is used for nothing and
  never served.
- **Nowhere else**: messages are served without their reactions everywhere (history sync v1 and
  v2 messages, search); reactions travel only as `react` records.

For tests, the tester build reacts and unreacts live, also with floods and invalid emoji
(`mumbot react --text HTML --sent-at <ms> --emoji E … [--author NAME] [--remove] [--count N]
--to NAME`), and its dishonest holder serves invented reaction records (`"react"` in a
`history-forge` record, see [cli.md](cli.md)).

## Filling gaps after downtime

While the bot is offline (maintenance, crash, network loss), people keep chatting and the bot
misses those messages. When it is back, it asks the Mumcord users on the server for them, the
same way a Mumcord client asks another client (history sync, packet version 1). Nothing changes
in Mumcord or on the Mumble server. Switch it off with `backfill = false` in `[history]`; the
bot then never asks and ignores every answer.

**What it asks for**

- Only the recorded channels (`channels` minus `exclude`) that it receives live again, and only
  the time it was really away: from the last moment the server answered it (stored at least
  once a minute, minus 5 seconds of clock tolerance) to the moment it received the channel
  again. Never further back than `retention_days`, and never more than 7 days, also when the
  bot keeps messages longer or without a time limit: other Mumcord clients do not answer for
  more.
- A channel the bot has never recorded before (first start, a channel newly added to
  `channels`, a renamed channel, a deleted database) has no gap: nothing is asked.
- Only people with "Share my channel history" switched on in Mumcord answer, and only for
  messages from before the bot's current session. Another history bot on the same server
  answers too: two bots fill each other's gaps.

**When it asks**

- 10 seconds after every login (start and reconnect), then again 10 minutes, 1 hour, 6 hours
  and 24 hours after it returned, for people who saw the missed messages but were not online
  when the bot came back. After that the gap is closed. If the bot goes offline again before
  that, the gap grows to the new return and the retries start again.
- One channel after the other, at most one round every 20 seconds. A round is one small packet
  to every user (`areq`), then a hash list from the up to 3 people with the most messages who
  have a client certificate (`hreq`), then the messages the bot does not have yet (`get`). A
  round carries at most 500 messages; an attempt runs at most 4 rounds (2000 messages) per
  channel, and the next retry continues.
- Recording and answering others go on while the bot asks.

**What it stores**

- A message is stored only if it answers the bot's own request to exactly that person, lies
  inside the asked time span, is at most 8 KB, and has a well-formed sender. Everything else is
  dropped and counted in the log line (`history: backfill asked for missed messages`, with
  counts only).
- Duplicates are recognized with Mumcord's rules: the same message stamped up to a second
  apart, or the same sender and text within 5 seconds. A message the bot already has is never
  stored twice.
- Clocks that run wrong: every holder sends its clock with its summary (`now` in `avail`). When
  it is off from the bot's by more than a second (up to 7 days), the bot shifts that holder's
  send times by the difference before comparing and storing them, so a holder whose clock runs
  20 seconds or 5 minutes wrong brings no duplicates and its messages sort into their real
  place. Holders that send no clock (older Mumcord and Mumbot versions) are taken as they are.
  The bot sends its own clock when it answers, too.
- A backfilled message keeps the holder's send time (corrected for its clock, see above) and
  gets the holder's name and certificate hash as its origin (`origin_name`, `origin_cert`, `backfilled_at`). It is served to Mumcord
  users exactly like a recorded message; Mumcord shows everything from the bot as coming from
  the bot's history and cannot tell the two apart.
- The retention applies unchanged.

**The honest limit: backfilled messages are second-hand.** The bot did not see them itself, and
nothing in Mumble or Mumcord is signed. Anyone on the server can run a modified client that
answers the bot's question with invented messages under any sender name. The bot cannot detect
this and afterwards hands those messages to everyone who asks. What limits it: only the time the
bot was really offline is accepted, the attacker must be online and answering while the bot
asks, at most 2000 messages per channel and attempt are taken, and every such message keeps who
supplied it. If you do not accept the remaining risk, set `backfill = false`.

To see what was backfilled and by whom, and to remove what one person supplied (stop the bot
first, or use a second connection while it runs):

```sql
-- Who supplied how much
SELECT origin_name, origin_cert, COUNT(*) FROM message
WHERE origin_cert IS NOT NULL GROUP BY origin_cert, origin_name;

-- Everything one holder supplied
SELECT channel, datetime(sent_at / 1000, 'unixepoch'), sender_name, body FROM message
WHERE origin_cert = '<certificate hash of the holder>' ORDER BY sent_at;

-- Remove it
DELETE FROM message WHERE origin_cert = '<certificate hash of the holder>';
```

## Transparency

After every login the bot sets its comment (what everyone sees when they look at the bot) to a
fixed notice: which channels it records so Mumcord users can load messages from before they
joined, how long messages are kept, and that private messages and voice are never recorded.
The notice states the real limits of your config:

| Config | Text |
| --- | --- |
| Days and count limited | "Messages are kept for 7 days (at most 5000 per channel)." |
| Only days limited | "Messages are kept for 30 days." |
| Only the count limited | "The newest 5000 messages per channel are kept, without a time limit." |
| No limit | "Messages are kept without a time limit." |
| `record_images` on (default) | in addition, after the limits: "Pictures posted in the chat are stored with the messages." |
| `read_back_days` set | in addition: "People who join can read the last 14 days." |

It also says that Mumcord users' emoji reactions in these channels are recorded too. Unless
`backfill = false`, it also says that after downtime the bot asks Mumcord users who share
their history for the messages it missed in these channels. The notice cannot be configured
away. Choose a name that makes the purpose obvious, such as
"History".

## Who gets the history

The bot answers like a Mumcord client, with Mumcord's rules (mumcord FR-1.60):

- Only people who currently receive the channel live (they are in it or listen to it) can ask
  (for [locked channels](#locked-channels) only people inside),
  and only for messages from before the moment the bot saw them start receiving it. For people
  who were already there when the bot logged in, that moment is the bot's login.
- As far back as the bot keeps messages, or `read_back_days` if you set it
  ([How long it is kept](#how-long-it-is-kept)), and 500 messages per request. Mumcord before
  0.11.0 asks for the last 7 days only and gets what it always got; newer versions page further
  back, 500 messages at a time, by asking again for the time before the oldest message they
  have. These rules and limits apply to every request, however far back it reaches.
- Each person may make about one request every 5 seconds (burst 6). At most 3 answers are
  prepared at the same time, 256 KB each. An answer that is not fetched within 60 seconds is
  dropped.
- The bot sends at most 3 plugin data packets per second (burst 10), below the server's default
  limit (4 per second, burst 15), round robin between receivers.

Official Mumble clients never ask (they do not know history sync), so they see the bot as an
ordinary user with a comment.

## Fast link: relay and direct

Mumcord 0.11 and newer read the history of a bot that offers it over an encrypted peer-to-peer
connection instead of plugin data (history sync v2): pages of 500 messages, up to 8 MB per
answer, pictures included, instead of about 3 KB per second. The bot announces it in its hello
(feature `p2p`, next to `hist2` and `msgedit`, which it always announces) unless `link = "off"`.
`link` says which ways the bot accepts:

- `"relay"` (default, **easiest and recommended**): through a mumpeer relay on the server. The
  bot needs no open port and no public address, and it works behind any home router or
  container network.
- `"direct"`: Mumcord connects straight to UDP ports the operator opened on the bot's machine.
  Choose it when the machine has a public address ([Direct connections](#direct-connections)).
- `"both"`: people whose Mumcord prefers the relay use the relay, people who allow direct
  connections reach the bot directly, and a failed direct attempt can still fall back to the
  relay.
- `"off"`: plugin data only.

Which way is used is decided by the person's own Mumcord connection setting; the bot only
answers.

### Through the relay

**What it needs:** a [mumpeer](https://github.com/Mumcord/mumpeer) relay on the server, announced
by a peer bot ([peer.md](peer.md)), whose use list allows history (`hist`). Easiest: run the peer
module in the same bot (`mumbot run` with `modules = ["peer", "history"]`); a separate peer bot
works as well. The bot needs **no open port and no public address**: both of its links to the
relay are outgoing, so it works behind any home router or container network. The relay cannot
read the connection: it is QUIC with mutual TLS, pinned to the certificate the Mumble server
reports for each side.

**Relay requirements for the operator:**

- The relay must list the use `history` in its status (mumpeer requirement MP-1). mumpeer up to
  0.3.2 does not know it yet; until it does, the bot announces no history use and Mumcord keeps
  using plugin data with the bot. Nothing breaks, it is only slow.
- When the relay allows only registered users (`registered_only`, the default) or certain groups
  (`allowed_groups`), the history bot must be registered, or a member of such a group, like
  every user. Register it once (for example with Mumcord or the official client logged in with
  the bot's certificate, or `mumbot-tester register`).
- A pair between a person and the history bot counts against that person's
  `max_pairs_per_cert`, not against the bot.

**How a connection comes about:** the person's Mumcord sends an offer through the Mumble server.
The bot accepts it only when that person has a certificate, said in their hello that they speak
history sync v2, currently receives a recorded channel and has no other attempt running, when one
of the `max_requesters` slots (default 8) is free, and when a way is possible: a relay that
allows history is announced, or direct mode is on and the person's setting allows direct
connections. Otherwise it declines and Mumcord uses plugin data, after at most 5 seconds. The bot
never starts a connection and never sends anything to an address someone names.

**What it serves:** exactly what plugin data would serve the same person at that moment (the
rules of [Who gets the history](#who-gets-the-history) and [Locked channels](#locked-channels)
apply to every single request), down to the same floor. Messages the bot got by backfill are
marked as passed on. A picture is sent only to someone who was sent the message with it, in that
channel, for an hour after its last use, and only while they still receive the channel. Limits
per person: 4 open requests, 5 requests per second (burst 20), a request without progress for
30 seconds is closed, a connection without requests for 60 seconds as well. Connections end when
the person leaves the server, when the bot reconnects and when it stops.

`link = "off"` turns the fast link off: the bot then does not announce `p2p` and answers over
plugin data only (v1 pages, and v2 search and changes on `mumcord.history2`).

### Direct connections

With `link = "direct"` or `"both"` the bot needs a `[history.direct]` section; it refuses to
start without one. You name the addresses people reach the bot at and the UDP ports it may use:

```toml
[history]
channels = ["Lobby"]
link = "direct"                       # or "both" to accept the relay too

[history.direct]
addresses = ["203.0.113.5", "2001:db8::5"]   # the bot's public IPv4 and/or IPv6 address
ports = "40000-40007"                        # UDP port range (or one port: 40000)
```

**What the bot does:** for each accepted offer it binds the first free port of the range,
announces exactly the configured addresses with that port and waits 10 seconds for the person's
Mumcord to connect. It never announces addresses it found itself, never asks a router for a port
mapping and never connects to anyone: it only accepts. A port is therefore open only while a
person who is logged in on the Mumble server and receives a recorded channel has asked for a
connection, and only that person's certificate can complete the handshake on it. If nobody
connects within 10 seconds, the port is closed again. A connected person keeps their port until
the connection ends (after 60 seconds without requests, when they leave, or when the bot
reconnects or stops). When every port of the range is in use, the bot offers only the relay
(with `"both"`) or declines, and Mumcord uses plugin data.

**How many ports:** each person connected directly holds one port, so the range is the number of
people who can be connected directly at the same time. Make it at least `max_requesters`
(default 8): `"40000-40007"` is plenty for a community server. A single port works too, for one
person at a time.

**Firewall and network:**

- Open the UDP port range in the firewall for incoming traffic (for example
  `ufw allow 40000:40007/udp`, or the security group of a cloud server). TCP is not needed.
- The machine has a public address: name it in `addresses`. Name the IPv6 address as well if the
  machine has one; Mumcord tries every address it can reach.
- Behind a home router (NAT): forward the same UDP ports to the bot's machine and name the
  router's **public** address, not the machine's local one. A home address that changes needs the
  config updated each time, so the relay is the better choice there.
- In Docker, publish the range as UDP with the same numbers inside and outside:
  `-p 40000-40007:40000-40007/udp` (or under `ports:` in compose). The ports are bound inside the
  container, so a different outside number would be announced wrongly.
- Mumcord 0.11 and newer reach the bot directly when their connection setting allows direct
  connections ("direct first, relay as fallback", "relay first" when no relay is available, or
  "direct only"). With "relay only" they use the relay or plugin data.

**What people see:** direct mode shows the bot's address to the people who connect to it. That
is the address of a server you run on purpose, so nothing private is revealed. People's own
addresses are shown to the bot only when their own Mumcord setting allows direct connections.

### Locked channels

A channel is **locked** when it or one of its parent channels restricts entering: a channel
password (access token) or an ACL that denies _Enter_. On a standard Mumble server _Listen_ is a
separate permission that everyone has by default, so listening to a locked channel must not be
enough to read its history (Mumcord issue #382). The bot follows the same rules as Mumcord; the
wire contract is Mumcord's `docs/history-sync.md`.

- **Only people physically inside** a locked channel get its history. Listeners get nothing: a
  summary request (`areq`) stays unanswered, a hash request (`hreq`) is denied. This is checked
  again before messages are sent (`get`), and an open answer ends as soon as the requester
  leaves the channel. Channels the bot does not know count as locked.
- **With channel passwords** in the config (`[[token]]`, the ones the bot logs in with), the bot
  also asks for a **password proof** before it sends anything for a locked channel. It cannot
  tell a password channel from one locked by groups, so it asks for every locked channel:
  1. It sends a challenge (`chal`) with 16 fresh random bytes and asks the server for its own
     permissions in that channel (PermissionQuery).
  2. The requester answers (`proof`) with one HMAC per password it holds; the password itself
     never travels. Both sides need a client certificate.
  3. The bot answers only if the proof arrives within 10 seconds, matches one of its own
     passwords (compared in constant time), the requester is still inside, and the server
     confirmed after the challenge that the bot may still enter (its password is current). Each
     challenge counts once, valid or not. Before sending the messages it checks again that it may
     still enter.
- **Without passwords** the bot answers people inside a locked channel on their presence alone,
  like a Mumcord client that got in through groups or registration.
- **Open channels** behave as before: whoever is in the channel or listens to it is answered.

A bot that only listens to a password channel is not inside it, so Mumcord does not send it a
proof: to share a password channel's history, let the bot sit in it (`server.channel`). Older
Mumcord versions do not answer challenges and get no history from a bot with passwords.

**The bot as requester.** When the bot [fills its own gaps](#filling-gaps-after-downtime), the
same rules apply to it from the other side. It asks for a locked channel only when that channel
is the one it sits in (`server.channel`); a locked channel it merely listens to is never asked
for, because holders would refuse. When a holder sends a challenge for the bot's own request,
the bot answers with a proof (one HMAC per configured `[[token]]`, at most 16, once per request)
only if it holds at least one password, has a client certificate, and the challenging holder is
inside that channel; otherwise it gives up on that holder for this attempt. The password itself
never travels.

**Proof test vector.** `K = HMAC-SHA256(key = "mumcord.history.token.v1", token)`, then
`proof = HMAC-SHA256(K, nonce ‖ channel id (u32 big endian) ‖ len ‖ requester cert hash ‖ len ‖
answerer cert hash)`, lengths as one byte. For the token `s3cret`, the nonce `00 01 … 0f`,
channel 7, requester certificate hash `a` × 40 and answerer certificate hash `b` × 40 the proof
is `89745f2f4b58fa89eb78ba68d735b8016f90b438fc15d1effcc2ab7d1cd95297`. The bot's unit test
checks this value, so any implementation can compare against it.

Mumcord itself keeps deleted history deleted: after "Clear history" a Mumcord client only asks
for messages after the clear and drops anything older, so the bot's copy cannot bring cleared
messages back to that person. Mumcord has no message editing or deletion over the network, so
there are no edits or deletions for the bot to follow.

On the [fast link](#fast-link-relay-and-direct) the same proof is asked for the reference list.
Because the messages and pictures are then fetched with separate requests, a valid proof is
remembered for that person and channel for 60 seconds and ends when they leave the channel;
without a fresh proof those requests are refused as locked.

## Where the database lives

`history.database`, by default `history.sqlite3` in the bot's data directory (`server.data_dir`,
`MUMBOT_DATA`, `/data` in the Docker image). The file is created readable only by the bot's user.
Use one database per server: the rows do not say which server they came from. Back it up like any
other personal data. With the default retention nothing is lost that would not be deleted within
a week anyway; a bot that keeps the chat for months or forever is an archive, and its file is the
only copy.

## Docker

[`examples/history/`](../examples/history/) runs the bot with Docker Compose and keeps the
certificate and the database on a volume. The image's health check asks the webhook module's
`/health`, so the example disables it for the history bot alone.
