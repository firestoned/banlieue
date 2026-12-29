// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! The enclave request: what the class carves and starts (ADR-0197
//! Decision 1).
//!
//! The provider sends it as the first part of banlieue's user data envelope
//! ([`crate::envelope`]); `userdata` copies that part's body, byte for byte,
//! to `/oem/.banlieue-enclave-request` (a dot file without `.yaml`, so Kairos
//! never applies it), where `enclave`, `enclave-run` and `ready` read it on
//! this boot and every later one, IMDS on or off. The body is `key=value`
//! lines and nothing else:
//!
//! ```text
//! cpus=2
//! memoryMiB=512
//! imageSha256=<64 lowercase hex, only when the image declares an EIF>
//! ```
//!
//! LF or CRLF line ends; any order; an unknown key, a duplicate key, a
//! blank line or a value that is not canonical is refused. The request
//! never carries a debug flag, a CID or a path: those are fixed here.

use std::fs;
use std::io;
use std::path::Path;

use thiserror::Error;

use crate::oemfile::write_atomically;

/// The request file's name in `/oem`.
pub const REQUEST_FILE_NAME: &str = ".banlieue-enclave-request";

/// The temporary file it is written through.
const REQUEST_TEMP_NAME: &str = ".banlieue-enclave-request.tmp";

/// Owner read/write only, like the user data beside it.
pub const REQUEST_FILE_MODE: u32 = 0o600;

/// Largest request body read: three short lines fit many times over.
pub const MAX_REQUEST_BYTES: usize = 256;

/// The key carrying the enclave's vCPUs.
pub const KEY_CPUS: &str = "cpus";
/// The key carrying the enclave's memory, MiB.
pub const KEY_MEMORY_MIB: &str = "memoryMiB";
/// The key carrying the EIF's SHA-256, when the image declares one.
pub const KEY_IMAGE_SHA256: &str = "imageSha256";

/// The driver's smallest enclave, MiB (`NE_MIN_ENCLAVE_MEM_SIZE`), and the
/// class's floor.
pub const MIN_ENCLAVE_MEMORY_MIB: u32 = 64;

/// Enclave memory is a whole number of 2 MiB regions.
pub const ENCLAVE_MEMORY_MULTIPLE_MIB: u32 = 2;

/// Hex digits of a SHA-256.
pub const SHA256_HEX_LEN: usize = 64;

/// The reason word every malformed request is reported under.
pub const BAD_REQUEST_REASON: &str = "BadRequest";

const KEY_VALUE_SEPARATOR: char = '=';

/// What the class asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnclaveRequest {
    /// vCPUs for the enclave.
    pub cpus: u32,
    /// Memory for the enclave, MiB.
    pub memory_mib: u32,
    /// The EIF's SHA-256 (lowercase hex), when the image declares one.
    pub image_sha256: Option<String>,
}

/// Why a request body was refused. Never carries the body.
#[derive(Debug, Clone, Copy, Error, PartialEq, Eq)]
pub enum RequestError {
    /// Longer than [`MAX_REQUEST_BYTES`].
    #[error("enclave request larger than {MAX_REQUEST_BYTES} bytes")]
    TooLarge,
    /// Not UTF-8.
    #[error("enclave request is not text")]
    NotText,
    /// A blank line or a line without `=`.
    #[error("enclave request has a line that is not key=value")]
    MalformedLine,
    /// A key other than the three.
    #[error("enclave request has an unknown key")]
    UnknownKey,
    /// A key given twice.
    #[error("enclave request has a duplicate key")]
    DuplicateKey,
    /// No `cpus`.
    #[error("enclave request has no cpus")]
    MissingCpus,
    /// No `memoryMiB`.
    #[error("enclave request has no memoryMiB")]
    MissingMemory,
    /// `cpus` is not a canonical decimal of at least 1.
    #[error("enclave request cpus is not a whole number of at least 1")]
    BadCpus,
    /// `memoryMiB` is not a canonical decimal, at least 64 and even.
    #[error("enclave request memoryMiB is not an even number of at least 64")]
    BadMemory,
    /// `imageSha256` is not 64 lowercase hex digits.
    #[error("enclave request imageSha256 is not 64 lowercase hex digits")]
    BadImageSha256,
    /// The file exists but could not be read.
    #[error("enclave request file could not be read")]
    Unreadable,
}

