# Security notes

What mumbot protects, what it does not (yet), and what an operator has to take care of.

## Summary

| Area | State |
| --- | --- |
| Connection to the Mumble server | Always TLS, with the bot's own client certificate. |
| Checking the server's certificate | The peer and plugins bots require `server.server_cert_sha256` and refuse any other certificate; the history bot does so when the key is set. The webhook and test bots accept any server certificate (see below). |
| HTTP API | Plain HTTP, loopback by default; API keys in a header, compared in constant time. |
| Secrets in files | `bot.toml`, `.env` and certificates are git-ignored; only placeholders in the repository. |
| Logs | Request metadata only: no keys, no passwords, no message texts. |
| Recorded chat | Only the history bot stores messages: channel messages of the listed channels, in an owner-only SQLite file, 7 days by default and for as long as the operator configures, up to unlimited ([history.md](history.md)). Never private messages or voice. Locked channels are shared only with people inside them, after a password proof when the bot holds channel passwords ([history.md](history.md#locked-channels)). |
| Second-hand chat | After downtime the history bot asks Mumcord users for the messages it missed (`backfill`, on by default). These messages are unsigned and second-hand: a modified client can answer with invented ones, and the bot serves them on. Only the time the bot was offline is accepted, and every such message keeps the name and certificate hash of who supplied it, so it can be traced and deleted ([history.md](history.md#filling-gaps-after-downtime)). `backfill = false` switches the asking off. |
| History fast link | With `link = "relay"` (default) the history bot serves Mumcord 0.11 and newer through a mumpeer relay and opens no port: both links to the relay are outgoing. With `link = "direct"` or `"both"` it also accepts direct connections on the UDP ports of `[history.direct]`: a port is bound only after an offer from a logged-in person with a certificate who receives a recorded channel, stays open at most 10 s without a connection and accepts only that person's certificate ([The direct port](#the-direct-port)). Either way it never starts a connection, never asks a router for a port mapping and never sends anything to an address a requester names, so it cannot be used to aim traffic at others. The connection is QUIC with mutual TLS pinned to the certificates the Mumble server reports, so a relay cannot read it. Every request gets exactly what plugin data would give that person. Bounded: `max_requesters` people (default 8), one connection attempt per person, 4 requests and 5 per second (burst 20) each, 1 MB frames checked before decoding, 8 MB per answer, idle requests and connections closed. `link = "off"` turns it off ([history.md](history.md#fast-link-relay-and-direct)). |
| Docker | Non-root user (uid 10001); the examples add a read-only root filesystem, no capabilities and `no-new-privileges`. |

## API keys

- A key is a password for posting into channels. Generate long random keys
  (`openssl rand -hex 32`), one per outside system, each with only the channels it needs.
- Keys live in `bot.toml`. Keep that file private: readable only by you and the bot (in Docker
  the container user, uid 10001, must be able to read the mounted file). Never commit it; the
  repository's `.gitignore` excludes every `bot.toml`.
- Store keys on the calling side as CI secrets or in a secret manager, never in a script in a
  repository.
- Keys are compared in constant time, so the answer time does not reveal them. The `Debug`
  output of the config hides them, and the log shows only the key's `label`.
- Rotating a key: add the new `[[keys]]` block, restart the bot, switch the caller over, then
  remove the old block and restart again. Keys are only read at startup.
- The rate limit (`rate_limit_per_minute`, default 20 per key) limits the damage of a leaked key,
  and the size limits (20 KB body, 5000 characters) cap every request.

## The HTTP listener

- The API speaks plain HTTP. Anyone who can watch the traffic sees the key.
- It binds to `127.0.0.1:8080` by default. Any other address must be set explicitly, and the bot
  then logs a warning at startup: `listening outside loopback over plain HTTP`.
- In Docker the bot has to listen on `0.0.0.0:8080` inside the container; the examples publish
  the port to `127.0.0.1` only, which keeps it off the network. The warning is expected there.
- To reach the bot from other machines, put a TLS reverse proxy (Caddy, nginx, Traefik) in front
  and keep the bot's own port on loopback. Built-in TLS and IP allowlists are candidate features
  ([roadmap](../specs/roadmap.md)).
- `GET /health` needs no key and reveals only the connection state, the uptime and the
  configured host name.

## Music sources

The music module ([music.md](music.md)) has its own listener (`127.0.0.1:8081` by default, the same
rules as above) and its own `[[music.keys]]`, so a webhook key cannot play audio.

- **Files** come only from `media_dir`: absolute paths, `..` and symlinks that lead outside are
  refused (403). Mount the folder read-only.
- **URLs** are refused unless `[music.urls] enabled = true`, and then only for hosts in
  `allow_hosts`. A host that resolves to a private, loopback, link-local, carrier-grade NAT,
  multicast or reserved address is refused unless `allow_private = true`; the bot connects to
  the address it checked. Redirects are not followed; HTTPS uses Mozilla's root store.
- **Limits**: size (`max_track_mb`, checked before more is read), length (`max_track_secs`), a
  download timeout, a 60-second request timeout, the queue length and a rate limit per key. The
  key is checked before an upload is read.
- **Logs** show the key label, endpoint, status, channel and the kind of source (with a URL's host
  only); never the key, file contents or full URLs.

## Message content

- Text from callers is escaped before it reaches the chat; only a small Markdown subset becomes
  formatting, and only `http`/`https` links become links ([http-api.md](http-api.md#message-format)).
  A caller cannot inject HTML, scripts or remote images into the chat.
- Error answers carry a short reason only, never a channel list.

## The history archive

The history database is the archive of your community: with a long retention it holds months or
years of chat, and with `record_images` (on by default) the pictures people posted. It is created
readable only by the bot's user; put it into your backup and access rules like any other personal
data, and say in your community how long you keep it (the bot's comment states it). The bot logs
counts, sizes and errors only, never message texts, names, certificate hashes or addresses.
Messages that came by backfill stay second-hand and are marked so when the bot passes them on.

With `search` (on by default) the archive can be searched by everyone who may read a channel,
within the same limits as reading it: only channels they receive, only messages from before they
joined and within `read_back_days`. Queries are never logged or stored, a search stops after 2
seconds and has its own rate limit. Edits and deletions are carried out only when they come from
the author's own certificate as the server reports it; a deleted message leaves only a marker
without text or name, and the bot serves only changes it verified itself. It cannot recall a
message from people who already saw it. Reactions count only as the sender's own (the
certificate the server reports), never from guests, and are served only to people who may read
the message; the log names no emoji, message or person.

## The direct port

Direct mode of the history bot (`link = "direct"` or `"both"`) is the only listener on the
network besides an HTTP API you open on purpose. It is off by default and needs the operator's
explicit `[history.direct]` section, which replaces the consent question a Mumcord user gets
before direct connections.

- **Who can open it.** Nobody on the internet can make the bot bind a port. A port is bound only
  after an offer that came through the Mumble server from a logged-in person with a certificate,
  who said in their hello that they speak history sync v2 and who receives a recorded channel.
  One attempt per person runs at a time, and at most `max_requesters` people are served.
- **Who can connect.** The handshake is mutual TLS pinned to the certificate the Mumble server
  reports for that person: anyone else, including someone who saw the address and port, cannot
  complete it. A port without a connection after 10 seconds is closed again; a connected port
  closes with its connection (60 seconds without requests, the person leaving, the bot
  reconnecting or stopping).
- **No reflection or amplification.** The bot never dials an address named in an offer
  (`accept_only` in Mumcord's connection library) and never asks a router to open a port. It
  only answers packets that reach its own port, and QUIC answers an address it has not verified
  with at most three times what it received.
- **What is revealed.** People who connect learn the addresses the operator configured, which
  belong to a server run on purpose. The bot announces nothing it found itself, such as a local
  network address. The logs never carry addresses.
- **Firewall.** Open only the configured UDP range. It holds at most one port per person
  connected directly.

## The bot's client certificate (its identity)

- On first start the bot creates its own client certificate in its data folder
  (`server.data_dir`, else `MUMBOT_DATA`, else `$XDG_DATA_HOME/mumbot`; in Docker `/data`).
- The certificate is the bot's identity on the server. Registrations, groups and channel
  permissions are tied to it: lose it and the server sees a new, unknown user; leak it and
  someone else can log in as the bot.
- Keep the folder on a persistent volume (all examples do), back it up like a password, and never
  commit or share it. The repository ignores `*.pem`, `*.key`, `*.p12` and `*.pfx`.
- The certificate is never logged.

## TLS to the Mumble server

- The connection to the server is always TLS; there is no plaintext mode. Voice goes over UDP
  with the server's encryption, or through the TLS tunnel as fallback.
- **Only the peer bot requires a check of the server's certificate.** It hands out relay tokens,
  so it refuses to start without `server.server_cert_sha256` and refuses any server with another
  certificate. The history bot accepts the same key and then checks too; set it, since the bot
  hands out recorded chat.
  The webhook and test bots come from Mumcord's test bot, which only talked to self-signed local
  test servers, so they accept any server certificate without a warning. Someone who can
  intercept the network path between the bot and
  the server could impersonate the server and read what the bot sends.
- For the webhook bot, run it where that path is trusted: on the same host or private
  network as the server (as in [`examples/webhook-with-server`](../examples/webhook-with-server/)),
  or over a VPN. Pinning the server certificate for these bots is
  planned ([roadmap](../specs/roadmap.md), "Server certificate check").

## Passwords

- The server's connect password should come from `SERVER_PASSWORD` in the environment (in the
  examples: `.env`, git-ignored) rather than from `bot.toml`.
- Channel passwords (`[[token]]`) and the SuperUser password are secrets as well: never logged,
  only in git-ignored files or CI variables.
- `superuser = true` and `--superuser` are for local test servers only. A production bot uses its
  certificate and the permissions an admin grants it.

## Test bot

- The test bot is for local or throwaway test servers. Never point it at public or third-party
  servers.
- In CI, generate the SuperUser password per run (`openssl rand -hex 16`) and remove the server
  with its volumes afterwards ([`examples/ci-test-bot`](../examples/ci-test-bot/)).
