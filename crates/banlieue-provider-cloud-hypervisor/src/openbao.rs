// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! OpenBao over HTTPS: the one client both the installer and the provider use.
//!
//! Two callers, each with one exchange:
//!
//! - the installer has the host CA's request signed once, at onboarding
//!   (ADR-0146 Decision 8, `banlieue-host`'s `openbao` module, which builds on
//!   [`Client`]);
//! - the provider has each guest's node certificate signed, per request, when
//!   the host config chooses the OpenBao signer (ADR-0193, [`OpenBaoIssuer`]),
//!   logging in with a fresh token for its own ServiceAccount scoped to
//!   OpenBao's audience ([`AudienceToken`]), never its API token.
//!
//! Here, in the provider crate, because the installer already depends on it
//! and the provider must never depend on the installer (ADR-0067 Decision 3).
//!
//! What this module must never do, and the tests hold it to:
//!
//! - talk to anything but a bare `https` origin, with the host's own trust
//!   store; there is no way to turn verification off outside tests (the
//!   test constructor exists only under `cfg(test)` or the `testing`
//!   feature, which no shipped build enables);
//! - follow a redirect, wait without a deadline, or buffer more than
//!   [`MAX_RESPONSE_BYTES`];
//! - print or return a response body, a token, a JWT or a request: an error
//!   names the step and the HTTP status, and nothing else;
//! - write a token anywhere.

use std::future::Future;
use std::time::Duration;

use banlieue_attestation_ca::{IssueError, IssueRequest, Issued, Issuer};

/// How long a connection may take to open.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a whole request may take.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Larger than any reply to a login or a signing (a few KiB), so a hostile or
/// broken server cannot make the caller buffer without bound.
pub const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
/// The header OpenBao reads a token from (Vault-compatible, as OpenBao accepts).
const TOKEN_HEADER: &str = "X-Vault-Token";
const JSON: &str = "application/json";
/// The provider's user agent towards OpenBao.
const PROVIDER_USER_AGENT: &str = concat!(
    "banlieue-provider-cloud-hypervisor/",
    env!("CARGO_PKG_VERSION")
);

/// Why an exchange with OpenBao failed: the step and, when there was a
/// reply, its HTTP status. Never a body, a token or a request.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct OpenBaoError(pub String);

fn fail(why: impl Into<String>) -> OpenBaoError {
    OpenBaoError(why.into())
}

/// Whether `path` is a mount path: one or more `/`-separated segments of
/// letters, digits, dots, dashes and underscores, none empty, none `.` or `..`.
#[must_use]
pub fn valid_path(path: &str) -> bool {
    !path.is_empty() && path.split('/').all(valid_segment)
}

/// Whether `s` is one path segment (a role name, a mount's single component).
#[must_use]
pub fn valid_segment(s: &str) -> bool {
    !s.is_empty()
        && s != "."
        && s != ".."
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
}

/// `addr` as a bare origin: `https` (or `http`, when `https_only` is false,
/// for tests), a host, no credentials, path, query or fragment.
///
/// # Errors
/// [`OpenBaoError`] saying which rule `addr` breaks.
pub fn check_origin(addr: &str) -> Result<(), OpenBaoError> {
    checked_origin(addr, true).map(|_| ())
}

fn checked_origin(addr: &str, https_only: bool) -> Result<reqwest::Url, OpenBaoError> {
    let url = reqwest::Url::parse(addr).map_err(|_| fail(format!("{addr:?} is not a URL")))?;
    let scheme_ok = url.scheme() == "https" || (!https_only && url.scheme() == "http");
    if !scheme_ok {
        return Err(fail("the address must be https"));
    }
    if url.host_str().is_none() {
        return Err(fail("the address names no host"));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(fail("the address must not carry credentials"));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(fail("the address must not carry a query or a fragment"));
    }
    if !matches!(url.path(), "" | "/") {
        return Err(fail("the address must be an origin, with no path"));
    }
    Ok(url)
}

