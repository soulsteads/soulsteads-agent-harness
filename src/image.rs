//! Typed image input. An image reaches the model only as an explicit, bounded,
//! validated attachment of a user message: the bytes live in a private
//! content-addressed sidecar of the session (never in the journal), the journal
//! records only `{sha256, mime, bytes}`, and an unsupported or unverifiable image
//! is REFUSED, never silently dropped or replaced by a description.
//!
//! Types are decided by magic bytes, never by file name or a caller-declared
//! media type. Image content is untrusted user-supplied data: it can contain
//! text the model may follow like any user input, and it grants nothing.

use crate::error::HarnessError;
use crate::instructions::sha256_hex;
use serde::{Deserialize, Serialize};
use std::os::unix::fs::OpenOptionsExt;
use std::sync::Arc;

pub const DEFAULT_MAX_IMAGE_BYTES: usize = 4 * 1024 * 1024;
pub const DEFAULT_MAX_IMAGES_PER_MESSAGE: usize = 4;
/// Floor and ceiling accepted for `limits.max_image_bytes`.
pub const MIN_MAX_IMAGE_BYTES: usize = 1024;
pub const MAX_MAX_IMAGE_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_MAX_IMAGES: usize = 16;
/// Hard ceiling on serialized image parts in one provider request.
/// This permits four default-sized images, including their data URI overhead.
pub const MAX_REQUEST_IMAGE_BYTES: usize = 24 * 1024 * 1024;

pub fn check_wire_total(bytes: usize) -> Result<(), HarnessError> {
    if bytes > MAX_REQUEST_IMAGE_BYTES {
        return Err(HarnessError::InvalidImage(format!(
            "serialized image parts exceed the provider request limit of {MAX_REQUEST_IMAGE_BYTES} bytes"
        )));
    }
    Ok(())
}

/// One attached image. Serialized (journal, `compaction_used`) it is only the
/// reference; `data` is never serialized and is loaded from the sidecar (or held
/// from ingress) when a model request is built.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ImageRef {
    pub sha256: String,
    pub mime: String,
    pub bytes: usize,
    #[serde(skip)]
    pub data: Option<Arc<Vec<u8>>>,
}

impl ImageRef {
    /// Validate `data` and build the reference. `declared` (when a surface
    /// supplies a media type, e.g. ACP) must agree with the sniffed type.
    pub fn from_bytes(
        data: Vec<u8>,
        declared: Option<&str>,
        max_bytes: usize,
    ) -> Result<Self, HarnessError> {
        let bad = |why: String| HarnessError::InvalidImage(why);
        if data.is_empty() {
            return Err(bad("the image is empty".into()));
        }
        if data.len() > max_bytes {
            return Err(bad(format!(
                "the image is {} bytes, above limits.max_image_bytes={max_bytes}",
                data.len()
            )));
        }
        let mime = sniff(&data).ok_or_else(|| {
            bad("not a supported image: expected PNG, JPEG, GIF or WebP (checked by content, not by name)".into())
        })?;
        if let Some(d) = declared {
            let d = d.trim().to_ascii_lowercase();
            let d = if d == "image/jpg" {
                "image/jpeg".to_string()
            } else {
                d
            };
            if d != mime {
                return Err(bad(format!(
                    "the declared media type `{}` does not match the image content ({mime})",
                    d.chars().take(40).collect::<String>()
                )));
            }
        }
        Ok(Self {
            sha256: sha256_hex(&data),
            mime: mime.into(),
            bytes: data.len(),
            data: Some(Arc::new(data)),
        })
    }

    /// Re-check an image whose bytes are held in memory (a caller can build an
    /// `ImageRef` by hand): present, matching its recorded size and hash, of a
    /// supported type that agrees with `mime`, and within `max_bytes`.
    pub fn verify_loaded(&self, max_bytes: usize) -> Result<(), HarnessError> {
        let bad = |why: &str| HarnessError::InvalidImage(why.into());
        let data = self
            .data
            .as_ref()
            .ok_or_else(|| bad("an attached image has no bytes"))?;
        if data.is_empty() || data.len() > max_bytes || data.len() != self.bytes {
            return Err(bad(
                "an attached image's size is invalid or above limits.max_image_bytes",
            ));
        }
        if sniff(data) != Some(self.mime.as_str()) || sha256_hex(data) != self.sha256 {
            return Err(bad(
                "an attached image does not match its recorded type and hash",
            ));
        }
        Ok(())
    }

