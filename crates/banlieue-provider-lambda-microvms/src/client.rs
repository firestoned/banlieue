// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! The AWS-facing seam.
//!
//! [`LambdaMicrovmsClientFactory`] builds an `Arc<dyn LambdaMicrovmsApi>`
//! for a `Provider`, so tests inject [`banlieue_aws::FakeLambdaMicrovms`]
//! and run the whole reconcile path with no account, no TLS and no network,
//! the same pattern as the EC2 provider.
//!
//! There is no Secret (ADR-0159). The credential is the provider's projected
//! ServiceAccount token (audience `sts.amazonaws.com`), read from
//! [`DEFAULT_WEB_IDENTITY_TOKEN_FILE`] (or `AWS_WEB_IDENTITY_TOKEN_FILE`)
//! and exchanged at STS by `AssumeRoleWithWebIdentity` for the role the
//! `Provider` declares in `spec.connection.lambdaMicrovms`, as a
//! fifteen-minute session refreshed at ten minutes. The token and the
//! session stay in memory in `banlieue-aws`; nothing here logs or stores
//! them.
//!
//! Every host a token goes to is checked first: `connection.endpoint` must be
//! the region's Lambda endpoint (or a VPC endpoint of it), `stsEndpoint` the
//! region's STS and `serviceQuotasEndpoint` the region's Service Quotas,
//! the rules admission applies too
//! ([`banlieue_api::banlieue::LambdaMicrovmsConnection::validate`]).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use banlieue_api::banlieue::{LambdaMicrovmsConnection, Provider, ProviderConnection};
use banlieue_aws::sts::role_session_name;
use banlieue_aws::{LambdaMicrovmsApi, LambdaMicrovmsClient, WebIdentityConfig, WebIdentitySource};
use kube::ResourceExt;

use crate::error::{Error, Result};

/// Where the operator mounts the projected ServiceAccount token (audience
/// `sts.amazonaws.com`), when `AWS_WEB_IDENTITY_TOKEN_FILE` is unset: the
/// same path as the EC2 provider's.
pub const DEFAULT_WEB_IDENTITY_TOKEN_FILE: &str = "/var/run/secrets/aws/tokens/aws-identity-token";

/// What a `Provider`'s connection field is called in errors.
const CONNECTION_FIELD: &str = "Provider.spec.connection.lambdaMicrovms";

/// What a `Provider`'s `credentialsRef` is called in errors.
const CREDENTIALS_REF_FIELD: &str = "Provider.spec.connection.credentialsRef";

/// Builds Lambda MicroVMs clients.
#[async_trait]
pub trait LambdaMicrovmsClientFactory: Send + Sync {
    /// A client for `provider`'s account and region, acting as its role.
    ///
    /// # Errors
    /// [`Error::Invalid`] when `spec.connection.lambdaMicrovms` is missing
    /// or breaks a rule of [`checked_connection`]; [`Error::Aws`] when the
    /// client cannot be built.
    async fn build(&self, provider: &Provider) -> Result<Arc<dyn LambdaMicrovmsApi>>;
}

/// The `lambdaMicrovms` block of `connection`.
///
/// # Errors
/// [`Error::Invalid`] when it is not set: a `lambda-microvms` `Provider`
/// without it names no region, role or architecture.
pub fn lambda_connection(connection: &ProviderConnection) -> Result<&LambdaMicrovmsConnection> {
    connection
        .lambda_microvms
        .as_ref()
        .ok_or_else(|| Error::Invalid {
            what: CONNECTION_FIELD,
            detail: "is not set; a lambda-microvms Provider declares its region, the role to \
                     assume there and its architecture"
                .to_string(),
        })
}

/// The `lambdaMicrovms` block of `connection`, after the checks admission
/// applies (the endpoints pinned to the region, the roles in its partition
/// and account, the key, the idle policy, the extra tags and the publisher).
/// A `credentialsRef` is refused: this provider reads no Secret and
/// authenticates only by web identity (ADR-0159). Checked before any client
/// is built, so a bad connection is the `Provider`'s `ConnectionInvalid`
/// condition and no credential is sent.
///
/// # Errors
/// [`Error::Invalid`] naming the first rule broken.
pub fn checked_connection(connection: &ProviderConnection) -> Result<&LambdaMicrovmsConnection> {
    if connection.credentials_ref.is_some() {
        return Err(Error::Invalid {
            what: CREDENTIALS_REF_FIELD,
            detail: "is not used: the lambda-microvms provider reads no Secret and \
                     authenticates only by web identity (ADR-0159); remove it"
                .to_string(),
        });
    }
    let lmvm = lambda_connection(connection)?;
    lmvm.validate(&connection.endpoint)
        .map_err(|detail| Error::Invalid {
            what: CONNECTION_FIELD,
            detail,
        })?;
    Ok(lmvm)
}

