//! The envelope of a Bovnar document sent as plugin data (Mumcord spec 16 FR-16.22, spec 07
//! FR-7.56), ported unchanged from Mumcord's `crates/engine/src/history_sync/v2/slices.rs`:
//! every packet is a short JSON line `{"v":<version>,"r":<id>,"i":<index>,"last":<bool>}`, a
//! line feed and a slice of the document. Used by the slow carrier of history sync v2 (`mumcord.history2`)
//! and by change notices (`mumcord.msgedit`), each with its own version and size limit.

use std::collections::HashMap;

use mumble_client_protocol::PLUGIN_DATA_MAX;
use serde::{Deserialize, Serialize};

use super::wire::WireError;

/// Bytes of the document in one packet; the rest of the packet is the envelope line.
pub const SLICE_BUDGET: usize = PLUGIN_DATA_MAX - 100;
/// Senders whose unfinished document is kept at a time.
const MAX_ASSEMBLIES: usize = 64;

/// The envelope version and the largest document of one use.
#[derive(Debug, Clone, Copy)]
pub struct Slicing {
    pub version: u32,
    pub max_document: usize,
}

/// The envelope line of one packet.
#[derive(Serialize, Deserialize)]
struct Envelope {
    v: u32,
    r: u32,
    i: u16,
    last: bool,
}

/// One packet: a slice of a document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Slice {
    /// Tells the documents of one sender apart (the request id of history sync).
    pub id: u32,
    pub index: u16,
    pub last: bool,
    pub data: Vec<u8>,
}

impl Slicing {
    /// Slices of one document at most.
    pub const fn max_slices(&self) -> usize {
        self.max_document.div_ceil(SLICE_BUDGET)
    }

    /// The plugin-data packets that carry `document`, each within [`PLUGIN_DATA_MAX`].
    pub fn packets(&self, id: u32, document: &[u8]) -> Vec<Vec<u8>> {
        let count = document.len().div_ceil(SLICE_BUDGET).max(1);
        (0..count)
            .map(|index| {
                let envelope = Envelope {
                    v: self.version,
                    r: id,
                    i: u16::try_from(index).unwrap_or(u16::MAX),
                    last: index + 1 == count,
                };
                let mut packet = serde_json::to_vec(&envelope).unwrap_or_default();
                packet.push(b'\n');
                let from = index * SLICE_BUDGET;
                let to = document.len().min(from + SLICE_BUDGET);
                packet.extend_from_slice(&document[from..to]);
                packet
            })
            .collect()
    }

    /// Reads one received packet.
    pub fn decode_packet(&self, data: &[u8]) -> Result<Slice, WireError> {
        if data.len() > PLUGIN_DATA_MAX {
            return Err(WireError::TooLarge);
        }
        let at = data
            .iter()
            .position(|&b| b == b'\n')
            .ok_or(WireError::Malformed)?;
        let envelope: Envelope =
            serde_json::from_slice(&data[..at]).map_err(|_| WireError::Malformed)?;
        if envelope.v == 0 {
            return Err(WireError::Malformed);
        }
        if envelope.v > self.version {
            return Err(WireError::Version(envelope.v));
        }
        if usize::from(envelope.i) >= self.max_slices() {
            return Err(WireError::TooLarge);
        }
        Ok(Slice {
            id: envelope.r,
            index: envelope.i,
            last: envelope.last,
            data: data[at + 1..].to_vec(),
        })
    }

    /// Puts received slices together again, up to [`Slicing::max_document`] bytes.
    pub fn assembler(&self) -> Assembler {
        Assembler {
            max_document: self.max_document,
            partial: HashMap::new(),
            counter: 0,
        }
    }
}

/// A document of one sender that has not arrived completely yet.
struct Partial {
    id: u32,
    next: u16,
    bytes: Vec<u8>,
    /// Orders the unfinished documents, so the oldest goes when there are too many.
    started: u64,
}