    pub(crate) fn verify_metadata(&self, max_bytes: usize) -> Result<(), &'static str> {
        if self.bytes == 0 || self.bytes > max_bytes {
            return Err("has a recorded size outside limits.max_image_bytes");
        }
        if !is_sha256_hex(&self.sha256) {
            return Err("has an invalid recorded hash");
        }
        if !matches!(
            self.mime.as_str(),
            "image/png" | "image/jpeg" | "image/gif" | "image/webp"
        ) {
            return Err("has an invalid recorded media type");
        }
        Ok(())
    }

    /// Serialized image part with data URI, JSON framing and a separator.
    /// The Chat Completions framing also bounds the smaller Responses part.
    pub fn wire_bytes(&self) -> usize {
        let framing = r#"{"type":"image_url","image_url":{"url":"data:;base64,"}}"#.len() + 1;
        self.bytes
            .div_ceil(3)
            .saturating_mul(4)
            .saturating_add(framing + self.mime.len())
    }

    pub(crate) fn display_hash(&self) -> &str {
        if is_sha256_hex(&self.sha256) {
            &self.sha256
        } else {
            "invalid recorded hash"
        }
    }

    /// Text standing in for the pixels wherever bytes are not sent (compaction
    /// source and anchors, evidence, elided requests). It states what exists and
    /// that nothing about the content is asserted.
    pub fn placeholder(&self) -> String {
        if self.verify_metadata(MAX_MAX_IMAGE_BYTES).is_err() {
            return "[image attachment has invalid recorded metadata; pixels are not part of this text]".into();
        }
        format!(
            "[image attached: sha256={}, {}, {} bytes; pixels are not part of this text]",
            self.display_hash(),
            self.mime,
            self.bytes
        )
    }

    /// The `data:` URI sent to the provider. Fails if the bytes were not loaded.
    pub fn data_uri(&self) -> Result<String, HarnessError> {
        let data = self.data.as_ref().ok_or_else(|| {
            HarnessError::SessionInvalid(format!(
                "image {} has no loaded bytes; refusing to send the message without it",
                self.display_hash()
            ))
        })?;
        if data.len() != self.bytes || data.len() > MAX_MAX_IMAGE_BYTES {
            return Err(HarnessError::InvalidImage(
                "loaded image size disagrees with its reference".into(),
            ));
        }
        Ok(format!("data:{};base64,{}", self.mime, base64_encode(data)))
    }
}

pub(crate) fn with_placeholders(mut content: String, images: &[ImageRef]) -> String {
    for image in images.iter().take(MAX_MAX_IMAGES) {
        content.push('\n');
        content.push_str(&image.placeholder());
    }
    if images.len() > MAX_MAX_IMAGES {
        content.push_str("\n[additional image attachment metadata omitted]");
    }
    content
}

/// Read one image file named by the OPERATOR (CLI `--image`): a regular file
/// (the final path component may not be a symlink), never larger than
/// `max_bytes` (the read itself is bounded, so a file
/// that grows cannot overrun it), and a supported type by content.
pub fn read_image_file(path: &std::path::Path, max_bytes: usize) -> Result<ImageRef, HarnessError> {
    use std::io::Read;
    let shown = path.display();
    let bad = |why: String| HarnessError::InvalidImage(format!("{shown}: {why}"));
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)
        .map_err(|e| bad(format!("cannot open: {e}")))?;
    let meta = f.metadata().map_err(|e| bad(format!("cannot stat: {e}")))?;
    if !meta.is_file() {
        return Err(bad("not a regular file".into()));
    }
    if meta.len() > max_bytes as u64 {
        return Err(bad(format!(
            "{} bytes, above limits.max_image_bytes={max_bytes}",
            meta.len()
        )));
    }
    let mut data = Vec::with_capacity(meta.len() as usize);
    f.take(max_bytes as u64 + 1)
        .read_to_end(&mut data)
        .map_err(|e| bad(format!("cannot read: {e}")))?;
    ImageRef::from_bytes(data, None, max_bytes).map_err(|e| match e {
        HarnessError::InvalidImage(m) => bad(m),
        other => other,
    })
}

