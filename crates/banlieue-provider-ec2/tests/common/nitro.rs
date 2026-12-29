// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! What the Nitro Enclaves suites need beyond the cluster and EC2 (roadmap
//! 27 phase F, ADR-0187): the console contract the test enclave image
//! writes, an attestation document verifier rooted in the AWS Nitro
//! Enclaves root, and a small KMS client for the test-only identities.
//!
//! **Crypto.** Every signature check here runs on aws-lc-rs: certificate
//! signatures through `x509-parser`'s `verify-aws` feature, the COSE_Sign1
//! signature with `aws_lc_rs::signature::ECDSA_P384_SHA384_FIXED`. The
//! attestation signature is AWS's ECDSA P-384 (`ES384`), a third-party key
//! banlieue does not choose (ADR-0187 Decision 7, threat model section 8).
//! The CBOR reader is the few lines below rather than a new dependency: an
//! attestation document uses definite lengths, integers, byte and text
//! strings, arrays, maps and `null` only.
//!
//! **The console contract** (what the test enclave image and its parent
//! side relay must write to the parent's serial console, `ttyS0`):
//!
//! ```text
//! banlieue-e2e-enclave attestation <seq> <index>/<count> <base64 chunk>
//! banlieue-e2e-enclave error <free text>
//! ```
//!
//! `<seq>` numbers one attestation document (decimal, a new number for each
//! fresh document), `<index>` runs from 1 to `<count>`, and the chunks,
//! concatenated in index order, are the standard base64 (RFC 4648 section
//! 4, padded) of the COSE_Sign1 bytes the Nitro Secure Module returned. A
//! line is complete only once a newline follows it.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use aws_lc_rs::digest::{SHA256, digest};
use aws_lc_rs::signature::{ECDSA_P384_SHA384_FIXED, UnparsedPublicKey};
use banlieue_aws::CredentialSource;
use banlieue_aws::sigv4::{Payload, SigningOptions, SigningRequest, sign};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde_json::{Value, json};
use x509_parser::prelude::{FromDer, X509Certificate};

// ---------------------------------------------------------------------------
// The root of trust
// ---------------------------------------------------------------------------

/// SHA-256 of the AWS Nitro Enclaves root certificate (DER), lowercase hex.
///
/// AWS publishes it beside the root's download in *Verifying the root of
/// trust* (<https://docs.aws.amazon.com/enclaves/latest/user/verify-root.html>)
/// as `64:1A:03:21:A3:E2:44:EF:E4:56:46:31:95:D6:06:31:7E:D7:CD:CC:3C:17:56:E0:98:93:F3:C6:8F:79:BB:5B`.
/// ADR-0187 Decision 7 pins the same value, and roadmap 27's phase 0
/// checked the downloaded root against it. The root is a P-384 key, valid
/// 2019-10-28 to 2049-10-28. Every attestation document carries it as the
/// first certificate of its `cabundle`; the verifier trusts that
/// certificate only when its hash is this one.
pub const AWS_NITRO_ROOT_SHA256_HEX: &str =
    "641a0321a3e244efe456463195d606317ed7cdcc3c1756e09893f3c68f79bb5b";

/// COSE algorithm `ES384` (ECDSA with SHA-384, RFC 9053 table 1).
pub const COSE_ALG_ES384: i128 = -35;
/// The COSE header label of `alg`.
const COSE_HEADER_ALG: u64 = 1;
/// The CBOR tag of an explicitly tagged COSE_Sign1 (RFC 9052).
const COSE_SIGN1_TAG: u64 = 18;
/// The `context` string of a COSE_Sign1 `Sig_structure` (RFC 9052 4.4).
const SIG_STRUCTURE_CONTEXT: &str = "Signature1";
/// Elements of a COSE_Sign1 array and of its `Sig_structure`.
const COSE_SIGN1_ELEMENTS: usize = 4;
/// What an attestation document's `digest` field must say.
pub const ATTESTATION_DIGEST: &str = "SHA384";
/// Bytes of an ECDSA P-384 signature in fixed (`r || s`) form.
const P384_FIXED_SIGNATURE_BYTES: usize = 96;
/// Bytes of a SHA-384 PCR.
pub const PCR_BYTES: usize = 48;

/// Lowercase hex of `bytes`.
pub fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut out, b| {
        let _ = write!(out, "{b:02x}");
        out
    })
}

/// SHA-256 of `bytes`, lowercase hex.
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex(digest(&SHA256, bytes).as_ref())
}

// ---------------------------------------------------------------------------
// CBOR, as much as an attestation document uses
// ---------------------------------------------------------------------------

/// One CBOR data item (RFC 8949). Arrays and maps may have come with a
/// definite or an indefinite length; the two read the same here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Cbor {
    /// Major type 0.
    Uint(u64),
    /// Major type 1: the value is `-1 - n`.
    Nint(u64),
    /// Major type 2.
    Bytes(Vec<u8>),
    /// Major type 3.
    Text(String),
    /// Major type 4.
    Array(Vec<Cbor>),
    /// Major type 5, in wire order.
    Map(Vec<(Cbor, Cbor)>),
    /// Major type 6.
    Tag(u64, Box<Cbor>),
    /// `false` and `true`.
    Bool(bool),
    /// `null`.
    Null,
}

const MAJOR_UINT: u8 = 0;
const MAJOR_NINT: u8 = 1;
const MAJOR_BYTES: u8 = 2;
const MAJOR_TEXT: u8 = 3;
const MAJOR_ARRAY: u8 = 4;
const MAJOR_MAP: u8 = 5;
const MAJOR_TAG: u8 = 6;
const MAJOR_SIMPLE: u8 = 7;
/// Bits of the initial byte holding the major type's shift.
const MAJOR_SHIFT: u8 = 5;
/// Bits of the initial byte holding the additional information.
const INFO_MASK: u8 = 0x1f;
/// Additional information values below this are the argument itself.
const INFO_DIRECT_MAX: u8 = 23;
const INFO_ONE_BYTE: u8 = 24;
const INFO_TWO_BYTES: u8 = 25;
const INFO_FOUR_BYTES: u8 = 26;
const INFO_EIGHT_BYTES: u8 = 27;
const SIMPLE_FALSE: u64 = 20;
const SIMPLE_TRUE: u64 = 21;
const SIMPLE_NULL: u64 = 22;
/// Opens an array of indefinite length.
const INDEFINITE_ARRAY: u8 = 0x9f;
/// Opens a map of indefinite length, as the Nitro hypervisor writes the
/// attestation payload.
const INDEFINITE_MAP: u8 = 0xbf;
/// Ends either.
const BREAK: u8 = 0xff;
/// Nesting deeper than this is refused (a document nests three levels).
const MAX_CBOR_DEPTH: usize = 16;

