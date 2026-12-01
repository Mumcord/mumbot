//! Plugin data messages of the peer module (data id `mumcord.peer`, spec 04 section 6.4) and the
//! Mumcord hello it listens for.
//!
//! The `mumcord.peer` messages themselves come from `mumcord-p2p`, the crate Mumcord uses too, so
//! the bot and the client cannot drift apart: compact JSON `{"v":1,"t":…}` of at most 1000 bytes
//! (the server's plugin data limit). Requests come from other clients and are untrusted; the
//! decoder checks the size before parsing, reads any `v >= 1` and ignores unknown fields. The
//! sender of a request is always the session the server stamped, never a payload field.

use serde::Deserialize;

pub use mumcord_p2p::{
    BroadcastErrorReason, BroadcastId, BroadcastKind, CAMERA_FEATURE, MEDIA_VERSION,
    PEER_DATA_ID as DATA_ID, PeerMessage, RelayAnnouncement, RelayState, RelayToken, RelayUse,
    RequestId, TokenErrorReason,
};

/// Plugin data id of the hello every Mumcord client sends on connect and to people who join.
pub const HELLO_ID: &str = "mumcord.hello";
/// The hello feature of clients that can use P2P, and so the relay.
pub const P2P_FEATURE: &str = "p2p";
/// The hello feature of clients that can share and watch screens; broadcasts need it on both
/// sides (Mumcord spec 07, section 6.6).
pub const SCREEN_SHARE_FEATURE: &str = "screen-share";
/// The hello feature of clients that run plugins; plugin data broadcasts need it on both sides
/// (Mumcord spec 09, FR-9.88).
pub const PLUGINS_FEATURE: &str = "plugins";

#[derive(Deserialize)]
struct Hello {
    app: String,
    v: u32,
    #[serde(default)]
    features: Vec<String>,
}

/// Whether the payload is a Mumcord hello (any version from 1 up), whatever it lists.
pub fn is_hello(data: &[u8]) -> bool {
    data.len() <= mumble_client_protocol::PLUGIN_DATA_MAX
        && serde_json::from_slice::<Hello>(data).is_ok_and(|h| h.app == "mumcord" && h.v >= 1)
}

/// Whether the payload is a Mumcord hello (any version from 1 up) that lists `p2p`.
pub fn is_p2p_hello(data: &[u8]) -> bool {
    hello_lists(data, P2P_FEATURE)
}

/// Whether the payload is a Mumcord hello (any version from 1 up) that lists `feature`.
pub fn hello_lists(data: &[u8], feature: &str) -> bool {
    data.len() <= mumble_client_protocol::PLUGIN_DATA_MAX
        && serde_json::from_slice::<Hello>(data).is_ok_and(|h| {
            h.app == "mumcord" && h.v >= 1 && h.features.iter().any(|f| f == feature)
        })
}