/// The web identity exchange `provider` declares, with the token read from
/// `token_file`: the region, the role, a session named after the `Provider`
/// (`<namespace>.<name>`, so CloudTrail names who acted), and the region's
/// STS endpoint unless `stsEndpoint` names a VPC endpoint of it. Pure.
///
/// # Errors
/// As [`checked_connection`]; [`Error::Invalid`] when the session name
/// breaks STS's rules.
pub fn web_identity_config(provider: &Provider, token_file: PathBuf) -> Result<WebIdentityConfig> {
    let lmvm = checked_connection(&provider.spec.connection)?;
    let session = role_session_name(
        &provider.namespace().unwrap_or_default(),
        &provider.name_any(),
    )
    .map_err(|e| Error::Invalid {
        what: "Provider name",
        detail: e.to_string(),
    })?;
    let mut config = WebIdentityConfig::new(&lmvm.region, &lmvm.role_arn, &session, token_file);
    config.sts_endpoint = Some(lmvm.sts_endpoint_or_default());
    Ok(config)
}

/// Install the process-default rustls crypto provider, which reqwest's
/// `rustls-no-provider` needs before its first TLS use: banlieue's one
/// provider, aws-lc-rs with X25519MLKEM768 offered first (ADR-0170).
pub use banlieue_tls::install_default_crypto_provider;

/// What identifies one client: two `Provider`s with the same values share
/// one client and so one cached session. The first value is the Lambda and
/// the Service Quotas endpoints together.
type ClientKey = (String, String, String, String, String);

/// The real factory: signed HTTPS to Lambda MicroVMs with a web identity
/// session, cached by connection so the STS session survives across
/// reconciles.
pub struct HttpClientFactory {
    token_file: PathBuf,
    clients: Mutex<BTreeMap<ClientKey, Arc<dyn LambdaMicrovmsApi>>>,
}

impl HttpClientFactory {
    /// A factory reading the ServiceAccount token from `token_file`.
    #[must_use]
    pub fn new(token_file: PathBuf) -> Self {
        Self {
            token_file,
            clients: Mutex::new(BTreeMap::new()),
        }
    }
}

#[async_trait]
impl LambdaMicrovmsClientFactory for HttpClientFactory {
    async fn build(&self, provider: &Provider) -> Result<Arc<dyn LambdaMicrovmsApi>> {
        let config = web_identity_config(provider, self.token_file.clone())?;
        let quotas_endpoint =
            checked_connection(&provider.spec.connection)?.service_quotas_endpoint_or_default();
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
        // The endpoint was pinned to the region's Lambda (or a VPC endpoint
        // of it) by `checked_connection`.
        let client: Arc<dyn LambdaMicrovmsApi> = Arc::new(
            LambdaMicrovmsClient::new(&region, source)?
                .with_endpoint(&endpoint)?
                .with_service_quotas_endpoint(&quotas_endpoint)?,
        );
        clients.insert(key, client.clone());
        Ok(client)
    }
}

/// A factory that always returns the API it was given: for tests and for
/// running the reconcilers against `FakeLambdaMicrovms`. It still checks the
/// connection, as the real factory does.
#[derive(Clone)]
pub struct StaticClientFactory {
    api: Arc<dyn LambdaMicrovmsApi>,
}

impl StaticClientFactory {
    /// Wrap `api`.
    pub fn new(api: Arc<dyn LambdaMicrovmsApi>) -> Self {
        Self { api }
    }
}

#[async_trait]
impl LambdaMicrovmsClientFactory for StaticClientFactory {
    async fn build(&self, provider: &Provider) -> Result<Arc<dyn LambdaMicrovmsApi>> {
        checked_connection(&provider.spec.connection)?;
        Ok(self.api.clone())
    }
}

#[cfg(test)]
#[path = "client_tests.rs"]
mod client_tests;
