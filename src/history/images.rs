//! Inline pictures in message bodies and their reference form (spec 07, FR-7.25, FR-7.30 …
//! FR-7.32), ported from Mumcord's `crates/engine/src/history_sync/images.rs`.
//!
//! A chat body carries its pictures as `<img src="data:image/…;base64,…">`. The bot stores each
//! picture once, keyed by its SHA-256, and the body in reference form: the `src` attribute is
//! swapped for [`ATTRIBUTE`]`="<sha256 hex>:<size>:<type>:<width>x<height>"`. The swap touches
//! nothing but that one attribute, so [`restore`] gives back the received body byte for byte, and
//! the reference form is exactly Mumcord's canonical form, which its reference keys hash.
//!
//! Bodies come from Mumcord's sanitizer (double-quoted attributes, `<` escaped in text), which
//! keeps the small tag scanner below exact. Anything it does not recognise stays inline.

use std::borrow::Cow;
use std::fmt;
use std::io::Cursor;
use std::ops::Range;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use image::{ImageFormat, ImageReader};
use ring::digest::{SHA256, digest};

/// Attribute that replaces the `src` of a referenced picture.
pub const ATTRIBUTE: &str = "data-mumcord-image";
/// Largest picture that travels as a reference (Mumcord's full-image limit).
pub const MAX_BYTES: usize = 512 * 1024;
/// Longest side a reference may announce (Mumcord's full-image limit).
const MAX_SIDE: u32 = 3840;

/// The picture formats Mumcord's reference form names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageKind {
    Png,
    Jpeg,
    Gif,
    Webp,
}

impl ImageKind {
    pub fn name(self) -> &'static str {
        match self {
            ImageKind::Png => "png",
            ImageKind::Jpeg => "jpeg",
            ImageKind::Gif => "gif",
            ImageKind::Webp => "webp",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "png" => Some(ImageKind::Png),
            "jpeg" => Some(ImageKind::Jpeg),
            "gif" => Some(ImageKind::Gif),
            "webp" => Some(ImageKind::Webp),
            _ => None,
        }
    }

    /// The format the bytes start with.
    fn sniff(data: &[u8]) -> Option<Self> {
        if data.starts_with(b"\x89PNG\r\n\x1a\n") {
            Some(Self::Png)
        } else if data.starts_with(&[0xFF, 0xD8, 0xFF]) {
            Some(Self::Jpeg)
        } else if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
            Some(Self::Gif)
        } else if data.len() > 12 && &data[..4] == b"RIFF" && &data[8..12] == b"WEBP" {
            Some(Self::Webp)
        } else {
            None
        }
    }

    fn format(self) -> ImageFormat {
        match self {
            ImageKind::Png => ImageFormat::Png,
            ImageKind::Jpeg => ImageFormat::Jpeg,
            ImageKind::Gif => ImageFormat::Gif,
            ImageKind::Webp => ImageFormat::WebP,
        }
    }
}

/// A referenced picture: content hash, size, type and pixel size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageRef {
    pub hash: [u8; 32],
    pub size: u32,
    pub kind: ImageKind,
    pub width: u32,
    pub height: u32,
}

impl ImageRef {
    /// Parses `<64 hex>:<size>:<type>:<w>x<h>` exactly as [`fmt::Display`] writes it; anything
    /// else, oversized pictures included, is `None`.
    pub fn parse(value: &str) -> Option<Self> {
        let mut parts = value.split(':');
        let (hash, size, kind, dims) = (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
        if parts.next().is_some() {
            return None;
        }
        let hash = sha256_hex(hash)?;
        if size.is_empty()
            || size.len() > 10
            || !size.bytes().all(|b| b.is_ascii_digit())
            || size.starts_with('0')
        {
            return None;
        }
        let size: u32 = size.parse().ok()?;
        if usize::try_from(size).ok()? > MAX_BYTES {
            return None;
        }
        let kind = ImageKind::from_name(kind)?;
        let (width, height) = dims.split_once('x')?;
        Some(Self {
            hash,
            size,
            kind,
            width: parse_side(width)?,
            height: parse_side(height)?,
        })
    }

    pub fn hash_hex(&self) -> String {
        hex(&self.hash)
    }
}

impl fmt::Display for ImageRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}:{}:{}:{}x{}",
            self.hash_hex(),
            self.size,
            self.kind.name(),
            self.width,
            self.height
        )
    }
}

