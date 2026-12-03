//! The wire format of history sync v2 on the fast link (spec 07, FR-7.20 … FR-7.27), ported
//! unchanged from Mumcord's `crates/engine/src/history_sync/v2/wire.rs` (Mumcord spec 16
//! section 4.4): Mumcord decodes what the bot writes, so every byte must stay identical. The
//! fixtures in `tests/v2_fixtures.txt` were written by Mumcord's own code.
//!
//! A request and every frame of its answer is one Bovnar document behind a 4-byte big-endian
//! length. Every document has the entries `v` (the layout version) and `t` (the message type);
//! entries a receiver does not know are ignored, a higher `v` is refused (FR-16.21a). This
//! module only encodes and decodes: the size is checked before anything is parsed, then every
//! field is validated for type, length and range, and a document that fails is refused as a
//! whole.
//!
//! Bovnar reads a list of sets only when every set has the same entries in the same order. A
//! message record therefore always carries all its entries, and an optional one that is absent
//! is written as `null`; the decoder treats `null` and a missing entry alike.

use std::borrow::Cow;

use bovnar::{
    Base, DomDoc, DomNode, DomType, EmitSpec, Event, ReadHandlers, ReadOptions, Reader, TokenType,
    ValueTypeSpec, Writer,
};

use super::core::MAX_BODY;
use super::images::{hex, sha256_hex};
use super::proof::{MAX_PROOFS, Mac, Nonce};
use super::wire::{HASH_LEN, WireError};

/// Layout version, entry `v`. Raised only when an existing entry changes or goes away.
pub const VERSION: u64 = 1;
/// Largest frame (FR-16.43), checked before anything is decoded.
pub const MAX_FRAME: usize = 1 << 20;
/// Most references in one `list` answer or `get` request.
pub const MAX_LIST: usize = 500;
/// Most bytes of all `msgs` frames of one answer.
pub const MAX_ANSWER: usize = 8 << 20;
/// Largest picture of a `blob` answer.
pub const MAX_BLOB: usize = 512 * 1024;
/// The byte that opens a history stream on a peer connection (FR-16.21).
pub const STREAM_KIND: u8 = 6;
/// Bytes of a reference key.
pub const REF_KEY_LEN: usize = 16;

/// Longest sender name, in bytes.
const MAX_NAME: usize = 512;
/// Longest certificate hash, in hex characters.
const MAX_CERT_HASH: usize = 128;
/// Longest type name read from `t`; longer ones are not looked at.
const MAX_KIND: usize = 32;
/// Deepest nesting of sets and of lists a document may have (FR-16.21a). The same number as
/// `MAX_DEPTH` of the plugin SDK's Bovnar helpers, which the engine does not depend on.
const MAX_DEPTH: u8 = 32;
/// Room kept free in a frame for one more message record. A record is at most this large: its
/// name and body with every byte escaped, plus the fixed entries.
const RECORD_RESERVE: usize = 2 * (MAX_NAME + MAX_BODY) + 1024;

/// The reference key of a message ([`super::hash::ref_key`]).
pub type RefKey = [u8; REF_KEY_LEN];

/// Points at a message without an id (FR-16.24): its key and the send time as the sender of
/// the reference knows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MessageRef {
    pub k: RefKey,
    pub ts: i64,
}

/// Which end of a range a `list` returns when the range holds more than `limit` messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dir {
    /// The newest ones.
    Back,
    /// The oldest ones.
    Fwd,
}

impl Dir {
    fn name(self) -> &'static str {
        match self {
            Dir::Back => "back",
            Dir::Fwd => "fwd",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    /// The references of the holder's messages from `after` (inclusive) to `before`
    /// (exclusive), in Unix milliseconds.
    List {
        channel: u32,
        before: i64,
        after: Option<i64>,
        limit: u32,
        dir: Dir,
    },
    /// The messages behind these references.
    Get { channel: u32, refs: Vec<MessageRef> },
    /// The bytes of one picture: its SHA-256 and size.
    Blob {
        channel: u32,
        hash: [u8; 32],
        size: u32,
    },
    /// The answer to a `chal`: one proof per password the requester knows.
    Proof { macs: Vec<Mac> },
    /// A well-formed request of a kind this client does not serve (`search`, `changes`, or any
    /// unknown `t`): answered with deny `unsupported` (FR-16.5).
    Unsupported,
}

/// Why a holder refuses a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DenyReason {
    NotAllowed,
    Locked,
    Rate,
    Busy,
    TooLarge,
    UseV1,
    Unsupported,
}