/// Adds the relay's version to an encoded relay announcement as `rv`.
///
/// `RelayAnnouncement` of the shared crate has no field for it yet, so the key is appended to
/// the encoded JSON object. Clients that do not know `rv` ignore it like any unknown field. The
/// announcement goes out unchanged when the result would not fit into one plugin data message:
/// the version is only shown, the rest is needed to connect.
pub fn with_relay_version(announcement: Vec<u8>, version: &str) -> Vec<u8> {
    let (Some(body), Ok(version)) = (
        announcement.strip_suffix(b"}"),
        serde_json::to_string(version),
    ) else {
        return announcement;
    };
    let mut data = body.to_vec();
    data.extend_from_slice(br#","rv":"#);
    data.extend_from_slice(version.as_bytes());
    data.push(b'}');
    if data.len() > mumble_client_protocol::PLUGIN_DATA_MAX {
        return announcement;
    }
    data
}

#[cfg(test)]
mod tests {
    use super::*;

    const RID: RequestId = RequestId(0x0123_4567_89ab_cdef);

    fn json(message: &PeerMessage) -> serde_json::Value {
        serde_json::from_slice(&message.encode().expect("encodes")).expect("json")
    }

    fn decode_request(data: &[u8]) -> Option<(RequestId, u32, Option<RelayUse>)> {
        match PeerMessage::decode(data) {
            Ok(PeerMessage::TokenRequest {
                rid,
                peer,
                relay_use,
            }) => Some((rid, peer, relay_use)),
            _ => None,
        }
    }

    fn announcement(host: &str) -> PeerMessage {
        PeerMessage::Relay(RelayAnnouncement {
            host: host.into(),
            udp: 443,
            tcp: 443,
            fingerprint: [0xab; 32],
            state: RelayState::Up,
            seq: 4,
            uses: Some(vec![RelayUse::Images]),
            broadcast: Some(25),
            plugin_data_kbps: None,
            registered_only: false,
            media: true,
        })
    }

    #[test]
    fn the_relay_version_is_appended_and_older_clients_still_read_the_announcement() {
        let relay = announcement("relay.example.org");
        let plain = relay.encode().expect("encodes");
        let data = with_relay_version(plain.clone(), "0.3.1");
        assert!(data.ends_with(br#","mv":2,"rv":"0.3.1"}"#));
        let mut expected = json(&relay);
        expected["rv"] = "0.3.1".into();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&data).expect("json"),
            expected
        );
        // The decoder of the shared crate knows no `rv`: it must read everything else unchanged.
        assert_eq!(PeerMessage::decode(&data).expect("decodes"), relay);

        // Characters that need escaping stay inside the JSON string.
        let quoted = with_relay_version(plain, r#"0.3.1 "x\y""#);
        let value: serde_json::Value = serde_json::from_slice(&quoted).expect("json");
        assert_eq!(value["rv"], r#"0.3.1 "x\y""#);
        assert_eq!(PeerMessage::decode(&quoted).expect("decodes"), relay);
    }

    #[test]
    fn the_relay_version_is_left_out_when_the_announcement_would_get_too_large() {
        // The longest host and the longest version together stay far below the limit.
        let label = "a".repeat(61);
        let host = format!("{label}.{label}.{label}.{label}.b.com");
        assert_eq!(host.len(), 253);
        let longest = announcement(&host).encode().expect("encodes");
        let data = with_relay_version(longest, &"9".repeat(32));
        assert!(data.len() <= mumble_client_protocol::PLUGIN_DATA_MAX);
        assert!(data.ends_with(br#"9"}"#));

        let mut full = br#"{"v":1,"t":"relay","pad":""#.to_vec();
        full.resize(mumble_client_protocol::PLUGIN_DATA_MAX - 2, b'x');
        full.extend_from_slice(br#""}"#);
        assert_eq!(with_relay_version(full.clone(), "0.3.1"), full);
        // Not a JSON object: nothing to append to.
        assert_eq!(with_relay_version(b"[]".to_vec(), "0.3.1"), b"[]");
    }

    #[test]
    fn outgoing_messages_match_the_spec() {
        let relay = PeerMessage::Relay(RelayAnnouncement {
            host: "relay.example.org".into(),
            udp: 443,
            tcp: 443,
            fingerprint: [0xab; 32],
            state: RelayState::Up,
            seq: 4,
            uses: Some(vec![RelayUse::Images, RelayUse::Files]),
            broadcast: Some(25),
            plugin_data_kbps: None,
            registered_only: true,
            media: false,
        });
        assert_eq!(
            json(&relay),
            serde_json::json!({"v":1,"t":"relay","host":"relay.example.org","udp":443,"tcp":443,
                "fp":"ab".repeat(32),"state":"up","seq":4,
                "u":["img","file"],"bc":25,"reg":true})
        );
        let token = PeerMessage::Token {
            rid: RID,
            a: 3,
            b: 5,
            token: RelayToken::parse(&"t".repeat(43)).expect("token"),
            ttl: 120,
        };
        assert_eq!(
            json(&token),
            serde_json::json!({"v":1,"t":"token","rid":"0123456789abcdef","a":3,"b":5,
                "tok":"t".repeat(43),"ttl":120})
        );
        let reasons = [
            (TokenErrorReason::Denied, "denied"),
            (TokenErrorReason::PeerGone, "peer-gone"),
            (TokenErrorReason::PeerNotMumcord, "peer-not-mumcord"),
            (TokenErrorReason::RateLimited, "rate-limited"),
            (TokenErrorReason::RelayDown, "relay-down"),
            (TokenErrorReason::RelayFull, "relay-full"),
            (TokenErrorReason::UseNotAllowed, "use-not-allowed"),
            (TokenErrorReason::NotRegistered, "not-registered"),
            (TokenErrorReason::GroupNotAllowed, "group-not-allowed"),
            (TokenErrorReason::NoHello, "no-hello"),
        ];
        for (reason, text) in reasons {
            assert_eq!(
                json(&PeerMessage::TokenError { rid: RID, reason }),
                serde_json::json!({"v":1,"t":"token-err","rid":"0123456789abcdef","r":text})
            );
        }
    }

    #[test]
    fn requests_are_read_leniently_and_everything_else_is_ignored() {
        assert_eq!(
            decode_request(br#"{"v":3,"t":"token-req","rid":"0123456789abcdef","peer":9,"x":1}"#),
            Some((RID, 9, None))
        );
        assert_eq!(
            decode_request(
                br#"{"v":1,"t":"token-req","rid":"0123456789abcdef","peer":9,"use":"file"}"#
            ),
            Some((RID, 9, Some(RelayUse::Files)))
        );
        for bad in [
            &br#"{"v":0,"t":"token-req","rid":"0123456789abcdef","peer":9}"#[..],
            br#"{"v":1,"t":"relay","rid":"0123456789abcdef","peer":9}"#,
            br#"{"v":1,"t":"token-req","peer":9}"#,
            br#"{"v":1,"t":"token-req","rid":"0123456789ABCDEF","peer":9}"#,
            br#"{"v":1,"t":"token-req","rid":"0123","peer":9}"#,
            br#"{"v":1,"t":"token-req","rid":"0123456789abcdef","peer":-1}"#,
            b"nope",
        ] {
            assert_eq!(decode_request(bad), None);
        }
        let mut big =
            br#"{"v":1,"t":"token-req","rid":"0123456789abcdef","peer":9,"pad":""#.to_vec();
        big.extend(std::iter::repeat_n(b'x', 1000));
        big.extend(br#""}"#);
        assert_eq!(decode_request(&big), None);
    }

    #[test]
    fn only_a_mumcord_hello_with_p2p_counts() {
        assert!(is_p2p_hello(
            br#"{"app":"mumcord","v":1,"features":["history-sync","p2p"]}"#
        ));
        assert!(is_p2p_hello(
            br#"{"app":"mumcord","v":4,"features":["p2p"],"x":1}"#
        ));
        assert!(!is_p2p_hello(
            br#"{"app":"mumcord","v":1,"features":["history-sync"]}"#
        ));
        assert!(!is_p2p_hello(br#"{"app":"mumcord","v":1}"#));
        assert!(!is_p2p_hello(
            br#"{"app":"other","v":1,"features":["p2p"]}"#
        ));
        assert!(!is_p2p_hello(
            br#"{"app":"mumcord","v":0,"features":["p2p"]}"#
        ));
    }
}