fn parse_side(text: &str) -> Option<u32> {
    if text.is_empty() || text.len() > 4 || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse().ok().filter(|&n| n > 0 && n <= MAX_SIDE)
}

/// One attribute of an `<img>` tag: its name, value and the bytes from name to closing quote.
struct Attribute<'a> {
    name: &'a str,
    value: &'a str,
    range: Range<usize>,
}

/// The attributes of every `<img>` tag in `body`, in order.
fn image_attributes(body: &str) -> Vec<Attribute<'_>> {
    let bytes = body.as_bytes();
    let mut found = Vec::new();
    let mut at = 0;
    while let Some(offset) = body[at..].find('<') {
        let start = at + offset + 1;
        let name_end = start
            + bytes[start..]
                .iter()
                .position(|b| b.is_ascii_whitespace() || *b == b'>' || *b == b'/')
                .unwrap_or(bytes.len() - start);
        let is_img = body[start..name_end].eq_ignore_ascii_case("img");
        at = name_end;
        // Attributes until the end of the tag; quoted values may contain `>`.
        loop {
            while at < bytes.len() && (bytes[at].is_ascii_whitespace() || bytes[at] == b'/') {
                at += 1;
            }
            if at >= bytes.len() || bytes[at] == b'>' {
                at = (at + 1).min(bytes.len());
                break;
            }
            let name_start = at;
            while at < bytes.len()
                && !bytes[at].is_ascii_whitespace()
                && !matches!(bytes[at], b'=' | b'>' | b'/')
            {
                at += 1;
            }
            let name = &body[name_start..at];
            if at < bytes.len() && bytes[at] == b'=' && bytes.get(at + 1) == Some(&b'"') {
                let value_start = at + 2;
                let Some(len) = body[value_start..].find('"') else {
                    return found;
                };
                at = value_start + len + 1;
                if is_img {
                    found.push(Attribute {
                        name,
                        value: &body[value_start..value_start + len],
                        range: name_start..at,
                    });
                }
            } else if at < bytes.len() && bytes[at] == b'=' {
                // Not the sanitizer's shape: skip the unquoted value, record nothing.
                while at < bytes.len() && !bytes[at].is_ascii_whitespace() && bytes[at] != b'>' {
                    at += 1;
                }
            } else if at == name_start {
                at += 1;
            }
        }
    }
    found
}

/// The picture of an inline `src` value, when it can travel as a reference: a supported type
/// whose bytes match it, canonical base64 (so [`restore`] gives back the same text), within
/// [`MAX_BYTES`] and with a pixel size readable from its header.
fn inline_image(src: &str) -> Option<(ImageRef, Vec<u8>)> {
    let rest = src.strip_prefix("data:image/")?;
    let (name, payload) = rest.split_once(";base64,")?;
    let kind = ImageKind::from_name(name)?;
    let bytes = STANDARD.decode(payload).ok()?;
    if bytes.is_empty() || bytes.len() > MAX_BYTES || STANDARD.encode(&bytes) != payload {
        return None;
    }
    if ImageKind::sniff(&bytes) != Some(kind) {
        return None;
    }
    let (width, height) = ImageReader::with_format(Cursor::new(&bytes), kind.format())
        .into_dimensions()
        .ok()?;
    if width == 0 || height == 0 || width > MAX_SIDE || height > MAX_SIDE {
        return None;
    }
    let mut hash = [0; 32];
    hash.copy_from_slice(digest(&SHA256, &bytes).as_ref());
    Some((
        ImageRef {
            hash,
            size: u32::try_from(bytes.len()).ok()?,
            kind,
            width,
            height,
        },
        bytes,
    ))
}

/// `body` with every eligible inline picture replaced by its reference, and those pictures.
/// Pictures that cannot travel as a reference stay inline.
pub fn to_references(body: &str) -> (Cow<'_, str>, Vec<(ImageRef, Vec<u8>)>) {
    if !body.contains("data:image/") {
        return (Cow::Borrowed(body), Vec::new());
    }
    let mut out = String::with_capacity(body.len());
    let mut images = Vec::new();
    let mut last = 0;
    for attribute in image_attributes(body) {
        if attribute.name != "src" {
            continue;
        }
        let Some((image, bytes)) = inline_image(attribute.value) else {
            continue;
        };
        out.push_str(&body[last..attribute.range.start]);
        out.push_str(&format!("{ATTRIBUTE}=\"{image}\""));
        last = attribute.range.end;
        images.push((image, bytes));
    }
    if images.is_empty() {
        return (Cow::Borrowed(body), images);
    }
    out.push_str(&body[last..]);
    (Cow::Owned(out), images)
}

