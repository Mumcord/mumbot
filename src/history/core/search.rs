//! Search for requesters (spec 07 FR-7.50 … FR-7.55, FR-7.57) on both carriers. The query
//! rules and the excerpt are Mumcord's (`history_sync/v2/search.rs`, FR-16.32), so a query
//! finds the same on every holder. The access rules of `list` are applied before anything is
//! searched, and only the time the requester may read is searched; the query is never logged
//! or stored.

use std::time::Duration;

use super::Core;
use crate::history::v2::{Answer, DenyReason, Hit, MAX_EXCERPT, MAX_QUERY, MessageRef};

/// Most terms of one query.
pub const MAX_TERMS: usize = 8;
/// Fewest characters of one term.
pub const MIN_TERM_CHARS: usize = 3;
/// Searches per requester on the fast link: refill per second and burst (FR-7.55).
pub(super) const SEARCH_RATE: f64 = 0.5;
pub(super) const SEARCH_BURST: f64 = 5.0;
/// A search running longer is cancelled and answered with `busy` (FR-7.55).
const SEARCH_TIMEOUT: Duration = Duration::from_secs(2);
/// Messages indexed per background step, and the pause between two (FR-7.53).
pub(super) const FILL_BATCH: u32 = 500;
pub(super) const FILL_PAUSE_MS: i64 = 250;
/// Wait after a failed fill step.
const FILL_RETRY_MS: i64 = 60_000;

/// Why a query cannot be searched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueryError {
    /// No term of at least 3 characters.
    TooShort,
    /// More than 8 terms or more than 128 bytes.
    TooLong,
}

/// The terms of a query. Words shorter than 3 characters are left out instead of refusing
/// the whole query, as Mumcord does.
pub fn terms(input: &str) -> Result<Vec<String>, QueryError> {
    let terms: Vec<String> = input
        .split_whitespace()
        .filter(|term| term.chars().count() >= MIN_TERM_CHARS)
        .map(str::to_owned)
        .collect();
    if terms.is_empty() {
        return Err(QueryError::TooShort);
    }
    if terms.len() > MAX_TERMS || terms.join(" ").len() > MAX_QUERY {
        return Err(QueryError::TooLong);
    }
    Ok(terms)
}

/// Plain text around the first match of any term, at most [`MAX_EXCERPT`] bytes, cut on
/// character boundaries; "…" marks a cut.
pub fn excerpt(text: &str, terms: &[String]) -> String {
    if text.len() <= MAX_EXCERPT {
        return text.to_owned();
    }
    let lower = text.to_lowercase();
    // Lowercasing can change byte lengths; positions are only usable when it did not.
    let first = (lower.len() == text.len())
        .then(|| {
            terms
                .iter()
                .filter_map(|term| lower.find(&term.to_lowercase()))
                .min()
        })
        .flatten()
        .unwrap_or(0);
    const MARK: &str = "…";
    let room = MAX_EXCERPT - 2 * MARK.len();
    let mut start = first.saturating_sub(room / 3);
    while !text.is_char_boundary(start) {
        start -= 1;
    }
    let mut end = (start + room).min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(MAX_EXCERPT);
    if start > 0 {
        out.push_str(MARK);
    }
    out.push_str(&text[start..end]);
    if end < text.len() {
        out.push_str(MARK);
    }
    out
}

impl Core {
    /// The answer to a `search` of `requester` in `channel`, at most `max_hits` hits.
    pub(super) fn serve_search(
        &mut self,
        requester: u32,
        channel: u32,
        query: &str,
        before: Option<i64>,
        (limit, max_hits): (u32, usize),
        now: i64,
    ) -> Answer {
        if !self.config.search {
            return Answer::Deny {
                why: DenyReason::Unsupported,
            };
        }
        let deny = |why| Answer::Deny { why };
        let Some((key, from, to)) = self.answer_range(requester, channel, 0, i64::MAX, now) else {
            return deny(self.fast_refusal(requester, channel));
        };
        // A locked channel needs the password proof of a `list` moments before (as Mumcord's
        // `changes`); a search alone never opens it.
        if !self.fast_proven(requester, channel, now) {
            return deny(DenyReason::Locked);
        }
        let terms = match terms(query) {
            Ok(terms) => terms,
            Err(QueryError::TooShort) => {
                return Answer::Hits {
                    more: false,
                    hits: Vec::new(),
                };
            }
            Err(QueryError::TooLong) => return deny(DenyReason::TooLarge),
        };
        let to = before.map_or(to, |before| to.min(before));
        let limit = limit.clamp(1, u32::try_from(max_hits).unwrap_or(u32::MAX));
        let found = match self
            .store
            .search(&key, &terms, (from, to), limit, SEARCH_TIMEOUT)
        {
            Ok(Some(found)) => found,
            Ok(None) => {
                tracing::debug!("history: a search took too long");
                return deny(DenyReason::Busy);
            }
            Err(error) => {
                tracing::warn!(%error, "history: searching failed");
                return deny(DenyReason::Busy);
            }
        };
        let (found, more) = found;
        tracing::debug!(hits = found.len(), "history: sending search hits");
        Answer::Hits {
            more,
            hits: found
                .into_iter()
                .map(|found| Hit {
                    m: MessageRef {
                        k: found.key,
                        ts: found.sent_at,
                    },
                    s: excerpt(&found.text, &terms),
                    n: found.sender_name,
                    h: found.sender_cert,
                })
                .collect(),
        }
    }

    /// One background step of the search index fill (FR-7.53): due every
    /// [`FILL_PAUSE_MS`] until the index is complete.
    pub(super) fn fill_search(&mut self, now: i64) {
        if !self.config.search || self.fill_done || now < self.fill_at {
            return;
        }
        self.fill_at = now + FILL_PAUSE_MS;
        match self.store.fill_search_index(FILL_BATCH) {
            Ok(0) => self.fill_done = true,
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(%error, "history: filling the search index failed");
                // Tried again later instead of every tick.
                self.fill_at = now + FILL_RETRY_MS;
            }
        }
    }
}
