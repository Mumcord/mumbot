//! The fast link endpoint of the history module in relay mode (spec 07, FR-7.12, FR-7.13,
//! FR-7.15 … FR-7.18). It moves frames; what may be read is decided by the holder logic in
//! [`super::core`].
//!
//! A Mumcord client that wants to read the history fast sends an `offer` over plugin data
//! `mumcord.p2p`. The bot answers only when the person may ask (a certificate, a hello with
//! `hist2` and `p2p`, a recorded channel received live), a requester slot is free and a relay
//! that allows `hist` is announced on the server; otherwise it declines with `unavailable` and the
//! client uses v1 over plugin data. The answer names no address and offers the relay (`rl`); the
//! client asks the peer bot for the pair token, the bot waits for the `token` that names its own
//! session and connects to the relay as the answering side. Both links to the relay are outgoing,
//! so the bot needs no open port, and the inner connection is QUIC with mutual TLS pinned to the
//! certificate the server reports for that session: the relay cannot read it. The bot never sends
//! an offer and never dials anything a requester names.
//!
//! On the connection the bot accepts bidirectional streams that open with the history stream
//! kind (`6`), one request each (FR-7.17); every other stream is reset. A connection without an
//! open stream for 60 s is closed, and so is a requester's connection when they leave or the
//! bot's own connection to the server ends.
//!
//! Logs carry counts and errors only: no message text, name, certificate hash or address.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use mumble_client_protocol::{ClientIdentity, ServerState};
use mumcord_p2p::quinn::{Connection, RecvStream, SendStream, VarInt};
use mumcord_p2p::{
    DeclineReason, P2p, P2pConfig, PeerMessage, RelayAnnouncement, RelayState, RelayToken,
    RelayUse, Reveal, Side, Signal,
};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinSet;
use tokio::time::Instant;

use super::blocking;
use super::core::{Core, FastReply};
use super::v2::{self, Answer, DenyReason, STREAM_KIND};
use super::wire::WireError;

/// Plugin data id of the peer-to-peer signalling.
pub use mumcord_p2p::DATA_ID as SIGNAL_ID;
/// Plugin data id of the relay bot's messages.
pub use mumcord_p2p::PEER_DATA_ID;

/// How long the bot waits for the pair token after its answer (FR-7.13).
const TOKEN_WAIT: Duration = Duration::from_secs(15);
/// A stream without progress for this long is closed (FR-7.42).
const STREAM_IDLE: Duration = Duration::from_secs(30);
/// A connection without an open stream for this long is closed (FR-7.17).
const CONNECTION_IDLE: Duration = Duration::from_secs(60);
/// How often an idle connection is looked at.
const IDLE_CHECK: Duration = Duration::from_secs(5);
/// QUIC application codes: closed because idle, the person left, or the bot stops.
const CLOSE_IDLE: u32 = 2;
const CLOSE_GONE: u32 = 3;
/// Stream reset code for streams of another kind.
const RESET_UNSUPPORTED: u32 = 1;

