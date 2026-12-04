// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! The link between the two hosts of a move (ADR-0127 Decision 10).
//!
//! Guest memory, disk and (from Stage 2) vTPM state cross this link, so its confidentiality
//! must not rest on a key exchange a recorded session could later break:
//!
//! - **TLS 1.3 only, with `X25519MLKEM768` as the only key exchange.** A peer that offers
//!   neither is refused. aws-lc-rs, as everywhere in banlieue.
//! - **Mutual authentication against a pinned certificate, not a CA.** Each side accepts exactly
//!   the certificate the other published on its machine and the controller copied across: one
//!   certificate, byte for byte, with no intermediates. The server name is never checked.
//! - **Per-move keys.** Each host makes an Ed25519 key and a self-signed certificate for one
//!   move ([`MoveKey`]); the key never leaves the host and is dropped when the move ends.
//!   Authentication only has to hold for the move's lifetime, so a classical signature is
//!   enough; confidentiality is the post-quantum requirement.

use std::sync::Arc;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, WebPkiSupportedAlgorithms, aws_lc_rs};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{
    CertificateError, DigitallySignedStruct, DistinguishedName, Error as TlsError, SignatureScheme,
};

/// The name the source gives the destination in its handshake. Never checked: the destination
/// is pinned by its certificate, not named.
pub const PEER_NAME: &str = "move.banlieue.invalid";

/// Why a link cannot be set up.
#[derive(Debug, thiserror::Error)]
#[error("move link: {0}")]
pub struct LinkError(String);

impl LinkError {
    fn new(what: impl std::fmt::Display) -> Self {
        Self(what.to_string())
    }
}

/// The only crypto a move's link uses: aws-lc-rs with `X25519MLKEM768` as its one key-exchange
/// group.
fn provider() -> CryptoProvider {
    CryptoProvider {
        kx_groups: vec![aws_lc_rs::kx_group::X25519MLKEM768],
        ..aws_lc_rs::default_provider()
    }
}

/// One host's key and certificate for one move.
pub struct MoveKey {
    certificate_pem: String,
    certificate_der: CertificateDer<'static>,
    key_der: Vec<u8>,
}

impl std::fmt::Debug for MoveKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MoveKey")
            .field("certificate_pem", &self.certificate_pem)
            .field("key", &"<redacted>")
            .finish()
    }
}

impl MoveKey {
    /// A fresh Ed25519 key and a self-signed certificate for it, naming `subject`.
    ///
    /// # Errors
    /// A [`LinkError`] if the key or the certificate cannot be made.
    pub fn generate(subject: &str) -> Result<Self, LinkError> {
        let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).map_err(LinkError::new)?;
        let cert = rcgen::CertificateParams::new(vec![subject.to_string()])
            .map_err(LinkError::new)?
            .self_signed(&key)
            .map_err(LinkError::new)?;
        Ok(Self {
            certificate_pem: cert.pem(),
            certificate_der: cert.der().clone(),
            key_der: key.serialize_der(),
        })
    }

    /// The certificate, PEM: what the host publishes for the controller to pin on the peer.
    #[must_use]
    pub fn certificate_pem(&self) -> &str {
        &self.certificate_pem
    }

    /// The certificate, DER.
    #[must_use]
    pub fn certificate_der(&self) -> CertificateDer<'static> {
        self.certificate_der.clone()
    }

    /// The private key, PKCS#8 DER, for the TLS config only.
    #[must_use]
    pub fn private_key_der(&self) -> PrivateKeyDer<'static> {
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(self.key_der.clone()))
    }
}

/// Exactly one certificate from `pem`.
fn one_certificate(pem: &str) -> Result<CertificateDer<'static>, LinkError> {
    let mut certs = CertificateDer::pem_slice_iter(pem.as_bytes());
    let first = certs
        .next()
        .ok_or_else(|| LinkError::new("the pinned peer is not a PEM certificate"))?
        .map_err(LinkError::new)?;
    if certs.next().is_some() {
        return Err(LinkError::new(
            "the pinned peer is more than one certificate",
        ));
    }
    Ok(first)
}

/// The pinned peer: one certificate, compared byte for byte, and the provider's algorithms
/// for the handshake signature.
#[derive(Debug)]
struct Pinned {
    certificate: CertificateDer<'static>,
    algorithms: WebPkiSupportedAlgorithms,
}

impl Pinned {
    fn new(peer_pem: &str) -> Result<Self, LinkError> {
        Ok(Self {
            certificate: one_certificate(peer_pem)?,
            algorithms: provider().signature_verification_algorithms,
        })
    }

    fn check(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
    ) -> Result<(), TlsError> {
        if intermediates.is_empty() && end_entity.as_ref() == self.certificate.as_ref() {
            Ok(())
        } else {
            Err(TlsError::InvalidCertificate(
                CertificateError::ApplicationVerificationFailure,
            ))
        }
    }

    fn tls13(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.algorithms)
    }

    fn schemes(&self) -> Vec<SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

fn no_tls12() -> TlsError {
    TlsError::General("a move's link is TLS 1.3 only".into())
}

impl ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        self.check(end_entity, intermediates)
            .map(|()| ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        Err(no_tls12())
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        self.tls13(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.schemes()
    }
}

impl ClientCertVerifier for Pinned {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, TlsError> {
        self.check(end_entity, intermediates)
            .map(|()| ClientCertVerified::assertion())
    }

    fn client_auth_mandatory(&self) -> bool {
        true
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        Err(no_tls12())
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        self.tls13(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.schemes()
    }
}

/// The destination's server config: TLS 1.3 and `X25519MLKEM768` only, its own move key, and a
/// client certificate required and pinned to `peer_pem`.
///
/// # Errors
/// A [`LinkError`] if `peer_pem` is not one certificate or the config cannot be built.
pub fn server_config(own: &MoveKey, peer_pem: &str) -> Result<rustls::ServerConfig, LinkError> {
    let pinned = Arc::new(Pinned::new(peer_pem)?);
    rustls::ServerConfig::builder_with_provider(Arc::new(provider()))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(LinkError::new)?
        .with_client_cert_verifier(pinned)
        .with_single_cert(vec![own.certificate_der()], own.private_key_der())
        .map_err(LinkError::new)
}

/// The source's client config: TLS 1.3 and `X25519MLKEM768` only, its own move key as client
/// certificate, and the server pinned to `peer_pem`.
///
/// # Errors
/// A [`LinkError`] if `peer_pem` is not one certificate or the config cannot be built.
pub fn client_config(own: &MoveKey, peer_pem: &str) -> Result<rustls::ClientConfig, LinkError> {
    rustls::ClientConfig::builder_with_provider(Arc::new(provider()))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(LinkError::new)?
        .dangerous()
        .with_custom_certificate_verifier(pinned_server(peer_pem)?)
        .with_client_auth_cert(vec![own.certificate_der()], own.private_key_der())
        .map_err(LinkError::new)
}

/// A verifier that accepts only the pinned server certificate.
pub(crate) fn pinned_server(peer_pem: &str) -> Result<Arc<dyn ServerCertVerifier>, LinkError> {
    Ok(Arc::new(Pinned::new(peer_pem)?))
}

#[cfg(test)]
#[path = "move_link_tests.rs"]
mod move_link_tests;
