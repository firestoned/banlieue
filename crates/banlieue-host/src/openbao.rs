// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! OpenBao as the signer of the host CA's request (ADR-0146 Decision 8).
//!
//! One exchange, once, by the installer: log in, post the pending request to
//! the node-attestation mount's `root/sign-intermediate`, revoke the token.
//! The login is the host's own ServiceAccount token (so OpenBao can pin the
//! CA's name to the host's identity), or, for a host with no cluster
//! identity, a token an administrator minted with the same pins.
//!
//! The HTTPS transport (origin checks, timeouts, response cap, login,
//! revoke) is the provider crate's `openbao::Client`, shared with the
//! provider's OpenBao signer (ADR-0193), so both callers keep one set of
//! rules.
//!
//! What this module must never do, and the tests hold it to:
//!
//! - talk to anything but an `https` origin with the host's own trust store
//!   (there is no way to turn verification off outside tests);
//! - send a parameter the policy does not list (a parameter not listed is
//!   refused by OpenBao, so the request is exactly five fields);
//! - print or return a response body, a token or a request: an error names
//!   the step and the HTTP status, and nothing else;
//! - trust the answer: what comes back is only text for the CA crate's
//!   `import`, which checks it against the pending key before installing it.

use crate::error::Error;
use async_trait::async_trait;

pub use banlieue_provider_cloud_hypervisor::openbao::{
    CONNECT_TIMEOUT, MAX_RESPONSE_BYTES, REQUEST_TIMEOUT, valid_path, valid_segment,
};
use banlieue_provider_cloud_hypervisor::openbao::{Client, OpenBaoError};

/// The CA's path length the request pins: it may sign leaves and nothing else.
///
/// Sent as a **string**. OpenBao's ACL compares a pinned value together with its
/// JSON type, and an integer pin never matches a JSON number (checked against a
/// real server by the OpenBao repository's `tests/test_attestation_ca.py`), so the
/// policy pins `"0"` and an integer `0` would be refused.
const CA_PATH_LENGTH: &str = "0";
/// The CA lifetime sent when none is asked for. It is **pinned by the policy**
/// the OpenBao repository's onboarding script writes, so it is sent exactly as
/// written, and must match that script's value.
pub const DEFAULT_CA_TTL: &str = "8760h";
const USER_AGENT: &str = concat!("banlieue-host/", env!("CARGO_PKG_VERSION"));

/// How the installer proves itself to OpenBao.
#[derive(Clone, PartialEq, Eq)]
pub enum Credential {
    /// Log in to the JWT auth mount `auth_mount`, role `role`, with the host's
    /// ServiceAccount token.
    Jwt {
        /// The JWT auth mount of this cluster.
        auth_mount: String,
        /// The login role, bound to this host's ServiceAccount.
        role: String,
        /// The ServiceAccount token.
        jwt: String,
    },
    /// A token already minted for this one signing.
    Token(String),
}

impl std::fmt::Debug for Credential {
    /// Never prints a secret.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Jwt {
                auth_mount, role, ..
            } => write!(
                f,
                "Jwt {{ auth_mount: {auth_mount:?}, role: {role:?}, jwt: <redacted> }}"
            ),
            Self::Token(_) => write!(f, "Token(<redacted>)"),
        }
    }
}

/// One request to sign.
#[derive(Debug)]
pub struct SignRequest<'a> {
    /// The pending request, PEM.
    pub csr_pem: &'a str,
    /// The CA's name: pinned by the policy, and the common name of the result.
    pub common_name: &'a str,
    /// The CA's lifetime, as the policy pins it (`8760h`).
    pub ttl: &'a str,
    /// How to authenticate.
    pub credential: &'a Credential,
}

