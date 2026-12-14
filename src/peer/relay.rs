//! The relay's allowlist API (mumpeer, spec 04 section 6.6), behind a narrow trait so the module
//! logic can be tested against a mock.
//!
//! HTTP/1.1 with JSON and `Authorization: Bearer <secret>`:
//! - `GET /v1/status` → `{"boot_id","host","udp","tcp","fp",…}`, with the relay's version as
//!   `ver` on relays that report it
//! - `POST /v1/pairs` with `{"a","b","use"}` (two certificate hashes and
//!   `images|files|screen_share|plugin_data|camera`) → `201 {"tok","expires_in"}`, `403` when the use is
//!   disabled, `503` when the relay is full, `429` when the bot asks too often
//! - `DELETE /v1/peers/{hash}` → `204`; the relay drops the hash from all pairs and broadcasts
//! - `POST /v1/broadcasts` with `{"publisher","max_viewers","use"}` (`use` is `screen_share` when
//!   missing, `plugin_data` or `camera`) → `201 {"id","tok","expires_in"}`, `403` when that use is
//!   disabled, `503` when the relay runs all broadcasts it allows
//! - `POST /v1/broadcasts/{id}/viewers` with `{"viewer"}` → `201 {"tok","expires_in"}`, `409`
//!   when the broadcast is full, `404` when it has ended
//! - `DELETE /v1/broadcasts/{id}/viewers/{hash}` and `DELETE /v1/broadcasts/{id}` → `204`
//!
//! A handful of calls do not justify an HTTP library: the client below sends one request per
//! connection and reads the answer up to a size cap. Over `https` the relay's self-signed
//! certificate is pinned by its SHA-256 (`api_fp`) instead of checked against authorities.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, SignatureScheme};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

use mumcord_p2p::{BroadcastId, RelayUse};

use crate::peer::config::{ApiUrl, PeerConfig, Secret, normalize_sha256};

/// Upper bound for one API call; the bot never waits longer on the relay.
pub const API_TIMEOUT: Duration = Duration::from_secs(5);
/// Largest answer the bot reads; the real ones are a few hundred bytes.
const MAX_RESPONSE: u64 = 16 * 1024;

/// What `GET /v1/status` reports; everything the announcement needs.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Status {
    /// Changes when the relay restarts.
    pub boot_id: String,
    /// Public address clients connect to.
    pub host: String,
    pub udp: u16,
    pub tcp: u16,
    /// SHA-256 of the relay certificate.
    pub fp: String,
    /// The uses the relay allows, by its names (`images`, `files`, `screen_share`,
    /// `plugin_data`, `camera`). `None` for a relay that predates the setting: it allows everything.
    #[serde(default)]
    pub uses: Option<Vec<String>>,
    /// Broadcast limits; absent when the relay offers no broadcasts.
    #[serde(default)]
    pub broadcast: Option<BroadcastStatus>,
    /// Plugin data limits (Mumcord spec 09); absent on a relay without plugin data.
    #[serde(default)]
    pub plugin_data: Option<PluginDataStatus>,
    /// The relay's media profile version (Mumcord FR-7.96); absent or 0 is the old format.
    #[serde(default)]
    pub media: u8,
    /// The relay's software version (for example `0.3.1`), shown to people in their client.
    /// `None` on a relay that reports none, or when the value is not a short plain text.
    #[serde(default, deserialize_with = "relay_version")]
    pub ver: Option<String>,
}

/// Longest relay version the bot passes on; real ones are a few characters.
const MAX_VERSION_LEN: usize = 32;

/// Reads `ver` leniently: the version is only shown, so a value the bot will not pass on (not a
/// string, empty, too long, anything but printable ASCII) counts as missing instead of failing
/// the whole status and taking the relay offline.
fn relay_version<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(value.as_str().and_then(clean_version))
}

fn clean_version(version: &str) -> Option<String> {
    let version = version.trim();
    let plain = version.bytes().all(|b| b == b' ' || b.is_ascii_graphic());
    (!version.is_empty() && version.len() <= MAX_VERSION_LEN && plain).then(|| version.to_owned())
}

