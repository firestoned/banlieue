// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! The user data an enclave machine is launched with (ADR-0197 Decision 1).
//!
//! An `EC2Machine` with `enclaveEnabled` carries its class's enclave request
//! in `spec.nitroEnclave`. EC2 has no channel for it but user data, so at
//! `RunInstances` the provider wraps the user's bytes in a `multipart/mixed`
//! envelope, every line ending in CRLF:
//!
//! ```text
//! Content-Type: multipart/mixed; boundary="<B>"
//! MIME-Version: 1.0
//!
//! --<B>
//! Content-Type: application/vnd.banlieue.enclave-request.v1
//!
//! cpus=<n>
//! memoryMiB=<n>
//! imageSha256=<64 hex>          (only when the image declares an EIF)
//!
//! --<B>                         (this part only when user data is set)
//! Content-Type: <label>
//!
//! <the user's bytes, unchanged>
//! --<B>--
//! ```
//!
//! the layout `banlieue_api`'s `ENCLAVE_ENVELOPE_OVERHEAD_BYTES` bounds.
//! `<label>` is the type cloud-init gives the user's document by its first
//! line ([`user_part_content_type`]), so a generic image's cloud-init
//! handles the user's part as before and skips banlieue's.
//!
//! The bytes are a pure function of the spec: the boundary is derived from
//! the SHA-256 of the user's bytes and checked not to occur in them
//! ([`boundary_for`]), so a retry with the same client token sends the same
//! request. A machine without an enclave sends the user's bytes unchanged
//! ([`launch_user_data`]).

use std::fmt::Write as _;

use banlieue_api::infrastructure::ec2_machine::{
    ENCLAVE_REQUEST_KEY_CPUS, ENCLAVE_REQUEST_KEY_IMAGE_SHA256, ENCLAVE_REQUEST_KEY_MEMORY_MIB,
    ENCLAVE_REQUEST_MEDIA_TYPE, MAX_MIME_BOUNDARY_LEN,
};
use banlieue_api::infrastructure::{EC2MachineSpec, Ec2NitroEnclave};
use sha2::{Digest, Sha256};

/// What every boundary starts with: letters and dashes only, which RFC 2046
/// allows in a boundary.
pub const BOUNDARY_PREFIX: &str = "banlieue-enclave-";

/// Hex digits of the SHA-256 digest after [`BOUNDARY_PREFIX`]: 192 bits, so
/// a boundary is [`BOUNDARY_LEN`] characters, within RFC 2046's 70.
pub const BOUNDARY_DIGEST_HEX_LEN: usize = 48;

/// Length of every boundary [`boundary_for`] returns.
pub const BOUNDARY_LEN: usize = BOUNDARY_PREFIX.len() + BOUNDARY_DIGEST_HEX_LEN;

const _: () = assert!(BOUNDARY_LEN <= MAX_MIME_BOUNDARY_LEN);

/// The envelope's line break.
const CRLF: &str = "\r\n";

/// The type cloud-init gives a document whose first line it does not know.
/// cloud-init detects the type of a `text/plain` part again from its first
/// line, so this label changes nothing for such a document.
pub const UNKNOWN_DOCUMENT_CONTENT_TYPE: &str = "text/plain";

/// The prefixes cloud-init recognises at the start of a document and the
/// type it gives each (cloud-init `handlers.INCLUSION_TYPES_MAP`), longest
/// prefix first, so `#cloud-config-archive` wins over `#cloud-config` and
/// `#include-once` over `#include`, as cloud-init's reverse-sorted search
/// does.
pub const CLOUD_INIT_DOCUMENT_TYPES: [(&str, &str); 9] = [
    ("#cloud-config-archive", "text/cloud-config-archive"),
    ("## template: jinja", "text/jinja2"),
    ("#cloud-config-jsonp", "text/cloud-config-jsonp"),
    ("#cloud-boothook", "text/cloud-boothook"),
    ("#cloud-config", "text/cloud-config"),
    ("#include-once", "text/x-include-once-url"),
    ("#part-handler", "text/part-handler"),
    ("#include", "text/x-include-url"),
    ("#!", "text/x-shellscript"),
];

/// The `Content-Type` cloud-init would give `user_data` by its first line:
/// matched case-insensitively after leading whitespace, as cloud-init's
/// `type_from_starts_with` does; [`UNKNOWN_DOCUMENT_CONTENT_TYPE`] when no
/// prefix matches.
#[must_use]
pub fn user_part_content_type(user_data: &str) -> &'static str {
    let start = user_data.trim_start().to_lowercase();
    CLOUD_INIT_DOCUMENT_TYPES
        .iter()
        .find(|(prefix, _)| start.starts_with(prefix))
        .map_or(UNKNOWN_DOCUMENT_CONTENT_TYPE, |(_, label)| label)
}