/// Something that can sign a host CA request.
#[async_trait]
pub trait Pki: Send + Sync {
    /// The signed certificate followed by the chain above it, PEM: the text
    /// the CA crate's `import` takes. Unverified: the caller checks it.
    ///
    /// # Errors
    /// [`Error::Pki`], naming the step and the HTTP status and never a body.
    async fn sign_intermediate(&self, req: &SignRequest<'_>) -> Result<String, Error>;
}

/// The installer with no OpenBao client: every route but the OpenBao one.
#[derive(Debug)]
pub struct NoPki;

#[async_trait]
impl Pki for NoPki {
    async fn sign_intermediate(&self, _req: &SignRequest<'_>) -> Result<String, Error> {
        Err(Error::Pki("this run has no OpenBao client".into()))
    }
}

fn pki(why: impl Into<String>) -> Error {
    Error::Pki(why.into())
}

fn from_bao(e: OpenBaoError) -> Error {
    Error::Pki(e.0)
}

/// The real client, for one OpenBao and one mount: the shared HTTPS client
/// (`banlieue_provider_cloud_hypervisor::openbao::Client`, the one the
/// provider's OpenBao signer uses too, ADR-0193) and the PKI mount.
pub struct OpenBao {
    client: Client,
    mount: String,
}

impl OpenBao {
    /// A client for `addr` (a bare `https` origin) and the PKI mount `mount`.
    ///
    /// # Errors
    /// [`Error::Pki`] for an address that is not a bare `https` origin (no
    /// credentials, path, query or fragment), a mount that could leave its
    /// place, or a TLS client that cannot be built.
    pub fn new(addr: &str, mount: &str) -> Result<Self, Error> {
        Self::with_client(Client::new(addr, USER_AGENT).map_err(from_bao)?, mount)
    }

    /// As [`OpenBao::new`] but `http` is accepted, so a test can talk to a
    /// loopback server. Compiled only into tests: no run of the installer can
    /// turn verification off.
    #[cfg(test)]
    pub(crate) fn new_plain_http_for_tests(addr: &str, mount: &str) -> Result<Self, Error> {
        Self::with_client(
            Client::new_plain_http_for_tests(addr, USER_AGENT).map_err(from_bao)?,
            mount,
        )
    }

    fn with_client(client: Client, mount: &str) -> Result<Self, Error> {
        if !valid_path(mount) {
            return Err(pki(format!("{mount:?} is not a mount path")));
        }
        Ok(Self {
            client,
            mount: mount.to_string(),
        })
    }

    async fn sign(&self, token: &str, req: &SignRequest<'_>) -> Result<String, Error> {
        // Exactly the parameters the policy lists: one it does not list is refused.
        let body = serde_json::json!({
            "csr": req.csr_pem,
            "common_name": req.common_name,
            "max_path_length": CA_PATH_LENGTH,
            "ttl": req.ttl,
            "use_csr_values": false,
        })
        .to_string();
        let reply = self
            .client
            .post_json(
                &format!("{}/root/sign-intermediate", self.mount),
                Some(token),
                body,
                "sign",
            )
            .await
            .map_err(from_bao)?;
        bundle_from(&reply)
    }
}

/// The certificate followed by its chain, as one PEM text: `ca_chain` when the
/// reply has one, else `issuing_ca`.
fn bundle_from(reply: &serde_json::Value) -> Result<String, Error> {
    let text = |v: &serde_json::Value| {
        v.as_str()
            .filter(|s| !s.trim().is_empty())
            .map(str::to_string)
    };
    let certificate = reply
        .pointer("/data/certificate")
        .and_then(text)
        .ok_or_else(|| pki("sign: the reply carries no certificate"))?;
    let chain: Vec<String> = match reply.pointer("/data/ca_chain").and_then(|c| c.as_array()) {
        Some(items) => items.iter().filter_map(text).collect(),
        None => reply
            .pointer("/data/issuing_ca")
            .and_then(text)
            .into_iter()
            .collect(),
    };
    // `ca_chain` may start with the signed certificate itself: keep it once.
    let mut out = String::new();
    let rest = chain.into_iter().filter(|c| c.trim() != certificate.trim());
    for part in std::iter::once(certificate.clone()).chain(rest) {
        out.push_str(&part);
        if !part.ends_with('\n') {
            out.push('\n');
        }
    }
    Ok(out)
}

#[async_trait]
impl Pki for OpenBao {
    async fn sign_intermediate(&self, req: &SignRequest<'_>) -> Result<String, Error> {
        let token = match req.credential {
            Credential::Token(t) => t.clone(),
            Credential::Jwt {
                auth_mount,
                role,
                jwt,
            } => self
                .client
                .login(auth_mount, role, jwt)
                .await
                .map_err(from_bao)?,
        };
        let signed = self.sign(&token, req).await;
        self.client.revoke_self(&token).await;
        signed
    }
}

#[cfg(test)]
#[path = "openbao_tests.rs"]
mod openbao_tests;