/// The relay's broadcast limits from `GET /v1/status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct BroadcastStatus {
    pub max_viewers: u16,
}

/// The relay's plugin data limits from `GET /v1/status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct PluginDataStatus {
    pub max_kbps_per_sender: u32,
}

/// The relay's name for `relay_use` in `/v1/status` and `POST /v1/pairs`.
fn api_use_name(relay_use: RelayUse) -> &'static str {
    match relay_use {
        RelayUse::Images => "images",
        RelayUse::Files => "files",
        RelayUse::ScreenShare => "screen_share",
        RelayUse::PluginData => "plugin_data",
        RelayUse::Camera => "camera",
        RelayUse::History => "history",
    }
}

/// The `use` of a `POST /v1/broadcasts`: left out for screen sharing, the relay's default, so a
/// relay older than plugin data still takes the request.
fn broadcast_use(relay_use: RelayUse) -> Option<&'static str> {
    (relay_use != RelayUse::ScreenShare).then(|| api_use_name(relay_use))
}

const ALL_USES: [RelayUse; 6] = [
    RelayUse::Images,
    RelayUse::Files,
    RelayUse::ScreenShare,
    RelayUse::PluginData,
    RelayUse::Camera,
    RelayUse::History,
];

impl Status {
    /// Checks what goes out to clients, so the bot never announces something they must reject
    /// (spec 04 section 6.4: host, ports and fingerprint rules).
    pub fn validate(mut self) -> Result<Self> {
        if !valid_host(&self.host) {
            bail!("relay API status: invalid host");
        }
        if self.udp == 0 || self.tcp == 0 {
            bail!("relay API status: invalid port");
        }
        self.fp = normalize_sha256(&self.fp).context("relay API status: invalid fp")?;
        if self.boot_id.is_empty() || self.boot_id.len() > 64 {
            bail!("relay API status: invalid boot_id");
        }
        if self.broadcast.is_some_and(|b| b.max_viewers == 0) {
            bail!("relay API status: invalid broadcast max_viewers");
        }
        if self.plugin_data.is_some_and(|p| p.max_kbps_per_sender == 0) {
            bail!("relay API status: invalid plugin_data max_kbps_per_sender");
        }
        // Names this bot does not know are ignored (a newer relay); the list is kept in a fixed
        // order so an unchanged relay never looks changed.
        if let Some(uses) = &mut self.uses {
            let known = |name: &str| uses.iter().any(|u| u == name);
            let normalized: Vec<String> = ALL_USES
                .into_iter()
                .map(api_use_name)
                .filter(|name| known(name))
                .map(str::to_owned)
                .collect();
            *uses = normalized;
        }
        Ok(self)
    }

    /// The allowed uses as announced to clients (`u`); `None` allows all.
    pub fn announced_uses(&self) -> Option<Vec<RelayUse>> {
        let uses = self.uses.as_ref()?;
        Some(
            ALL_USES
                .into_iter()
                .filter(|u| uses.iter().any(|name| name == api_use_name(*u)))
                .collect(),
        )
    }

    /// The per-sender plugin data limit as announced to clients (`pk`): only while the relay
    /// allows plugin data, so a client never reads a limit for a use it cannot have.
    pub fn plugin_data_kbps(&self) -> Option<u32> {
        let allowed = self
            .uses
            .as_ref()
            .is_none_or(|uses| uses.iter().any(|u| u == api_use_name(RelayUse::PluginData)));
        self.plugin_data
            .filter(|_| allowed)
            .map(|p| p.max_kbps_per_sender)
    }
}

/// A token for one pair, as the relay issued it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Pair {
    pub tok: String,
    pub expires_in: u64,
}

/// Why `POST /v1/pairs` gave no token.
#[derive(Debug)]
pub enum PairError {
    /// `503`: the relay has no room for another session.
    Full,
    /// `429`: the bot asked too often.
    RateLimited,
    /// `403`: the relay does not allow this use.
    UseNotAllowed,
    /// Anything else: unreachable, wrong secret, unexpected answer.
    Unavailable(anyhow::Error),
}

