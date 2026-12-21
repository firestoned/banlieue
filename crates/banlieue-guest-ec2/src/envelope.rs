// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! banlieue's user data envelope (ADR-0197 Decision 1, point 4).
//!
//! For an enclave machine the provider sends, instead of the user's bytes,
//! a `multipart/mixed` document with CRLF line breaks:
//!
//! ```text
//! Content-Type: multipart/mixed; boundary="<B>"
//! MIME-Version: 1.0
//!
//! --<B>
//! Content-Type: application/vnd.banlieue.enclave-request.v1
//!
//! cpus=2
//! memoryMiB=512
//! imageSha256=<64 hex>
//!
//! --<B>
//! Content-Type: text/cloud-config
//!
//! <the user's bytes, unchanged>
//! --<B>--
//! ```
//!
//! The second part is present only when the machine has user data. Per RFC
//! 2046 the CRLF before each delimiter belongs to the delimiter, so the
//! request body ends with its last line's CRLF and the user's bytes are
//! exactly what the user wrote.
//!
//! [`parse_envelope`] recognises **only** this: an outer `multipart/mixed`
//! whose **first** part has banlieue's media type. Anything else is
//! `Ok(None)`, and `userdata` handles it exactly as before. Once the first
//! part is banlieue's, the rest is strict: a malformed request, a missing
//! close delimiter, a third part or an encoded user part is refused.

use thiserror::Error;

use crate::request::{EnclaveRequest, RequestError};

/// Media type of banlieue's part (the same string as
/// `banlieue_api::infrastructure::ec2_machine::ENCLAVE_REQUEST_MEDIA_TYPE`;
/// this crate does not depend on the API crate).
pub const ENCLAVE_REQUEST_MEDIA_TYPE: &str = "application/vnd.banlieue.enclave-request.v1";

/// Longest MIME boundary, RFC 2046 section 5.1.1.
pub const MAX_BOUNDARY_LEN: usize = 70;

const CRLF: &[u8] = b"\r\n";
const HEADER_END: &[u8] = b"\r\n\r\n";
const DASHES: &[u8] = b"--";
const MULTIPART_MIXED: &str = "multipart/mixed";
const HEADER_CONTENT_TYPE: &str = "content-type";
const HEADER_TRANSFER_ENCODING: &str = "content-transfer-encoding";
const BOUNDARY_PARAM: &str = "boundary";
const PARAM_SEPARATOR: char = ';';
const HEADER_SEPARATOR: char = ':';
const QUOTE: char = '"';
/// Transfer encodings that leave the bytes as they are.
const IDENTITY_ENCODINGS: [&str; 3] = ["7bit", "8bit", "binary"];

/// banlieue's envelope, split.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Envelope<'a> {
    /// The first part's body, verbatim: what `userdata` writes to
    /// `/oem/.banlieue-enclave-request`.
    pub request_body: &'a [u8],
    /// The request, parsed.
    pub request: EnclaveRequest,
    /// The user's bytes, when the machine has user data.
    pub user_part: Option<&'a [u8]>,
}

/// Why banlieue's envelope was refused.
#[derive(Debug, Clone, Copy, Error, PartialEq, Eq)]
pub enum EnvelopeError {
    /// The request part did not parse.
    #[error(transparent)]
    Request(#[from] RequestError),
    /// No close delimiter.
    #[error("enclave envelope has no closing boundary")]
    Unterminated,
    /// More than the request and the user's part.
    #[error("enclave envelope has more than two parts")]
    TooManyParts,
    /// The user's part is transfer-encoded.
    #[error("enclave envelope's user part is transfer-encoded")]
    Encoded,
    /// Anything else about the envelope's shape.
    #[error("enclave envelope is malformed")]
    Malformed,
}

fn find(hay: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if from > hay.len() {
        return None;
    }
    hay[from..]
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|p| p + from)
}

/// Header lines as `(lowercase name, trimmed value)`.
type Headers = Vec<(String, String)>;

/// Header lines, unfolded (a line starting with a space or tab continues
/// the previous one), as `(lowercase name, trimmed value)`.
fn headers(block: &[u8]) -> Option<Headers> {
    let text = std::str::from_utf8(block).ok()?;
    let mut out: Headers = Vec::new();
    for line in text.split("\r\n") {
        if line.starts_with([' ', '\t']) {
            let (_, value) = out.last_mut()?;
            value.push(' ');
            value.push_str(line.trim());
            continue;
        }
        let (name, value) = line.split_once(HEADER_SEPARATOR)?;
        out.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
    }
    Some(out)
}

fn header<'h>(all: &'h [(String, String)], name: &str) -> Option<&'h str> {
    all.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
}

/// The media type of a `Content-Type` value, lowercased, parameters cut.
fn media_type(value: &str) -> String {
    value
        .split(PARAM_SEPARATOR)
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
}

