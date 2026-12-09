// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! The AWS-facing seam.
//!
//! [`Ec2ClientFactory`] builds an `Arc<dyn Ec2Api>` for a `Provider`, so
//! tests inject [`banlieue_aws::FakeEc2`] and run the whole reconcile path
//! with no account, no TLS and no network, the same pattern the sibling
//! providers use.
//!
//! Three ways to authenticate, chosen by the `Provider` alone (ADR-0185
//! Decisions 1 and 2):
//!
//! - **Web identity** (no `credentialsRef`, `roleArn` required, ADR-0159):
//!   the provider's projected ServiceAccount token (audience
//!   `sts.amazonaws.com`), read from [`DEFAULT_WEB_IDENTITY_TOKEN_FILE`] (or
//!   `AWS_WEB_IDENTITY_TOKEN_FILE`), is exchanged at STS by
//!   `AssumeRoleWithWebIdentity` for the role in `spec.connection.ec2.roleArn`,
//!   as a fifteen-minute session refreshed at ten minutes (ADR-0174
//!   Decision 6). No Secret is read.
//! - **Static access key** (`credentialsRef`, no `roleArn`; the fallback for
//!   a cluster that cannot federate): the Secret holds `accessKeyId`,
//!   `secretAccessKey` and an optional `sessionToken`. The key signs EC2 and
//!   Service Quotas requests directly, with no STS call.
//! - **Static key that assumes a role** (`credentialsRef` and `roleArn`): the
//!   key signs one `sts:AssumeRole` call on `roleArn` (session name, external
//!   ID and length from the connection, STS pinned to the region's), and the
//!   session signs the requests, cached and refreshed before it expires.
//!
//! In both key modes the Secret is read again every time a client is built,
//! and a key client is never cached, so a rotated key (and a session assumed
//! with the old one) is gone with the next build. The key lives in memory
//! only and its `Debug` shows nothing of it. A refused key or `AssumeRole`
//! surfaces on the first call as the AWS error code and message, never key
//! material. Nothing selects the mode but the `Provider`: there is no flag
//! and no environment variable.
//!
//! Every host a token goes to is checked first: `connection.endpoint` must be
//! the region's EC2 endpoint (or a VPC endpoint of it), `stsEndpoint` the
//! region's STS and `serviceQuotasEndpoint` the region's Service Quotas (or
//! VPC endpoints of them), the rules admission applies too
//! ([`banlieue_api::banlieue::Ec2Connection::validate`]). The vCPU quota is
//! read from the Service Quotas endpoint with the same session or key as EC2.
//! A signed request goes only to AWS in either mode.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use banlieue_api::banlieue::{Ec2Connection, Provider, ProviderConnection};
use banlieue_aws::sigv4::Credentials;
use banlieue_aws::sts::role_session_name;
use banlieue_aws::{
    AssumeRoleConfig, AssumeRoleSource, CredentialSource, Ec2Api, Ec2Client, StaticSource,
    WebIdentityConfig, WebIdentitySource,
};
use k8s_openapi::api::core::v1::Secret;
use kube::{Api, ResourceExt};

use crate::error::{Error, Result};

/// Where the operator mounts the projected ServiceAccount token (audience
/// `sts.amazonaws.com`), when `AWS_WEB_IDENTITY_TOKEN_FILE` is unset.
pub const DEFAULT_WEB_IDENTITY_TOKEN_FILE: &str = "/var/run/secrets/aws/tokens/aws-identity-token";

/// What a `Provider`'s connection field is called in errors.
const CONNECTION_FIELD: &str = "Provider.spec.connection.ec2";

/// What a `Provider`'s `credentialsRef` is called in errors.
const CREDENTIALS_REF_FIELD: &str = "Provider.spec.connection.credentialsRef";

/// The Secret key holding the access key ID.
pub const SECRET_KEY_ACCESS_KEY_ID: &str = "accessKeyId";
/// The Secret key holding the secret access key.
pub const SECRET_KEY_SECRET_ACCESS_KEY: &str = "secretAccessKey";
/// The optional Secret key holding a session token.
pub const SECRET_KEY_SESSION_TOKEN: &str = "sessionToken";

/// Builds EC2 clients.
#[async_trait]
pub trait Ec2ClientFactory: Send + Sync {
    /// A client for `provider`'s account and region, acting as its role or
    /// signing with the access key its `credentialsRef` names.
    ///
    /// # Errors
    /// [`Error::Invalid`] when `spec.connection.ec2` is missing or breaks a
    /// rule of [`checked_ec2_connection`]; [`Error::Aws`] when the client
    /// cannot be built.
    async fn build(&self, provider: &Provider) -> Result<Arc<dyn Ec2Api>>;
}

