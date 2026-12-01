// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! The AWS-facing seam.
//!
//! [`Ec2ClientFactory`] builds an `Arc<dyn Ec2Api>` for a `Provider`, so
//! tests inject [`banlieue_aws::FakeEc2`] and run the whole reconcile path
//! with no account, no TLS and no network, the same pattern the sibling
//! providers use.
//!
//! There is no Secret (ADR-0159). The credential is the provider's projected
//! ServiceAccount token (audience `sts.amazonaws.com`), read from
//! [`DEFAULT_WEB_IDENTITY_TOKEN_FILE`] (or `AWS_WEB_IDENTITY_TOKEN_FILE`) and
//! exchanged at STS by `AssumeRoleWithWebIdentity` for the role the
//! `Provider` declares in `spec.connection.ec2`, as a fifteen-minute session
//! refreshed at ten minutes (ADR-0174 Decision 6). The token and the session
//! stay in memory in `banlieue-aws`; nothing here logs or stores them.
//!
//! Every host a token goes to is checked first: `connection.endpoint` must be
//! the region's EC2 endpoint (or a VPC endpoint of it), `stsEndpoint` the
//! region's STS and `serviceQuotasEndpoint` the region's Service Quotas (or
//! VPC endpoints of them), the rules admission applies too
//! ([`banlieue_api::banlieue::Ec2Connection::validate`]). The vCPU quota is
//! read from the Service Quotas endpoint with the same session as EC2.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use banlieue_api::banlieue::{Ec2Connection, Provider, ProviderConnection};
use banlieue_aws::sts::role_session_name;
use banlieue_aws::{
    AssumeRoleConfig, AssumeRoleSource, CredentialSource, Ec2Api, Ec2Client, StaticSource,
    WebIdentityConfig, WebIdentitySource,
};
use k8s_openapi::ByteString;
use k8s_openapi::api::core::v1::Secret;
use kube::{Api, ResourceExt};

use crate::error::{Error, Result};

/// Where the operator mounts the projected ServiceAccount token (audience
/// `sts.amazonaws.com`), when `AWS_WEB_IDENTITY_TOKEN_FILE` is unset.
pub const DEFAULT_WEB_IDENTITY_TOKEN_FILE: &str = "/var/run/secrets/aws/tokens/aws-identity-token";

/// What a `Provider`'s connection field is called in errors.
const CONNECTION_FIELD: &str = "Provider.spec.connection.ec2";

/// EXPERIMENTAL (ADR pending): the key the access key mode reads in the
/// Secret `credentialsRef` names: the IAM user's access key ID.
pub const SECRET_ACCESS_KEY_ID: &str = "accessKeyId";
/// The IAM user's secret access key.
pub const SECRET_SECRET_ACCESS_KEY: &str = "secretAccessKey";
/// Optional: the role's `sts:ExternalId`.
pub const SECRET_EXTERNAL_ID: &str = "externalId";

/// Builds EC2 clients.
#[async_trait]
pub trait Ec2ClientFactory: Send + Sync {
    /// A client for `provider`'s account and region, acting as its role.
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

/// The `ec2` block of `connection`, after the checks admission applies: the
/// endpoint and STS endpoint pinned to the region's own AWS names, the role
/// in the region's partition, and KMS keys and extra tags of the right shape.
/// A `credentialsRef` is allowed here and selects the access key mode
/// (EXPERIMENTAL, ADR pending); [`web_identity_config`] refuses it, since the
/// token exchange has no use for a Secret. Checked before any client is
/// built, so a bad connection is the `Provider`'s `ConnectionInvalid`
/// condition and no credential is sent.
///
/// # Errors
/// [`Error::Invalid`] naming the first rule broken.
pub fn checked_ec2_connection(connection: &ProviderConnection) -> Result<&Ec2Connection> {
    let ec2 = ec2_connection(connection)?;
    ec2.validate(&connection.endpoint)
        .map_err(|detail| Error::Invalid {
            what: CONNECTION_FIELD,
            detail,
        })?;
    Ok(ec2)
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
    if provider.spec.connection.credentials_ref.is_some() {
        return Err(Error::Invalid {
            what: "Provider.spec.connection.credentialsRef",
            detail: "is not used by the token exchange: remove it, or the provider reads it as an access key".to_string(),
        });
    }
    let ec2 = checked_ec2_connection(&provider.spec.connection)?;
    let session = role_session_name(
        &provider.namespace().unwrap_or_default(),
        &provider.name_any(),
    )
    .map_err(|e| Error::Invalid {
        what: "Provider name",
        detail: e.to_string(),
    })?;
    let mut config = WebIdentityConfig::new(&ec2.region, &ec2.role_arn, &session, token_file);
    config.sts_endpoint = Some(ec2.sts_endpoint_or_default());
    Ok(config)
}

/// A Secret named by `<namespace>/<name>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SecretRef {
    /// The Secret's namespace.
    pub namespace: String,
    /// The Secret's name.
    pub name: String,
}