/// The `boundary` parameter of a `Content-Type` value, quoted or not.
fn boundary(value: &str) -> Option<String> {
    value.split(PARAM_SEPARATOR).skip(1).find_map(|param| {
        let (name, v) = param.split_once('=')?;
        if !name.trim().eq_ignore_ascii_case(BOUNDARY_PARAM) {
            return None;
        }
        let v = v.trim();
        let v = v
            .strip_prefix(QUOTE)
            .and_then(|s| s.strip_suffix(QUOTE))
            .unwrap_or(v);
        (!v.is_empty() && v.len() <= MAX_BOUNDARY_LEN).then(|| v.to_string())
    })
}

/// A part's headers and body: `None` when it has no header block.
fn split_part(part: &[u8]) -> Option<(Headers, &[u8])> {
    if part.starts_with(CRLF) {
        return None;
    }
    let end = find(part, HEADER_END, 0)?;
    Some((headers(&part[..end])?, &part[end + HEADER_END.len()..]))
}

/// Recognise and split banlieue's envelope (module docs).
///
/// `Ok(None)`: not banlieue's envelope, handle the bytes as before.
///
/// # Errors
/// [`EnvelopeError`] when the first part is banlieue's but the envelope or
/// the request is malformed.
pub fn parse_envelope(bytes: &[u8]) -> Result<Option<Envelope<'_>>, EnvelopeError> {
    let Some(head_end) = find(bytes, HEADER_END, 0) else {
        return Ok(None);
    };
    let Some(outer) = headers(&bytes[..head_end]) else {
        return Ok(None);
    };
    let Some(content_type) = header(&outer, HEADER_CONTENT_TYPE) else {
        return Ok(None);
    };
    if media_type(content_type) != MULTIPART_MIXED {
        return Ok(None);
    }
    let Some(b) = boundary(content_type) else {
        return Ok(None);
    };
    let body = &bytes[head_end + HEADER_END.len()..];
    let dash_boundary = [DASHES, b.as_bytes()].concat();
    let delimiter = [CRLF, DASHES, b.as_bytes()].concat();

    // The first delimiter: at the start of the body, or after a preamble.
    let first_end = if body.starts_with(&dash_boundary) {
        dash_boundary.len()
    } else {
        match find(body, &delimiter, 0) {
            Some(p) => p + delimiter.len(),
            None => return Ok(None),
        }
    };
    if !body[first_end..].starts_with(CRLF) {
        return Ok(None);
    }
    let first_start = first_end + CRLF.len();
    let next = find(body, &delimiter, first_start);
    let first_part = &body[first_start..next.unwrap_or(body.len())];
    let Some((first_headers, request_body)) = split_part(first_part) else {
        return Ok(None);
    };
    let first_type = header(&first_headers, HEADER_CONTENT_TYPE).map(media_type);
    if first_type.as_deref() != Some(ENCLAVE_REQUEST_MEDIA_TYPE) {
        return Ok(None);
    }

    // banlieue's envelope from here on: strict.
    let Some(next) = next else {
        return Err(EnvelopeError::Unterminated);
    };
    let request = EnclaveRequest::parse(request_body)?;
    let after_first = next + delimiter.len();
    let (user_part, close_end) = match &body[after_first..] {
        rest if rest.starts_with(DASHES) => (None, after_first + DASHES.len()),
        rest if rest.starts_with(CRLF) => {
            let start = after_first + CRLF.len();
            let end = find(body, &delimiter, start).ok_or(EnvelopeError::Unterminated)?;
            let after = end + delimiter.len();
            if !body[after..].starts_with(DASHES) {
                return Err(if body[after..].starts_with(CRLF) {
                    EnvelopeError::TooManyParts
                } else {
                    EnvelopeError::Malformed
                });
            }
            let (user_headers, user_bytes) =
                split_part(&body[start..end]).ok_or(EnvelopeError::Malformed)?;
            if header(&user_headers, HEADER_CONTENT_TYPE).is_none() {
                return Err(EnvelopeError::Malformed);
            }
            if let Some(cte) = header(&user_headers, HEADER_TRANSFER_ENCODING)
                && !IDENTITY_ENCODINGS
                    .iter()
                    .any(|e| cte.eq_ignore_ascii_case(e))
            {
                return Err(EnvelopeError::Encoded);
            }
            (Some(user_bytes), after + DASHES.len())
        }
        _ => return Err(EnvelopeError::Malformed),
    };
    let epilogue = &body[close_end..];
    if !epilogue.is_empty() && epilogue != CRLF {
        return Err(EnvelopeError::Malformed);
    }
    Ok(Some(Envelope {
        request_body,
        request,
        user_part,
    }))
}

#[cfg(test)]
#[path = "envelope_tests.rs"]
mod envelope_tests;