/// A broadcast the relay created, with the publisher's token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewBroadcast {
    pub id: BroadcastId,
    pub tok: String,
    pub expires_in: u64,
}

/// A viewer's token for one broadcast.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ViewerToken {
    pub tok: String,
    pub expires_in: u64,
}

/// Why a broadcast call got no token.
#[derive(Debug)]
pub enum BroadcastError {
    /// `503` on create: the relay runs as many broadcasts as it allows (or none at all).
    RelayFull,
    /// `409` on admit: the broadcast has no room for another viewer.
    Full,
    /// `403` on create: the relay does not allow the broadcast's use.
    UseNotAllowed,
    /// `404` on admit: the broadcast has already ended at the relay.
    Gone,
    /// Anything else: unreachable, wrong secret, unexpected answer.
    Unavailable(anyhow::Error),
}

pub trait RelayApi {
    fn status(&self) -> impl Future<Output = Result<Status>> + Send;
    /// Creates a token for the pair of certificate hashes `a` and `b`, for `relay_use`.
    fn create_pair(
        &self,
        a: &str,
        b: &str,
        relay_use: RelayUse,
    ) -> impl Future<Output = Result<Pair, PairError>> + Send;
    /// Drops `hash` from all pairs and broadcasts and closes its sessions.
    fn remove_peer(&self, hash: &str) -> impl Future<Output = Result<()>> + Send;
    /// Creates a broadcast of `relay_use` (`ScreenShare` or `PluginData`) published by
    /// certificate hash `publisher` for up to `max_viewers`.
    fn create_broadcast(
        &self,
        publisher: &str,
        max_viewers: u16,
        relay_use: RelayUse,
        media: bool,
    ) -> impl Future<Output = Result<NewBroadcast, BroadcastError>> + Send;
    /// Admits certificate hash `viewer` to broadcast `id`; admitting again replaces the token.
    fn admit_viewer(
        &self,
        id: BroadcastId,
        viewer: &str,
    ) -> impl Future<Output = Result<ViewerToken, BroadcastError>> + Send;
    /// Removes `viewer` from broadcast `id`; the relay tells the publisher the viewer is gone.
    fn remove_viewer(
        &self,
        id: BroadcastId,
        viewer: &str,
    ) -> impl Future<Output = Result<()>> + Send;
    /// Ends broadcast `id` and closes all its links.
    fn delete_broadcast(&self, id: BroadcastId) -> impl Future<Output = Result<()>> + Send;
}

/// 16 lowercase hex digits, as the relay names broadcasts in paths and answers.
pub fn broadcast_path_id(id: BroadcastId) -> String {
    format!("{:016x}", id.0)
}

fn parse_broadcast_id(text: &str) -> Option<BroadcastId> {
    (text.len() == 16 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
        .then(|| u64::from_str_radix(text, 16).ok())
        .flatten()
        .map(BroadcastId)
}

/// Certificate hashes are hex; anything else must not reach a URL path or the relay.
fn check_hash(hash: &str, what: &str) -> Result<()> {
    if hash.is_empty() || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("relay API {what}: not a certificate hash");
    }
    Ok(())
}

/// The real API.
pub struct HttpRelay {
    url: ApiUrl,
    secret: Secret,
    /// Set for `https`.
    tls: Option<TlsConnector>,
}

impl HttpRelay {
    pub fn new(config: &PeerConfig, secret: Secret) -> Result<Self> {
        let url = config.url()?;
        let tls = match (url.tls, config.api_fp()?) {
            (true, Some(pin)) => Some(pinned_connector(pin)?),
            (true, None) => bail!("peer: an https api_url needs api_fp"),
            (false, _) => None,
        };
        Ok(Self { url, secret, tls })
    }

    async fn call(&self, method: &str, path: &str, body: Option<Vec<u8>>) -> Result<Answer> {
        tokio::time::timeout(API_TIMEOUT, self.exchange(method, path, body))
            .await
            .map_err(|_| anyhow!("no answer within {} s", API_TIMEOUT.as_secs()))?
    }