/// An HTTPS client for one OpenBao origin.
pub struct Client {
    base: String,
    client: reqwest::Client,
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client")
            .field("base", &self.base)
            .finish_non_exhaustive()
    }
}

impl Client {
    /// A client for `addr`, a bare `https` origin.
    ///
    /// # Errors
    /// [`OpenBaoError`] for an address that is not a bare `https` origin (no
    /// credentials, path, query or fragment), or a TLS client that cannot be
    /// built.
    pub fn new(addr: &str, user_agent: &str) -> Result<Self, OpenBaoError> {
        Self::build(addr, user_agent, true)
    }

    /// As [`Client::new`] but `http` is accepted, so a test can talk to a
    /// loopback server. Compiled only into tests (this crate's, or a crate
    /// that enables the `testing` feature as a dev-dependency): no shipped
    /// build can turn verification off.
    ///
    /// # Errors
    /// As [`Client::new`].
    #[cfg(any(test, feature = "testing"))]
    pub fn new_plain_http_for_tests(addr: &str, user_agent: &str) -> Result<Self, OpenBaoError> {
        Self::build(addr, user_agent, false)
    }

    fn build(addr: &str, user_agent: &str, https_only: bool) -> Result<Self, OpenBaoError> {
        let url = checked_origin(addr, https_only)?;
        // reqwest's `rustls-no-provider` needs a process-wide provider (aws-lc-rs,
        // X25519MLKEM768 first); installing it twice is harmless.
        let _ = banlieue_tls::install_default_crypto_provider();
        let client = reqwest::Client::builder()
            .https_only(https_only)
            .user_agent(user_agent)
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(REQUEST_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| fail(format!("TLS client (is ca-certificates installed?): {e}")))?;
        Ok(Self {
            base: url.origin().ascii_serialization(),
            client,
        })
    }

    /// The origin this client talks to.
    #[must_use]
    pub fn base(&self) -> &str {
        &self.base
    }

    /// POST `body` to `/v1/<path>`, with `token` when there is one; the
    /// reply's status and body, refused past [`MAX_RESPONSE_BYTES`].
    ///
    /// # Errors
    /// [`OpenBaoError`] naming `step`: the request could not be sent, or the
    /// reply was too large.
    pub async fn post(
        &self,
        path: &str,
        token: Option<&str>,
        body: String,
        step: &str,
    ) -> Result<(u16, Vec<u8>), OpenBaoError> {
        let mut request = self
            .client
            .post(format!("{}/v1/{path}", self.base))
            .header(reqwest::header::CONTENT_TYPE, JSON)
            .body(body);
        if let Some(t) = token {
            request = request.header(TOKEN_HEADER, t);
        }
        // reqwest's own error text, without the URL, names the cause and never a body.
        let mut resp = request
            .send()
            .await
            .map_err(|e| fail(format!("{step}: {}", e.without_url())))?;
        let status = resp.status().as_u16();
        let mut buf = Vec::new();
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| fail(format!("{step}: {}", e.without_url())))?
        {
            if buf.len() + chunk.len() > MAX_RESPONSE_BYTES {
                return Err(fail(format!(
                    "{step}: reply larger than {MAX_RESPONSE_BYTES} bytes"
                )));
            }
            buf.extend_from_slice(&chunk);
        }
        Ok((status, buf))
    }

    /// POST and require a 2xx reply with a JSON body.
    ///
    /// # Errors
    /// As [`Client::post`], or `<step> refused (HTTP <status>)`, or a reply
    /// that is not JSON.
    pub async fn post_json(
        &self,
        path: &str,
        token: Option<&str>,
        body: String,
        step: &str,
    ) -> Result<serde_json::Value, OpenBaoError> {
        let (status, bytes) = self.post(path, token, body, step).await?;
        if !(200..300).contains(&status) {
            return Err(fail(format!("{step} refused (HTTP {status})")));
        }
        serde_json::from_slice(&bytes).map_err(|_| fail(format!("{step}: the reply is not JSON")))
    }

    /// Log in to the JWT or Kubernetes auth method at `auth_mount` as `role`
    /// with `jwt` (both take the same `{"role", "jwt"}` body); the client token.
    ///
    /// # Errors
    /// A mount or role that is not a plain name, a refused login, or a reply
    /// with no token.
    pub async fn login(
        &self,
        auth_mount: &str,
        role: &str,
        jwt: &str,
    ) -> Result<String, OpenBaoError> {
        if !valid_path(auth_mount) || !valid_segment(role) {
            return Err(fail("the auth mount or the role is not a plain name"));
        }
        let body = serde_json::json!({"role": role, "jwt": jwt}).to_string();
        let reply = self
            .post_json(&format!("auth/{auth_mount}/login"), None, body, "login")
            .await?;
        reply
            .pointer("/auth/client_token")
            .and_then(serde_json::Value::as_str)
            .filter(|t| !t.is_empty())
            .map(str::to_string)
            .ok_or_else(|| fail("login: the reply carries no client token"))
    }

    /// Revoke `token`. Best effort: a one-use token is already spent once its
    /// one request returned, so a refusal here is the expected case.
    pub async fn revoke_self(&self, token: &str) {
        let _ = self
            .post(
                "auth/token/revoke-self",
                Some(token),
                String::new(),
                "revoke",
            )
            .await;
    }
}