impl DenyReason {
    fn name(self) -> &'static str {
        match self {
            DenyReason::NotAllowed => "not-allowed",
            DenyReason::Locked => "locked",
            DenyReason::Rate => "rate",
            DenyReason::Busy => "busy",
            DenyReason::TooLarge => "too-large",
            DenyReason::UseV1 => "use-v1",
            DenyReason::Unsupported => "unsupported",
        }
    }

    /// A reason added later reads as `unsupported`: the request was refused either way.
    fn from_name(name: &str) -> Self {
        match name {
            "not-allowed" => DenyReason::NotAllowed,
            "locked" => DenyReason::Locked,
            "rate" => DenyReason::Rate,
            "busy" => DenyReason::Busy,
            "too-large" => DenyReason::TooLarge,
            "use-v1" => DenyReason::UseV1,
            _ => DenyReason::Unsupported,
        }
    }
}

/// One message of a `msgs` answer (FR-16.28). `ts`, `n`, `h`, `b` and `k` mean what they mean
/// in v1 ([`super::wire::WireMessage`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub ts: i64,
    pub n: String,
    pub h: Option<String>,
    pub b: String,
    pub k: Option<String>,
    /// Entry `src`: the holder got the message from someone else's history instead of
    /// receiving it live.
    pub second_hand: bool,
    /// Entry `e`, present only for an edited message.
    pub edited: Option<Edited>,
}

/// When a message was edited, and the reference key of its original text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Edited {
    pub at: i64,
    pub k: RefKey,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    /// References, oldest first. `more`: older messages exist that the requester may read;
    /// `floor`: the oldest send time the holder gives this requester, if it has a limit.
    Refs {
        more: bool,
        floor: Option<i64>,
        refs: Vec<MessageRef>,
    },
    Msgs {
        messages: Vec<Message>,
    },
    Blob {
        bytes: Vec<u8>,
    },
    /// The channel is locked: the requester answers with [`Request::Proof`].
    Chal {
        nonce: Nonce,
    },
    Deny {
        why: DenyReason,
    },
}

/// One decoded answer frame; `last` is the entry `last` (absent = false).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnswerFrame {
    pub answer: Answer,
    pub last: bool,
}

/// One request as a Bovnar document, without the length prefix. Lists are cut at the limits of
/// the format ([`MAX_LIST`], [`MAX_PROOFS`]), because the holder refuses a longer one.
pub fn encode_request(request: &Request) -> Vec<u8> {
    let written = document(|w| match request {
        Request::List {
            channel,
            before,
            after,
            limit,
            dir,
        } => {
            head(w, "list", false)?;
            w.write_uint("c", (*channel).into(), 32, Base::DECIMAL)?;
            write_time(w, "before", *before)?;
            if let Some(after) = after {
                write_time(w, "after", *after)?;
            }
            w.write_uint("limit", (*limit).into(), 32, Base::DECIMAL)?;
            w.write_string("dir", dir.name())
        }
        Request::Get { channel, refs } => {
            head(w, "get", false)?;
            w.write_uint("c", (*channel).into(), 32, Base::DECIMAL)?;
            write_refs(w, &refs[..refs.len().min(MAX_LIST)])
        }
        Request::Blob {
            channel,
            hash,
            size,
        } => {
            head(w, "blob", false)?;
            w.write_uint("c", (*channel).into(), 32, Base::DECIMAL)?;
            w.write_string("h", &hex(hash))?;
            w.write_uint("n", (*size).into(), 32, Base::DECIMAL)
        }
        Request::Proof { macs } => {
            head(w, "proof", false)?;
            begin_list(w, "macs")?;
            for mac in macs.iter().take(MAX_PROOFS) {
                write_octets_item(w, mac)?;
            }
            w.end_array_row()
        }
        Request::Unsupported => head(w, "unsupported", false),
    });
    // Every entry of a request has a bounded size and holds no text Bovnar cannot carry, so
    // writing one cannot fail; an empty document would be refused by the holder as malformed.
    written.unwrap_or_default()
}