    async fn exchange(&self, method: &str, path: &str, body: Option<Vec<u8>>) -> Result<Answer> {
        let tcp = TcpStream::connect((self.url.host.as_str(), self.url.port))
            .await
            .context("cannot connect")?;
        let host = if self.url.host.contains(':') {
            format!("[{}]:{}", self.url.host, self.url.port)
        } else {
            format!("{}:{}", self.url.host, self.url.port)
        };
        let body = body.unwrap_or_default();
        let mut request = format!(
            "{method} {base}{path} HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {secret}\r\n\
             Accept: application/json\r\nConnection: close\r\nContent-Length: {length}\r\n",
            base = self.url.base,
            secret = self.secret.expose(),
            length = body.len(),
        )
        .into_bytes();
        if !body.is_empty() {
            request.extend_from_slice(b"Content-Type: application/json\r\n");
        }
        request.extend_from_slice(b"\r\n");
        request.extend_from_slice(&body);
        match &self.tls {
            Some(connector) => {
                let name = ServerName::try_from(self.url.host.clone())
                    .context("invalid TLS server name")?;
                let stream = connector
                    .connect(name, tcp)
                    .await
                    .context("TLS handshake failed (check api_fp)")?;
                send(stream, &request).await
            }
            None => send(tcp, &request).await,
        }
    }
}

/// Status code and body of an answer.
struct Answer {
    status: u16,
    body: Vec<u8>,
}

async fn send<S: AsyncRead + AsyncWrite + Unpin>(mut stream: S, request: &[u8]) -> Result<Answer> {
    stream.write_all(request).await.context("sending failed")?;
    stream.flush().await.context("sending failed")?;
    let mut raw = Vec::new();
    (&mut stream)
        .take(MAX_RESPONSE + 1)
        .read_to_end(&mut raw)
        .await
        .context("reading the answer failed")?;
    if raw.len() as u64 > MAX_RESPONSE {
        bail!("answer too large");
    }
    parse_answer(&raw)
}

/// Reads status line, headers and a `Content-Length` (or read-to-close) body.
fn parse_answer(raw: &[u8]) -> Result<Answer> {
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .context("malformed answer")?;
    let head = std::str::from_utf8(&raw[..split]).context("malformed answer")?;
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .and_then(|line| line.strip_prefix("HTTP/1."))
        .and_then(|rest| rest.get(2..5))
        .and_then(|code| code.parse::<u16>().ok())
        .context("malformed status line")?;
    let mut body = raw[split + 4..].to_vec();
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if name.eq_ignore_ascii_case("transfer-encoding") {
            bail!("chunked answers are not supported");
        }
        if name.eq_ignore_ascii_case("content-length") {
            let length: usize = value.trim().parse().context("malformed Content-Length")?;
            if body.len() < length {
                bail!("answer cut short");
            }
            body.truncate(length);
        }
    }
    Ok(Answer { status, body })
}

#[derive(Serialize)]
struct BroadcastRequest<'a> {
    publisher: &'a str,
    max_viewers: u16,
    #[serde(rename = "use", skip_serializing_if = "Option::is_none")]
    relay_use: Option<&'static str>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    media: bool,
}

#[derive(Deserialize)]
struct BroadcastAnswer {
    id: String,
    tok: String,
    expires_in: u64,
}

#[derive(Serialize)]
struct ViewerRequest<'a> {
    viewer: &'a str,
}

#[derive(Serialize)]
struct PairRequest<'a> {
    a: &'a str,
    b: &'a str,
    #[serde(rename = "use")]
    relay_use: &'static str,
}

impl RelayApi for HttpRelay {
    async fn status(&self) -> Result<Status> {
        let answer = self
            .call("GET", "/v1/status", None)
            .await
            .context("relay API status")?;
        if answer.status != 200 {
            bail!("relay API status: HTTP {}", answer.status);
        }
        let status: Status =
            serde_json::from_slice(&answer.body).context("relay API status: invalid answer")?;
        status.validate()
    }