impl SecretRef {
    /// Parse `<namespace>/<name>`, both non-empty.
    ///
    /// # Errors
    /// [`Error::Invalid`] for any other shape.
    pub fn parse(text: &str) -> Result<Self> {
        let invalid = || Error::Invalid {
            what: "--access-key-secret",
            detail: "must be <namespace>/<name>".to_string(),
        };
        let (namespace, name) = text.split_once('/').ok_or_else(invalid)?;
        let (namespace, name) = (namespace.trim(), name.trim());
        if namespace.is_empty() || name.is_empty() || name.contains('/') {
            return Err(invalid());
        }
        Ok(Self {
            namespace: namespace.to_string(),
            name: name.to_string(),
        })
    }
}

/// The access key Secret to use for `provider`: the one its `credentialsRef`
/// names (in the Provider's namespace), else `default`. `None` selects the
/// token exchange.
#[must_use]
pub fn key_secret_ref(provider: &Provider, default: Option<&SecretRef>) -> Option<SecretRef> {
    if let Some(name) = provider.spec.connection.credentials_secret() {
        return Some(SecretRef {
            namespace: provider.namespace().unwrap_or_default(),
            name: name.to_string(),
        });
    }
    default.cloned()
}

/// The IAM user's key from the Secret `credentialsRef` names, and the
/// optional external ID (EXPERIMENTAL, ADR pending). Pure. No message
/// carries a value, only the key it was missing.
///
/// # Errors
/// [`Error::Invalid`] when `accessKeyId` or `secretAccessKey` is missing,
/// blank or not UTF-8.
pub fn access_key_from_secret(
    data: &BTreeMap<String, ByteString>,
) -> Result<(StaticSource, Option<String>)> {
    let text = |key: &str| {
        data.get(key)
            .and_then(|v| String::from_utf8(v.0.clone()).ok())
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };
    let required = |key: &'static str| {
        text(key).ok_or_else(|| Error::Invalid {
            what: "credentials Secret",
            detail: format!("has no usable {key}"),
        })
    };
    let source = StaticSource::new(banlieue_aws::sigv4::Credentials::new(
        required(SECRET_ACCESS_KEY_ID)?,
        required(SECRET_SECRET_ACCESS_KEY)?,
        None,
    ));
    Ok((source, text(SECRET_EXTERNAL_ID)))
}

