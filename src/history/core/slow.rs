//! The slow carrier of history sync v2 (spec 07 FR-7.56, Mumcord FR-16.22, FR-16.46): v2
//! documents as plugin data with the id [`DATA_ID`], cut into slices and paced with the v1
//! packets. Only `search`, `changes` and the context of a search hit travel here, with small
//! limits; everything else is `use-v1`. Requests are taken only from sessions whose hello
//! lists `hist2`, and draw from the same per-person budget as v1.
//!
//! The slow carrier has no stream for a password challenge: in a locked channel with
//! configured tokens it serves only a requester whose proof on the fast link is fresh, and
//! refuses everyone else with `locked`.

use super::fast::{FastReply, Listing};
use super::search::SlowSearch;
use super::{Core, channel_locked};
use crate::history::slices::{Assembled, Assembler, Slicing};
use crate::history::v2::{self, Answer, DenyReason, Request};
use crate::history::wire::WireError;

/// Plugin data id of the slow carrier.
pub const DATA_ID: &str = "mumcord.history2";
/// Largest answer on the slow carrier.
pub const MAX_SLOW_ANSWER: usize = 64 * 1024;
/// The envelope of the slow carrier: version 2, so v1 receivers never mistake it.
pub const SLICES: Slicing = Slicing {
    version: 2,
    max_document: MAX_SLOW_ANSWER,
};
/// Hits of one `search`, references of one `list`, messages of one `get` and records of one
/// `changes` on the slow carrier.
pub const SLOW_HITS: usize = 20;
pub const SLOW_LIST: usize = 50;
pub const SLOW_GET: usize = 20;
pub const SLOW_CHANGES: usize = 100;

/// What the slow carrier remembers.
pub(super) struct Slow {
    assembler: Assembler,
}

impl Default for Slow {
    fn default() -> Self {
        Self {
            assembler: SLICES.assembler(),
        }
    }
}

impl Slow {
    pub(super) fn left(&mut self, session: u32) {
        self.assembler.forget(session);
    }
}

impl Core {
    /// One packet of the slow carrier from `sender`.
    pub(super) fn on_packet2(&mut self, sender: u32, data: &[u8], now: i64) {
        let asking = self
            .peers
            .get(&sender)
            .is_some_and(|peer| peer.hist2 && Some(sender) != self.state.session);
        if !asking {
            return;
        }
        let slice = match SLICES.decode_packet(data) {
            Ok(slice) => slice,
            Err(error) => {
                tracing::debug!(%error, "history: ignoring a history sync v2 packet");
                return;
            }
        };
        let id = slice.id;
        let document = match self.slow.assembler.push(sender, slice) {
            Assembled::Waiting => return,
            Assembled::Refused => {
                tracing::debug!("history: a v2 document did not fit together");
                return;
            }
            Assembled::Document(document) => document,
        };
        if self.catchup.awaits(sender, id) {
            return self.on_changes_answer(sender, id, &document, now);
        }
        let answer = if !self.spend(sender, now) {
            Answer::Deny {
                why: DenyReason::Rate,
            }
        } else {
            match v2::decode_request(&document) {
                Ok(Request::Search {
                    channel,
                    query,
                    before,
                    limit,
                }) => match self.prepare_search(
                    sender,
                    channel,
                    &query,
                    before,
                    (limit, SLOW_HITS),
                    now,
                ) {
                    Ok(job) => {
                        // Run outside the core; the answer comes through `slow_answer`.
                        self.searches.push(SlowSearch {
                            requester: sender,
                            id,
                            job,
                        });
                        return;
                    }
                    Err(answer) => answer,
                },
                Ok(request) => self.slow_reply(sender, &request, now),
                Err(error) => {
                    tracing::debug!(%error, "history: unreadable v2 request");
                    Answer::Deny {
                        why: match error {
                            WireError::TooLarge => DenyReason::TooLarge,
                            _ => DenyReason::Unsupported,
                        },
                    }
                }
            }
        };
        self.slow_answer(sender, id, answer);
    }

    /// Sends `answer` to `requester` under the request id `id`, if it is still here.
    pub fn slow_answer(&mut self, requester: u32, id: u32, answer: Answer) {
        if !self.peers.contains_key(&requester) {
            return;
        }
        let document = fitted(answer);
        for packet in SLICES.packets(id, &document) {
            self.outbox.push_data(vec![requester], DATA_ID, packet);
        }
    }

    fn slow_reply(&mut self, requester: u32, request: &Request, now: i64) -> Answer {
        let use_v1 = Answer::Deny {
            why: DenyReason::UseV1,
        };
        match request {
            Request::Changes {
                channel,
                since,
                limit,
            } => {
                let limit = (*limit).min(SLOW_CHANGES as u32);
                self.serve_changes(requester, *channel, *since, limit, MAX_SLOW_ANSWER, now)
            }
            // Pages travel on v1; only the few messages around a search hit come here.
            Request::List { limit, .. } if *limit as usize > SLOW_LIST => use_v1,
            Request::Get { refs, .. } if refs.len() > SLOW_GET => use_v1,
            Request::List {
                channel,
                before,
                after,
                limit,
                dir,
            } => {
                if !self.slow_open(requester, *channel, now) {
                    return locked();
                }
                let listing = Listing {
                    channel: *channel,
                    before: *before,
                    after: *after,
                    limit: *limit,
                    dir: *dir,
                };
                to_answer(self.fast_list_refs(requester, &listing, now))
            }
            Request::Get { channel, refs } => {
                if !self.slow_open(requester, *channel, now) {
                    return locked();
                }
                to_answer(self.fast_get(requester, *channel, refs, now))
            }
            Request::Blob { .. } => use_v1,
            // Searches are prepared by the caller and run outside the core.
            Request::Search { .. } | Request::Proof { .. } | Request::Unsupported => Answer::Deny {
                why: DenyReason::Unsupported,
            },
        }
    }

    /// Whether `channel` may be read here without a password challenge.
    fn slow_open(&self, requester: u32, channel: u32, now: i64) -> bool {
        !channel_locked(&self.state, channel) || self.fast_proven(requester, channel, now)
    }
}

fn locked() -> Answer {
    Answer::Deny {
        why: DenyReason::Locked,
    }
}

fn to_answer(reply: FastReply) -> Answer {
    match reply {
        FastReply::Refs { more, floor, refs } => Answer::Refs { more, floor, refs },
        FastReply::Messages(messages) => Answer::Msgs { messages },
        FastReply::Answer(answer) => answer,
        FastReply::Deny(why) => Answer::Deny { why },
        FastReply::Blob(_) => Answer::Deny {
            why: DenyReason::UseV1,
        },
        FastReply::Challenge(_) => locked(),
        FastReply::Search(_) => Answer::Deny {
            why: DenyReason::Unsupported,
        },
    }
}

/// The answer as one document within [`MAX_SLOW_ANSWER`]: messages that do not fit are left
/// out (the requester counts what it does not get as dealt with), anything else too large is
/// refused.
fn fitted(answer: Answer) -> Vec<u8> {
    let mut answer = answer;
    loop {
        let document = v2::encode_answer(&answer, true);
        if document.len() <= MAX_SLOW_ANSWER {
            return document;
        }
        answer = match answer {
            Answer::Msgs { mut messages } if !messages.is_empty() => {
                messages.pop();
                Answer::Msgs { messages }
            }
            _ => Answer::Deny {
                why: DenyReason::TooLarge,
            },
        };
    }
}