    async fn create_pair(&self, a: &str, b: &str, relay_use: RelayUse) -> Result<Pair, PairError> {
        let body = serde_json::to_vec(&PairRequest {
            a,
            b,
            relay_use: api_use_name(relay_use),
        })
        .map_err(|e| PairError::Unavailable(e.into()))?;
        let answer = self
            .call("POST", "/v1/pairs", Some(body))
            .await
            .map_err(|e| PairError::Unavailable(e.context("relay API pairs")))?;
        match answer.status {
            200 | 201 => serde_json::from_slice(&answer.body).map_err(|e| {
                PairError::Unavailable(anyhow!("relay API pairs: invalid answer: {e}"))
            }),
            403 => Err(PairError::UseNotAllowed),
            503 => Err(PairError::Full),
            429 => Err(PairError::RateLimited),
            status => Err(PairError::Unavailable(anyhow!(
                "relay API pairs: HTTP {status}"
            ))),
        }
    }

    async fn remove_peer(&self, hash: &str) -> Result<()> {
        check_hash(hash, "peers")?;
        self.delete(&format!("/v1/peers/{hash}"), "peers").await
    }

    async fn create_broadcast(
        &self,
        publisher: &str,
        max_viewers: u16,
        relay_use: RelayUse,
        media: bool,
    ) -> Result<NewBroadcast, BroadcastError> {
        check_hash(publisher, "broadcasts").map_err(BroadcastError::Unavailable)?;
        let body = serde_json::to_vec(&BroadcastRequest {
            publisher,
            max_viewers,
            relay_use: broadcast_use(relay_use),
            media,
        })
        .map_err(|e| BroadcastError::Unavailable(e.into()))?;
        let answer = self
            .call("POST", "/v1/broadcasts", Some(body))
            .await
            .map_err(|e| BroadcastError::Unavailable(e.context("relay API broadcasts")))?;
        match answer.status {
            200 | 201 => {
                let raw: BroadcastAnswer = serde_json::from_slice(&answer.body).map_err(|e| {
                    BroadcastError::Unavailable(anyhow!(
                        "relay API broadcasts: invalid answer: {e}"
                    ))
                })?;
                let id = parse_broadcast_id(&raw.id).ok_or_else(|| {
                    BroadcastError::Unavailable(anyhow!("relay API broadcasts: invalid id"))
                })?;
                Ok(NewBroadcast {
                    id,
                    tok: raw.tok,
                    expires_in: raw.expires_in,
                })
            }
            403 => Err(BroadcastError::UseNotAllowed),
            503 => Err(BroadcastError::RelayFull),
            status => Err(BroadcastError::Unavailable(anyhow!(
                "relay API broadcasts: HTTP {status}"
            ))),
        }
    }

    async fn admit_viewer(
        &self,
        id: BroadcastId,
        viewer: &str,
    ) -> Result<ViewerToken, BroadcastError> {
        check_hash(viewer, "viewers").map_err(BroadcastError::Unavailable)?;
        let body = serde_json::to_vec(&ViewerRequest { viewer })
            .map_err(|e| BroadcastError::Unavailable(e.into()))?;
        let path = format!("/v1/broadcasts/{}/viewers", broadcast_path_id(id));
        let answer = self
            .call("POST", &path, Some(body))
            .await
            .map_err(|e| BroadcastError::Unavailable(e.context("relay API viewers")))?;
        match answer.status {
            200 | 201 => serde_json::from_slice(&answer.body).map_err(|e| {
                BroadcastError::Unavailable(anyhow!("relay API viewers: invalid answer: {e}"))
            }),
            404 => Err(BroadcastError::Gone),
            409 => Err(BroadcastError::Full),
            status => Err(BroadcastError::Unavailable(anyhow!(
                "relay API viewers: HTTP {status}"
            ))),
        }
    }

    async fn remove_viewer(&self, id: BroadcastId, viewer: &str) -> Result<()> {
        check_hash(viewer, "viewers")?;
        let path = format!("/v1/broadcasts/{}/viewers/{viewer}", broadcast_path_id(id));
        self.delete(&path, "viewers").await
    }