/// Decodes exactly one CBOR item from `bytes`, refusing trailing bytes,
/// strings of indefinite length, floats and nesting past [`MAX_CBOR_DEPTH`].
///
/// # Errors
/// A description of the first malformed byte.
pub fn cbor_decode(bytes: &[u8]) -> Result<Cbor, String> {
    let mut reader = CborReader { bytes, pos: 0 };
    let item = reader.item(0)?;
    if reader.pos != bytes.len() {
        return Err(format!(
            "{} trailing byte(s) after the CBOR item",
            bytes.len() - reader.pos
        ));
    }
    Ok(item)
}

struct CborReader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl CborReader<'_> {
    fn take(&mut self, n: usize) -> Result<&[u8], String> {
        let end = self
            .pos
            .checked_add(n)
            .filter(|end| *end <= self.bytes.len())
            .ok_or_else(|| format!("CBOR truncated at byte {}", self.pos))?;
        let out = &self.bytes[self.pos..end];
        self.pos = end;
        Ok(out)
    }

    fn head(&mut self) -> Result<(u8, u8, u64), String> {
        let first = self.take(1)?[0];
        let major = first >> MAJOR_SHIFT;
        let info = first & INFO_MASK;
        let width = match info {
            0..=INFO_DIRECT_MAX => return Ok((major, info, u64::from(info))),
            INFO_ONE_BYTE => 1,
            INFO_TWO_BYTES => 2,
            INFO_FOUR_BYTES => 4,
            INFO_EIGHT_BYTES => 8,
            _ => {
                return Err(format!(
                    "CBOR additional information {info} (indefinite or reserved) at byte {}",
                    self.pos - 1
                ));
            }
        };
        let arg = self
            .take(width)?
            .iter()
            .fold(0u64, |acc, b| (acc << u8::BITS) | u64::from(*b));
        Ok((major, info, arg))
    }

    /// Whether the next byte is `byte`; takes it when it is.
    fn take_if(&mut self, byte: u8) -> bool {
        let is_next = self.bytes.get(self.pos) == Some(&byte);
        self.pos += usize::from(is_next);
        is_next
    }

    fn pair(&mut self, depth: usize) -> Result<(Cbor, Cbor), String> {
        Ok((self.item(depth)?, self.item(depth)?))
    }

    fn length(&self, arg: u64) -> Result<usize, String> {
        let n = usize::try_from(arg).map_err(|_| format!("CBOR length {arg} too large"))?;
        if n > self.bytes.len() - self.pos {
            return Err(format!("CBOR length {n} past the end at byte {}", self.pos));
        }
        Ok(n)
    }

    fn item(&mut self, depth: usize) -> Result<Cbor, String> {
        if depth > MAX_CBOR_DEPTH {
            return Err(format!("CBOR nested deeper than {MAX_CBOR_DEPTH}"));
        }
        // Each turn takes at least one byte or fails, so both loops end.
        if self.take_if(INDEFINITE_ARRAY) {
            let mut items = Vec::new();
            while !self.take_if(BREAK) {
                items.push(self.item(depth + 1)?);
            }
            return Ok(Cbor::Array(items));
        }
        if self.take_if(INDEFINITE_MAP) {
            let mut pairs = Vec::new();
            while !self.take_if(BREAK) {
                pairs.push(self.pair(depth + 1)?);
            }
            return Ok(Cbor::Map(pairs));
        }
        let (major, info, arg) = self.head()?;
        match major {
            MAJOR_UINT => Ok(Cbor::Uint(arg)),
            MAJOR_NINT => Ok(Cbor::Nint(arg)),
            MAJOR_BYTES => {
                let n = self.length(arg)?;
                Ok(Cbor::Bytes(self.take(n)?.to_vec()))
            }
            MAJOR_TEXT => {
                let n = self.length(arg)?;
                let raw = self.take(n)?.to_vec();
                String::from_utf8(raw)
                    .map(Cbor::Text)
                    .map_err(|_| "CBOR text is not UTF-8".to_string())
            }
            MAJOR_ARRAY => {
                // Each element is at least one byte, so a count past the
                // remaining bytes is refused before anything is allocated.
                let n = self.length(arg)?;
                (0..n)
                    .map(|_| self.item(depth + 1))
                    .collect::<Result<_, _>>()
                    .map(Cbor::Array)
            }
            MAJOR_MAP => {
                let n = self.length(arg)?;
                (0..n)
                    .map(|_| self.pair(depth + 1))
                    .collect::<Result<_, _>>()
                    .map(Cbor::Map)
            }
            MAJOR_TAG => Ok(Cbor::Tag(arg, Box::new(self.item(depth + 1)?))),
            MAJOR_SIMPLE if info <= INFO_DIRECT_MAX => match arg {
                SIMPLE_FALSE => Ok(Cbor::Bool(false)),
                SIMPLE_TRUE => Ok(Cbor::Bool(true)),
                SIMPLE_NULL => Ok(Cbor::Null),
                other => Err(format!("CBOR simple value {other} is not used here")),
            },
            _ => Err(format!(
                "CBOR major type {major} with additional information {info} (a float?) is \
                 not used in an attestation document"
            )),
        }
    }
}

