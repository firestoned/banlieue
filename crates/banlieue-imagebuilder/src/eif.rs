// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! banlieue's own reader for a Nitro Enclaves image file (EIF), computing the
//! measurements a KMS key policy names (ADR-0187 Decision 4, ADR-0197
//! Decision 2, point 3) from the file alone: no `nitro-cli`, no enclave.
//!
//! The file is read once, front to back, as `nitro-cli describe-eif` reads
//! it (AWS `aws-nitro-enclaves-image-format`, `EifReader`), and every byte
//! is also fed to a SHA-256 of the whole file. Layout, big endian:
//!
//! ```text
//! header (548 bytes): magic ".eif", version u16, flags u16, default_mem u64,
//!   default_cpus u64, reserved u16, num_sections u16,
//!   section_offsets [u64; 32], section_sizes [u64; 32], unused u32, crc32 u32
//! then num_sections sections, each: type u16, flags u16, size u64, data
//!   types: 1 kernel, 2 cmdline, 3 ramdisk, 4 signature, 5 metadata
//! ```
//!
//! The measurements, each a TPM-style extend of a SHA-384 from a zero PCR,
//! `PCR = SHA384(0^48 || SHA384(stream))`:
//!
//! - **PCR0**: kernel, cmdline and every ramdisk, in file order, then the
//!   header flags other than the architecture bit as two bytes, when any;
//! - **PCR1**: kernel, cmdline and the first ramdisk (AWS's bootstrap);
//! - **PCR2**: every ramdisk after the first (the application);
//! - **PCR8**, only for a signed EIF: the DER of the signing certificate the
//!   signature section carries (as PEM, inside a CBOR array of
//!   `{signing_certificate, signature}` maps, the byte strings encoded as
//!   arrays of integers by AWS's `serde_cbor`).
//!
//! Section headers and the metadata section are not measured. The header
//! flags' bit 0 is the architecture: set for `aarch64`.
//!
//! The reader is stricter than AWS's: the sections must sit exactly where the
//! header's table says, in order, there must be exactly one kernel and one
//! cmdline and at least one ramdisk, and nothing may follow the last
//! section. A file it accepts measures as `describe-eif` measures it.

use std::io::{self, Read};

use banlieue_api::banlieue::{Architecture, EnclaveMeasurements};
use base64::Engine as _;
use sha2::{Digest as _, Sha256, Sha384};

/// The EIF magic, `.eif`.
pub const EIF_MAGIC: &[u8; 4] = b".eif";
/// Bytes in the EIF header.
pub const EIF_HEADER_LEN: usize = 548;
/// Bytes in a section header.
pub const SECTION_HEADER_LEN: usize = 12;
/// Entries in the header's section tables.
pub const MAX_SECTIONS: usize = 32;
/// Header flag bit 0: the image is for `aarch64`.
pub const ARCH_ARM64_FLAG: u16 = 0x1;
/// Largest signature section accepted: a certificate and a COSE signature,
/// encoded as CBOR integer arrays, are a few KiB.
pub const SIGNATURE_SECTION_MAX_BYTES: u64 = 64 * 1024;

/// Section type: the Linux kernel.
const SECTION_KERNEL: u16 = 1;
/// Section type: the kernel command line.
const SECTION_CMDLINE: u16 = 2;
/// Section type: a ramdisk.
const SECTION_RAMDISK: u16 = 3;
/// Section type: the PCR signature.
const SECTION_SIGNATURE: u16 = 4;
/// Section type: build metadata (JSON), not measured.
const SECTION_METADATA: u16 = 5;

const FLAGS_OFFSET: usize = 6;
const NUM_SECTIONS_OFFSET: usize = 26;
const OFFSETS_OFFSET: usize = 28;
const U64_LEN: usize = std::mem::size_of::<u64>();
/// Where a section header's size field starts, after its type and flags.
const SECTION_SIZE_OFFSET: usize = 2 * std::mem::size_of::<u16>();
const SIZES_OFFSET: usize = OFFSETS_OFFSET + MAX_SECTIONS * U64_LEN;
/// Bytes of a SHA-384 digest: the zero PCR an extend starts from.
const SHA384_LEN: usize = 48;
/// Read buffer for streaming a section.
const READ_CHUNK: usize = 64 * 1024;