    async fn delete_broadcast(&self, id: BroadcastId) -> Result<()> {
        let path = format!("/v1/broadcasts/{}", broadcast_path_id(id));
        self.delete(&path, "broadcasts").await
    }
}

impl HttpRelay {
    async fn delete(&self, path: &str, what: &str) -> Result<()> {
        let answer = self
            .call("DELETE", path, None)
            .await
            .with_context(|| format!("relay API {what}"))?;
        if !(200..300).contains(&answer.status) {
            bail!("relay API {what}: HTTP {}", answer.status);
        }
        Ok(())
    }
}

/// DNS name (at most 253 characters of letter-digit-hyphen labels) or an IP literal that is not
/// unspecified, multicast or broadcast.
fn valid_host(host: &str) -> bool {
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        let broadcast = matches!(ip, std::net::IpAddr::V4(v4) if v4.is_broadcast());
        return !ip.is_unspecified() && !ip.is_multicast() && !broadcast;
    }
    !host.is_empty()
        && host.len() <= 253
        && host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

/// TLS 1.3 client that accepts exactly the certificate with SHA-256 `pin`.
fn pinned_connector(pin: String) -> Result<TlsConnector> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = ClientConfig::builder_with_provider(Arc::clone(&provider))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .context("TLS setup")?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Pinned { pin, provider }))
        .with_no_client_auth();
    Ok(TlsConnector::from(Arc::new(config)))
}