/// Reads one request. A request of a higher layout version gives [`WireError::Version`]; one of
/// an unknown kind is [`Request::Unsupported`].
pub fn decode_request(document: &[u8]) -> Result<Request, WireError> {
    let doc = parse(document)?;
    let request = match kind(&doc)? {
        "list" => Request::List {
            channel: channel(&doc)?,
            before: time(required(doc.get("before"))?)?,
            after: optional(doc.get("after")).map(time).transpose()?,
            limit: match optional(doc.get("limit")) {
                None => MAX_LIST as u32,
                Some(node) => match uint(node, u64::MAX)? {
                    0 => return Err(WireError::Malformed),
                    limit => limit.min(MAX_LIST as u64) as u32,
                },
            },
            dir: match optional(doc.get("dir")) {
                None => Dir::Back,
                Some(node) => match text(node, MAX_KIND)? {
                    "back" => Dir::Back,
                    "fwd" => Dir::Fwd,
                    _ => return Err(WireError::Malformed),
                },
            },
        },
        "get" => Request::Get {
            channel: channel(&doc)?,
            refs: read_refs(required(doc.get("m"))?)?,
        },
        "blob" => Request::Blob {
            channel: channel(&doc)?,
            hash: sha256_hex(text(required(doc.get("h"))?, 64)?).ok_or(WireError::Malformed)?,
            size: match uint(required(doc.get("n"))?, u32::MAX.into())? {
                0 => return Err(WireError::Malformed),
                size if size > MAX_BLOB as u64 => return Err(WireError::TooLarge),
                size => size as u32,
            },
        },
        "proof" => Request::Proof {
            macs: list(required(doc.get("macs"))?, MAX_PROOFS)?
                .map(octets)
                .collect::<Result<_, _>>()?,
        },
        _ => Request::Unsupported,
    };
    Ok(request)
}

/// One answer frame as a Bovnar document, without the length prefix. An answer that does not
/// fit a frame becomes a deny `too-large`; many messages go through [`encode_messages`].
pub fn encode_answer(answer: &Answer, last: bool) -> Vec<u8> {
    let written = document(|w| match answer {
        Answer::Refs { more, floor, refs } => {
            head(w, "refs", last)?;
            w.write_uint("n", refs.len() as u64, 32, Base::DECIMAL)?;
            w.write_bool("more", *more)?;
            if let Some(floor) = floor {
                write_time(w, "floor", *floor)?;
            }
            write_refs(w, refs)
        }
        Answer::Msgs { messages } => {
            head(w, "msgs", last)?;
            begin_list(w, "m")?;
            for message in messages {
                write_message(w, message)?;
            }
            w.end_array_row()
        }
        Answer::Blob { bytes } => {
            head(w, "blob", last)?;
            w.write_octets("d", bytes)
        }
        Answer::Chal { nonce } => {
            head(w, "chal", last)?;
            w.write_octets("nonce", nonce)
        }
        Answer::Deny { why } => write_deny(w, *why, last),
    });
    written
        .or_else(|| document(|w| write_deny(w, DenyReason::TooLarge, last)))
        // A deny holds two numbers and two fixed words; writing it cannot fail.
        .unwrap_or_default()
}

/// Reads one answer frame.
pub fn decode_answer(document: &[u8]) -> Result<AnswerFrame, WireError> {
    let doc = parse(document)?;
    let answer = match kind(&doc)? {
        "refs" => {
            let refs = read_refs(required(doc.get("m"))?)?;
            if uint(required(doc.get("n"))?, u64::MAX)? != refs.len() as u64 {
                return Err(WireError::Malformed);
            }
            Answer::Refs {
                more: flag(required(doc.get("more"))?)?,
                floor: optional(doc.get("floor")).map(time).transpose()?,
                refs,
            }
        }
        "msgs" => Answer::Msgs {
            messages: list(required(doc.get("m"))?, MAX_LIST)?
                .map(read_message)
                .collect::<Result<_, _>>()?,
        },
        "blob" => {
            let bytes = octet_slice(required(doc.get("d"))?)?;
            if bytes.is_empty() {
                return Err(WireError::Malformed);
            }
            if bytes.len() > MAX_BLOB {
                return Err(WireError::TooLarge);
            }
            Answer::Blob {
                bytes: bytes.to_vec(),
            }
        }
        "chal" => Answer::Chal {
            nonce: octets(required(doc.get("nonce"))?)?,
        },
        "deny" => Answer::Deny {
            why: DenyReason::from_name(text(required(doc.get("why"))?, MAX_KIND)?),
        },
        _ => return Err(WireError::Malformed),
    };
    let last = optional(doc.get("last")).map(flag).transpose()?;
    Ok(AnswerFrame {
        answer,
        last: last.unwrap_or(false),
    })
}

