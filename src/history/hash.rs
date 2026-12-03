//! Content hashes of Mumcord's history sync (mumcord QA.48). Ported from Mumcord's
//! `crates/engine/src/history_sync/hash.rs`: requesters recompute and compare them, so every
//! byte of the input must stay identical.
//!
//! A hash covers the channel, the sender (certificate hash, or name for users without one),
//! the send time rounded down to the second and the normalized body. Mumble has no server
//! timestamps, so every client stamps messages with its own receive time; two clients see the
//! same message a few milliseconds apart and may round to neighbouring seconds; requesters
//! compare with ±1 s ([`variants`]), so a holder only sends the hash of its own stamp.
//! The body is reduced to its text (tags removed, common entities decoded, whitespace
//! collapsed), so different sanitizer versions on both sides still agree.

use ring::digest::{Context, SHA1_FOR_LEGACY_USE_ONLY, SHA256};

use super::images;
use super::wire::{HASH_LEN, Hash};

/// Prefix that versions the hash input.
const DOMAIN: &[u8] = b"mumcord-history-v1";
/// Prefix of [`text_key`], kept apart from the content hashes.
const TEXT_DOMAIN: &[u8] = b"mumcord-history-text-v1";

/// Prefix of [`ref_key`], kept apart from the v1 hashes.
const REF_DOMAIN: &[u8] = b"mumcord-history-ref-v2";
/// Bytes of a [`ref_key`].
pub const REF_KEY_LEN: usize = 16;

/// What identifies a message for deduplication.
pub struct Content<'a> {
    pub channel: &'a str,
    pub sender_name: &'a str,
    pub sender_cert_hash: Option<&'a str>,
    pub sent_at: i64,
    pub body: &'a str,
}

/// The hash of a message.
pub fn content_hash(content: &Content<'_>) -> Hash {
    hash_at(
        content,
        &normalize(content.body),
        content.sent_at.div_euclid(1000),
    )
}

/// The hashes of a message at the second before, of and after its send time: what a
/// requester compares with, because two clients may stamp one message in neighbouring seconds.
pub fn variants(content: &Content<'_>) -> [Hash; 3] {
    let body = normalize(content.body);
    let second = content.sent_at.div_euclid(1000);
    [-1, 0, 1].map(|d| hash_at(content, &body, second + d))
}

/// A message without its time: channel, sender and normalized body. Clients whose clocks are
/// off by more than [`variants`] covers stamp the same message seconds apart; the backfill
/// compares this key within a small time window to catch those duplicates. Never sent, so
/// unlike Mumcord's it needs no image handling: the bot stores no image references.
pub fn text_key(content: &Content<'_>) -> Hash {
    digest(&[
        TEXT_DOMAIN,
        content.channel.as_bytes(),
        sender(content).as_bytes(),
        normalize(content.body).as_bytes(),
    ])
}

/// The message reference key of history sync v2 (spec 07, FR-7.22; Mumcord FR-16.24): what a
/// reference points at a message with, together with its send time. It covers the channel, the
/// sender and the normalized body with pictures in reference form. The time is left out on
/// purpose: every holder stamps a message with its own clock.
pub fn ref_key(content: &Content<'_>) -> [u8; REF_KEY_LEN] {
    let (canonical, _) = images::to_references(content.body);
    let body = normalize(&canonical);
    let mut sha = Context::new(&SHA256);
    for part in [
        REF_DOMAIN,
        content.channel.as_bytes(),
        sender(content).as_bytes(),
        body.as_bytes(),
    ] {
        sha.update(part);
        // The zero byte ends each part, so two different splits never hash the same.
        sha.update(&[0]);
    }
    let digest = sha.finish();
    let mut key = [0; REF_KEY_LEN];
    key.copy_from_slice(&digest.as_ref()[..REF_KEY_LEN]);
    key
}

fn sender(content: &Content<'_>) -> String {
    match content.sender_cert_hash {
        Some(cert) => format!("cert:{cert}"),
        None => format!("name:{}", content.sender_name),
    }
}

fn hash_at(content: &Content<'_>, body: &str, second: i64) -> Hash {
    digest(&[
        DOMAIN,
        content.channel.as_bytes(),
        sender(content).as_bytes(),
        second.to_string().as_bytes(),
        body.as_bytes(),
    ])
}

fn digest(parts: &[&[u8]]) -> Hash {
    // SHA-1 is Mumcord's choice for a short dedup key, not a security property.
    let mut sha = Context::new(&SHA1_FOR_LEGACY_USE_ONLY);
    for part in parts {
        sha.update(part);
        sha.update(&[0]);
    }
    let digest = sha.finish();
    let mut hash = [0; HASH_LEN];
    hash.copy_from_slice(&digest.as_ref()[..HASH_LEN]);
    hash
}

/// The text of a message body: tags removed, common entities decoded, whitespace
/// collapsed. Bodies without text (e.g. only an image) use the whole markup instead.
pub fn normalize(body: &str) -> String {
    let text = plain_text(body);
    if text.is_empty() {
        collapse(body)
    } else {
        text
    }
}