/// The `ec2` block of `connection`.
///
/// # Errors
/// [`Error::Invalid`] when it is not set: an `ec2` `Provider` without it
/// names no region or role.
pub fn ec2_connection(connection: &ProviderConnection) -> Result<&Ec2Connection> {
    connection.ec2.as_ref().ok_or_else(|| Error::Invalid {
        what: CONNECTION_FIELD,
        detail: "is not set; an ec2 Provider declares its region and the role to assume there"
            .to_string(),
    })
}

/// Whether `connection` selects the static access key mode: it names a
/// `credentialsRef` (ADR-0185 Decision 1).
#[must_use]
pub fn is_static_key(connection: &ProviderConnection) -> bool {
    connection.credentials_ref.is_some()
}

/// The `ec2` block of `connection`, after the checks admission applies: the
/// `ec2` block present, exactly one of `roleArn` and `credentialsRef`, the
/// endpoint and STS endpoint pinned to the region's own AWS names, the role
/// in the region's partition, and KMS keys and extra tags of the right shape
/// ([`ProviderConnection::validate_ec2`]). Checked before any client is
/// built, so a bad connection is the `Provider`'s `ConnectionInvalid`
/// condition and no credential is sent.
///
/// # Errors
/// [`Error::Invalid`] naming the first rule broken.
pub fn checked_ec2_connection(connection: &ProviderConnection) -> Result<&Ec2Connection> {
    connection.validate_ec2().map_err(|detail| Error::Invalid {
        what: CONNECTION_FIELD,
        detail,
    })?;
    ec2_connection(connection)
}

/// The value of Secret key `key`, trimmed, or `None` when it is absent or
/// blank.
///
/// # Errors
/// [`Error::Invalid`] naming the Secret and the key, never the value, when
/// the value is not UTF-8.
fn secret_value(secret: &Secret, secret_name: &str, key: &str) -> Result<Option<String>> {
    let Some(bytes) = secret.data.as_ref().and_then(|d| d.get(key)) else {
        return Ok(None);
    };
    let text = std::str::from_utf8(&bytes.0).map_err(|_| Error::Invalid {
        what: CREDENTIALS_REF_FIELD,
        detail: format!("Secret {secret_name:?} key {key:?} is not valid UTF-8"),
    })?;
    let trimmed = text.trim();
    Ok((!trimmed.is_empty()).then(|| trimmed.to_string()))
}

/// The access key in `secret` (named `secret_name`): `accessKeyId`,
/// `secretAccessKey` and, when set, `sessionToken`. Values are trimmed.
///
/// # Errors
/// [`Error::Invalid`] (so `ConnectionInvalid`) naming the Secret and the key
/// that is missing, empty or not UTF-8. A value never appears in the message.
pub fn credentials_from_secret(secret: &Secret, secret_name: &str) -> Result<Credentials> {
    let required = |key: &str| {
        secret_value(secret, secret_name, key)?.ok_or_else(|| Error::Invalid {
            what: CREDENTIALS_REF_FIELD,
            detail: format!("Secret {secret_name:?} has no value under key {key:?}"),
        })
    };
    Ok(Credentials::new(
        required(SECRET_KEY_ACCESS_KEY_ID)?,
        required(SECRET_KEY_SECRET_ACCESS_KEY)?,
        secret_value(secret, secret_name, SECRET_KEY_SESSION_TOKEN)?,
    ))
}

/// The session name for `provider`: `ec2.roleSessionName` when set, else
/// `<namespace>.<name>` of the `Provider` (so CloudTrail names who acted).
///
/// # Errors
/// [`Error::Invalid`] when the default breaks STS's rules, for example a
/// name over 64 characters.
fn session_name(provider: &Provider, ec2: &Ec2Connection) -> Result<String> {
    if let Some(name) = &ec2.role_session_name {
        return Ok(name.clone());
    }
    role_session_name(
        &provider.namespace().unwrap_or_default(),
        &provider.name_any(),
    )
    .map_err(|e| Error::Invalid {
        what: "Provider name",
        detail: e.to_string(),
    })
}