/// The start of a PEM block's armour, before its label.
const PEM_BEGIN_PREFIX: &str = "-----BEGIN ";
/// The dashes that close a PEM armour line.
const PEM_DASHES: &str = "-----";
/// The only label accepted for the signing certificate.
const PEM_CERTIFICATE_LABEL: &str = "CERTIFICATE";
/// The end of the certificate block.
const PEM_END: &str = "-----END CERTIFICATE-----";
/// Labels OpenSSL could take a certificate from (`PEM_read_bio_X509`, and
/// the `_AUX` variant): the first block with one of them is the one AWS
/// measures, so it must be a plain `CERTIFICATE` block.
const OPENSSL_CERTIFICATE_LABELS: [&str; 3] =
    ["CERTIFICATE", "X509 CERTIFICATE", "TRUSTED CERTIFICATE"];

/// DER tag of a SEQUENCE.
const DER_SEQUENCE: u8 = 0x30;
/// DER tag of a BIT STRING.
const DER_BIT_STRING: u8 = 0x03;
/// The tags of a certificate's three elements, in order: tbsCertificate,
/// signatureAlgorithm, signatureValue (RFC 5280, section 4.1).
const CERTIFICATE_ELEMENT_TAGS: [u8; 3] = [DER_SEQUENCE, DER_SEQUENCE, DER_BIT_STRING];
/// A DER length byte with this bit set counts the length bytes that follow.
const DER_LONG_FORM: u8 = 0x80;
/// The most length bytes accepted: a certificate is far under 4 GiB.
const DER_MAX_LENGTH_BYTES: usize = std::mem::size_of::<u32>();
/// Bits in a byte, for assembling a long-form length.
const BITS_PER_BYTE: u32 = 8;
/// The two keys of a CBOR `PcrSignature` map.
const CBOR_KEY_CERTIFICATE: &str = "signing_certificate";
const CBOR_KEY_SIGNATURE: &str = "signature";

/// What one pass over an EIF measured.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EifMeasurement {
    /// PCR0, lowercase hex.
    pub pcr0: String,
    /// PCR1, lowercase hex.
    pub pcr1: String,
    /// PCR2, lowercase hex.
    pub pcr2: String,
    /// PCR8, lowercase hex, only for a signed EIF.
    pub pcr8: Option<String>,
    /// SHA-256 of the whole file, lowercase hex.
    pub sha256: String,
    /// The architecture the header's flags name.
    pub architecture: Architecture,
    /// The file's length in bytes.
    pub len: u64,
}

impl EifMeasurement {
    /// The status record for these measurements of `image`, the
    /// digest-pinned `enclaveImage` they were computed from.
    #[must_use]
    pub fn to_status(&self, image: &str) -> EnclaveMeasurements {
        EnclaveMeasurements {
            image: image.to_string(),
            pcr0: self.pcr0.clone(),
            pcr1: self.pcr1.clone(),
            pcr2: self.pcr2.clone(),
            pcr8: self.pcr8.clone(),
            eif_sha256: self.sha256.clone(),
        }
    }
}

/// Why an EIF was not measured.
#[derive(Debug, thiserror::Error)]
pub enum EifError {
    /// The file could not be read to its end.
    #[error("reading the EIF: {0}")]
    Io(#[from] io::Error),
    /// The file is not an EIF, or not one this reader accepts.
    #[error("not a valid EIF: {0}")]
    Malformed(String),
    /// The signature section cannot be decoded.
    #[error("the EIF's signature section: {0}")]
    Signature(String),
    /// The EIF is built for another architecture than the image.
    #[error("the EIF is built for {eif}, but the VMImage's architecture is {image}")]
    ArchitectureMismatch {
        /// What the EIF's header flags name.
        eif: &'static str,
        /// The `VMImage`'s `spec.architecture`.
        image: &'static str,
    },
}

fn malformed(why: impl Into<String>) -> EifError {
    EifError::Malformed(why.into())
}

/// Feeds every byte read through it to a SHA-256 of the whole file.
struct Hashing<R> {
    inner: R,
    hasher: Sha256,
    len: u64,
}

impl<R: Read> Read for Hashing<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.hasher.update(&buf[..n]);
        self.len += n as u64;
        Ok(n)
    }
}

/// `SHA384(0^48 || digest)`, in lowercase hex.
fn extend(digest: &[u8]) -> String {
    let mut pcr = Sha384::new();
    pcr.update([0u8; SHA384_LEN]);
    pcr.update(digest);
    banlieue_oci::manifest::hex(&pcr.finalize())
}

fn be16(b: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([b[at], b[at + 1]])
}