/// The boundary candidate number `attempt` for `seed`: [`BOUNDARY_PREFIX`]
/// and the first [`BOUNDARY_DIGEST_HEX_LEN`] hex digits of SHA-256 over
/// `seed` (attempt 0), or over `seed` followed by `attempt` as eight
/// big-endian bytes (any later attempt).
#[must_use]
pub fn boundary_candidate(seed: &[u8], attempt: u64) -> String {
    let mut hasher = Sha256::new();
    hasher.update(seed);
    if attempt > 0 {
        hasher.update(attempt.to_be_bytes());
    }
    let digest = hasher.finalize();
    let mut boundary = String::with_capacity(BOUNDARY_LEN);
    boundary.push_str(BOUNDARY_PREFIX);
    for byte in digest {
        // Writing to a String cannot fail.
        let _ = write!(boundary, "{byte:02x}");
    }
    boundary.truncate(BOUNDARY_LEN);
    boundary
}

/// The first [`boundary_candidate`] of `seed` that does not occur in
/// `body`. Deterministic: the same inputs give the same boundary.
///
/// It always ends: `body` holds at most `body.len()` distinct substrings of
/// [`BOUNDARY_LEN`] bytes, so among that many candidates plus one, which
/// differ unless SHA-256 collides, one is absent.
#[must_use]
pub fn first_free_boundary(seed: &[u8], body: &[u8]) -> String {
    let mut attempt: u64 = 0;
    loop {
        let candidate = boundary_candidate(seed, attempt);
        if !contains(body, candidate.as_bytes()) {
            return candidate;
        }
        attempt = attempt.wrapping_add(1);
    }
}

/// The boundary of the envelope around `user_data`: derived from its
/// SHA-256 and absent from it ([`first_free_boundary`] with `user_data` as
/// both seed and body).
#[must_use]
pub fn boundary_for(user_data: &[u8]) -> String {
    first_free_boundary(user_data, user_data)
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    needle.is_empty() || haystack.windows(needle.len()).any(|w| w == needle)
}

/// The body of banlieue's part: one `key=value` line per field, CRLF-ended,
/// `imageSha256` only when set.
#[must_use]
pub fn enclave_request_body(enclave: &Ec2NitroEnclave) -> String {
    let mut body = format!(
        "{ENCLAVE_REQUEST_KEY_CPUS}={}{CRLF}{ENCLAVE_REQUEST_KEY_MEMORY_MIB}={}{CRLF}",
        enclave.cpus, enclave.memory_mi_b
    );
    if let Some(sha) = &enclave.image_sha256 {
        let _ = write!(body, "{ENCLAVE_REQUEST_KEY_IMAGE_SHA256}={sha}{CRLF}");
    }
    body
}

/// The envelope with an explicit `boundary` and, when set, the user's part
/// as its `(label, bytes)`. [`render_envelope`] picks both.
#[must_use]
pub fn render_with_boundary(
    enclave: &Ec2NitroEnclave,
    user_part: Option<(&str, &[u8])>,
    boundary: &str,
) -> Vec<u8> {
    let mut out = format!(
        "Content-Type: multipart/mixed; boundary=\"{boundary}\"{CRLF}\
         MIME-Version: 1.0{CRLF}\
         {CRLF}\
         --{boundary}{CRLF}\
         Content-Type: {ENCLAVE_REQUEST_MEDIA_TYPE}{CRLF}\
         {CRLF}{}",
        enclave_request_body(enclave)
    )
    .into_bytes();
    if let Some((label, bytes)) = user_part {
        out.extend_from_slice(
            format!("{CRLF}--{boundary}{CRLF}Content-Type: {label}{CRLF}{CRLF}").as_bytes(),
        );
        out.extend_from_slice(bytes);
    }
    out.extend_from_slice(format!("{CRLF}--{boundary}--{CRLF}").as_bytes());
    out
}

/// The envelope for `enclave` around `user_data` (ADR-0197 Decision 1). An
/// absent or empty `user_data` gives banlieue's part alone; otherwise the
/// user's bytes follow unchanged, labelled by [`user_part_content_type`].
/// The boundary is [`boundary_for`] the user's bytes.
#[must_use]
pub fn render_envelope(enclave: &Ec2NitroEnclave, user_data: Option<&str>) -> Vec<u8> {
    let user = user_data.filter(|u| !u.is_empty());
    let bytes = user.map_or(&[][..], str::as_bytes);
    let boundary = boundary_for(bytes);
    render_with_boundary(
        enclave,
        user.map(|u| (user_part_content_type(u), u.as_bytes())),
        &boundary,
    )
}

/// The user data `RunInstances` sends for `spec`: the user's bytes
/// unchanged for a machine without an enclave, [`render_envelope`] for one
/// with `nitroEnclave` set.
///
/// # Errors
/// A human-readable reason when `enclaveEnabled` is set without
/// `nitroEnclave` (which `EC2MachineSpec::validate` refuses first): an
/// enclave machine is never launched without its request.
pub fn launch_user_data(spec: &EC2MachineSpec) -> Result<Vec<u8>, String> {
    match (&spec.nitro_enclave, spec.enclave_enabled) {
        (Some(enclave), true) => Ok(render_envelope(enclave, spec.user_data.as_deref())),
        (None, false) => Ok(spec.user_data.clone().unwrap_or_default().into_bytes()),
        (None, true) => Err(
            "enclaveEnabled is true but nitroEnclave is not set: an enclave machine carries its enclave request".to_string(),
        ),
        (Some(_), false) => Err("nitroEnclave is set but enclaveEnabled is false".to_string()),
    }
}

#[cfg(test)]
#[path = "enclave_envelope_tests.rs"]
mod enclave_envelope_tests;