/// The `AssumeRole` exchange `provider` declares (`credentialsRef` and
/// `roleArn`, ADR-0185 Decision 2): its role, session name (default
/// `<namespace>.<name>`), external ID, session length (default
/// [`SESSION_DURATION`]) and the pinned STS endpoint, signed by `base`.
/// Pure: no request is made.
///
/// # Errors
/// As [`checked_ec2_connection`]; [`Error::Invalid`] when the `Provider` has
/// no `roleArn` or its default session name breaks STS's rules.
pub fn assume_role_config(
    provider: &Provider,
    base: Arc<dyn CredentialSource>,
) -> Result<AssumeRoleConfig> {
    let ec2 = checked_ec2_connection(&provider.spec.connection)?;
    let Some(role_arn) = ec2.role_arn.as_deref() else {
        return Err(Error::Invalid {
            what: CONNECTION_FIELD,
            detail: "has no roleArn to assume".to_string(),
        });
    };
    let session = session_name(provider, ec2)?;
    let mut config = AssumeRoleConfig::new(&ec2.region, role_arn, &session, base);
    config.external_id.clone_from(&ec2.external_id);
    if let Some(seconds) = ec2.session_duration_seconds {
        config.session_duration = Duration::from_secs(u64::from(seconds));
    }
    config.sts_endpoint = Some(ec2.sts_endpoint_or_default());
    Ok(config)
}

/// A client for `provider` over the access key `credentials`, at the
/// endpoints [`checked_ec2_connection`] pinned. With no `roleArn` the key
/// signs EC2 and Service Quotas requests directly (no STS call); with one
/// ([`ProviderConnection::ec2_assumes_role`]) the key signs one
/// `sts:AssumeRole` call and the session signs the requests, cached inside
/// the client's source and refreshed before it expires. The client is built
/// per call and never cached, so a rotated key is used by the next build.
/// Pure: no request is made.
///
/// # Errors
/// As [`checked_ec2_connection`] and, for `AssumeRole`,
/// [`assume_role_config`]; [`Error::Aws`] if the client cannot be built.
pub fn static_client(provider: &Provider, credentials: Credentials) -> Result<Arc<dyn Ec2Api>> {
    let ec2 = checked_ec2_connection(&provider.spec.connection)?;
    let quotas_endpoint = ec2.service_quotas_endpoint_or_default();
    let base: Arc<dyn CredentialSource> = Arc::new(StaticSource::new(credentials));
    let source: Arc<dyn CredentialSource> = if provider.spec.connection.ec2_assumes_role() {
        let config = assume_role_config(provider, base)?;
        Arc::new(AssumeRoleSource::new(config)?)
    } else {
        base
    };
    let client = Ec2Client::new(&ec2.region, source)?
        .with_endpoint(&provider.spec.connection.endpoint)?
        .with_service_quotas_endpoint(&quotas_endpoint)?;
    Ok(Arc::new(client))
}

/// The web identity exchange `provider` declares, with the token read from
/// `token_file`: the region, the role, a session named after the `Provider`
/// (`<namespace>.<name>`, so CloudTrail names who acted), the 900 s session
/// `banlieue-aws` defaults to, and the region's STS endpoint unless
/// `stsEndpoint` names a VPC endpoint of it. Pure, so the mapping is tested
/// without a network.
///
/// # Errors
/// As [`checked_ec2_connection`]; [`Error::Invalid`] when the session name
/// breaks STS's rules.
pub fn web_identity_config(provider: &Provider, token_file: PathBuf) -> Result<WebIdentityConfig> {
    let ec2 = checked_ec2_connection(&provider.spec.connection)?;
    let Some(role_arn) = ec2.role_arn.as_deref() else {
        return Err(Error::Invalid {
            what: CONNECTION_FIELD,
            detail:
                "has no roleArn to assume; a static access key Provider does not exchange a token"
                    .to_string(),
        });
    };
    let session = session_name(provider, ec2)?;
    let mut config = WebIdentityConfig::new(&ec2.region, role_arn, &session, token_file);
    config.sts_endpoint = Some(ec2.sts_endpoint_or_default());
    Ok(config)
}

/// Install the process-default rustls crypto provider, which reqwest's
/// `rustls-no-provider` needs before its first TLS use: banlieue's one
/// provider, aws-lc-rs with X25519MLKEM768 offered first (ADR-0170).
/// Idempotent: an already-installed provider is not an error.
pub use banlieue_tls::install_default_crypto_provider;

/// What identifies one client: two `Provider`s with the same values share
/// one client and so one cached session. The first value is the EC2 and the
/// Service Quotas endpoints together.
type ClientKey = (String, String, String, String, String);

