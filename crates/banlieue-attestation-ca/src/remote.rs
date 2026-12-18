// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! A signer that holds no CA: it forwards each guest's CSR to a remote PKI
//! and answers only what it has verified (ADR-0193).
//!
//! The guest-side checks are the local signer's, in the same order and before
//! the PKI is asked: the size cap, the subject's alphabet, the per-subject
//! rate limit, a PEM CSR, an EC P-256 key and the CSR's own signature. Then
//! the request goes to an [`Issuer`] (OpenBao's PKI, in the Cloud Hypervisor
//! provider) with exactly the subject CN and the one URI SAN this host may
//! carry. What comes back is evidence, not authority: the leaf must certify
//! the CSR's key, carry the subject as its only CN and the requested SAN as
//! its only SAN, and not be a CA. The reply is the leaf, then the chain
//! without any self-signed certificate and without a repeat of the leaf, each
//! re-encoded from what was parsed. Anything else answers nothing.
//!
//! This module has no network code: the [`Issuer`] is the caller's. Nothing
//! here logs, returns in an error, or prints a CSR or certificate body.

use std::future::Future;
use std::sync::Mutex;
use std::time::SystemTime;

use p256::ecdsa::VerifyingKey;
use thiserror::Error;
use tracing::warn;
use x509_cert::Certificate;
use x509_cert::der::asn1::ObjectIdentifier;
use x509_cert::der::{Encode, EncodePem, pem::LineEnding};
use x509_cert::ext::pkix::name::{DirectoryString, GeneralName};
use x509_cert::ext::pkix::{BasicConstraints, KeyUsage, SubjectAltName};

use crate::RateLimit;
use crate::ratelimit::RateLimiter;
use crate::serve::GuestSigner;
use crate::signer::{MAX_CSR_BYTES, SignError, SignerConfigError, admit_request, p256_spki};

/// `id-at-commonName`.
const OID_COMMON_NAME: ObjectIdentifier = ObjectIdentifier::new_unwrap("2.5.4.3");
/// Longest URI SAN accepted: a trust domain (255) plus a short path.
const MAX_URI_SAN_BYTES: usize = 512;

/// What the remote PKI is asked to sign. The CSR is the guest's, as parsed and
/// re-encoded; the CN and the SAN are the host's, never the guest's.
pub struct IssueRequest<'a> {
    /// The guest's request, PEM.
    pub csr_pem: &'a str,
    /// The subject CN: the machine's UID.
    pub common_name: &'a str,
    /// The one URI SAN the certificate must carry.
    pub uri_san: &'a str,
}

impl std::fmt::Debug for IssueRequest<'_> {
    /// Never prints the request.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IssueRequest")
            .field("common_name", &self.common_name)
            .field("uri_san", &self.uri_san)
            .finish_non_exhaustive()
    }
}

/// What the remote PKI answered, unverified.
pub struct Issued {
    /// The signed certificate, PEM.
    pub certificate: String,
    /// The certificates the PKI says are above it, PEM, in order.
    pub chain: Vec<String>,
}

impl std::fmt::Debug for Issued {
    /// Never prints a certificate.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Issued")
            .field("chain_len", &self.chain.len())
            .finish_non_exhaustive()
    }
}

/// Why the remote PKI did not sign: the step and, where there is one, the
/// HTTP status. Never a body, a token or a request.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
#[error("{0}")]
pub struct IssueError(pub String);

/// A remote PKI that signs one guest's request.
pub trait Issuer: Send + Sync + 'static {
    /// Sign `req`.
    ///
    /// # Errors
    /// [`IssueError`] naming the step that failed.
    fn issue(
        &self,
        req: &IssueRequest<'_>,
    ) -> impl Future<Output = Result<Issued, IssueError>> + Send;
}

/// Signs guest certificates through a remote PKI, for one URI SAN.
pub struct RemoteSigner<I> {
    issuer: I,
    uri_san: String,
    limiter: Mutex<RateLimiter>,
}

impl<I> std::fmt::Debug for RemoteSigner<I> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteSigner")
            .field("uri_san", &self.uri_san)
            .finish_non_exhaustive()
    }
}

/// Which check a remote certificate failed. Logged by name, never with content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Refusal {
    LeafNotOneCertificate,
    KeyMismatch,
    CommonName,
    SubjectAltName,
    IsCa,
    ChainUnparsable,
    Encoding,
}

/// Whether `san` can be put in a certificate as an `IA5String` URI: printable
/// ASCII with no space, bounded.
fn valid_uri_san(san: &str) -> bool {
    !san.is_empty()
        && san.len() <= MAX_URI_SAN_BYTES
        && san.contains("://")
        && san.bytes().all(|b| (b'!'..=b'~').contains(&b))
}

impl<I: Issuer> RemoteSigner<I> {
    /// A signer asking `issuer` for certificates carrying `uri_san`, rate
    /// limited per subject by `limit`.
    ///
    /// # Errors
    /// [`SignerConfigError::UriSanInvalid`] for a SAN that is not a plain
    /// URI; [`SignerConfigError::RateLimitInvalid`] for a limit that refuses
    /// everything.
    pub fn new(issuer: I, uri_san: String, limit: RateLimit) -> Result<Self, SignerConfigError> {
        if !valid_uri_san(&uri_san) {
            return Err(SignerConfigError::UriSanInvalid);
        }
        if limit.max_requests == 0 || limit.window.is_zero() {
            return Err(SignerConfigError::RateLimitInvalid);
        }
        Ok(Self {
            issuer,
            uri_san,
            limiter: Mutex::new(RateLimiter::new(limit)),
        })
    }