/// Where the OpenBao signer logs in and signs: the `[attestation.openbao]`
/// section, less the address (which builds the [`Client`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SigningRoute {
    /// The Kubernetes auth mount, e.g. `kubernetes`.
    pub auth_mount: String,
    /// The login role on it.
    pub auth_role: String,
    /// The PKI mount.
    pub pki_mount: String,
    /// The PKI role that signs node certificates.
    pub pki_role: String,
    /// The certificate lifetime, as OpenBao reads a duration (`86400s`).
    pub ttl: String,
}

/// Where the login's JWT comes from: a fresh token for the provider's own
/// ServiceAccount, scoped to OpenBao's audience (ADR-0193 Decision 4). Never
/// the host's API token, which OpenBao's role refuses by audience.
pub trait LoginToken: Send + Sync + 'static {
    /// A token to log in with, now.
    ///
    /// # Errors
    /// [`OpenBaoError`] naming the step, never a token.
    fn login_token(&self) -> impl Future<Output = Result<String, OpenBaoError>> + Send;
}

/// The real [`LoginToken`]: a TokenRequest for the provider's own
/// ServiceAccount with `audience`, valid for the API server's floor (600 s),
/// per login. Held in memory for the login only; never written, never logged.
pub struct AudienceToken {
    client: kube::Client,
    namespace: String,
    name: String,
    audience: String,
}

impl AudienceToken {
    /// Tokens for the ServiceAccount `namespace`/`name`, scoped to `audience`.
    #[must_use]
    pub fn new(client: kube::Client, namespace: String, name: String, audience: String) -> Self {
        Self {
            client,
            namespace,
            name,
            audience,
        }
    }
}

impl std::fmt::Debug for AudienceToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AudienceToken")
            .field("namespace", &self.namespace)
            .field("name", &self.name)
            .field("audience", &self.audience)
            .finish_non_exhaustive()
    }
}

impl LoginToken for AudienceToken {
    async fn login_token(&self) -> Result<String, OpenBaoError> {
        let token = crate::token::request_audience_token(
            &self.client,
            &self.namespace,
            &self.name,
            &self.audience,
        )
        .await
        // kube's error names the API status and the reason, never a token.
        .map_err(|e| {
            fail(format!(
                "token request for audience {:?}: {e}",
                self.audience
            ))
        })?;
        if token.is_empty() {
            return Err(fail("token request: the API server returned no token"));
        }
        Ok(token)
    }
}