impl Cbor {
    /// The value of text key `key` in a map.
    pub fn get(&self, key: &str) -> Option<&Cbor> {
        let Cbor::Map(pairs) = self else {
            return None;
        };
        pairs.iter().find_map(|(k, v)| match k {
            Cbor::Text(t) if t == key => Some(v),
            _ => None,
        })
    }

    /// The integer value of an unsigned or negative integer.
    pub fn as_int(&self) -> Option<i128> {
        match self {
            Cbor::Uint(n) => Some(i128::from(*n)),
            Cbor::Nint(n) => Some(-1 - i128::from(*n)),
            _ => None,
        }
    }
}

/// The CBOR head of major type `major` with argument `arg`, shortest form.
pub fn cbor_head(major: u8, arg: u64) -> Vec<u8> {
    let top = major << MAJOR_SHIFT;
    if arg <= u64::from(INFO_DIRECT_MAX) {
        return vec![top | u8::try_from(arg).unwrap_or(INFO_DIRECT_MAX)];
    }
    let (info, width) = if arg <= u64::from(u8::MAX) {
        (INFO_ONE_BYTE, 1)
    } else if arg <= u64::from(u16::MAX) {
        (INFO_TWO_BYTES, 2)
    } else if arg <= u64::from(u32::MAX) {
        (INFO_FOUR_BYTES, 4)
    } else {
        (INFO_EIGHT_BYTES, 8)
    };
    let mut out = vec![top | info];
    out.extend_from_slice(&arg.to_be_bytes()[std::mem::size_of::<u64>() - width..]);
    out
}

/// A CBOR byte string.
pub fn cbor_bytes(bytes: &[u8]) -> Vec<u8> {
    let mut out = cbor_head(MAJOR_BYTES, bytes.len() as u64);
    out.extend_from_slice(bytes);
    out
}

/// A CBOR text string.
pub fn cbor_text(text: &str) -> Vec<u8> {
    let mut out = cbor_head(MAJOR_TEXT, text.len() as u64);
    out.extend_from_slice(text.as_bytes());
    out
}

/// The head of a CBOR array of `n` items.
pub fn cbor_array_head(n: usize) -> Vec<u8> {
    cbor_head(MAJOR_ARRAY, n as u64)
}

/// The head of a CBOR map of `n` pairs.
pub fn cbor_map_head(n: usize) -> Vec<u8> {
    cbor_head(MAJOR_MAP, n as u64)
}

/// A CBOR unsigned integer.
pub fn cbor_uint(n: u64) -> Vec<u8> {
    cbor_head(MAJOR_UINT, n)
}

/// A CBOR negative integer `-1 - n`.
pub fn cbor_nint(n: u64) -> Vec<u8> {
    cbor_head(MAJOR_NINT, n)
}

/// The CBOR `null`.
pub fn cbor_null() -> Vec<u8> {
    cbor_head(MAJOR_SIMPLE, SIMPLE_NULL)
}

/// The bytes a COSE_Sign1 signature covers (RFC 9052 4.4):
/// `["Signature1", protected, h'', payload]`.
pub fn sig_structure(protected: &[u8], payload: &[u8]) -> Vec<u8> {
    let mut out = cbor_array_head(COSE_SIGN1_ELEMENTS);
    out.extend(cbor_text(SIG_STRUCTURE_CONTEXT));
    out.extend(cbor_bytes(protected));
    out.extend(cbor_bytes(&[]));
    out.extend(cbor_bytes(payload));
    out
}

// ---------------------------------------------------------------------------
// The attestation document
// ---------------------------------------------------------------------------

/// The payload of a Nitro attestation document (AWS, *Verifying the root
/// of trust*, "Attestation document specification").
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttestationDoc {
    pub module_id: String,
    pub digest: String,
    /// Milliseconds since the Unix epoch, as the NSM stamped it.
    pub timestamp_ms: u64,
    /// PCR index to value.
    pub pcrs: BTreeMap<u64, Vec<u8>>,
    /// The signing certificate (DER).
    pub certificate: Vec<u8>,
    /// The chain from the root (first) to the signing certificate's issuer.
    pub cabundle: Vec<Vec<u8>>,
    pub public_key: Option<Vec<u8>>,
    pub user_data: Option<Vec<u8>>,
    pub nonce: Option<Vec<u8>>,
}

impl AttestationDoc {
    /// PCR `index` as lowercase hex, when present.
    pub fn pcr_hex(&self, index: u64) -> Option<String> {
        self.pcrs.get(&index).map(|v| hex(v))
    }
}

/// Why a document was not accepted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AttestationError {
    /// Not a COSE_Sign1 attestation document at all: bad base64, CBOR or
    /// shape. On a console this can be a line another writer cut into, so
    /// the suites wait for the next document.
    Malformed(String),
    /// Well formed, but not signed by a chain to the pinned AWS root (or
    /// expired). Never waited out: the suite fails.
    Untrusted(String),
}

impl std::fmt::Display for AttestationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Malformed(m) => write!(f, "malformed attestation document: {m}"),
            Self::Untrusted(m) => write!(f, "untrusted attestation document: {m}"),
        }
    }
}

/// The parts of a COSE_Sign1.
struct CoseSign1 {
    protected: Vec<u8>,
    payload: Vec<u8>,
    signature: Vec<u8>,
}

fn malformed(m: impl Into<String>) -> AttestationError {
    AttestationError::Malformed(m.into())
}

fn untrusted(m: impl Into<String>) -> AttestationError {
    AttestationError::Untrusted(m.into())
}

fn parse_cose_sign1(bytes: &[u8]) -> Result<CoseSign1, AttestationError> {
    let mut item = cbor_decode(bytes).map_err(malformed)?;
    if let Cbor::Tag(COSE_SIGN1_TAG, inner) = item {
        item = *inner;
    }
    let Cbor::Array(parts) = item else {
        return Err(malformed("not a CBOR array"));
    };
    let [protected, unprotected, payload, signature]: [Cbor; COSE_SIGN1_ELEMENTS] = parts
        .try_into()
        .map_err(|p: Vec<Cbor>| malformed(format!("{} elements, not 4", p.len())))?;
    let (Cbor::Bytes(protected), Cbor::Map(_), Cbor::Bytes(payload), Cbor::Bytes(signature)) =
        (protected, unprotected, payload, signature)
    else {
        return Err(malformed(
            "not [protected bstr, unprotected map, payload bstr, signature bstr]",
        ));
    };
    Ok(CoseSign1 {
        protected,
        payload,
        signature,
    })
}