    /// The URI SAN every certificate carries.
    #[must_use]
    pub fn uri_san(&self) -> &str {
        &self.uri_san
    }

    async fn sign(
        &self,
        csr_pem: &[u8],
        subject: &str,
        now: SystemTime,
    ) -> Result<String, SignError> {
        if csr_pem.len() > MAX_CSR_BYTES {
            return Err(SignError::TooLarge);
        }
        let (req, key) = admit_request(csr_pem, subject, &self.limiter, now)?;
        // Forward the request as parsed, never the bytes as received.
        let forwarded = req
            .to_pem(LineEnding::LF)
            .map_err(|_| SignError::Malformed)?;
        let issued = self
            .issuer
            .issue(&IssueRequest {
                csr_pem: &forwarded,
                common_name: subject,
                uri_san: &self.uri_san,
            })
            .await
            .map_err(|error| {
                warn!(machine = %subject, %error, "attestation signer: the PKI did not sign");
                SignError::Upstream
            })?;
        verified_reply(&issued, &key, subject, &self.uri_san).map_err(|check| {
            warn!(machine = %subject, ?check, "attestation signer: the PKI's certificate was refused");
            SignError::BadIssued
        })
    }
}

impl<I: Issuer> GuestSigner for RemoteSigner<I> {
    fn sign_request(
        &self,
        csr_pem: &[u8],
        subject: &str,
        now: SystemTime,
    ) -> impl Future<Output = Result<String, SignError>> + Send {
        self.sign(csr_pem, subject, now)
    }
}

/// Exactly one certificate out of one PEM text.
fn one_certificate(pem: &str) -> Option<Certificate> {
    let mut certs = Certificate::load_pem_chain(pem.as_bytes()).ok()?;
    (certs.len() == 1).then(|| certs.remove(0))
}

/// The subject's common names, as text; `None` if one is not a string.
fn common_names(cert: &Certificate) -> Option<Vec<String>> {
    cert.tbs_certificate()
        .subject()
        .iter()
        .filter(|atv| atv.oid == OID_COMMON_NAME)
        .map(|atv| {
            DirectoryString::try_from(&atv.value)
                .ok()
                .map(|s| s.value().into_owned())
        })
        .collect()
}

/// The leaf checks: the CSR's key, the subject as the only CN, the SAN as the
/// only SAN, not a CA.
fn check_leaf(
    leaf: &Certificate,
    key: &VerifyingKey,
    subject: &str,
    uri_san: &str,
) -> Result<(), Refusal> {
    let tbs = leaf.tbs_certificate();
    let certified = p256_spki(tbs.subject_public_key_info()).map_err(|_| Refusal::KeyMismatch)?;
    if &certified != key {
        return Err(Refusal::KeyMismatch);
    }
    if common_names(leaf).as_deref() != Some(&[subject.to_owned()]) {
        return Err(Refusal::CommonName);
    }
    let san = tbs
        .get_extension::<SubjectAltName>()
        .map_err(|_| Refusal::SubjectAltName)?
        .ok_or(Refusal::SubjectAltName)?
        .1;
    match san.0.as_slice() {
        [GeneralName::UniformResourceIdentifier(uri)] if uri.as_str() == uri_san => {}
        _ => return Err(Refusal::SubjectAltName),
    }
    let basic = tbs
        .get_extension::<BasicConstraints>()
        .map_err(|_| Refusal::IsCa)?;
    if basic.is_some_and(|(_, b)| b.ca) {
        return Err(Refusal::IsCa);
    }
    let usage = tbs.get_extension::<KeyUsage>().map_err(|_| Refusal::IsCa)?;
    if usage.is_some_and(|(_, u)| u.key_cert_sign() || u.crl_sign()) {
        return Err(Refusal::IsCa);
    }
    Ok(())
}

/// Verify `issued` against the request and build the reply: the leaf, then
/// the chain without self-signed certificates or repeats.
fn verified_reply(
    issued: &Issued,
    key: &VerifyingKey,
    subject: &str,
    uri_san: &str,
) -> Result<String, Refusal> {
    let leaf = one_certificate(&issued.certificate).ok_or(Refusal::LeafNotOneCertificate)?;
    check_leaf(&leaf, key, subject, uri_san)?;
    let leaf_der = leaf.to_der().map_err(|_| Refusal::Encoding)?;
    let mut reply = leaf.to_pem(LineEnding::LF).map_err(|_| Refusal::Encoding)?;
    let mut emitted = vec![leaf_der];
    for entry in &issued.chain {
        let certs =
            Certificate::load_pem_chain(entry.as_bytes()).map_err(|_| Refusal::ChainUnparsable)?;
        if certs.is_empty() {
            return Err(Refusal::ChainUnparsable);
        }
        for cert in certs {
            let tbs = cert.tbs_certificate();
            // A self-signed (self-issued) certificate is a trust anchor: the
            // verifier has it in its bundle, and the guest must not present it.
            if tbs.subject() == tbs.issuer() {
                continue;
            }
            let der = cert.to_der().map_err(|_| Refusal::Encoding)?;
            if emitted.contains(&der) {
                continue;
            }
            reply.push_str(&cert.to_pem(LineEnding::LF).map_err(|_| Refusal::Encoding)?);
            emitted.push(der);
        }
    }
    Ok(reply)
}

#[cfg(test)]
#[path = "remote_tests.rs"]
mod remote_tests;