/// The picture references in `body`, in order (duplicates included).
pub fn references(body: &str) -> Vec<ImageRef> {
    image_attributes(body)
        .into_iter()
        .filter(|a| a.name == ATTRIBUTE)
        .filter_map(|a| ImageRef::parse(a.value))
        .collect()
}

/// `body` with every reference that `bytes_of` can resolve turned back into its inline picture.
pub fn restore<'a>(
    body: &'a str,
    mut bytes_of: impl FnMut(&ImageRef) -> Option<Vec<u8>>,
) -> Cow<'a, str> {
    if !body.contains(ATTRIBUTE) {
        return Cow::Borrowed(body);
    }
    let mut out = String::new();
    let mut last = 0;
    for attribute in image_attributes(body) {
        if attribute.name != ATTRIBUTE {
            continue;
        }
        let Some(image) = ImageRef::parse(attribute.value) else {
            continue;
        };
        let Some(bytes) = bytes_of(&image) else {
            continue;
        };
        out.push_str(&body[last..attribute.range.start]);
        out.push_str(&format!(
            "src=\"data:image/{};base64,{}\"",
            image.kind.name(),
            STANDARD.encode(&bytes)
        ));
        last = attribute.range.end;
    }
    if last == 0 {
        return Cow::Borrowed(body);
    }
    out.push_str(&body[last..]);
    Cow::Owned(out)
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A SHA-256 written as 64 lowercase hex characters.
pub fn sha256_hex(text: &str) -> Option<[u8; 32]> {
    if text.len() != 64 || !text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    let mut hash = [0u8; 32];
    for (i, byte) in hash.iter_mut().enumerate() {
        *byte = u8::from_str_radix(text.get(2 * i..2 * i + 2)?, 16).ok()?;
    }
    Some(hash)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A valid 1×1 PNG (Mumcord's test picture).
    pub(crate) const TEST_PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";

    fn inline(payload: &str) -> String {
        format!("<p>look <img src=\"data:image/png;base64,{payload}\" alt=\"x\"> here</p>")
    }

    #[test]
    fn references_replace_only_the_src_and_restore_exactly() {
        let body = inline(TEST_PNG);
        let (referenced, images) = to_references(&body);
        assert_eq!(images.len(), 1);
        let (image, bytes) = &images[0];
        assert_eq!(
            (image.width, image.height, image.kind),
            (1, 1, ImageKind::Png)
        );
        assert_eq!(image.size as usize, bytes.len());
        assert_eq!(
            referenced,
            format!("<p>look <img {ATTRIBUTE}=\"{image}\" alt=\"x\"> here</p>")
        );
        assert_eq!(references(&referenced), vec![*image]);
        let restored = restore(&referenced, |r| (r == image).then(|| bytes.clone()));
        assert_eq!(restored, body);
    }

    #[test]
    fn pictures_that_cannot_be_referenced_stay_inline() {
        for body in [
            // Not canonical base64 (no padding), wrong type, not a picture, not an img.
            inline(TEST_PNG.trim_end_matches('=')),
            inline(TEST_PNG).replace("image/png", "image/jpeg"),
            inline("aGVsbG8="),
            format!("<a href=\"data:image/png;base64,{TEST_PNG}\">x</a>"),
            "<p>no picture</p>".to_owned(),
        ] {
            let (referenced, images) = to_references(&body);
            assert!(images.is_empty(), "{body}");
            assert_eq!(referenced, body);
        }
    }

    #[test]
    fn malformed_references_are_ignored() {
        let hash = "ab".repeat(32);
        for value in [
            format!("{hash}:0:png:1x1"),
            format!("{hash}:01:png:1x1"),
            format!("{hash}:524289:png:1x1"),
            format!("{hash}:5:bmp:1x1"),
            format!("{hash}:5:png:0x1"),
            format!("{hash}:5:png:3841x1"),
            format!("{hash}:5:png:1x1:extra"),
            format!("{}:5:png:1x1", "AB".repeat(32)),
        ] {
            assert_eq!(ImageRef::parse(&value), None, "{value}");
        }
        let good = format!("{hash}:5:png:3840x1");
        assert_eq!(ImageRef::parse(&good).map(|r| r.to_string()), Some(good));
    }
}