/// The provider's half of ADR-0193: each guest's CSR goes to OpenBao's
/// `sign/<role>`, under a one-use token from a Kubernetes-auth login with an
/// audience-scoped token for the provider's own ServiceAccount.
///
/// The OpenBao token lives for one signing and is revoked after it, whether
/// or not the signing worked.
pub struct OpenBaoIssuer<T> {
    client: Client,
    route: SigningRoute,
    tokens: T,
}

impl<T> std::fmt::Debug for OpenBaoIssuer<T> {
    /// Names where it talks to; holds no secret to print.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenBaoIssuer")
            .field("base", &self.client.base)
            .field("route", &self.route)
            .finish_non_exhaustive()
    }
}

impl<T: LoginToken> OpenBaoIssuer<T> {
    /// An issuer for `addr` (a bare `https` origin).
    ///
    /// # Errors
    /// [`OpenBaoError`] for a bad address or a mount or role that is not a
    /// plain name.
    pub fn new(addr: &str, route: SigningRoute, tokens: T) -> Result<Self, OpenBaoError> {
        Self::with_client(Client::new(addr, PROVIDER_USER_AGENT)?, route, tokens)
    }

    /// As [`OpenBaoIssuer::new`] with a client already built (a test's
    /// plain-HTTP one).
    ///
    /// # Errors
    /// A mount or role that is not a plain name.
    pub fn with_client(
        client: Client,
        route: SigningRoute,
        tokens: T,
    ) -> Result<Self, OpenBaoError> {
        if !valid_path(&route.auth_mount)
            || !valid_segment(&route.auth_role)
            || !valid_path(&route.pki_mount)
            || !valid_segment(&route.pki_role)
        {
            return Err(fail("a mount or a role is not a plain name"));
        }
        Ok(Self {
            client,
            route,
            tokens,
        })
    }

    async fn sign(&self, token: &str, req: &IssueRequest<'_>) -> Result<Issued, OpenBaoError> {
        // Exactly these five parameters: the role fixes everything else, and
        // enforces the SAN from the login's identity.
        let body = serde_json::json!({
            "csr": req.csr_pem,
            "common_name": req.common_name,
            "uri_sans": req.uri_san,
            "exclude_cn_from_sans": true,
            "ttl": self.route.ttl,
        })
        .to_string();
        let reply = self
            .client
            .post_json(
                &format!("{}/sign/{}", self.route.pki_mount, self.route.pki_role),
                Some(token),
                body,
                "sign",
            )
            .await?;
        issued_from(&reply)
    }
}

/// The certificate and the chain OpenBao says is above it: `ca_chain` when
/// the reply has one, else `issuing_ca`. Unverified: the signer checks both.
fn issued_from(reply: &serde_json::Value) -> Result<Issued, OpenBaoError> {
    let text = |v: &serde_json::Value| {
        v.as_str()
            .filter(|s| !s.trim().is_empty())
            .map(str::to_string)
    };
    let certificate = reply
        .pointer("/data/certificate")
        .and_then(text)
        .ok_or_else(|| fail("sign: the reply carries no certificate"))?;
    let chain = match reply.pointer("/data/ca_chain").and_then(|c| c.as_array()) {
        Some(items) => items.iter().filter_map(text).collect(),
        None => reply
            .pointer("/data/issuing_ca")
            .and_then(text)
            .into_iter()
            .collect(),
    };
    Ok(Issued { certificate, chain })
}

impl<T: LoginToken> Issuer for OpenBaoIssuer<T> {
    async fn issue(&self, req: &IssueRequest<'_>) -> Result<Issued, IssueError> {
        let jwt = self
            .tokens
            .login_token()
            .await
            .map_err(|e| IssueError(e.0))?;
        let token = self
            .client
            .login(&self.route.auth_mount, &self.route.auth_role, &jwt)
            .await
            .map_err(|e| IssueError(e.0))?;
        drop(jwt);
        let signed = self.sign(&token, req).await;
        self.client.revoke_self(&token).await;
        signed.map_err(|e| IssueError(e.0))
    }
}

#[cfg(test)]
#[path = "openbao_tests.rs"]
mod openbao_tests;