/// The `AssumeRole` exchange `provider` declares, signed by `base` (the IAM
/// user's key): the region, the role, a session named after the `Provider`,
/// the 900 s session and the region's STS endpoint unless `stsEndpoint`
/// names a VPC endpoint of it (EXPERIMENTAL, ADR pending). Pure.
///
/// # Errors
/// As [`checked_ec2_connection`]; [`Error::Invalid`] when the session name
/// breaks STS's rules.
pub fn assume_role_config(
    provider: &Provider,
    base: Arc<dyn CredentialSource>,
    external_id: Option<String>,
) -> Result<AssumeRoleConfig> {
    let ec2 = checked_ec2_connection(&provider.spec.connection)?;
    let session = role_session_name(
        &provider.namespace().unwrap_or_default(),
        &provider.name_any(),
    )
    .map_err(|e| Error::Invalid {
        what: "Provider name",
        detail: e.to_string(),
    })?;
    let mut config = AssumeRoleConfig::new(&ec2.region, &ec2.role_arn, &session, base);
    config.external_id = external_id;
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
type ClientKey = (String, String, String, String, String, String);

/// The real factory: signed HTTPS to EC2 with a web identity session.
///
/// Clients are cached by connection, so the STS session each caches
/// (refreshed at ten minutes of fifteen) survives across reconciles instead
/// of being exchanged on every one. There is no Secret to rotate (ADR-0159):
/// a changed connection is a different key, and the kubelet-rotated token
/// file is read again on every exchange.
pub struct HttpClientFactory {
    token_file: PathBuf,
    /// Reads the access key Secret in key mode (EXPERIMENTAL, ADR pending).
    kube: Option<kube::Client>,
    /// The key Secret used for a Provider with no `credentialsRef` (dev flag).
    default_key_secret: Option<SecretRef>,
    clients: Mutex<BTreeMap<ClientKey, Arc<dyn Ec2Api>>>,
}

impl HttpClientFactory {
    /// A factory reading the ServiceAccount token from `token_file`.
    #[must_use]
    pub fn new(token_file: PathBuf) -> Self {
        Self {
            token_file,
            kube: None,
            default_key_secret: None,
            clients: Mutex::new(BTreeMap::new()),
        }
    }

    /// The same factory able to read a `Provider`'s access key Secret
    /// (EXPERIMENTAL, ADR pending). Without it, a `Provider` that names a
    /// `credentialsRef` is refused rather than served by the token exchange.
    #[must_use]
    pub fn with_kube_client(mut self, client: kube::Client) -> Self {
        self.kube = Some(client);
        self
    }

    /// Use `secret` as the access key for a `Provider` that has no
    /// `credentialsRef` (admission forbids one on an ec2 Provider). A
    /// development path outside the CRD; needs [`Self::with_kube_client`].
    #[must_use]
    pub fn with_default_key_secret(mut self, secret: SecretRef) -> Self {
        self.default_key_secret = Some(secret);
        self
    }

    /// A client for a `Provider` that names a `credentialsRef`: the IAM
    /// user's key signs one `AssumeRole`, and the role session signs EC2.
    /// The Secret's name and resource version are part of the cache key, so
    /// a rotated key builds a new client.
    async fn build_with_key(
        &self,
        provider: &Provider,
        secret_ref: &SecretRef,
    ) -> Result<Arc<dyn Ec2Api>> {
        let quotas_endpoint =
            checked_ec2_connection(&provider.spec.connection)?.service_quotas_endpoint_or_default();
        let name = secret_ref.name.as_str();
        let kube = self.kube.clone().ok_or_else(|| Error::Invalid {
            what: "Provider.spec.connection.credentialsRef",
            detail: "needs a Kubernetes client to read the Secret".to_string(),
        })?;
        let secret = Api::<Secret>::namespaced(kube, &secret_ref.namespace)
            .get(name)
            .await?;
        let identity = format!(
            "{name}@{}",
            secret.metadata.resource_version.clone().unwrap_or_default()
        );
        let (source, external_id) = access_key_from_secret(&secret.data.unwrap_or_default())?;
        let config = assume_role_config(provider, Arc::new(source), external_id)?;
        let endpoint = provider.spec.connection.endpoint.clone();
        let key = (
            format!("{endpoint} {quotas_endpoint}"),
            config.region.clone(),
            config.role_arn.clone(),
            config.sts_endpoint.clone().unwrap_or_default(),
            config.role_session_name.clone(),
            identity,
        );
        let mut clients = self
            .clients
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(client) = clients.get(&key) {
            return Ok(client.clone());
        }
        let region = config.region.clone();
        let source = Arc::new(AssumeRoleSource::new(config)?);
        let client: Arc<dyn Ec2Api> = Arc::new(
            Ec2Client::new(&region, source)?
                .with_endpoint(&endpoint)?
                .with_service_quotas_endpoint(&quotas_endpoint)?,
        );
        clients.insert(key, client.clone());
        Ok(client)
    }
}

#[async_trait]
impl Ec2ClientFactory for HttpClientFactory {
    async fn build(&self, provider: &Provider) -> Result<Arc<dyn Ec2Api>> {
        if let Some(secret_ref) = key_secret_ref(provider, self.default_key_secret.as_ref()) {
            return self.build_with_key(provider, &secret_ref).await;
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
            String::new(),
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