impl RequestError {
    /// The reason word for the console and the refused marker.
    #[must_use]
    pub fn reason(self) -> &'static str {
        BAD_REQUEST_REASON
    }
}

/// A canonical decimal `u32`: digits only, no sign, no leading zero.
fn canonical_u32(value: &str) -> Option<u32> {
    let digits_only = !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit());
    let leading_zero = value.len() > 1 && value.starts_with('0');
    if !digits_only || leading_zero {
        return None;
    }
    value.parse().ok()
}

fn is_sha256_hex(value: &str) -> bool {
    value.len() == SHA256_HEX_LEN
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Set `slot` once; a second value is a duplicate key.
fn set_once<T>(slot: &mut Option<T>, value: T) -> Result<(), RequestError> {
    if slot.is_some() {
        return Err(RequestError::DuplicateKey);
    }
    *slot = Some(value);
    Ok(())
}

impl EnclaveRequest {
    /// Parse a request body strictly (module docs).
    ///
    /// # Errors
    /// [`RequestError`], naming the rule.
    pub fn parse(bytes: &[u8]) -> Result<Self, RequestError> {
        if bytes.len() > MAX_REQUEST_BYTES {
            return Err(RequestError::TooLarge);
        }
        let text = std::str::from_utf8(bytes).map_err(|_| RequestError::NotText)?;
        let text = text.strip_suffix('\n').unwrap_or(text);
        let mut cpus = None;
        let mut memory = None;
        let mut sha = None;
        if !text.is_empty() {
            for raw in text.split('\n') {
                let line = raw.strip_suffix('\r').unwrap_or(raw);
                let (key, value) = line
                    .split_once(KEY_VALUE_SEPARATOR)
                    .ok_or(RequestError::MalformedLine)?;
                match key {
                    KEY_CPUS => {
                        let n = canonical_u32(value)
                            .filter(|n| *n >= 1)
                            .ok_or(RequestError::BadCpus)?;
                        set_once(&mut cpus, n)?;
                    }
                    KEY_MEMORY_MIB => {
                        let n = canonical_u32(value)
                            .filter(|n| {
                                *n >= MIN_ENCLAVE_MEMORY_MIB
                                    && n.is_multiple_of(ENCLAVE_MEMORY_MULTIPLE_MIB)
                            })
                            .ok_or(RequestError::BadMemory)?;
                        set_once(&mut memory, n)?;
                    }
                    KEY_IMAGE_SHA256 => {
                        if !is_sha256_hex(value) {
                            return Err(RequestError::BadImageSha256);
                        }
                        set_once(&mut sha, value.to_string())?;
                    }
                    "" => return Err(RequestError::MalformedLine),
                    _ => return Err(RequestError::UnknownKey),
                }
            }
        }
        Ok(Self {
            cpus: cpus.ok_or(RequestError::MissingCpus)?,
            memory_mib: memory.ok_or(RequestError::MissingMemory)?,
            image_sha256: sha,
        })
    }
}

/// The request in `oem_dir`: `Ok(None)` when the file is absent (this
/// class has no enclave).
///
/// # Errors
/// [`RequestError`] when the file exists but is unreadable or malformed.
pub fn read_request(oem_dir: &Path) -> Result<Option<EnclaveRequest>, RequestError> {
    match fs::read(oem_dir.join(REQUEST_FILE_NAME)) {
        Ok(bytes) => EnclaveRequest::parse(&bytes).map(Some),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(RequestError::Unreadable),
    }
}

/// Write a request body (already parsed) to `oem_dir`, verbatim and
/// atomically; returns whether the content changed.
///
/// # Errors
/// Any I/O error; the file is never left partially written.
pub fn write_request(oem_dir: &Path, body: &[u8]) -> io::Result<bool> {
    write_atomically(
        oem_dir,
        REQUEST_FILE_NAME,
        REQUEST_TEMP_NAME,
        body,
        REQUEST_FILE_MODE,
    )
}

#[cfg(test)]
#[path = "request_tests.rs"]
mod request_tests;
