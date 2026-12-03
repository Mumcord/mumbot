//! The wire format of a change notice (Mumcord spec 21 FR-21.25, MB-21.1), ported unchanged
//! from Mumcord's `crates/engine/src/msgedit/wire.rs`: plugin data with the id
//! [`DATA_ID`], sent only to sessions that announced the hello feature [`FEATURE`].
//!
//! A notice is one Bovnar document with the entries `v, t, c, m{k,ts}, now, at, rev, b, qk`.
//! Every plugin-data packet is a short JSON line `{"v":1,"r":<id>,"i":<index>,"last":<bool>}`,
//! a line feed and a slice of the document: the envelope of history sync (FR-16.22). A
//! document that fits one packet is a single slice with `i` 0 and `last` true.
//!
//! Everything received is untrusted: the size is checked before anything is parsed, every
//! entry is validated for type, length and range, entries a receiver does not know are
//! ignored, and a higher `v` (of the packet or of the document) is dropped.

use bovnar::{Base, Writer};
#[cfg(test)]
use mumble_client_protocol::PLUGIN_DATA_MAX;

use super::core::MAX_BODY;
pub use super::slices::{Assembled, Assembler, SLICE_BUDGET, Slice, Slicing};
pub use super::v2::MessageRef;
use super::v2::{
    begin_list, carryable, document, list, octets, optional, parse_document, required, text, time,
    uint, write_octets_item, write_time,
};
pub use super::wire::WireError;

/// Plugin data id of a change notice; other ids are ignored.
pub const DATA_ID: &str = "mumcord.msgedit";
/// Hello feature of clients that carry out change notices (FR-21.25b).
pub const FEATURE: &str = "msgedit";
/// Version of the packet envelope and of the document layout.
pub const VERSION: u32 = 1;
/// Quote keys a notice carries at most (FR-21.40).
pub const MAX_QUOTE_KEYS: usize = 8;
/// Highest revision of one message (FR-21.26).
pub const MAX_REVISION: u32 = 100;
/// Bytes of a channel key (the channel's path) at most.
const MAX_CHANNEL_KEY: usize = 2048;
/// Bytes of a whole document at most: the largest body plus everything around it.
pub const MAX_DOCUMENT: usize = MAX_BODY + MAX_CHANNEL_KEY + 1024;

/// What a notice does to its message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    /// The new body, with pictures as references and never as data (FR-16.28).
    Edit {
        body: String,
    },
    Delete,
}

/// A change notice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub change: Change,
    /// Channel key as in FR-16.24; `None` for a private chat.
    pub channel: Option<String>,
    /// The message as originally sent (FR-21.11, FR-21.12).
    pub message: MessageRef,
    /// The author's clock when the notice is sent (FR-21.13).
    pub now: i64,
    /// When the change was made.
    pub at: i64,
    /// Revision number, starting at 1.
    pub rev: u32,
    /// Quote keys of the earlier versions (FR-21.40).
    pub quote_keys: Vec<[u8; 16]>,
}