/// The real factory: signed HTTPS to EC2 with a web identity session.
///
/// Clients are cached by connection, so the STS session each caches
/// (refreshed at ten minutes of fifteen) survives across reconciles instead
/// of being exchanged on every one. A web identity `Provider` has no Secret
/// to rotate (ADR-0159): a changed connection is a different key, and the
/// kubelet-rotated token file is read again on every exchange. A static key
/// `Provider` (ADR-0185) is never cached: its Secret is read again on every
/// build, so a rotated key is used by the next request.
pub struct HttpClientFactory {
    token_file: PathBuf,
    kube: kube::Client,
    clients: Mutex<BTreeMap<ClientKey, Arc<dyn Ec2Api>>>,
}

impl HttpClientFactory {
    /// A factory reading the ServiceAccount token from `token_file`, and a
    /// static key `Provider`'s one Secret through `kube`.
    #[must_use]
    pub fn new(token_file: PathBuf, kube: kube::Client) -> Self {
        Self {
            token_file,
            kube,
            clients: Mutex::new(BTreeMap::new()),
        }
    }
}

impl HttpClientFactory {
    /// The key in the Secret `provider`'s `credentialsRef` names, read now
    /// from the `Provider`'s namespace.
    ///
    /// # Errors
    /// As [`checked_ec2_connection`]; [`Error::Invalid`] when the Secret does
    /// not exist or lacks a key ([`credentials_from_secret`]); [`Error::Kube`]
    /// when it cannot be read.
    async fn read_credentials(&self, provider: &Provider) -> Result<Credentials> {
        checked_ec2_connection(&provider.spec.connection)?;
        let Some(reference) = provider.spec.connection.credentials_ref.as_ref() else {
            return Err(Error::Missing(CREDENTIALS_REF_FIELD));
        };
        let namespace = provider.namespace().unwrap_or_default();
        let secrets: Api<Secret> = Api::namespaced(self.kube.clone(), &namespace);
        let Some(secret) = secrets.get_opt(&reference.name).await? else {
            return Err(Error::Invalid {
                what: CREDENTIALS_REF_FIELD,
                detail: format!(
                    "Secret {:?} does not exist in namespace {namespace:?}",
                    reference.name
                ),
            });
        };
        credentials_from_secret(&secret, &reference.name)
    }
}

#[async_trait]
impl Ec2ClientFactory for HttpClientFactory {
    async fn build(&self, provider: &Provider) -> Result<Arc<dyn Ec2Api>> {
        if is_static_key(&provider.spec.connection) {
            let credentials = self.read_credentials(provider).await?;
            return static_client(provider, credentials);
        }
        let config = web_identity_config(provider, self.token_file.clone())?;
        let quotas_endpoint =
            checked_ec2_connection(&provider.spec.connection)?.service_quotas_endpoint_or_default();
        let endpoint = provider.spec.connection.endpoint.clone();
        let key = (
            format!("{endpoint} {quotas_endpoint}"),
            config.region.clone(),
            config.role_arn.clone(),
            config.sts_endpoint.clone().unwrap_or_default(),
            config.role_session_name.clone(),
        );
        let mut clients = self
            .clients
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(client) = clients.get(&key) {
            return Ok(client.clone());
        }
        let region = config.region.clone();
        let source = Arc::new(WebIdentitySource::new(config)?);
        // The endpoint was pinned to the region's EC2 (or a VPC endpoint of
        // it) by `checked_ec2_connection`, which also covers the `aws-cn`
        // suffix the client's default would miss.
        let client: Arc<dyn Ec2Api> = Arc::new(
            Ec2Client::new(&region, source)?
                .with_endpoint(&endpoint)?
                .with_service_quotas_endpoint(&quotas_endpoint)?,
        );
        clients.insert(key, client.clone());
        Ok(client)
    }
}

/// A factory that always returns the API it was given: for tests and for
/// running the reconcilers against `FakeEc2`. It still checks the
/// connection, as the real factory does.
#[derive(Clone)]
pub struct StaticClientFactory {
    api: Arc<dyn Ec2Api>,
}

impl StaticClientFactory {
    /// Wrap `api`.
    pub fn new(api: Arc<dyn Ec2Api>) -> Self {
        Self { api }
    }
}

#[async_trait]
impl Ec2ClientFactory for StaticClientFactory {
    async fn build(&self, provider: &Provider) -> Result<Arc<dyn Ec2Api>> {
        checked_ec2_connection(&provider.spec.connection)?;
        Ok(self.api.clone())
    }
}

#[cfg(test)]
#[path = "client_tests.rs"]
mod client_tests;