fn be64(b: &[u8], at: usize) -> u64 {
    let mut word = [0u8; U64_LEN];
    word.copy_from_slice(&b[at..at + U64_LEN]);
    u64::from_be_bytes(word)
}

/// The architecture the header flags name.
#[must_use]
pub fn architecture_of(flags: u16) -> Architecture {
    if flags & ARCH_ARM64_FLAG != 0 {
        return Architecture::Arm64;
    }
    Architecture::Amd64
}

/// The bytes PCR0 folds in after the sections: the flags other than the
/// architecture bit, as two big-endian bytes, or nothing when there are
/// none (as AWS's `pcr0_flag_fold_bytes`).
#[must_use]
pub fn pcr0_flag_fold(flags: u16) -> Option<[u8; 2]> {
    let folded = flags & !ARCH_ARM64_FLAG;
    (folded != 0).then(|| folded.to_be_bytes())
}

/// Measure the EIF read from `reader`, in one pass.
///
/// # Errors
/// [`EifError::Malformed`] for anything the module documentation refuses,
/// [`EifError::Signature`] for a signature section that does not decode,
/// [`EifError::Io`] when the file cannot be read.
pub fn measure<R: Read>(reader: R) -> Result<EifMeasurement, EifError> {
    let mut file = Hashing {
        inner: reader,
        hasher: Sha256::new(),
        len: 0,
    };
    let mut header = [0u8; EIF_HEADER_LEN];
    read_exact(&mut file, &mut header, "the header")?;
    if &header[..EIF_MAGIC.len()] != EIF_MAGIC {
        return Err(malformed("no .eif magic"));
    }
    let flags = be16(&header, FLAGS_OFFSET);
    let sections = usize::from(be16(&header, NUM_SECTIONS_OFFSET));
    if sections > MAX_SECTIONS {
        return Err(malformed(format!(
            "{sections} sections, more than {MAX_SECTIONS}"
        )));
    }

    let (mut pcr0, mut pcr1, mut pcr2) = (Sha384::new(), Sha384::new(), Sha384::new());
    let mut pcr8 = None;
    let (mut kernels, mut cmdlines, mut ramdisks, mut metadata) = (0, 0, 0, 0);
    let mut position = EIF_HEADER_LEN as u64;
    for i in 0..sections {
        let declared_offset = be64(&header, OFFSETS_OFFSET + i * U64_LEN);
        let declared_size = be64(&header, SIZES_OFFSET + i * U64_LEN);
        if declared_offset != position {
            return Err(malformed(format!(
                "section {i} is declared at {declared_offset}, but follows at {position}"
            )));
        }
        let mut section = [0u8; SECTION_HEADER_LEN];
        read_exact(&mut file, &mut section, "a section header")?;
        let kind = be16(&section, 0);
        let size = be64(&section, SECTION_SIZE_OFFSET);
        if size != declared_size {
            return Err(malformed(format!(
                "section {i} is {size} bytes, declared {declared_size}"
            )));
        }
        match kind {
            SECTION_KERNEL | SECTION_CMDLINE => {
                if kind == SECTION_KERNEL {
                    kernels += 1;
                } else {
                    cmdlines += 1;
                }
                stream(&mut file, size, &mut [&mut pcr0, &mut pcr1])?;
            }
            SECTION_RAMDISK => {
                if ramdisks == 0 {
                    stream(&mut file, size, &mut [&mut pcr0, &mut pcr1])?;
                } else {
                    stream(&mut file, size, &mut [&mut pcr0, &mut pcr2])?;
                }
                ramdisks += 1;
            }
            SECTION_METADATA => {
                metadata += 1;
                stream(&mut file, size, &mut [])?;
            }
            SECTION_SIGNATURE => {
                if pcr8.is_some() {
                    return Err(malformed("two signature sections"));
                }
                if size > SIGNATURE_SECTION_MAX_BYTES {
                    return Err(malformed(format!(
                        "a signature section of {size} bytes is over {SIGNATURE_SECTION_MAX_BYTES}"
                    )));
                }
                let mut body = Vec::new();
                (&mut file).take(size).read_to_end(&mut body)?;
                if body.len() as u64 != size {
                    return Err(malformed("the file ends inside the signature section"));
                }
                let der = signing_certificate_der(&body)?;
                pcr8 = Some(extend(&Sha384::digest(&der)));
            }
            other => return Err(malformed(format!("section {i} has unknown type {other}"))),
        }
        position += (SECTION_HEADER_LEN as u64) + size;
    }
    if kernels != 1 || cmdlines != 1 {
        return Err(malformed(format!(
            "{kernels} kernel and {cmdlines} cmdline sections, not one of each"
        )));
    }
    if ramdisks == 0 {
        return Err(malformed("no ramdisk"));
    }
    if metadata > 1 {
        return Err(malformed("more than one metadata section"));
    }
    let mut probe = [0u8; 1];
    if file.read(&mut probe)? != 0 {
        return Err(malformed("bytes follow the last section"));
    }
    if let Some(fold) = pcr0_flag_fold(flags) {
        pcr0.update(fold);
    }
    Ok(EifMeasurement {
        pcr0: extend(&pcr0.finalize()),
        pcr1: extend(&pcr1.finalize()),
        pcr2: extend(&pcr2.finalize()),
        pcr8,
        sha256: banlieue_oci::manifest::hex(&file.hasher.finalize()),
        architecture: architecture_of(flags),
        len: file.len,
    })
}