/// What a slice did.
#[derive(Debug, PartialEq, Eq)]
pub enum Assembled {
    /// More slices are to come.
    Waiting,
    /// The whole document.
    Document(Vec<u8>),
    /// The slice does not continue the sender's document, or the document is too large.
    Refused,
}

/// Puts the slices of each sender together again. A sender has one document on its way at a
/// time; a slice with index 0 starts a new one and drops an unfinished one.
pub struct Assembler {
    max_document: usize,
    partial: HashMap<u32, Partial>,
    counter: u64,
}

impl Assembler {
    pub fn push(&mut self, sender: u32, slice: Slice) -> Assembled {
        if slice.index == 0 {
            self.partial.remove(&sender);
            if slice.data.len() > self.max_document {
                return Assembled::Refused;
            }
            if slice.last {
                return Assembled::Document(slice.data);
            }
            if self.partial.len() >= MAX_ASSEMBLIES
                && let Some(oldest) = self
                    .partial
                    .iter()
                    .min_by_key(|(_, p)| p.started)
                    .map(|(s, _)| *s)
            {
                self.partial.remove(&oldest);
            }
            self.counter += 1;
            self.partial.insert(
                sender,
                Partial {
                    id: slice.id,
                    next: 1,
                    bytes: slice.data,
                    started: self.counter,
                },
            );
            return Assembled::Waiting;
        }
        let Some(partial) = self.partial.get_mut(&sender) else {
            return Assembled::Refused;
        };
        if partial.id != slice.id
            || partial.next != slice.index
            || partial.bytes.len() + slice.data.len() > self.max_document
        {
            self.partial.remove(&sender);
            return Assembled::Refused;
        }
        partial.bytes.extend_from_slice(&slice.data);
        partial.next += 1;
        if !slice.last {
            return Assembled::Waiting;
        }
        self.partial
            .remove(&sender)
            .map_or(Assembled::Refused, |done| Assembled::Document(done.bytes))
    }

    /// Drops what `sender` has on its way; they left.
    pub fn forget(&mut self, sender: u32) {
        self.partial.remove(&sender);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SLICES: Slicing = Slicing {
        version: 2,
        max_document: 64 * 1024,
    };

    fn slice(id: u32, index: u16, last: bool, len: usize) -> Slice {
        Slice {
            id,
            index,
            last,
            data: vec![b'x'; len],
        }
    }

    #[test]
    fn unfinished_documents_are_bounded() {
        let mut assembler = SLICES.assembler();
        for sender in 0..(MAX_ASSEMBLIES as u32 + 10) {
            assembler.push(sender, slice(1, 0, false, 1));
        }
        assert_eq!(assembler.partial.len(), MAX_ASSEMBLIES);
        // The oldest went first.
        assert_eq!(assembler.push(0, slice(1, 1, true, 1)), Assembled::Refused);
    }

    #[test]
    fn a_document_round_trips_with_its_version_and_limit() {
        let document: Vec<u8> = (0..40_000u32).map(|i| i as u8).collect();
        let packets = SLICES.packets(9, &document);
        assert!(packets.len() > 1);
        let mut assembler = SLICES.assembler();
        let mut out = Assembled::Waiting;
        for packet in &packets {
            assert!(packet.len() <= PLUGIN_DATA_MAX);
            assert!(packet.starts_with(br#"{"v":2,"r":9,"#));
            out = assembler.push(5, SLICES.decode_packet(packet).expect("packet"));
        }
        assert_eq!(out, Assembled::Document(document));
        let older = Slicing {
            version: 1,
            ..SLICES
        };
        assert_eq!(older.decode_packet(&packets[0]), Err(WireError::Version(2)));
    }

    #[test]
    fn a_document_over_the_limit_is_refused() {
        let document = vec![b'x'; SLICES.max_document + 1];
        let mut assembler = SLICES.assembler();
        let mut refused = false;
        for packet in SLICES.packets(1, &document) {
            match SLICES.decode_packet(&packet) {
                Ok(slice) => refused |= assembler.push(1, slice) == Assembled::Refused,
                Err(_) => refused = true,
            }
        }
        assert!(refused);
    }
}