/// The Bovnar document of `notice`; `None` if it is larger than a notice may be.
pub fn encode(notice: &Notice) -> Option<Vec<u8>> {
    let written = document(|w: &mut Writer| {
        w.write_uint("v", VERSION.into(), 8, Base::DECIMAL)?;
        w.write_string(
            "t",
            match notice.change {
                Change::Edit { .. } => "edit",
                Change::Delete => "del",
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
        w.write_uint("rev", notice.rev.into(), 32, Base::DECIMAL)?;
        if let Change::Edit { body } = &notice.change {
            w.write_string("b", &carryable(body))?;
        }
        if !notice.quote_keys.is_empty() {
            begin_list(w, "qk")?;
            for key in &notice.quote_keys {
                write_octets_item(w, key)?;
            }
            w.end_array_row()?;
        }
        Ok(())
    })?;
    (written.len() <= MAX_DOCUMENT).then_some(written)
}

/// Reads a notice from a reassembled document.
pub fn decode(bytes: &[u8]) -> Result<Notice, WireError> {
    let doc = parse_document(bytes, MAX_DOCUMENT, VERSION.into())?;
    let kind = text(required(doc.get("t"))?, 16)?;
    let change = match kind {
        "edit" => Change::Edit {
            body: text(required(doc.get("b"))?, MAX_BODY)?.to_owned(),
        },
        "del" => Change::Delete,
        // A kind a newer client added: nothing this client can carry out.
        _ => return Err(WireError::Malformed),
    };
    let reference = required(doc.get("m"))?;
    let quote_keys = match optional(doc.get("qk")) {
        Some(keys) => list(keys, MAX_QUOTE_KEYS)?
            .map(octets)
            .collect::<Result<_, _>>()?,
        None => Vec::new(),
    };
    Ok(Notice {
        change,
        channel: optional(doc.get("c"))
            .map(|c| text(c, MAX_CHANNEL_KEY).map(str::to_owned))
            .transpose()?,
        message: MessageRef {
            k: octets(required(reference.get("k"))?)?,
            ts: time(required(reference.get("ts"))?)?,
        },
        now: time(required(doc.get("now"))?)?,
        at: time(required(doc.get("at"))?)?,
        rev: uint(required(doc.get("rev"))?, u32::MAX.into())? as u32,
        quote_keys,
    })
}

/// The slices of a notice: the envelope of history sync (FR-16.22) with this layout version.
pub const SLICES: Slicing = Slicing {
    version: VERSION,
    max_document: MAX_DOCUMENT,
};

/// The plugin-data packets that carry `document`, each within [`mumble_client_protocol::PLUGIN_DATA_MAX`].
pub fn packets(id: u32, document: &[u8]) -> Vec<Vec<u8>> {
    SLICES.packets(id, document)
}

/// Reads one received packet.
pub fn decode_packet(data: &[u8]) -> Result<Slice, WireError> {
    SLICES.decode_packet(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edit(body: &str) -> Notice {
        Notice {
            change: Change::Edit {
                body: body.to_owned(),
            },
            channel: Some("Lobby/Team 1".to_owned()),
            message: MessageRef {
                k: [7; 16],
                ts: 1_700_000_000_000,
            },
            now: 1_700_000_093_000,
            at: 1_700_000_092_000,
            rev: 3,
            quote_keys: vec![[1; 16], [2; 16]],
        }
    }

    fn deletion() -> Notice {
        Notice {
            change: Change::Delete,
            channel: None,
            quote_keys: Vec::new(),
            ..edit("")
        }
    }

    fn reassembled(notice: &Notice) -> Notice {
        let document = encode(notice).expect("fits");
        let mut assembler = SLICES.assembler();
        let mut out = None;
        for packet in packets(5, &document) {
            assert!(packet.len() <= PLUGIN_DATA_MAX);
            match assembler.push(9, decode_packet(&packet).expect("packet")) {
                Assembled::Document(bytes) => out = Some(bytes),
                Assembled::Waiting => {}
                Assembled::Refused => panic!("refused"),
            }
        }
        decode(&out.expect("complete")).expect("notice")
    }

    #[test]
    fn edits_and_deletions_round_trip() {
        for notice in [edit("<b>new</b> text"), deletion()] {
            assert_eq!(reassembled(&notice), notice);
        }
        assert_eq!(packets(1, &encode(&deletion()).expect("fits")).len(), 1);
    }

    #[test]
    fn a_large_body_is_cut_into_slices_and_put_together_again() {
        let notice = edit(&"x".repeat(MAX_BODY));
        let document = encode(&notice).expect("fits");
        let packets = packets(1, &document);
        assert!(packets.len() > 1 && packets.len() <= SLICES.max_slices());
        assert_eq!(reassembled(&notice), notice);
    }

    #[test]
    fn a_body_over_the_limit_is_not_sent_and_not_read() {
        assert_eq!(encode(&edit(&"x".repeat(MAX_DOCUMENT))), None);
        // A document that claims a longer body than a message may have.
        let forged = document(|w: &mut Writer| {
            w.write_uint("v", 1, 8, Base::DECIMAL)?;
            w.write_string("t", "edit")?;
            w.begin_struct("m")?;
            w.write_octets("k", &[0; 16])?;
            write_time(w, "ts", 1)?;
            w.end_struct()?;
            write_time(w, "now", 1)?;
            write_time(w, "at", 1)?;
            w.write_uint("rev", 1, 32, Base::DECIMAL)?;
            w.write_string("b", &"x".repeat(MAX_BODY + 1))
        })
        .expect("document");
        assert_eq!(decode(&forged), Err(WireError::Malformed));
        assert_eq!(decode(&vec![0; MAX_DOCUMENT + 1]), Err(WireError::TooLarge));
    }

    /// A document with the entries of a deletion, written by hand.
    fn patched(version: u64, kind: &str, key: &[u8], extra: bool) -> Vec<u8> {
        document(|w: &mut Writer| {
            w.write_uint("v", version, 8, Base::DECIMAL)?;
            w.write_string("t", kind)?;
            if extra {
                w.write_string("later", "something a newer client adds")?;
            }
            w.begin_struct("m")?;
            w.write_octets("k", key)?;
            write_time(w, "ts", 1)?;
            w.end_struct()?;
            write_time(w, "now", 2)?;
            write_time(w, "at", 2)?;
            w.write_uint("rev", 1, 32, Base::DECIMAL)
        })
        .expect("document")
    }

    #[test]
    fn unknown_entries_are_ignored_and_a_higher_version_is_dropped() {
        let notice = decode(&patched(1, "del", &[3; 16], true)).expect("notice");
        assert_eq!(notice.change, Change::Delete);
        assert_eq!(notice.message.k, [3; 16]);
        assert_eq!(
            decode(&patched(2, "del", &[3; 16], false)),
            Err(WireError::Version(2))
        );
        assert_eq!(
            decode(&patched(0, "del", &[3; 16], false)),
            Err(WireError::Malformed)
        );
    }

    #[test]
    fn hostile_documents_are_refused() {
        // An unknown kind, a key of the wrong length, an edit without a body, no document.
        assert!(decode(&patched(1, "hide", &[3; 16], false)).is_err());
        assert!(decode(&patched(1, "del", &[3; 15], false)).is_err());
        assert!(decode(&patched(1, "edit", &[3; 16], false)).is_err());
        assert!(decode(b"").is_err());
        assert!(decode(b"{\"t\":\"del\"}").is_err());
        assert!(decode(&[0xff; 64]).is_err());
        // More quote keys than a message keeps.
        let mut many = deletion();
        many.quote_keys = vec![[4; 16]; MAX_QUOTE_KEYS + 1];
        let bytes = encode(&many).expect("document");
        assert_eq!(decode(&bytes), Err(WireError::TooLarge));
    }

    #[test]
    fn hostile_packets_are_refused() {
        assert_eq!(
            decode_packet(&vec![b'x'; PLUGIN_DATA_MAX + 1]),
            Err(WireError::TooLarge)
        );
        assert_eq!(decode_packet(b"no line feed"), Err(WireError::Malformed));
        assert_eq!(decode_packet(b"not json\nx"), Err(WireError::Malformed));
        assert_eq!(
            decode_packet(b"{\"v\":2,\"r\":1,\"i\":0,\"last\":true}\nx"),
            Err(WireError::Version(2))
        );
        assert_eq!(
            decode_packet(b"{\"v\":1,\"r\":1,\"i\":9999,\"last\":true}\nx"),
            Err(WireError::TooLarge)
        );
        // Entries a newer client adds to the envelope are ignored.
        let slice =
            decode_packet(b"{\"v\":1,\"r\":4,\"i\":0,\"last\":true,\"z\":1}\nabc").expect("slice");
        assert_eq!((slice.id, slice.data.as_slice()), (4, b"abc".as_slice()));
    }

    fn slice(id: u32, index: u16, last: bool, len: usize) -> Slice {
        Slice {
            id,
            index,
            last,
            data: vec![0; len],
        }
    }

    #[test]
    fn slices_out_of_order_or_too_many_are_refused() {
        let mut assembler = SLICES.assembler();
        // A slice without a start, a skipped one, one of another document.
        assert_eq!(assembler.push(1, slice(1, 1, true, 10)), Assembled::Refused);
        assert_eq!(
            assembler.push(1, slice(1, 0, false, 10)),
            Assembled::Waiting
        );
        assert_eq!(assembler.push(1, slice(1, 2, true, 10)), Assembled::Refused);
        assert_eq!(
            assembler.push(1, slice(1, 0, false, 10)),
            Assembled::Waiting
        );
        assert_eq!(assembler.push(1, slice(2, 1, true, 10)), Assembled::Refused);
        // More bytes than a document may have.
        assert_eq!(
            assembler.push(1, slice(1, 0, false, SLICE_BUDGET)),
            Assembled::Waiting
        );
        let mut outcome = Assembled::Waiting;
        for index in 1..=SLICES.max_slices() {
            outcome = assembler.push(1, slice(1, index as u16, false, SLICE_BUDGET));
            if outcome != Assembled::Waiting {
                break;
            }
        }
        assert_eq!(outcome, Assembled::Refused);
        // Each sender has its own document; a sender that left has none.
        assert_eq!(assembler.push(1, slice(1, 0, false, 1)), Assembled::Waiting);
        assert_eq!(assembler.push(2, slice(1, 1, true, 1)), Assembled::Refused);
        assembler.forget(1);
        assert_eq!(assembler.push(1, slice(1, 1, true, 1)), Assembled::Refused);
    }
}