/// Refuse an EIF whose architecture is not the image's (ADR-0197 Decision
/// 2, point 3): an `x86_64` enclave cannot start on a Graviton parent.
///
/// # Errors
/// [`EifError::ArchitectureMismatch`] naming both.
pub fn check_architecture(measured: &EifMeasurement, image: &Architecture) -> Result<(), EifError> {
    if measured.architecture == *image {
        return Ok(());
    }
    Err(EifError::ArchitectureMismatch {
        eif: eif_arch_name(&measured.architecture),
        image: crate::reconciler::vmimage::arch_str(image),
    })
}

/// The EIF's own name for an architecture, as `nitro-cli` prints it.
fn eif_arch_name(architecture: &Architecture) -> &'static str {
    match architecture {
        Architecture::Amd64 => "x86_64",
        Architecture::Arm64 => "aarch64",
    }
}

fn read_exact<R: Read>(file: &mut R, buf: &mut [u8], what: &str) -> Result<(), EifError> {
    file.read_exact(buf).map_err(|e| match e.kind() {
        io::ErrorKind::UnexpectedEof => malformed(format!("the file ends inside {what}")),
        _ => EifError::Io(e),
    })
}

/// Stream `size` bytes of `file` into each of `hashers`.
fn stream<R: Read>(file: &mut R, size: u64, hashers: &mut [&mut Sha384]) -> Result<(), EifError> {
    let mut left = size;
    let mut buf = vec![0u8; READ_CHUNK];
    while left > 0 {
        let want = usize::try_from(left.min(READ_CHUNK as u64)).unwrap_or(READ_CHUNK);
        let n = file.read(&mut buf[..want])?;
        if n == 0 {
            return Err(malformed("the file ends inside a section"));
        }
        for h in hashers.iter_mut() {
            h.update(&buf[..n]);
        }
        left -= n as u64;
    }
    Ok(())
}

/// The DER of the first signing certificate in a signature section.
///
/// # Errors
/// [`EifError::Signature`] when the section is not a CBOR array of
/// `{signing_certificate, signature}` maps, or the certificate is not PEM.
pub fn signing_certificate_der(section: &[u8]) -> Result<Vec<u8>, EifError> {
    let mut cbor = Cbor {
        bytes: section,
        at: 0,
    };
    let entries = cbor.array_len()?;
    if entries == 0 {
        return Err(EifError::Signature("no signature in it".into()));
    }
    let mut first = None;
    for _ in 0..entries {
        let (certificate, _signature) = cbor.pcr_signature()?;
        first.get_or_insert(certificate);
    }
    if cbor.at != section.len() {
        return Err(EifError::Signature("bytes follow the CBOR array".into()));
    }
    let pem = first.unwrap_or_default();
    pem_certificate_der(&pem)
}