/// The plain text of a body as the search index holds it (spec 07 FR-7.52, Mumcord's
/// `plain_text`): the normalization without the markup fallback, so a body with only a
/// picture has no text and markup is never searched.
pub fn plain_text(body: &str) -> String {
    let mut text = String::with_capacity(body.len());
    let mut in_tag = false;
    for c in body.chars() {
        match c {
            '<' => {
                in_tag = true;
                text.push(' ');
            }
            '>' if in_tag => in_tag = false,
            _ if !in_tag => text.push(c),
            _ => {}
        }
    }
    let text = text
        .replace("&nbsp;", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&");
    collapse(&text)
}

fn collapse(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn content(sent_at: i64, body: &str) -> Content<'_> {
        Content {
            channel: "Lobby",
            sender_name: "Alice",
            sender_cert_hash: Some("aa"),
            sent_at,
            body,
        }
    }

    #[test]
    fn markup_and_whitespace_do_not_change_the_hash() {
        let a = content_hash(&content(1_000, "<p>Hello   <b>world</b> &amp; you</p>"));
        let b = content_hash(&content(1_999, "Hello world & you"));
        assert_eq!(a, b, "same second, same text");
        assert_ne!(a, content_hash(&content(2_000, "Hello world & you")));
        assert_ne!(a, content_hash(&content(1_000, "Hello world")));
    }

    #[test]
    fn sender_and_channel_are_part_of_the_hash() {
        let base = content(1_000, "hi");
        let other_channel = Content {
            channel: "Raid",
            ..content(1_000, "hi")
        };
        let other_sender = Content {
            sender_cert_hash: Some("bb"),
            ..content(1_000, "hi")
        };
        let guest = Content {
            sender_cert_hash: None,
            ..content(1_000, "hi")
        };
        let h = content_hash(&base);
        assert_ne!(h, content_hash(&other_channel));
        assert_ne!(h, content_hash(&other_sender));
        assert_ne!(h, content_hash(&guest));
    }

    #[test]
    fn image_only_bodies_keep_their_markup() {
        assert_eq!(normalize("<img src=\"a.png\">"), "<img src=\"a.png\">");
        assert_ne!(
            content_hash(&content(1_000, "<img src=\"a.png\">")),
            content_hash(&content(1_000, "<img src=\"b.png\">"))
        );
    }

    fn hex(hash: Hash) -> String {
        hash.iter().map(|b| format!("{b:02x}")).collect()
    }

    /// Values computed with Mumcord's own `history_sync/hash.rs` (sha1 crate): the bot's hashes
    /// must match them byte for byte, or requesters drop every message.
    #[test]
    fn hashes_match_mumcord() {
        let cases = [
            (
                "Lobby",
                "Alice",
                Some("aa"),
                1_000,
                "<p>Hello   <b>world</b> &amp; you</p>",
                "8567ca7599e32538",
            ),
            (
                "Lobby",
                "Alice",
                Some("aa"),
                1_999,
                "Hello world & you",
                "8567ca7599e32538",
            ),
            ("Raid", "Alice", Some("aa"), 1_000, "hi", "40ffcee8eb4393d0"),
            (
                "Lobby",
                "Guest",
                None,
                1_700_000_000_123,
                "hi",
                "722587abd97cfb35",
            ),
            (
                "",
                "Bob",
                Some("0123456789abcdef0123456789abcdef01234567"),
                1_700_000_001_999,
                "<img src=\"a.png\">",
                "65d6c215f13fb4a7",
            ),
            (
                "Lobby/Sub",
                "Zoë",
                None,
                -1,
                "  multi\n line\ttext &lt;tag&gt; &quot;q&quot; &#39;s&#39; a&nbsp;b ",
                "41140ed4f64900ce",
            ),
        ];
        for (channel, sender_name, sender_cert_hash, sent_at, body, expected) in cases {
            let content = Content {
                channel,
                sender_name,
                sender_cert_hash,
                sent_at,
                body,
            };
            assert_eq!(hex(content_hash(&content)), expected, "{body:?}");
        }
        assert_eq!(
            normalize("  multi\n line\ttext &lt;tag&gt; &quot;q&quot; &#39;s&#39; a&nbsp;b "),
            "multi line text <tag> \"q\" 's' a b"
        );
    }

    #[test]
    fn ref_key_is_the_same_for_an_inline_picture_and_its_reference() {
        let png = crate::history::images::tests::TEST_PNG;
        let inline = format!("<p>a <img src=\"data:image/png;base64,{png}\"></p>");
        let (referenced, images) = crate::history::images::to_references(&inline);
        assert_eq!(images.len(), 1);
        assert_ne!(referenced, inline);
        assert_eq!(
            ref_key(&content(1_000, &inline)),
            ref_key(&content(2_000, &referenced))
        );
        // The time is not part of the key, the text is.
        assert_ne!(ref_key(&content(1_000, "a")), ref_key(&content(1_000, "b")));
    }
}