/// Splits messages into `msgs` documents that each fit [`MAX_FRAME`], the last one marked
/// `last`; stops adding messages once [`MAX_ANSWER`] bytes would be exceeded (the rest is
/// simply not sent). A message the requester would refuse (a field over its limit) is left
/// out, so it cannot make the requester drop the whole frame. Always returns at least one
/// frame.
pub fn encode_messages(messages: &[Message]) -> Vec<Vec<u8>> {
    let mut frames = Vec::new();
    let mut sent = 0;
    let mut rest = messages.iter().filter(|m| is_valid_message(m)).peekable();
    loop {
        let mut within_answer = true;
        let frame = document(|w| {
            // Whether this frame is the last one is only known once it is full, so the entry
            // `last` is written at its end.
            head(w, "msgs", false)?;
            begin_list(w, "m")?;
            while rest.peek().is_some() {
                let written = usize::try_from(w.bytes_written()).unwrap_or(usize::MAX);
                if sent + written + RECORD_RESERVE > MAX_ANSWER {
                    within_answer = false;
                    break;
                }
                if written + RECORD_RESERVE > MAX_FRAME {
                    break;
                }
                if let Some(message) = rest.next() {
                    write_message(w, message)?;
                }
            }
            w.end_array_row()?;
            if !within_answer || rest.peek().is_none() {
                w.write_bool("last", true)?;
            }
            Ok(())
        });
        let Some(frame) = frame else {
            // Not reachable for records within [`RECORD_RESERVE`]; the requester still gets a
            // closed answer instead of a stream that ends without one.
            frames.push(encode_answer(
                &Answer::Deny {
                    why: DenyReason::TooLarge,
                },
                true,
            ));
            return frames;
        };
        sent += frame.len();
        frames.push(frame);
        if !within_answer || rest.peek().is_none() {
            return frames;
        }
    }
}

/// 4-byte big-endian length + document.
pub fn frame(document: &[u8]) -> Vec<u8> {
    // A document that does not fit the prefix gets the largest length, which every receiver
    // refuses ([`frame_len`]).
    let len = u32::try_from(document.len()).unwrap_or(u32::MAX);
    let mut out = Vec::with_capacity(4 + document.len());
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(document);
    out
}

/// The length a frame header announces, or `Err(TooLarge)` if it is 0 or above [`MAX_FRAME`].
pub fn frame_len(header: [u8; 4]) -> Result<usize, WireError> {
    match usize::try_from(u32::from_be_bytes(header)) {
        Ok(len) if (1..=MAX_FRAME).contains(&len) => Ok(len),
        _ => Err(WireError::TooLarge),
    }
}

/// Writes one document of at most [`MAX_FRAME`] bytes; `None` if it does not fit or holds
/// something Bovnar cannot carry.
fn document(write: impl FnOnce(&mut Writer) -> bovnar::Result<()>) -> Option<Vec<u8>> {
    let mut w = Writer::to_mem(MAX_FRAME, false).ok()?;
    write(&mut w).and_then(|()| w.finish()).ok()?;
    Some(w.get_output().to_vec())
}

fn head(w: &mut Writer, kind: &str, last: bool) -> bovnar::Result<()> {
    w.write_uint("v", VERSION, 8, Base::DECIMAL)?;
    w.write_string("t", kind)?;
    if last {
        w.write_bool("last", true)?;
    }
    Ok(())
}

fn write_deny(w: &mut Writer, why: DenyReason, last: bool) -> bovnar::Result<()> {
    head(w, "deny", last)?;
    w.write_string("why", why.name())
}

/// A time in Unix milliseconds. The format has no times before 1970, so a negative one (a
/// broken clock) is written as 0.
fn write_time(w: &mut Writer, key: &str, ms: i64) -> bovnar::Result<()> {
    w.write_uint(key, u64::try_from(ms).unwrap_or(0), 64, Base::DECIMAL)
}

fn begin_list(w: &mut Writer, key: &str) -> bovnar::Result<()> {
    w.emit(Event::AssignmentStart, EmitSpec::key(key))?;
    w.begin_array_row()
}