/// The DER of the certificate in the first block of `pem` OpenSSL would
/// read as one, checked so that hashing it gives what AWS hashes for PCR8
/// (`X509::from_pem(..).to_der()`).
///
/// OpenSSL skips blocks of other types, reads one DER element and ignores
/// anything after it, and re-encodes what it parsed. So the block must be a
/// plain `CERTIFICATE` block, its DER exactly one SEQUENCE of the three
/// certificate elements with minimal definite lengths and nothing after it.
/// A certificate where the two could differ is refused, never mis-measured.
///
/// # Errors
/// [`EifError::Signature`] when there is no such block, it is not base64,
/// or its DER is not shaped as above.
pub fn pem_certificate_der(pem: &[u8]) -> Result<Vec<u8>, EifError> {
    let text = std::str::from_utf8(pem)
        .map_err(|_| EifError::Signature("the certificate is not PEM text".into()))?;
    let mut rest = text;
    let body = loop {
        let (_, after) = rest
            .split_once(PEM_BEGIN_PREFIX)
            .ok_or_else(|| sig_err("no PEM CERTIFICATE block"))?;
        let (label, after_label) = after
            .split_once(PEM_DASHES)
            .ok_or_else(|| sig_err("an unterminated PEM armour line"))?;
        rest = after_label;
        if !OPENSSL_CERTIFICATE_LABELS.contains(&label) {
            continue;
        }
        if label != PEM_CERTIFICATE_LABEL {
            return Err(EifError::Signature(format!(
                "the first certificate block is {label:?}, not {PEM_CERTIFICATE_LABEL:?}"
            )));
        }
        let (body, _) = after_label
            .split_once(PEM_END)
            .ok_or_else(|| sig_err("the CERTIFICATE block has no end line"))?;
        break body;
    };
    let compact: String = body.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    let der = base64::engine::general_purpose::STANDARD
        .decode(compact)
        .map_err(|e| EifError::Signature(format!("the certificate is not base64: {e}")))?;
    check_certificate_der(&der)?;
    Ok(der)
}

/// One DER element at `*at` in `bytes`: its tag and content. Only minimal
/// definite lengths are accepted.
fn der_element<'a>(bytes: &'a [u8], at: &mut usize) -> Result<(u8, &'a [u8]), EifError> {
    let truncated = || sig_err("the certificate's DER is truncated");
    let tag = *bytes.get(*at).ok_or_else(truncated)?;
    let first = *bytes.get(*at + 1).ok_or_else(truncated)?;
    *at += 2;
    let len = if first & DER_LONG_FORM == 0 {
        usize::from(first)
    } else {
        let count = usize::from(first & !DER_LONG_FORM);
        if count == 0 {
            return Err(sig_err("the certificate's DER has an indefinite length"));
        }
        if count > DER_MAX_LENGTH_BYTES {
            return Err(sig_err("the certificate's DER has an oversized length"));
        }
        let raw = bytes.get(*at..*at + count).ok_or_else(truncated)?;
        *at += count;
        let len = raw
            .iter()
            .fold(0usize, |acc, b| (acc << BITS_PER_BYTE) | usize::from(*b));
        let minimal = raw[0] != 0 && len >= usize::from(DER_LONG_FORM);
        if !minimal {
            return Err(sig_err("the certificate's DER length is not minimal"));
        }
        len
    };
    let end = at.checked_add(len).ok_or_else(truncated)?;
    let content = bytes.get(*at..end).ok_or_else(truncated)?;
    *at = end;
    Ok((tag, content))
}

/// `der` is exactly one SEQUENCE holding exactly the three certificate
/// elements, each with a minimal definite length.
fn check_certificate_der(der: &[u8]) -> Result<(), EifError> {
    let mut at = 0;
    let (tag, content) = der_element(der, &mut at)?;
    if tag != DER_SEQUENCE {
        return Err(sig_err("the certificate's DER is not a SEQUENCE"));
    }
    if at != der.len() {
        return Err(sig_err("bytes follow the certificate's DER"));
    }
    let mut inner = 0;
    let mut tags = Vec::new();
    while inner < content.len() {
        tags.push(der_element(content, &mut inner)?.0);
    }
    if tags != CERTIFICATE_ELEMENT_TAGS {
        return Err(sig_err(
            "the certificate's DER does not hold exactly three elements \
             (tbsCertificate, signatureAlgorithm, signatureValue)",
        ));
    }
    Ok(())
}

/// Just enough CBOR (RFC 8949) for AWS's signature section: definite-length
/// arrays, maps, text strings, byte strings and small unsigned integers.
struct Cbor<'a> {
    bytes: &'a [u8],
    at: usize,
}

/// CBOR major types used.
const MAJOR_UNSIGNED: u8 = 0;
const MAJOR_BYTES: u8 = 2;
const MAJOR_TEXT: u8 = 3;
const MAJOR_ARRAY: u8 = 4;
const MAJOR_MAP: u8 = 5;
/// Bits of the initial byte: major type in the top three.
const MAJOR_SHIFT: u8 = 5;
const INFO_MASK: u8 = 0x1f;
/// Additional-information values below this are the value itself.
const INFO_DIRECT_MAX: u8 = 23;
const INFO_U8: u8 = 24;
const INFO_U16: u8 = 25;
const INFO_U32: u8 = 26;
const INFO_U64: u8 = 27;