fn optional_bytes(doc: &Cbor, key: &str) -> Result<Option<Vec<u8>>, AttestationError> {
    match doc.get(key) {
        None | Some(Cbor::Null) => Ok(None),
        Some(Cbor::Bytes(b)) => Ok(Some(b.clone())),
        Some(other) => Err(malformed(format!("{key} is {other:?}, not bytes or null"))),
    }
}

/// Parses the document's payload, checking the fields' types.
///
/// # Errors
/// [`AttestationError::Malformed`] naming the first bad field.
pub fn parse_attestation_payload(payload: &[u8]) -> Result<AttestationDoc, AttestationError> {
    let doc = cbor_decode(payload).map_err(malformed)?;
    let text = |key: &str| match doc.get(key) {
        Some(Cbor::Text(t)) => Ok(t.clone()),
        other => Err(malformed(format!("{key} is {other:?}, not text"))),
    };
    let module_id = text("module_id")?;
    let digest_name = text("digest")?;
    let Some(Cbor::Uint(timestamp_ms)) = doc.get("timestamp") else {
        return Err(malformed("timestamp is not an unsigned integer"));
    };
    let Some(Cbor::Map(pcr_pairs)) = doc.get("pcrs") else {
        return Err(malformed("pcrs is not a map"));
    };
    let mut pcrs = BTreeMap::new();
    for (k, v) in pcr_pairs {
        let (Cbor::Uint(index), Cbor::Bytes(value)) = (k, v) else {
            return Err(malformed("a pcrs entry is not uint -> bytes"));
        };
        pcrs.insert(*index, value.clone());
    }
    let Some(Cbor::Bytes(certificate)) = doc.get("certificate") else {
        return Err(malformed("certificate is not bytes"));
    };
    let Some(Cbor::Array(bundle)) = doc.get("cabundle") else {
        return Err(malformed("cabundle is not an array"));
    };
    let cabundle = bundle
        .iter()
        .map(|c| match c {
            Cbor::Bytes(b) => Ok(b.clone()),
            other => Err(malformed(format!("a cabundle entry is {other:?}"))),
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(AttestationDoc {
        module_id,
        digest: digest_name,
        timestamp_ms: *timestamp_ms,
        pcrs,
        certificate: certificate.clone(),
        cabundle,
        public_key: optional_bytes(&doc, "public_key")?,
        user_data: optional_bytes(&doc, "user_data")?,
        nonce: optional_bytes(&doc, "nonce")?,
    })
}

/// Verifies `bytes`, a COSE_Sign1 attestation document, against the root
/// whose DER hashes to `root_sha256_hex` (the AWS root:
/// [`AWS_NITRO_ROOT_SHA256_HEX`]), and returns its payload.
///
/// Checks, in order: the protected header names `ES384`; the payload parses
/// and its digest is `SHA384`; the first `cabundle` certificate is the
/// pinned root; each certificate is signed by the one before it (the root
/// by itself), every issuer is a CA, every certificate is valid now; the
/// COSE signature verifies under the signing certificate's P-384 key. It
/// does not check PCRs, freshness or the public key: the caller does.
///
/// # Errors
/// [`AttestationError::Malformed`] for bytes that are not a document,
/// [`AttestationError::Untrusted`] for a document that does not verify.
pub fn verify_attestation(
    bytes: &[u8],
    root_sha256_hex: &str,
) -> Result<AttestationDoc, AttestationError> {
    let cose = parse_cose_sign1(bytes)?;
    let protected = cbor_decode(&cose.protected).map_err(malformed)?;
    let Cbor::Map(headers) = &protected else {
        return Err(malformed("the protected header is not a map"));
    };
    let alg = headers
        .iter()
        .find_map(|(k, v)| (*k == Cbor::Uint(COSE_HEADER_ALG)).then(|| v.as_int()))
        .flatten();
    if alg != Some(COSE_ALG_ES384) {
        return Err(untrusted(format!(
            "protected header alg is {alg:?}, not ES384 ({COSE_ALG_ES384})"
        )));
    }
    let doc = parse_attestation_payload(&cose.payload)?;
    if doc.digest != ATTESTATION_DIGEST {
        return Err(untrusted(format!(
            "digest is {:?}, not {ATTESTATION_DIGEST}",
            doc.digest
        )));
    }

    let root = doc
        .cabundle
        .first()
        .ok_or_else(|| untrusted("the cabundle is empty"))?;
    let root_hash = sha256_hex(root);
    if !root_hash.eq_ignore_ascii_case(root_sha256_hex) {
        return Err(untrusted(format!(
            "the cabundle's root hashes to {root_hash}, not the pinned {root_sha256_hex}"
        )));
    }

    let ders: Vec<&[u8]> = doc
        .cabundle
        .iter()
        .map(Vec::as_slice)
        .chain(std::iter::once(doc.certificate.as_slice()))
        .collect();
    let mut certs = Vec::with_capacity(ders.len());
    for (i, der) in ders.iter().enumerate() {
        let (rest, cert) = X509Certificate::from_der(der)
            .map_err(|e| malformed(format!("certificate {i} does not parse: {e}")))?;
        if !rest.is_empty() {
            return Err(malformed(format!("certificate {i} has trailing bytes")));
        }
        certs.push(cert);
    }
    let last = certs.len() - 1;
    for (i, cert) in certs.iter().enumerate() {
        if !cert.validity().is_valid() {
            return Err(untrusted(format!(
                "certificate {i} ({}) is not valid now: {:?}",
                cert.subject(),
                cert.validity()
            )));
        }
        let issuer = if i == 0 { cert } else { &certs[i - 1] };
        if i < last && !cert.is_ca() {
            return Err(untrusted(format!(
                "certificate {i} ({}) issues another but is not a CA",
                cert.subject()
            )));
        }
        if cert.issuer() != issuer.subject() {
            return Err(untrusted(format!(
                "certificate {i}'s issuer {} is not {}",
                cert.issuer(),
                issuer.subject()
            )));
        }
        cert.verify_signature(Some(issuer.public_key()))
            .map_err(|e| {
                untrusted(format!(
                    "certificate {i} ({}) is not signed by {}: {e}",
                    cert.subject(),
                    issuer.subject()
                ))
            })?;
    }

    if cose.signature.len() != P384_FIXED_SIGNATURE_BYTES {
        return Err(untrusted(format!(
            "the COSE signature is {} bytes, not an ES384 r||s of {P384_FIXED_SIGNATURE_BYTES}",
            cose.signature.len()
        )));
    }
    let leaf_key = certs[last].public_key().subject_public_key.data.as_ref();
    UnparsedPublicKey::new(&ECDSA_P384_SHA384_FIXED, leaf_key)
        .verify(
            &sig_structure(&cose.protected, &cose.payload),
            &cose.signature,
        )
        .map_err(|_| untrusted("the COSE_Sign1 signature does not verify"))?;
    Ok(doc)
}

// ---------------------------------------------------------------------------
// The console contract
// ---------------------------------------------------------------------------

/// Every line the test enclave image writes starts with this word.
pub const ENCLAVE_LINE_TAG: &str = "banlieue-e2e-enclave";
/// A chunk of an attestation document.
pub const KIND_ATTESTATION: &str = "attestation";
/// The test enclave image failed; the rest of the line says why.
pub const KIND_ERROR: &str = "error";
/// Between `<index>` and `<count>`.
const CHUNK_INDEX_SEPARATOR: char = '/';
/// A document in more chunks than this is refused (a real one is about
/// 5 KiB, so a few dozen lines at most).
pub const MAX_ATTESTATION_CHUNKS: usize = 256;

/// The complete lines of `console` (text after the last newline may be cut
/// off by the snapshot), each from the tag on.
fn tagged_lines(console: &str) -> impl Iterator<Item = &str> {
    let complete = console.rfind('\n').map_or("", |end| &console[..end]);
    let needle = format!("{ENCLAVE_LINE_TAG} ");
    complete.lines().filter_map(move |line| {
        let start = line.find(&needle)?;
        Some(line[start + needle.len()..].trim_end())
    })
}

/// What the test enclave image reported as an error, oldest first.
pub fn enclave_errors(console: &str) -> Vec<String> {
    tagged_lines(console)
        .filter_map(|rest| {
            let (kind, text) = rest.split_once(' ').unwrap_or((rest, ""));
            (kind == KIND_ERROR).then(|| text.trim().to_string())
        })
        .collect()
}

#[derive(Default)]
struct Chunks {
    count: Option<usize>,
    parts: BTreeMap<usize, String>,
    broken: Option<String>,
}

/// Every attestation document on `console` whose chunks are all there,
/// by sequence number, ascending: the decoded bytes, or why they could not
/// be put together. Incomplete documents (the snapshot cut their first
/// lines off, or the rest is not written yet) are left out.
pub fn attestation_documents(console: &str) -> Vec<(u64, Result<Vec<u8>, String>)> {
    let mut docs: BTreeMap<u64, Chunks> = BTreeMap::new();
    for rest in tagged_lines(console) {
        let mut words = rest.split_whitespace();
        if words.next() != Some(KIND_ATTESTATION) {
            continue;
        }
        let (Some(seq), Some(position), Some(chunk), None) =
            (words.next(), words.next(), words.next(), words.next())
        else {
            continue;
        };
        let Ok(seq) = seq.parse::<u64>() else {
            continue;
        };
        let entry = docs.entry(seq).or_default();
        let Some((index, count)) = position.split_once(CHUNK_INDEX_SEPARATOR) else {
            entry.broken = Some(format!("chunk position {position:?}"));
            continue;
        };
        let (Ok(index), Ok(count)) = (index.parse::<usize>(), count.parse::<usize>()) else {
            entry.broken = Some(format!("chunk position {position:?}"));
            continue;
        };
        if count == 0 || count > MAX_ATTESTATION_CHUNKS || index == 0 || index > count {
            entry.broken = Some(format!("chunk {index} of {count}"));
            continue;
        }
        if entry.count.is_some_and(|c| c != count) {
            entry.broken = Some(format!("chunks disagree on the count ({count})"));
            continue;
        }
        entry.count = Some(count);
        if let Some(previous) = entry.parts.insert(index, chunk.to_string())
            && previous != chunk
        {
            entry.broken = Some(format!("chunk {index} written twice, differently"));
        }
    }
    docs.into_iter()
        .filter_map(|(seq, chunks)| {
            let count = chunks.count?;
            if let Some(why) = chunks.broken {
                return Some((seq, Err(why)));
            }
            if chunks.parts.len() != count {
                return None;
            }
            let joined: String = chunks.parts.into_values().collect();
            Some((
                seq,
                BASE64
                    .decode(joined.as_bytes())
                    .map_err(|e| format!("base64: {e}")),
            ))
        })
        .collect()
}

/// The lines a test enclave image would write for `document` as sequence
/// `seq`, in chunks of `chunk_len` base64 characters (for the offline
/// tests, and as the reference for whoever writes that image).
pub fn attestation_lines(seq: u64, document: &[u8], chunk_len: usize) -> Vec<String> {
    let encoded = BASE64.encode(document);
    let chunks: Vec<&str> = encoded
        .as_bytes()
        .chunks(chunk_len.max(1))
        .map(|c| std::str::from_utf8(c).unwrap_or_default())
        .collect();
    let count = chunks.len();
    chunks
        .iter()
        .enumerate()
        .map(|(i, c)| {
            format!(
                "{ENCLAVE_LINE_TAG} {KIND_ATTESTATION} {seq} {}{CHUNK_INDEX_SEPARATOR}{count} {c}",
                i + 1
            )
        })
        .collect()
}

// ---------------------------------------------------------------------------
// The enclave key policy
// ---------------------------------------------------------------------------

/// The key policy template banlieue ships for a consumer's enclave key.
/// The suite renders and uses this very file, so the policy the guide tells
/// consumers to write is the one proven live.
pub const ENCLAVE_KEY_POLICY_TEMPLATE: &str =
    include_str!("../../../../deploy/provider-ec2/iam/setup/kms-enclave-key-policy.json");
const TEMPLATE_CONSUMER_ARN: &str = "arn:aws:iam::ACCOUNT_ID:role/ENCLAVE_CONSUMER_ROLE_NAME";
const TEMPLATE_ACCOUNT: &str = "ACCOUNT_ID";
const TEMPLATE_PCR0: &str = "ENCLAVE_PCR0";
/// Placeholders that must all be gone after rendering.
const TEMPLATE_PLACEHOLDERS: [&str; 3] =
    ["ACCOUNT_ID", "ENCLAVE_CONSUMER_ROLE_NAME", "ENCLAVE_PCR0"];
/// The field of an IAM role ARN that holds the account
/// (`arn:aws:iam::<account>:role/<name>`).
const ARN_ACCOUNT_FIELD: usize = 4;
const ARN_SEPARATOR: char = ':';

/// The account of an IAM role ARN.
///
/// # Errors
/// When `arn` is not `arn:<partition>:iam::<account>:role/<name>`.
pub fn account_of_role(arn: &str) -> Result<String, String> {
    let fields: Vec<&str> = arn.split(ARN_SEPARATOR).collect();
    let ok = fields.len() == ARN_ACCOUNT_FIELD + 2
        && fields[0] == "arn"
        && fields[2] == "iam"
        && fields[ARN_ACCOUNT_FIELD + 1].starts_with("role/")
        && !fields[ARN_ACCOUNT_FIELD].is_empty();
    if !ok {
        return Err(format!("{arn:?} is not an IAM role ARN"));
    }
    Ok(fields[ARN_ACCOUNT_FIELD].to_string())
}

/// [`ENCLAVE_KEY_POLICY_TEMPLATE`] rendered for `consumer_role_arn` (who
/// may decrypt, only for an enclave whose PCR0 is `pcr0`) in its account.
///
/// # Errors
/// When the template no longer has the expected placeholders, or the
/// result is not JSON.
pub fn render_enclave_key_policy(consumer_role_arn: &str, pcr0: &str) -> Result<String, String> {
    let account = account_of_role(consumer_role_arn)?;
    if !ENCLAVE_KEY_POLICY_TEMPLATE.contains(TEMPLATE_CONSUMER_ARN)
        || !ENCLAVE_KEY_POLICY_TEMPLATE.contains(TEMPLATE_PCR0)
    {
        return Err(format!(
            "the key policy template no longer names {TEMPLATE_CONSUMER_ARN} and \
             {TEMPLATE_PCR0}: update the suite with it"
        ));
    }
    let rendered = ENCLAVE_KEY_POLICY_TEMPLATE
        .replace(TEMPLATE_CONSUMER_ARN, consumer_role_arn)
        .replace(TEMPLATE_ACCOUNT, &account)
        .replace(TEMPLATE_PCR0, pcr0);
    if let Some(left) = TEMPLATE_PLACEHOLDERS
        .iter()
        .find(|p| rendered.contains(**p))
    {
        return Err(format!(
            "placeholder {left} left in the rendered key policy"
        ));
    }
    serde_json::from_str::<Value>(&rendered)
        .map_err(|e| format!("the rendered key policy is not JSON: {e}"))?;
    Ok(rendered)
}

/// What the actor does with the key it created. Never `kms:Decrypt`: only
/// the consumer's statement allows that, and only for the enclave.
pub const ACTOR_KEY_ACTIONS: [&str; 5] = [
    "kms:CreateAlias",
    "kms:DescribeKey",
    "kms:Encrypt",
    "kms:PutKeyPolicy",
    "kms:ScheduleKeyDeletion",
];

/// `policy` with one more statement, letting `actor_role_arn` administer
/// this key. The grant sits on the key, so the actor's IAM policy
/// (`deploy/provider-ec2/iam/e2e/enclave-kms-actor.json`) reaches no
/// existing key: a grant by tag would, since the actor may tag.
///
/// # Errors
/// When `policy` is not a JSON policy with a `Statement` list.
pub fn with_actor_statement(policy: &str, actor_role_arn: &str) -> Result<String, String> {
    let mut value: Value =
        serde_json::from_str(policy).map_err(|e| format!("the key policy is not JSON: {e}"))?;
    let statements = value
        .get_mut("Statement")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| "the key policy has no Statement list".to_string())?;
    statements.push(json!({
        "Sid": "TestActorAdministersThisKey",
        "Effect": "Allow",
        "Principal": { "AWS": actor_role_arn },
        "Action": ACTOR_KEY_ACTIONS,
        "Resource": "*",
    }));
    Ok(value.to_string())
}

/// `pcr0` with its last hex digit changed: a PCR0 one digit off.
pub fn other_pcr(pcr0: &str) -> String {
    let mut out: Vec<char> = pcr0.chars().collect();
    if let Some(last) = out.last_mut() {
        *last = if *last == '0' { '1' } else { '0' };
    }
    out.into_iter().collect()
}

// ---------------------------------------------------------------------------
// KMS, for the test-only identities
// ---------------------------------------------------------------------------

/// KMS's JSON protocol: `POST /` with this content type and an
/// `X-Amz-Target` of `TrentService.<Operation>`.
const KMS_CONTENT_TYPE: &str = "application/x-amz-json-1.1";
const KMS_TARGET_PREFIX: &str = "TrentService.";
const KMS_SERVICE: &str = "kms";
const HEADER_CONTENT_TYPE: &str = "content-type";
const HEADER_TARGET: &str = "x-amz-target";
const HTTP_POST: &str = "POST";
const ROOT_PATH: &str = "/";
const HTTPS: &str = "https";
/// Separates a JSON error's namespace from its code (`ns#Code`).
const ERROR_NAMESPACE_SEPARATOR: char = '#';
const KMS_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const KMS_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const KMS_USER_AGENT: &str = "banlieue-e2e";
/// KMS's code for a refusal by policy.
pub const KMS_ACCESS_DENIED: &str = "AccessDeniedException";
/// The only key encryption algorithm KMS offers a recipient.
pub const KMS_RECIPIENT_ALGORITHM: &str = "RSAES_OAEP_SHA_256";
/// KMS's minimum waiting period before a key is deleted.
pub const KMS_MIN_PENDING_DAYS: u32 = 7;
/// A key scheduled for deletion is in this state.
pub const KMS_PENDING_DELETION: &str = "PendingDeletion";
/// The prefix of every KMS alias name.
pub const KMS_ALIAS_PREFIX: &str = "alias/";
/// `ListAliases` pages read before giving up.
const KMS_MAX_ALIAS_PAGES: usize = 50;

/// A KMS refusal or failure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KmsError {
    /// HTTP status, 0 for a transport failure.
    pub status: u16,
    /// The error code (`AccessDeniedException`), namespace stripped.
    pub code: String,
    pub message: String,
}