#[derive(Debug)]
struct Pinned {
    pin: String,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let digest = ring::digest::digest(&ring::digest::SHA256, end_entity.as_ref());
        let hex: String = digest.as_ref().iter().map(|b| format!("{b:02x}")).collect();
        if hex == self.pin {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General(
                "relay API certificate does not match api_fp".into(),
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_are_parsed_with_and_without_length() {
        let answer =
            parse_answer(b"HTTP/1.1 201 Created\r\nContent-Length: 2\r\n\r\n{}junk").expect("ok");
        assert_eq!((answer.status, answer.body.as_slice()), (201, &b"{}"[..]));
        let answer = parse_answer(b"HTTP/1.0 204 No Content\r\n\r\n").expect("ok");
        assert_eq!((answer.status, answer.body.len()), (204, 0));
        assert!(parse_answer(b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\n{}").is_err());
        assert!(parse_answer(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n").is_err());
        assert!(parse_answer(b"garbage").is_err());
    }

    #[test]
    fn broadcast_ids_are_16_lowercase_hex() {
        assert_eq!(
            parse_broadcast_id("00000000000000ff"),
            Some(BroadcastId(255))
        );
        assert_eq!(broadcast_path_id(BroadcastId(255)), "00000000000000ff");
        for bad in [
            "00000000000000FF",
            "ff",
            "00000000000000fg",
            "000000000000000ff",
            "../x",
        ] {
            assert_eq!(parse_broadcast_id(bad), None, "{bad}");
        }
    }

    #[test]
    fn unknown_and_repeated_uses_are_dropped_from_the_status() {
        let status: Status = serde_json::from_str(&(
            r#"{"boot_id":"b","host":"relay.test","udp":1,"tcp":1,"fp":""#.to_owned()
                + &"ab".repeat(32)
                + r#"","uses":["screen_share","voice","images","images"],"broadcast":{"max_viewers":25}}"#),
        )
        .expect("parses");
        let status = status.validate().expect("valid");
        assert_eq!(
            status.uses,
            Some(vec!["images".to_owned(), "screen_share".to_owned()])
        );
        assert_eq!(
            status.announced_uses(),
            Some(vec![RelayUse::Images, RelayUse::ScreenShare])
        );
    }

    #[test]
    fn the_camera_use_passes_through_to_the_announcement() {
        let status: Status = serde_json::from_str(
            &(r#"{"boot_id":"b","host":"relay.test","udp":1,"tcp":1,"fp":""#.to_owned()
                + &"ab".repeat(32)
                + r#"","uses":["camera","screen_share"]}"#),
        )
        .expect("parses");
        let status = status.validate().expect("valid");
        assert_eq!(
            status.announced_uses(),
            Some(vec![RelayUse::ScreenShare, RelayUse::Camera])
        );
    }

    #[test]
    fn plugin_data_passes_through_with_its_limit_only_while_allowed() {
        let parse = |uses: &str| {
            let status: Status = serde_json::from_str(
                &(r#"{"boot_id":"b","host":"relay.test","udp":1,"tcp":1,"fp":""#.to_owned()
                    + &"ab".repeat(32)
                    + r#"","plugin_data":{"max_kbps_per_sender":512}"#
                    + uses
                    + "}"),
            )
            .expect("parses");
            status.validate().expect("valid")
        };
        let on = parse(r#","uses":["plugin_data","images"]"#);
        assert_eq!(
            on.announced_uses(),
            Some(vec![RelayUse::Images, RelayUse::PluginData])
        );
        assert_eq!(on.plugin_data_kbps(), Some(512));
        let off = parse(r#","uses":["images"]"#);
        assert_eq!(off.announced_uses(), Some(vec![RelayUse::Images]));
        assert_eq!(off.plugin_data_kbps(), None);
        assert_eq!(parse("").plugin_data_kbps(), Some(512));
    }

    #[test]
    fn a_broadcast_names_its_use_except_for_screen_sharing() {
        let body = |relay_use| {
            serde_json::to_string(&BroadcastRequest {
                publisher: "p",
                max_viewers: 8,
                relay_use: broadcast_use(relay_use),
                media: false,
            })
            .expect("encodes")
        };
        assert_eq!(
            body(RelayUse::ScreenShare),
            r#"{"publisher":"p","max_viewers":8}"#
        );
        assert_eq!(
            body(RelayUse::PluginData),
            r#"{"publisher":"p","max_viewers":8,"use":"plugin_data"}"#
        );
        assert_eq!(
            body(RelayUse::Camera),
            r#"{"publisher":"p","max_viewers":8,"use":"camera"}"#
        );
    }

    fn status_with(extra: &str) -> Status {
        let json = format!(
            r#"{{"boot_id":"b","host":"relay.example.org","udp":443,"tcp":443,"fp":"{}"{extra}}}"#,
            "ab".repeat(32)
        );
        serde_json::from_str(&json).expect("status")
    }

    #[test]
    fn the_relay_version_is_read_from_the_status() {
        assert_eq!(
            status_with(r#","ver":"0.3.1""#).ver.as_deref(),
            Some("0.3.1")
        );
        assert_eq!(
            status_with(r#","ver":"  1.0.0-rc.1+build 7 ""#)
                .ver
                .as_deref(),
            Some("1.0.0-rc.1+build 7")
        );
        let longest = "9".repeat(32);
        assert_eq!(
            status_with(&format!(r#","ver":"{longest}""#)).ver,
            Some(longest)
        );
    }

    #[test]
    fn a_relay_without_a_version_reports_none() {
        assert_eq!(status_with("").ver, None);
        assert_eq!(status_with(r#","ver":null"#).ver, None);
    }

    #[test]
    fn an_invalid_relay_version_counts_as_missing() {
        let too_long = format!(r#","ver":"{}""#, "9".repeat(33));
        for extra in [
            r#","ver":"""#,
            r#","ver":"   ""#,
            r#","ver":"0.3.1\n<b>""#,
            r#","ver":"0.3.1\u0000""#,
            r#","ver":"v\u00e4rsion""#,
            r#","ver":3"#,
            r#","ver":["0.3.1"]"#,
            r#","ver":{"major":0}"#,
            too_long.as_str(),
        ] {
            let status = status_with(extra);
            assert_eq!(status.ver, None, "{extra}");
            // The rest of the status is still good: a bad version never takes the relay offline.
            assert_eq!(status.host, "relay.example.org", "{extra}");
        }
    }

    #[test]
    fn status_is_checked_before_it_is_announced() {
        let good = Status {
            boot_id: "0123456789abcdef".into(),
            host: "relay.example.org".into(),
            udp: 443,
            tcp: 443,
            fp: "AB".repeat(32),
            uses: None,
            broadcast: None,
            plugin_data: None,
            media: 0,
            ver: None,
        };
        assert_eq!(good.clone().validate().expect("valid").fp, "ab".repeat(32));
        let bad: [fn(&mut Status); 9] = [
            |s| s.broadcast = Some(BroadcastStatus { max_viewers: 0 }),
            |s| {
                s.plugin_data = Some(PluginDataStatus {
                    max_kbps_per_sender: 0,
                })
            },
            |s| s.host = "0.0.0.0".into(),
            |s| s.host = "224.0.0.1".into(),
            |s| s.host = "255.255.255.255".into(),
            |s| s.host = "bad_host.example".into(),
            |s| s.udp = 0,
            |s| s.fp = "abc".into(),
            |s| s.boot_id = String::new(),
        ];
        for change in bad {
            let mut status = good.clone();
            change(&mut status);
            assert!(status.validate().is_err());
        }
        for host in ["127.0.0.1", "::1", "192.168.1.2", "relay-1.local"] {
            assert!(valid_host(host), "{host}");
        }
    }

    /// A one-shot HTTPS relay with a fresh self-signed certificate; returns its URL and pin.
    async fn tls_relay() -> (String, String) {
        tls_relay_with(rustls::crypto::aws_lc_rs::default_provider()).await
    }

    async fn tls_relay_with(provider: rustls::crypto::CryptoProvider) -> (String, String) {
        let generated =
            rcgen::generate_simple_self_signed(vec!["localhost".into()]).expect("certificate");
        let der = generated.cert.der().clone();
        let pin = ring::digest::digest(&ring::digest::SHA256, der.as_ref())
            .as_ref()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let key =
            rustls::pki_types::PrivateKeyDer::Pkcs8(generated.signing_key.serialize_der().into());
        let config = rustls::ServerConfig::builder_with_provider(Arc::new(provider))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .expect("versions")
            .with_no_client_auth()
            .with_single_cert(vec![der], key)
            .expect("server config");
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let url = format!(
            "https://localhost:{}",
            listener.local_addr().expect("addr").port()
        );
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let Ok(mut tls) = acceptor.accept(tcp).await else {
                    continue;
                };
                let mut buf = [0u8; 4096];
                let _ = tls.read(&mut buf).await;
                let body = format!(
                    r#"{{"boot_id":"b","host":"relay.test","udp":443,"tcp":443,"fp":"{}"}}"#,
                    "ab".repeat(32)
                );
                let answer = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                let _ = tls.write_all(answer.as_bytes()).await;
                let _ = tls.shutdown().await;
            }
        });
        (url, pin)
    }

    fn relay(url: &str, pin: &str) -> HttpRelay {
        let config = PeerConfig {
            api_fp: Some(pin.into()),
            ..PeerConfig::new(url)
        };
        HttpRelay::new(&config, Secret::new("s".repeat(32))).expect("relay")
    }

    #[tokio::test]
    async fn https_accepts_only_the_pinned_certificate() {
        let (url, pin) = tls_relay().await;
        let status = relay(&url, &pin)
            .status()
            .await
            .expect("pinned certificate");
        assert_eq!(status.host, "relay.test");
        let error = relay(&url, &"00".repeat(32))
            .status()
            .await
            .expect_err("another certificate");
        assert!(format!("{error:#}").contains("api_fp"), "{error:#}");
    }

    /// mumpeer up to 0.4.0 has no post-quantum key exchange.
    #[tokio::test]
    async fn older_relays_still_work() {
        #[expect(deprecated, reason = "older relays use it")]
        let older = rustls::crypto::ring::default_provider();
        let (url, pin) = tls_relay_with(older).await;
        let status = relay(&url, &pin).status().await.expect("older relay");
        assert_eq!(status.host, "relay.test");
    }
}