/// Plugin data to send: receivers, data id, payload.
pub type Outgoing = (Vec<u32>, &'static str, Vec<u8>);

/// The endpoint: the bot's identity for the link, the relay it may use and the people it is
/// connected to.
pub struct Fast {
    p2p: P2p,
    max_requesters: usize,
    out: mpsc::UnboundedSender<Outgoing>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// The bot's own session on the server, which receives its own handed-over messages.
    own: Option<u32>,
    /// Relay announcements by the session that sent them.
    announcers: HashMap<u32, RelayAnnouncement>,
    /// Requesters whose answer went out, waiting for their pair token.
    waiting: HashMap<u32, oneshot::Sender<(RelayAnnouncement, RelayToken)>>,
    /// Requesters with a connection, or `None` while it is being set up.
    links: HashMap<u32, Option<Connection>>,
    tasks: JoinSet<()>,
}

impl Fast {
    /// An endpoint with the bot's certificate; `out` takes the plugin data it sends.
    pub fn new(
        identity: &ClientIdentity,
        max_requesters: u8,
        out: mpsc::UnboundedSender<Outgoing>,
    ) -> Self {
        let config = P2pConfig {
            // The bot never asks a router for a port mapping (FR-7.14).
            port_mapping: false,
            ..P2pConfig::default()
        };
        Self {
            p2p: P2p::new(identity, config),
            max_requesters: usize::from(max_requesters),
            out,
            state: Mutex::new(State::default()),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The bot logged in (again) as `own`.
    pub fn logged_in(&self, own: u32) {
        self.state().own = Some(own);
    }

    /// The bot's connection to the server ended: sessions are only valid per connection.
    pub fn disconnected(&self) {
        let mut state = self.state();
        state.own = None;
        state.announcers.clear();
        state.waiting.clear();
        for connection in state.links.drain().filter_map(|(_, c)| c) {
            connection.close(VarInt::from_u32(CLOSE_GONE), b"gone");
        }
        state.tasks.abort_all();
    }

    /// `session` left the server.
    pub fn left(&self, session: u32) {
        let mut state = self.state();
        state.announcers.remove(&session);
        state.waiting.remove(&session);
        if let Some(Some(connection)) = state.links.remove(&session) {
            connection.close(VarInt::from_u32(CLOSE_GONE), b"gone");
        }
    }

    /// Reaps finished tasks.
    pub fn tick(&self) {
        let mut state = self.state();
        while state.tasks.try_join_next().is_some() {}
    }

    /// Plugin data `mumcord.p2p` or `mumcord.peer` from `sender`; `state` is the connection's
    /// current state.
    pub fn on_plugin_data(
        self: &Arc<Self>,
        core: &Arc<Mutex<Core>>,
        sender: u32,
        data_id: &str,
        data: &[u8],
        state: &ServerState,
    ) {
        if Some(sender) == state.session {
            return;
        }
        if data_id == SIGNAL_ID {
            match Signal::decode(data) {
                Ok(offer @ Signal::Offer { .. }) => {
                    let (fast, core) = (Arc::clone(self), Arc::clone(core));
                    self.state()
                        .tasks
                        .spawn(async move { fast.answer(core, sender, offer).await });
                }
                // The bot never offers, so answers and declines are not for it.
                Ok(_) => {}
                Err(error) => tracing::debug!(%error, "history: ignoring a signalling message"),
            }
        } else if data_id == PEER_DATA_ID {
            match PeerMessage::decode(data) {
                Ok(message) => {
                    let user = state.users.get(&sender);
                    // As in Mumcord, only a registered user with a certificate announces a relay.
                    let trusted =
                        user.is_some_and(|u| u.user_id.is_some() && u.cert_hash.is_some());
                    self.on_peer_message(sender, message, trusted);
                }
                Err(error) => tracing::debug!(%error, "history: ignoring a relay message"),
            }
        }
    }

    /// A relay announcement the peer module in this process handed over (FR-7.15).
    pub fn local_announcement(&self, data: &[u8]) {
        let Some(own) = self.state().own else {
            return;
        };
        match PeerMessage::decode(data) {
            Ok(message @ PeerMessage::Relay(_)) => self.on_peer_message(own, message, true),
            Ok(_) => {}
            Err(error) => tracing::warn!(%error, "history: unreadable own relay announcement"),
        }
    }

    /// The relay is gone from the peer module in this process.
    pub fn local_announcement_gone(&self) {
        let mut state = self.state();
        if let Some(own) = state.own {
            state.announcers.remove(&own);
        }
    }

    /// A pair token the peer module in this process handed over (FR-7.15).
    pub fn local_token(&self, data: &[u8]) {
        let Some(own) = self.state().own else {
            return;
        };
        match PeerMessage::decode(data) {
            Ok(message @ PeerMessage::Token { .. }) => self.on_peer_message(own, message, true),
            Ok(_) => {}
            Err(error) => tracing::warn!(%error, "history: unreadable own relay token"),
        }
    }

    fn on_peer_message(&self, sender: u32, message: PeerMessage, trusted: bool) {
        let mut state = self.state();
        match message {
            PeerMessage::Relay(announcement) if trusted => {
                let stale = state
                    .announcers
                    .get(&sender)
                    .is_some_and(|last| announcement.seq < last.seq);
                if !stale {
                    state.announcers.insert(sender, announcement);
                }
            }
            PeerMessage::Token { a, b, token, .. } => {
                // Only from the relay bot whose relay is in use, and only for the bot itself.
                let Some(own) = state.own else {
                    return;
                };
                let Some((announcer, relay)) = usable(&state.announcers) else {
                    return;
                };
                let requester = match (a == own, b == own) {
                    (true, false) => b,
                    (false, true) => a,
                    _ => return,
                };
                if announcer != sender {
                    return;
                }
                if let Some(waiting) = state.waiting.remove(&requester) {
                    // The attempt may have ended meanwhile; nothing is lost then.
                    let _ = waiting.send((relay, token));
                }
            }
            _ => {}
        }
    }

    /// Whether a relay that carries history is announced now (FR-7.13).
    pub fn relay_available(&self) -> bool {
        usable(&self.state().announcers).is_some()
    }

    fn send_signal(&self, to: u32, signal: &Signal) {
        match signal.encode() {
            Ok(data) => {
                // The receiving end lives as long as the module.
                let _ = self.out.send((vec![to], SIGNAL_ID, data));
            }
            Err(error) => tracing::warn!(%error, "history: signalling message not encoded"),
        }
    }

    /// Takes a requester slot for `requester`; `false` when all are taken or an attempt of that
    /// person is already running. A connection the person had is replaced.
    fn reserve(&self, requester: u32) -> bool {
        let mut state = self.state();
        match state.links.get(&requester) {
            Some(None) => return false,
            Some(Some(old)) => {
                old.close(VarInt::from_u32(CLOSE_GONE), b"replaced");
            }
            None if state.links.len() >= self.max_requesters => return false,
            None => {}
        }
        state.links.insert(requester, None);
        true
    }

    fn release(&self, requester: u32, connection: Option<&Connection>) {
        let mut state = self.state();
        state.waiting.remove(&requester);
        let ours = match (state.links.get(&requester), connection) {
            (Some(Some(held)), Some(connection)) => held.stable_id() == connection.stable_id(),
            (Some(None), None) => true,
            _ => false,
        };
        if ours {
            state.links.remove(&requester);
        }
    }

    /// Answers one offer and, when the relay comes through, serves the connection until it ends.
    async fn answer(self: Arc<Self>, core: Arc<Mutex<Core>>, requester: u32, offer: Signal) {
        let Signal::Offer {
            session,
            relay: requester_relay,
            ..
        } = &offer
        else {
            return;
        };
        let session = *session;
        let cert = blocking(&core, move |core| core.fast_requester_cert(requester))
            .await
            .ok()
            .flatten();
        let decline = Signal::Decline {
            session,
            reason: DeclineReason::Unavailable,
        };
        let Some(cert) = cert.filter(|_| *requester_relay && self.relay_available()) else {
            tracing::debug!("history: offer declined, no usable relay or requester");
            return self.send_signal(requester, &decline);
        };
        if !self.reserve(requester) {
            tracing::debug!("history: offer declined, no free requester slot");
            return self.send_signal(requester, &decline);
        }
        let (got_token, token) = oneshot::channel();
        // Waiting before the answer goes out: the token can follow it at once.
        self.state().waiting.insert(requester, got_token);
        let reveal = Reveal {
            direct: false,
            relay: true,
        };
        let answer = match self.p2p.answer_with(&offer, &cert, reveal).await {
            Ok(pending) => pending.signal().clone(),
            Err(error) => {
                tracing::debug!(%error, "history: offer declined");
                self.release(requester, None);
                return self.send_signal(requester, &decline);
            }
        };
        self.send_signal(requester, &answer);
        let Ok(Ok((relay, token))) = tokio::time::timeout(TOKEN_WAIT, token).await else {
            tracing::debug!("history: no pair token in time");
            return self.release(requester, None);
        };
        let link = match self
            .p2p
            .connect_via_relay(&relay, &token, &cert, Side::Answering)
            .await
        {
            Ok(link) => link,
            Err(error) => {
                tracing::info!(%error, "history: relayed connection not established");
                return self.release(requester, None);
            }
        };
        let connection = link.connection().clone();
        {
            let mut state = self.state();
            // The person left or the bot disconnected meanwhile.
            if !matches!(state.links.get(&requester), Some(None)) {
                connection.close(VarInt::from_u32(CLOSE_GONE), b"gone");
                return;
            }
            state.links.insert(requester, Some(connection.clone()));
        }
        tracing::info!("history: relayed connection open");
        serve_connection(&core, requester, &connection).await;
        self.release(requester, Some(&connection));
        drop(link);
        tracing::info!("history: relayed connection closed");
    }

    /// The bot stops: closes every connection (FR-7.9).
    pub fn close_all(&self) {
        self.disconnected();
    }
}

/// The one announced relay and its announcer, when exactly one session announces a relay that
/// is up and allows history; several announcers are a conflict and none is used, as in Mumcord.
fn usable(announcers: &HashMap<u32, RelayAnnouncement>) -> Option<(u32, RelayAnnouncement)> {
    let mut all = announcers.iter();
    let (session, relay) = all.next()?;
    if all.next().is_some() || relay.state != RelayState::Up || !relay.allows(RelayUse::History) {
        return None;
    }
    Some((*session, relay.clone()))
}

/// Accepts the requester's streams until the connection ends or stays idle.
async fn serve_connection(core: &Arc<Mutex<Core>>, requester: u32, connection: &Connection) {
    // Open streams and when the last one ended.
    let activity = Arc::new(Mutex::new((0usize, Instant::now())));
    let mut streams = JoinSet::new();
    let mut check = tokio::time::interval(IDLE_CHECK);
    loop {
        tokio::select! {
            accepted = connection.accept_bi() => {
                let Ok((send, recv)) = accepted else { break };
                let (core, activity) = (Arc::clone(core), Arc::clone(&activity));
                streams.spawn(async move {
                    activity.lock().unwrap_or_else(PoisonError::into_inner).0 += 1;
                    serve_stream(&core, requester, send, recv).await;
                    let mut open = activity.lock().unwrap_or_else(PoisonError::into_inner);
                    *open = (open.0.saturating_sub(1), Instant::now());
                });
            }
            accepted = connection.accept_uni() => {
                let Ok(mut recv) = accepted else { break };
                // History uses bidirectional streams only.
                let _ = recv.stop(VarInt::from_u32(RESET_UNSUPPORTED));
            }
            _ = check.tick() => {
                let (open, since) = *activity.lock().unwrap_or_else(PoisonError::into_inner);
                if open == 0 && since.elapsed() >= CONNECTION_IDLE {
                    connection.close(VarInt::from_u32(CLOSE_IDLE), b"idle");
                    break;
                }
            }
            Some(_) = streams.join_next() => {}
        }
    }
    streams.abort_all();
}

/// Frees the stream's slot at the holder however the stream ends.
struct Slot {
    core: Arc<Mutex<Core>>,
    requester: u32,
    stream: u64,
}

impl Drop for Slot {
    fn drop(&mut self) {
        let (core, requester, stream) = (Arc::clone(&self.core), self.requester, self.stream);
        // The core may be busy with the database: not on the async workers.
        tokio::task::spawn_blocking(move || {
            core.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .fast_closed(requester, stream);
        });
    }
}

/// Answers the request on one history stream; a `list` for a locked channel is followed by the
/// proof on the same stream.
async fn serve_stream(
    core: &Arc<Mutex<Core>>,
    requester: u32,
    mut send: SendStream,
    mut recv: RecvStream,
) {
    static NEXT_STREAM: AtomicU64 = AtomicU64::new(1);
    let mut kind = [0u8; 1];
    match tokio::time::timeout(STREAM_IDLE, recv.read_exact(&mut kind)).await {
        Ok(Ok(())) if kind[0] == STREAM_KIND => {}
        Ok(Ok(())) => {
            let _ = send.reset(VarInt::from_u32(RESET_UNSUPPORTED));
            let _ = recv.stop(VarInt::from_u32(RESET_UNSUPPORTED));
            return;
        }
        _ => return,
    }
    let stream = NEXT_STREAM.fetch_add(1, Ordering::Relaxed);
    let opened = blocking(core, move |core| core.fast_opened(requester, stream)).await;
    let _slot = match opened {
        Ok(Ok(())) => Slot {
            core: Arc::clone(core),
            requester,
            stream,
        },
        Ok(Err(why)) => {
            let _ = write_frame(&mut send, &v2::encode_answer(&Answer::Deny { why }, true)).await;
            let _ = send.finish();
            return;
        }
        Err(_) => return,
    };
    let mut served = 0usize;
    while let Some(document) = read_frame(&mut recv).await {
        let reply = match v2::decode_request(&document) {
            Ok(request) => {
                let now = super::now_millis();
                match blocking(core, move |core| {
                    core.fast_serve(requester, stream, &request, now)
                })
                .await
                {
                    Ok(reply) => reply,
                    Err(_) => break,
                }
            }
            // A higher layout version or an oversized document: refused; anything else broken
            // ends the stream.
            Err(WireError::Version(_)) => FastReply::Deny(DenyReason::Unsupported),
            Err(WireError::TooLarge) => FastReply::Deny(DenyReason::TooLarge),
            Err(WireError::Malformed) => {
                tracing::debug!("history: malformed request on the fast link");
                break;
            }
        };
        let (documents, more) = match reply {
            FastReply::Challenge(nonce) => (
                vec![v2::encode_answer(&Answer::Chal { nonce }, false)],
                true,
            ),
            FastReply::Refs { more, floor, refs } => (
                vec![v2::encode_answer(&Answer::Refs { more, floor, refs }, true)],
                false,
            ),
            FastReply::Messages(messages) => (v2::encode_messages(&messages), false),
            FastReply::Blob(bytes) => (
                vec![v2::encode_answer(&Answer::Blob { bytes }, true)],
                false,
            ),
            FastReply::Answer(answer) => (vec![v2::encode_answer(&answer, true)], false),
            // Searched on its own connection, so the core stays free meanwhile.
            FastReply::Search(job) => match tokio::task::spawn_blocking(move || job.run()).await {
                Ok(answer) => (vec![v2::encode_answer(&answer, true)], false),
                Err(_) => break,
            },
            FastReply::Deny(why) => (vec![v2::encode_answer(&Answer::Deny { why }, true)], false),
        };
        for document in documents {
            served += document.len();
            if write_frame(&mut send, &document).await.is_err() {
                return;
            }
        }
        if !more {
            break;
        }
    }
    tracing::debug!(bytes = served, "history: fast link answer sent");
    let _ = send.finish();
}

/// One frame; `None` when the stream ended, stalled for [`STREAM_IDLE`] or announced a length
/// outside the limit (checked before anything is read into memory).
async fn read_frame(recv: &mut RecvStream) -> Option<Vec<u8>> {
    let mut header = [0u8; 4];
    tokio::time::timeout(STREAM_IDLE, recv.read_exact(&mut header))
        .await
        .ok()?
        .ok()?;
    let len = v2::frame_len(header).ok()?;
    let mut document = vec![0u8; len];
    tokio::time::timeout(STREAM_IDLE, recv.read_exact(&mut document))
        .await
        .ok()?
        .ok()?;
    Some(document)
}

async fn write_frame(send: &mut SendStream, document: &[u8]) -> Result<(), ()> {
    match tokio::time::timeout(STREAM_IDLE, send.write_all(&v2::frame(document))).await {
        Ok(Ok(())) => Ok(()),
        _ => Err(()),
    }
}