impl KmsError {
    /// Whether KMS refused the call by policy.
    pub fn is_access_denied(&self) -> bool {
        self.code == KMS_ACCESS_DENIED
    }
}

impl std::fmt::Display for KmsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} (HTTP {}): {}", self.code, self.status, self.message)
    }
}

/// What `Decrypt` returned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecryptOutcome {
    /// Present only without a recipient.
    pub plaintext: Option<Vec<u8>>,
    /// Present only with a recipient: CMS enveloped to the document's key.
    pub ciphertext_for_recipient: Option<Vec<u8>>,
}

/// A KMS key the suite created.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KmsKey {
    pub key_id: String,
    pub arn: String,
}

/// A minimal KMS client: SigV4 from `banlieue-aws`, TLS from the process
/// provider (`banlieue-tls`, aws-lc-rs with X25519MLKEM768 first).
pub struct Kms {
    http: reqwest::Client,
    host: String,
    region: String,
    credentials: Arc<dyn CredentialSource>,
}

fn kms_error(status: u16, body: &str) -> KmsError {
    let parsed: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let code = parsed
        .get("__type")
        .and_then(Value::as_str)
        .map(|t| {
            t.rsplit(ERROR_NAMESPACE_SEPARATOR)
                .next()
                .unwrap_or(t)
                .to_string()
        })
        .unwrap_or_else(|| format!("HTTP{status}"));
    let message = ["message", "Message"]
        .iter()
        .find_map(|k| parsed.get(*k).and_then(Value::as_str))
        .unwrap_or(body)
        .to_string();
    KmsError {
        status,
        code,
        message,
    }
}