/// A byte value as a list item; [`Writer::write_octets`] only writes entries.
fn write_octets_item(w: &mut Writer, value: &[u8]) -> bovnar::Result<()> {
    let none = ValueTypeSpec::default();
    w.event(Event::OctetStreamStart, TokenType::Identifier, none, &[])?;
    w.event(Event::Data, TokenType::OctetStream, none, value)?;
    w.event(Event::OctetStreamEnd, TokenType::Identifier, none, &[])
}

fn write_refs(w: &mut Writer, refs: &[MessageRef]) -> bovnar::Result<()> {
    begin_list(w, "m")?;
    for reference in refs {
        w.emit(Event::StructStart, EmitSpec::NONE)?;
        w.write_octets("k", &reference.k)?;
        write_time(w, "ts", reference.ts)?;
        w.emit(Event::StructEnd, EmitSpec::NONE)?;
    }
    w.end_array_row()
}

/// One message record. Every record has the same entries in the same order (see the module
/// documentation), so an absent optional one is `null`.
fn write_message(w: &mut Writer, message: &Message) -> bovnar::Result<()> {
    w.emit(Event::StructStart, EmitSpec::NONE)?;
    write_time(w, "ts", message.ts)?;
    w.write_string("n", &carryable(&message.n))?;
    write_optional_string(w, "h", message.h.as_deref())?;
    w.write_string("b", &carryable(&message.b))?;
    write_optional_string(w, "k", message.k.as_deref())?;
    w.write_uint("src", message.second_hand.into(), 8, Base::DECIMAL)?;
    match &message.edited {
        Some(edited) => {
            w.begin_struct("e")?;
            write_time(w, "at", edited.at)?;
            w.write_octets("k", &edited.k)?;
            w.end_struct()?;
        }
        None => w.write_null("e")?,
    }
    w.emit(Event::StructEnd, EmitSpec::NONE)
}

fn write_optional_string(w: &mut Writer, key: &str, value: Option<&str>) -> bovnar::Result<()> {
    match value {
        Some(value) => w.write_string(key, value),
        None => w.write_null(key),
    }
}

/// `text` as a Bovnar string can hold it: the format has no ASCII control characters other
/// than tab to carriage return, so the others become `_` (as in a file offer). One byte stays
/// one byte, so the length limits hold.
fn carryable(text: &str) -> Cow<'_, str> {
    let forbidden = |c: char| matches!(c, '\0'..='\u{8}' | '\u{e}'..='\u{1f}' | '\u{7f}');
    if text.contains(forbidden) {
        Cow::Owned(text.replace(forbidden, "_"))
    } else {
        Cow::Borrowed(text)
    }
}

/// Parses a document after checking its size and nesting, and refuses a higher layout version.
fn parse(document: &[u8]) -> Result<DomDoc, WireError> {
    if document.len() > MAX_FRAME {
        return Err(WireError::TooLarge);
    }
    // The document parser reads up to the format's own limit of 255 levels; the reader takes a
    // lower one, so it goes over the document first.
    let limits = ReadOptions {
        max_struct_nesting: MAX_DEPTH,
        max_array_nesting: MAX_DEPTH,
        ..ReadOptions::default()
    };
    Reader::new()
        .and_then(|mut reader| reader.read_mem_with(document, &limits, ReadHandlers::default()))
        .map_err(|_| WireError::Malformed)?;
    let doc = DomDoc::parse(document).map_err(|_| WireError::Malformed)?;
    match uint(required(doc.get("v"))?, u64::MAX)? {
        0 => Err(WireError::Malformed),
        version if version > VERSION => Err(WireError::Version(
            u32::try_from(version).unwrap_or(u32::MAX),
        )),
        _ => Ok(doc),
    }
}

fn kind(doc: &DomDoc) -> Result<&str, WireError> {
    let node = required(doc.get("t"))?;
    if node.dom_type() != Some(DomType::String) {
        return Err(WireError::Malformed);
    }
    // A name too long to be a known kind is still a well-formed unknown one.
    Ok(node
        .as_str()
        .filter(|kind| kind.len() <= MAX_KIND)
        .unwrap_or(""))
}

fn channel(doc: &DomDoc) -> Result<u32, WireError> {
    Ok(uint(required(doc.get("c"))?, u32::MAX.into())? as u32)
}

