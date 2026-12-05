//! The wire format of a reaction notice (Mumcord spec 27 FR-27.39, MB-27.1), following
//! `mumcord.msgedit` ([`super::msgedit`]) exactly: plugin data with the id [`DATA_ID`], sent
//! only to sessions that announced the hello feature [`FEATURE`].
//!
//! A notice is one Bovnar document with the entries `v, t, c, m{k,ts}, now, at, e`, carried in
//! the slice envelope of history sync (FR-16.22); a notice is small and fits one slice.
//!
//! Everything received is untrusted: the size is checked before anything is parsed, every
//! entry is validated for type, length and range, entries a receiver does not know are
//! ignored, and a higher `v` (of the packet or of the document) is dropped. Whether the emoji
//! is one emoji is checked by [`is_emoji`], not here, so a refusal can be counted as such.

use std::collections::HashSet;
use std::sync::LazyLock;

use bovnar::{Base, Writer};

pub use super::slices::{Assembled, Assembler, Slice, Slicing};
pub use super::v2::MessageRef;
use super::v2::{
    carryable, document, octets, optional, parse_document, required, text, time, write_time,
};
pub use super::wire::WireError;

/// Plugin data id of a reaction notice; other ids are ignored.
pub const DATA_ID: &str = "mumcord.react";
/// Hello feature of clients that send and take reactions (FR-27.41).
pub const FEATURE: &str = "react";
/// Version of the packet envelope and of the document layout.
pub const VERSION: u32 = 1;
/// Bytes of an emoji at most (FR-27.39).
pub const MAX_EMOJI: usize = 64;
/// Bytes of a channel key (the channel's path) at most, as in a change notice.
const MAX_CHANNEL_KEY: usize = 2048;
/// Bytes of a whole document at most: the channel key plus everything around it.
pub const MAX_DOCUMENT: usize = MAX_CHANNEL_KEY + 1024;

/// The fully-qualified emoji Mumcord offers (FR-27.2): every emoji of Unicode's
/// `emoji-test.txt` for Emoji 18.0 without components, with its skin-tone variants, one per
/// line. Generated from Mumcord's `assets/emoji/emoji.json`; Unicode data under the licence in
/// `assets/emoji/LICENSE-Unicode-3.0.txt`.
const EMOJI_LIST: &str = include_str!("../../assets/emoji/fully-qualified.txt");

static EMOJI: LazyLock<HashSet<&'static str>> = LazyLock::new(|| EMOJI_LIST.lines().collect());

/// Whether `text` is exactly one fully-qualified emoji (FR-27.27): letters, two emoji, a form
/// without its variation selector or anything else is refused.
pub fn is_emoji(text: &str) -> bool {
    text.len() <= MAX_EMOJI && EMOJI.contains(text)
}

/// Every emoji [`is_emoji`] takes, in the order of the list.
#[cfg(test)]
pub(crate) fn all_emoji() -> impl Iterator<Item = &'static str> {
    EMOJI_LIST.lines()
}

/// Whether a notice adds or removes the reaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Add,
    Remove,
}

/// A reaction notice. It never names the reactor: that is always the session that sent it
/// (FR-27.32).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub action: Action,
    /// Channel key as in FR-16.24; `None` for a private chat.
    pub channel: Option<String>,
    /// The message as originally sent (FR-27.30).
    pub message: MessageRef,
    /// The reactor's clock when the notice is sent (FR-27.31).
    pub now: i64,
    /// When the reaction was added or removed, by the reactor's clock.
    pub at: i64,
    pub emoji: String,
}

/// The Bovnar document of `notice`; `None` if it is larger than a notice may be.
pub fn encode(notice: &Notice) -> Option<Vec<u8>> {
    let written = document(|w: &mut Writer| {
        w.write_uint("v", VERSION.into(), 8, Base::DECIMAL)?;
        w.write_string(
            "t",
            match notice.action {
                Action::Add => "add",
                Action::Remove => "rm",
            },
        )?;
        if let Some(channel) = &notice.channel {
            w.write_string("c", &carryable(channel))?;
        }
        w.begin_struct("m")?;
        w.write_octets("k", &notice.message.k)?;
        write_time(w, "ts", notice.message.ts)?;
        w.end_struct()?;
        write_time(w, "now", notice.now)?;
        write_time(w, "at", notice.at)?;
        w.write_string("e", &carryable(&notice.emoji))
    })?;
    (written.len() <= MAX_DOCUMENT).then_some(written)
}

/// Reads a notice from a reassembled document.
pub fn decode(bytes: &[u8]) -> Result<Notice, WireError> {
    let doc = parse_document(bytes, MAX_DOCUMENT, VERSION.into())?;
    let action = match text(required(doc.get("t"))?, 16)? {
        "add" => Action::Add,
        "rm" => Action::Remove,
        // A kind a newer client added: nothing this client can carry out.
        _ => return Err(WireError::Malformed),
    };
    let reference = required(doc.get("m"))?;
    Ok(Notice {
        action,
        channel: optional(doc.get("c"))
            .map(|c| text(c, MAX_CHANNEL_KEY).map(str::to_owned))
            .transpose()?,
        message: MessageRef {
            k: octets(required(reference.get("k"))?)?,
            ts: time(required(reference.get("ts"))?)?,
        },
        now: time(required(doc.get("now"))?)?,
        at: time(required(doc.get("at"))?)?,
        emoji: text(required(doc.get("e"))?, MAX_EMOJI)?.to_owned(),
    })
}