/// The JSON of a successful KMS answer. `CreateAlias` and `PutKeyPolicy`
/// succeed with an empty body, which reads as `null`.
///
/// # Errors
/// A body that is neither empty nor JSON.
pub fn kms_answer(body: &str) -> Result<Value, serde_json::Error> {
    if body.is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_str(body)
}

fn decode_blob(value: Option<&Value>, what: &str) -> Result<Option<Vec<u8>>, KmsError> {
    let Some(text) = value.and_then(Value::as_str) else {
        return Ok(None);
    };
    BASE64.decode(text).map(Some).map_err(|e| KmsError {
        status: 0,
        code: "Decode".into(),
        message: format!("{what}: {e}"),
    })
}

impl Kms {
    /// A client for KMS in `region`, signing with `credentials`.
    pub fn new(region: &str, credentials: Arc<dyn CredentialSource>) -> Self {
        let _ = banlieue_tls::install_default_crypto_provider();
        let http = reqwest::Client::builder()
            .user_agent(KMS_USER_AGENT)
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(KMS_CONNECT_TIMEOUT)
            .timeout(KMS_REQUEST_TIMEOUT)
            .build()
            .expect("KMS HTTP client");
        Self {
            http,
            host: format!("{KMS_SERVICE}.{region}.amazonaws.com"),
            region: region.to_string(),
            credentials,
        }
    }