fn required(node: Option<DomNode<'_>>) -> Result<DomNode<'_>, WireError> {
    node.ok_or(WireError::Malformed)
}

/// An optional entry: `null` is absent, like a missing one.
fn optional(node: Option<DomNode<'_>>) -> Option<DomNode<'_>> {
    node.filter(|node| !node.is_null())
}

fn uint(node: DomNode<'_>, max: u64) -> Result<u64, WireError> {
    node.as_u64()
        .filter(|value| *value <= max)
        .ok_or(WireError::Malformed)
}

fn time(node: DomNode<'_>) -> Result<i64, WireError> {
    Ok(uint(node, i64::MAX as u64)? as i64)
}

fn flag(node: DomNode<'_>) -> Result<bool, WireError> {
    node.as_bool().ok_or(WireError::Malformed)
}

/// A string of at most `max` bytes; symbols and references are not text here.
fn text(node: DomNode<'_>, max: usize) -> Result<&str, WireError> {
    if node.dom_type() != Some(DomType::String) {
        return Err(WireError::Malformed);
    }
    node.as_str()
        .filter(|text| text.len() <= max)
        .ok_or(WireError::Malformed)
}

fn octet_slice(node: DomNode<'_>) -> Result<&[u8], WireError> {
    if node.dom_type() != Some(DomType::OctetStream) {
        return Err(WireError::Malformed);
    }
    node.as_bytes().ok_or(WireError::Malformed)
}

/// A byte value of exactly `N` bytes.
fn octets<const N: usize>(node: DomNode<'_>) -> Result<[u8; N], WireError> {
    octet_slice(node)?
        .try_into()
        .map_err(|_| WireError::Malformed)
}

/// The items of a list of at most `max` items; a longer one is too large.
fn list(node: DomNode<'_>, max: usize) -> Result<impl Iterator<Item = DomNode<'_>>, WireError> {
    // `[..] / [..]` is a table with several rows, not a list.
    if node.dom_type() != Some(DomType::Array) || node.array_dims() > 1 {
        return Err(WireError::Malformed);
    }
    let len = node.len();
    if len > max {
        return Err(WireError::TooLarge);
    }
    let items: Vec<_> = (0..len).filter_map(|index| node.at(index)).collect();
    if items.len() != len {
        return Err(WireError::Malformed);
    }
    Ok(items.into_iter())
}

fn read_refs(node: DomNode<'_>) -> Result<Vec<MessageRef>, WireError> {
    list(node, MAX_LIST)?
        .map(|item| {
            Ok(MessageRef {
                k: octets(required(item.get("k"))?)?,
                ts: time(required(item.get("ts"))?)?,
            })
        })
        .collect()
}

fn read_message(node: DomNode<'_>) -> Result<Message, WireError> {
    let edited = match optional(node.get("e")) {
        Some(edited) => Some(Edited {
            at: time(required(edited.get("at"))?)?,
            k: octets(required(edited.get("k"))?)?,
        }),
        None => None,
    };
    let message = Message {
        ts: time(required(node.get("ts"))?)?,
        n: text(required(node.get("n"))?, MAX_NAME)?.to_owned(),
        h: optional(node.get("h"))
            .map(|h| text(h, MAX_CERT_HASH).map(str::to_owned))
            .transpose()?,
        b: text(required(node.get("b"))?, MAX_BODY)?.to_owned(),
        k: optional(node.get("k"))
            .map(|k| text(k, 2 * HASH_LEN).map(str::to_owned))
            .transpose()?,
        second_hand: uint(required(node.get("src"))?, 1)? == 1,
        edited,
    };
    if is_valid_message(&message) {
        Ok(message)
    } else {
        Err(WireError::Malformed)
    }
}

/// Whether the text fields of a message are within the limits of the format.
fn is_valid_message(message: &Message) -> bool {
    let is_hex = |text: &str| text.bytes().all(|b| b.is_ascii_hexdigit());
    message.n.len() <= MAX_NAME
        && message.b.len() <= MAX_BODY
        && message
            .h
            .as_deref()
            .is_none_or(|h| !h.is_empty() && h.len() <= MAX_CERT_HASH && is_hex(h))
        && message
            .k
            .as_deref()
            .is_none_or(|k| k.len() == 2 * HASH_LEN && is_hex(k))
}

#[cfg(test)]
#[path = "tests/v2_wire.rs"]
mod tests;