fn sig_err(why: &str) -> EifError {
    EifError::Signature(why.to_string())
}

impl Cbor<'_> {
    fn take(&mut self, n: usize) -> Result<&[u8], EifError> {
        let end = self
            .at
            .checked_add(n)
            .filter(|end| *end <= self.bytes.len())
            .ok_or_else(|| sig_err("truncated CBOR"))?;
        let out = &self.bytes[self.at..end];
        self.at = end;
        Ok(out)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], EifError> {
        let mut out = [0u8; N];
        out.copy_from_slice(self.take(N)?);
        Ok(out)
    }

    /// The major type and argument of the next item.
    fn head(&mut self) -> Result<(u8, u64), EifError> {
        let initial = self.take(1)?[0];
        let major = initial >> MAJOR_SHIFT;
        let info = initial & INFO_MASK;
        let arg = match info {
            0..=INFO_DIRECT_MAX => u64::from(info),
            INFO_U8 => u64::from(u8::from_be_bytes(self.array()?)),
            INFO_U16 => u64::from(u16::from_be_bytes(self.array()?)),
            INFO_U32 => u64::from(u32::from_be_bytes(self.array()?)),
            INFO_U64 => u64::from_be_bytes(self.array()?),
            _ => return Err(sig_err("indefinite or reserved CBOR length")),
        };
        Ok((major, arg))
    }

    fn len_of(&mut self, want: u8, what: &str) -> Result<usize, EifError> {
        let (major, arg) = self.head()?;
        if major != want {
            return Err(EifError::Signature(format!("expected a CBOR {what}")));
        }
        let len = usize::try_from(arg).map_err(|_| sig_err("CBOR length too large"))?;
        if len > self.bytes.len() {
            return Err(sig_err("CBOR length past the section"));
        }
        Ok(len)
    }

    fn array_len(&mut self) -> Result<usize, EifError> {
        self.len_of(MAJOR_ARRAY, "array")
    }

    fn text(&mut self) -> Result<String, EifError> {
        let len = self.len_of(MAJOR_TEXT, "text string")?;
        let raw = self.take(len)?;
        String::from_utf8(raw.to_vec()).map_err(|_| sig_err("CBOR text is not UTF-8"))
    }

    /// A byte string, or an array of integers 0 to 255 (how `serde_cbor`
    /// encodes a `Vec<u8>`).
    fn bytes(&mut self) -> Result<Vec<u8>, EifError> {
        let (major, arg) = self.head()?;
        let len = usize::try_from(arg).map_err(|_| sig_err("CBOR length too large"))?;
        if len > self.bytes.len() {
            return Err(sig_err("CBOR length past the section"));
        }
        match major {
            MAJOR_BYTES => Ok(self.take(len)?.to_vec()),
            MAJOR_ARRAY => (0..len)
                .map(|_| match self.head()? {
                    (MAJOR_UNSIGNED, v) => u8::try_from(v).map_err(|_| sig_err("a byte over 255")),
                    _ => Err(sig_err("a byte array holds a non-integer")),
                })
                .collect(),
            _ => Err(sig_err("expected CBOR bytes")),
        }
    }

    /// One `{signing_certificate, signature}` map: exactly those two keys.
    fn pcr_signature(&mut self) -> Result<(Vec<u8>, Vec<u8>), EifError> {
        let pairs = self.len_of(MAJOR_MAP, "map")?;
        let (mut certificate, mut signature) = (None, None);
        for _ in 0..pairs {
            let key = self.text()?;
            let value = self.bytes()?;
            let slot = match key.as_str() {
                CBOR_KEY_CERTIFICATE => &mut certificate,
                CBOR_KEY_SIGNATURE => &mut signature,
                other => {
                    return Err(EifError::Signature(format!("unknown key {other:?}")));
                }
            };
            if slot.replace(value).is_some() {
                return Err(EifError::Signature(format!("key {key:?} appears twice")));
            }
        }
        match (certificate, signature) {
            (Some(c), Some(s)) => Ok((c, s)),
            _ => Err(sig_err(
                "a signature entry lacks its certificate or signature",
            )),
        }
    }
}

#[cfg(test)]
#[path = "eif_tests.rs"]
mod eif_tests;