    /// Calls `operation` with `body`, returning the JSON answer.
    ///
    /// # Errors
    /// KMS's error, or a transport or credential failure (status 0).
    pub async fn call(&self, operation: &str, body: &Value) -> Result<Value, KmsError> {
        let transport = |m: String| KmsError {
            status: 0,
            code: "Transport".into(),
            message: m,
        };
        let payload = serde_json::to_vec(body).map_err(|e| transport(e.to_string()))?;
        let credentials = self
            .credentials
            .credentials()
            .await
            .map_err(|e| transport(format!("credentials: {e}")))?;
        let headers = vec![
            (
                HEADER_CONTENT_TYPE.to_string(),
                KMS_CONTENT_TYPE.to_string(),
            ),
            (
                HEADER_TARGET.to_string(),
                format!("{KMS_TARGET_PREFIX}{operation}"),
            ),
        ];
        let signed = sign(
            &SigningRequest {
                method: HTTP_POST,
                host: &self.host,
                path: ROOT_PATH,
                query: &[],
                headers: &headers,
                payload: Payload::Bytes(&payload),
                region: &self.region,
                service: KMS_SERVICE,
                timestamp: jiff::Timestamp::now(),
            },
            &credentials,
            &SigningOptions::standard(),
        )
        .map_err(|e| transport(format!("signing: {e}")))?;
        let mut request = self
            .http
            .post(format!("{HTTPS}://{}{ROOT_PATH}", self.host));
        for (name, value) in headers.iter().chain(signed.headers.iter()) {
            request = request.header(name.as_str(), value.as_str());
        }
        let response = request
            .body(payload)
            .send()
            .await
            .map_err(|e| transport(e.without_url().to_string()))?;
        let success = response.status().is_success();
        let status = response.status().as_u16();
        let text = response
            .text()
            .await
            .map_err(|e| transport(e.without_url().to_string()))?;
        if !success {
            return Err(kms_error(status, &text));
        }
        kms_answer(&text).map_err(|e| transport(format!("{operation} answer: {e}")))
    }