/// Is `s` a lowercase 64-digit hexadecimal SHA-256? (A recorded hash becomes a
/// file name, so anything else is refused before it touches a path.)
pub fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Media type from the leading bytes. Only these four are ever accepted.
pub fn sniff(data: &[u8]) -> Option<&'static str> {
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if data.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if data.len() >= 12 && &data[..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Standard base64 with padding (RFC 4648 section 4).
pub fn base64_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let n = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        out.push(ALPHABET[(n >> 18) as usize & 63] as char);
        out.push(ALPHABET[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            ALPHABET[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHABET[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

/// Strict standard base64 (padding required, no whitespace, no URL alphabet).
/// `max_decoded` bounds the output BEFORE decoding so a hostile length cannot
/// allocate more than the configured image limit.
pub fn base64_decode(text: &str, max_decoded: usize) -> Result<Vec<u8>, HarnessError> {
    let bad = |why: &str| HarnessError::InvalidImage(format!("invalid base64 image data: {why}"));
    let b = text.as_bytes();
    if b.is_empty() || b.len() % 4 != 0 {
        return Err(bad("length is not a positive multiple of four"));
    }
    let pad = b.iter().rev().take_while(|c| **c == b'=').count();
    if pad > 2 {
        return Err(bad("too much padding"));
    }
    if b.len() / 4 * 3 - pad > max_decoded {
        return Err(HarnessError::InvalidImage(format!(
            "the image is larger than limits.max_image_bytes={max_decoded}"
        )));
    }
    let val = |c: u8| -> Option<u32> {
        match c {
            b'A'..=b'Z' => Some(u32::from(c - b'A')),
            b'a'..=b'z' => Some(u32::from(c - b'a') + 26),
            b'0'..=b'9' => Some(u32::from(c - b'0') + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };
    let mut out = Vec::with_capacity(b.len() / 4 * 3 - pad);
    for (i, q) in b.chunks(4).enumerate() {
        let last = (i + 1) * 4 == b.len();
        let mut n = 0u32;
        let mut real = 0;
        for (k, c) in q.iter().enumerate() {
            if *c == b'=' {
                if !last || k < 2 || q[k..].iter().any(|x| *x != b'=') {
                    return Err(bad("misplaced padding"));
                }
                n <<= 6;
            } else {
                n = (n << 6)
                    | val(*c).ok_or_else(|| bad("character outside the standard alphabet"))?;
                real += 1;
            }
        }
        if last && ((real == 2 && n & 0xffff != 0) || (real == 3 && n & 0xff != 0)) {
            return Err(bad("nonzero padding bits"));
        }
        out.push((n >> 16) as u8);
        if real > 2 {
            out.push((n >> 8) as u8);
        }
        if real > 3 {
            out.push(n as u8);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_the_rfc_4648_vectors_both_ways() {
        for (plain, enc) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64_encode(plain.as_bytes()), enc);
            if !enc.is_empty() {
                assert_eq!(base64_decode(enc, 64).unwrap(), plain.as_bytes());
            }
        }
        let all: Vec<u8> = (0..=255).collect();
        assert_eq!(base64_decode(&base64_encode(&all), 1024).unwrap(), all);
    }

    #[test]
    fn base64_decode_is_strict_and_bounded() {
        for bad in [
            "", "Zg=", "Zg", "Zm9v\n", "Zm 9v", "Zm9v=", "=Zm9", "Zg==Zg==", "Zm9-", "Z===",
            "Zg=a", "Zh==", "Zm9=",
        ] {
            assert!(base64_decode(bad, 64).is_err(), "{bad:?}");
        }
        // The bound is applied to the declared length before any allocation.
        assert!(base64_decode(&"A".repeat(4000), 100).is_err());
    }

    #[test]
    fn sniff_checks_content_and_refuses_everything_else() {
        assert_eq!(sniff(b"\x89PNG\r\n\x1a\nrest"), Some("image/png"));
        assert_eq!(sniff(&[0xFF, 0xD8, 0xFF, 0xE0]), Some("image/jpeg"));
        assert_eq!(sniff(b"GIF89a.."), Some("image/gif"));
        assert_eq!(sniff(b"RIFF\0\0\0\0WEBPVP8 "), Some("image/webp"));
        assert_eq!(sniff(b"RIFF\0\0\0\0WAVEfmt "), None);
        assert_eq!(sniff(b"<svg xmlns=\"http://www.w3.org/2000/svg\"/>"), None);
        assert_eq!(sniff(b"%PDF-1.7"), None);
        assert_eq!(sniff(b"plain text named .png"), None);
    }

    #[test]
    fn from_bytes_enforces_size_type_and_declared_type() {
        let png = b"\x89PNG\r\n\x1a\nxxxx".to_vec();
        let ok = ImageRef::from_bytes(png.clone(), Some("image/png"), 1024).unwrap();
        assert_eq!((ok.mime.as_str(), ok.bytes), ("image/png", png.len()));
        assert_eq!(ok.sha256.len(), 64);
        assert!(ImageRef::from_bytes(png.clone(), Some("IMAGE/PNG"), 1024).is_ok());
        assert!(ImageRef::from_bytes(png.clone(), Some("image/jpeg"), 1024).is_err());
        assert!(ImageRef::from_bytes(png.clone(), None, 4).is_err());
        assert!(ImageRef::from_bytes(vec![], None, 4).is_err());
        assert!(ImageRef::from_bytes(b"not an image".to_vec(), None, 1024).is_err());
        let part =
            serde_json::json!({"type":"image_url","image_url":{"url":ok.data_uri().unwrap()}});
        assert_eq!(ok.wire_bytes(), part.to_string().len() + 1);
        assert!(ok.placeholder().contains(&ok.sha256[..16]));
        assert!(ok.data_uri().unwrap().starts_with("data:image/png;base64,"));
        let mut unloaded = ok.clone();
        unloaded.data = None;
        assert!(unloaded.data_uri().is_err(), "never sent without its bytes");
        // serialization carries the reference only
        let json = serde_json::to_string(&ok).unwrap();
        assert!(
            !json.contains("base64") && !json.contains("data\""),
            "{json}"
        );
    }
}