/// The slices of a notice: the envelope of history sync (FR-16.22) with this layout version.
pub const SLICES: Slicing = Slicing {
    version: VERSION,
    max_document: MAX_DOCUMENT,
};

/// The plugin-data packets that carry `document`, each within
/// [`mumble_client_protocol::PLUGIN_DATA_MAX`].
pub fn packets(id: u32, document: &[u8]) -> Vec<Vec<u8>> {
    SLICES.packets(id, document)
}

/// Reads one received packet.
pub fn decode_packet(data: &[u8]) -> Result<Slice, WireError> {
    SLICES.decode_packet(data)
}

#[cfg(test)]
mod tests {
    use mumble_client_protocol::PLUGIN_DATA_MAX;

    use super::*;

    fn notice(action: Action) -> Notice {
        Notice {
            action,
            channel: Some("Lobby/Team 1".to_owned()),
            message: MessageRef {
                k: [7; 16],
                ts: 1_700_000_000_000,
            },
            now: 1_700_000_093_000,
            at: 1_700_000_092_000,
            emoji: "👍🏽".to_owned(),
        }
    }

    fn reassembled(notice: &Notice) -> Notice {
        let document = encode(notice).expect("fits");
        let packets = packets(5, &document);
        assert_eq!(packets.len(), 1, "a notice is one slice");
        assert!(packets[0].len() <= PLUGIN_DATA_MAX);
        let mut assembler = SLICES.assembler();
        match assembler.push(9, decode_packet(&packets[0]).expect("packet")) {
            Assembled::Document(bytes) => decode(&bytes).expect("notice"),
            other => panic!("not complete: {other:?}"),
        }
    }

    #[test]
    fn additions_and_removals_round_trip() {
        for notice in [notice(Action::Add), notice(Action::Remove)] {
            assert_eq!(reassembled(&notice), notice);
        }
        let private = Notice {
            channel: None,
            ..notice(Action::Add)
        };
        assert_eq!(reassembled(&private), private);
    }

    /// A document with the entries of a notice, written by hand.
    fn patched(version: u64, kind: &str, key: &[u8], emoji: Option<&str>, extra: bool) -> Vec<u8> {
        document(|w: &mut Writer| {
            w.write_uint("v", version, 8, Base::DECIMAL)?;
            w.write_string("t", kind)?;
            if extra {
                w.write_string("later", "something a newer client adds")?;
            }
            w.write_string("c", "Lobby")?;
            w.begin_struct("m")?;
            w.write_octets("k", key)?;
            write_time(w, "ts", 1)?;
            w.end_struct()?;
            write_time(w, "now", 2)?;
            write_time(w, "at", 2)?;
            match emoji {
                Some(emoji) => w.write_string("e", emoji),
                None => Ok(()),
            }
        })
        .expect("document")
    }

    #[test]
    fn unknown_entries_are_ignored_and_a_higher_version_is_dropped() {
        let notice = decode(&patched(1, "rm", &[3; 16], Some("🎉"), true)).expect("notice");
        assert_eq!(notice.action, Action::Remove);
        assert_eq!(notice.emoji, "🎉");
        assert_eq!(
            decode(&patched(2, "add", &[3; 16], Some("🎉"), false)),
            Err(WireError::Version(2))
        );
        assert_eq!(
            decode(&patched(0, "add", &[3; 16], Some("🎉"), false)),
            Err(WireError::Malformed)
        );
    }

    #[test]
    fn hostile_documents_are_refused() {
        // An unknown kind, a key of the wrong length, no emoji, an emoji over 64 bytes.
        assert!(decode(&patched(1, "set", &[3; 16], Some("🎉"), false)).is_err());
        assert!(decode(&patched(1, "add", &[3; 15], Some("🎉"), false)).is_err());
        assert!(decode(&patched(1, "add", &[3; 16], None, false)).is_err());
        let long = "x".repeat(MAX_EMOJI + 1);
        assert!(decode(&patched(1, "add", &[3; 16], Some(&long), false)).is_err());
        assert!(decode(b"").is_err());
        assert!(decode(&[0xff; 64]).is_err());
        assert_eq!(decode(&vec![0; MAX_DOCUMENT + 1]), Err(WireError::TooLarge));
        assert_eq!(
            decode_packet(&vec![b'x'; PLUGIN_DATA_MAX + 1]),
            Err(WireError::TooLarge)
        );
        assert_eq!(
            decode_packet(b"{\"v\":2,\"r\":1,\"i\":0,\"last\":true}\nx"),
            Err(WireError::Version(2))
        );
    }

    #[test]
    fn only_one_fully_qualified_emoji_is_an_emoji() {
        for good in ["👍", "👍🏽", "❤️", "🏳️‍🌈", "👩🏿‍💻", "🇩🇪", "#️⃣", "🏴󠁧󠁢󠁳󠁣󠁴󠁿"]
        {
            assert!(is_emoji(good), "{good}");
        }
        // Not fully-qualified, two emoji, a skin tone alone, text, nothing.
        for bad in ["❤", "👍👍", "🏽", "ok", "👍 ", "", "a👍"] {
            assert!(!is_emoji(bad), "{bad}");
        }
    }
}