    /// `CreateKey`: a symmetric key with `policy`, tagged `tags`.
    ///
    /// # Errors
    /// KMS's refusal.
    pub async fn create_key(
        &self,
        policy: &str,
        description: &str,
        tags: &[(&str, &str)],
    ) -> Result<KmsKey, KmsError> {
        let tags: Vec<Value> = tags
            .iter()
            .map(|(k, v)| json!({ "TagKey": k, "TagValue": v }))
            .collect();
        let answer = self
            .call(
                "CreateKey",
                &json!({ "Policy": policy, "Description": description, "Tags": tags }),
            )
            .await?;
        let meta = &answer["KeyMetadata"];
        Ok(KmsKey {
            key_id: meta["KeyId"].as_str().unwrap_or_default().to_string(),
            arn: meta["Arn"].as_str().unwrap_or_default().to_string(),
        })
    }

    /// `CreateAlias`: `alias` (with its `alias/` prefix) for `key_id`.
    ///
    /// # Errors
    /// KMS's refusal.
    pub async fn create_alias(&self, alias: &str, key_id: &str) -> Result<(), KmsError> {
        self.call(
            "CreateAlias",
            &json!({ "AliasName": alias, "TargetKeyId": key_id }),
        )
        .await
        .map(|_| ())
    }

    /// `Encrypt`: the ciphertext blob of `plaintext` under `key_id`.
    ///
    /// # Errors
    /// KMS's refusal.
    pub async fn encrypt(&self, key_id: &str, plaintext: &[u8]) -> Result<Vec<u8>, KmsError> {
        let answer = self
            .call(
                "Encrypt",
                &json!({ "KeyId": key_id, "Plaintext": BASE64.encode(plaintext) }),
            )
            .await?;
        decode_blob(answer.get("CiphertextBlob"), "CiphertextBlob")?.ok_or_else(|| KmsError {
            status: 0,
            code: "Decode".into(),
            message: "Encrypt returned no CiphertextBlob".into(),
        })
    }

    /// `Decrypt` of `ciphertext` under `key_id`, with an attestation
    /// document as the `Recipient` when given.
    ///
    /// # Errors
    /// KMS's refusal ([`KmsError::is_access_denied`] for a policy's).
    pub async fn decrypt(
        &self,
        key_id: &str,
        ciphertext: &[u8],
        attestation_document: Option<&[u8]>,
    ) -> Result<DecryptOutcome, KmsError> {
        let mut body = json!({
            "KeyId": key_id,
            "CiphertextBlob": BASE64.encode(ciphertext),
        });
        if let Some(document) = attestation_document {
            body["Recipient"] = json!({
                "KeyEncryptionAlgorithm": KMS_RECIPIENT_ALGORITHM,
                "AttestationDocument": BASE64.encode(document),
            });
        }
        let answer = self.call("Decrypt", &body).await?;
        Ok(DecryptOutcome {
            plaintext: decode_blob(answer.get("Plaintext"), "Plaintext")?,
            ciphertext_for_recipient: decode_blob(
                answer.get("CiphertextForRecipient"),
                "CiphertextForRecipient",
            )?,
        })
    }

    /// `PutKeyPolicy`: replaces `key_id`'s policy.
    ///
    /// # Errors
    /// KMS's refusal.
    pub async fn put_key_policy(&self, key_id: &str, policy: &str) -> Result<(), KmsError> {
        self.call(
            "PutKeyPolicy",
            &json!({ "KeyId": key_id, "PolicyName": "default", "Policy": policy }),
        )
        .await
        .map(|_| ())
    }

    /// `ScheduleKeyDeletion` after [`KMS_MIN_PENDING_DAYS`].
    ///
    /// # Errors
    /// KMS's refusal.
    pub async fn schedule_key_deletion(&self, key_id: &str) -> Result<(), KmsError> {
        self.call(
            "ScheduleKeyDeletion",
            &json!({ "KeyId": key_id, "PendingWindowInDays": KMS_MIN_PENDING_DAYS }),
        )
        .await
        .map(|_| ())
    }

    /// `DescribeKey`: the key's state (`Enabled`, `PendingDeletion`, ...).
    ///
    /// # Errors
    /// KMS's refusal.
    pub async fn key_state(&self, key_id: &str) -> Result<String, KmsError> {
        let answer = self
            .call("DescribeKey", &json!({ "KeyId": key_id }))
            .await?;
        Ok(answer["KeyMetadata"]["KeyState"]
            .as_str()
            .unwrap_or_default()
            .to_string())
    }

    /// `ListAliases`: every alias whose name starts with `prefix`, with the
    /// key it points to.
    ///
    /// # Errors
    /// KMS's refusal.
    pub async fn aliases(&self, prefix: &str) -> Result<Vec<(String, String)>, KmsError> {
        let mut out = Vec::new();
        let mut marker: Option<String> = None;
        for _ in 0..KMS_MAX_ALIAS_PAGES {
            let mut body = json!({});
            if let Some(m) = &marker {
                body["Marker"] = json!(m);
            }
            let answer = self.call("ListAliases", &body).await?;
            for alias in answer["Aliases"].as_array().into_iter().flatten() {
                let name = alias["AliasName"].as_str().unwrap_or_default();
                let target = alias["TargetKeyId"].as_str().unwrap_or_default();
                if name.starts_with(prefix) && !target.is_empty() {
                    out.push((name.to_string(), target.to_string()));
                }
            }
            if answer["Truncated"].as_bool() != Some(true) {
                return Ok(out);
            }
            marker = answer["NextMarker"].as_str().map(ToString::to_string);
        }
        Err(KmsError {
            status: 0,
            code: "Paging".into(),
            message: format!("ListAliases returned more than {KMS_MAX_ALIAS_PAGES} pages"),
        })
    }
}
