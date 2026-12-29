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
//! In both key modes the Secret is read again on every reconcile, and the
//! client is kept only while the key and the connection are unchanged, so a
//! rotated key (and a session assumed with the old one) is gone with the next
//! reconcile, and so is a key whose Secret cannot be read. The key lives in memory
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
use banlieue_api::aws;
use banlieue_api::banlieue::{Ec2Connection, Ec2Publisher, Provider, ProviderConnection};
use banlieue_aws::sigv4::Credentials;
use banlieue_aws::sts::{SessionCredentials, role_session_name, validate_role_session_name};
use banlieue_aws::{
    AssumeRoleConfig, AssumeRoleSource, CredentialSource, Ec2Api, Ec2Client, StaticSource,
    WebIdentityConfig, WebIdentitySource,
};
use k8s_openapi::api::core::v1::Secret;
use kube::{Api, ResourceExt};
use sha2::{Digest, Sha256};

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

    /// The short-lived session a publish or delete Job runs on, for a
    /// `Provider` that authenticates with a static access key (ADR-0192):
    /// one `sts:AssumeRole` of `publisher.roleArn`, signed by the key, with
    /// an inline session policy ([`publisher_session_policy`]). The key stays
    /// here; the Job receives only the session. `None` for a web identity
    /// `Provider`, whose Job exchanges its own projected token.
    ///
    /// # Errors
    /// [`Error::Invalid`] when the `Provider` has no `publisher` or its
    /// connection breaks a rule of [`checked_ec2_connection`]; [`Error::Kube`]
    /// when the Secret cannot be read; [`Error::Aws`] when STS refuses.
    async fn publish_session(&self, provider: &Provider) -> Result<Option<SessionCredentials>> {
        let _ = provider;
        Ok(None)
    }
}

/// Suffix of a publish session's name, after the runtime session's, so
/// CloudTrail tells a publish from the runtime role's own calls.
const PUBLISH_SESSION_SUFFIX: &str = "publish";

/// The inline session policy of a publish session (ADR-0192): the actions the
/// publish Job needs and nothing else, on the staging bucket, the VM Import
/// role and (when `publisher.kmsKeyId` is set) KMS. A session policy can only
/// narrow, so the role's own policy still bounds this from above; this bounds
/// a stolen session below it. No S3 read, no sharing, no wildcard action.
/// At most 2048 characters (STS's plain-text limit). Pure.
#[must_use]
pub fn publisher_session_policy(publisher: &Ec2Publisher, region: &str) -> String {
    let partition = aws::partition_of_region(region);
    let account = aws::account_of_role_arn(&publisher.role_arn).unwrap_or_default();
    let bucket = format!("arn:{partition}:s3:::{}", publisher.staging_bucket);
    let mut statements = vec![
        serde_json::json!({
            "Effect": "Allow",
            "Action": ["s3:PutObject", "s3:AbortMultipartUpload", "s3:DeleteObject",
                       "s3:ListMultipartUploadParts"],
            "Resource": format!("{bucket}/*"),
        }),
        serde_json::json!({
            "Effect": "Allow",
            "Action": "s3:ListBucketMultipartUploads",
            "Resource": bucket,
        }),
        serde_json::json!({
            "Effect": "Allow",
            "Action": ["ec2:ImportSnapshot", "ec2:DescribeImportSnapshotTasks",
                       "ec2:DescribeSnapshots", "ec2:DescribeImages", "ec2:CreateTags",
                       "ec2:RegisterImage", "ec2:DeregisterImage", "ec2:DeleteSnapshot"],
            "Resource": "*",
        }),
        serde_json::json!({
            "Effect": "Allow",
            "Action": "iam:PassRole",
            "Resource": format!(
                "arn:{partition}:iam::{account}:role/{}", publisher.vm_import_role_name
            ),
        }),
    ];
    if publisher.kms_key_id.is_some() {
        statements.push(serde_json::json!({
            "Effect": "Allow",
            "Action": ["kms:CreateGrant", "kms:Decrypt", "kms:DescribeKey",
                       "kms:GenerateDataKeyWithoutPlaintext", "kms:ReEncryptFrom",
                       "kms:ReEncryptTo"],
            "Resource": "*",
        }));
    }
    serde_json::json!({ "Version": "2012-10-17", "Statement": statements }).to_string()
}

/// The `AssumeRole` exchange that mints a publish session for `provider`
/// (`credentialsRef`, `roleArn` and `publisher`, ADR-0192): the publisher's
/// role, a session named `<runtime session>.publish`, the `Provider`'s
/// external ID, the publisher's session length (default one hour), the pinned
/// STS endpoint and [`publisher_session_policy`], signed by `base`. Pure: no
/// request is made.
///
/// # Errors
/// As [`checked_ec2_connection`]; [`Error::Invalid`] when the session name,
/// with its suffix, breaks STS's rules.
pub fn publish_session_config(
    provider: &Provider,
    publisher: &Ec2Publisher,
    base: Arc<dyn CredentialSource>,
) -> Result<AssumeRoleConfig> {
    let ec2 = checked_ec2_connection(&provider.spec.connection)?;
    let session = format!("{}.{PUBLISH_SESSION_SUFFIX}", session_name(provider, ec2)?);
    validate_role_session_name(&session).map_err(|e| Error::Invalid {
        what: CONNECTION_FIELD,
        detail: format!("the publish session name {session:?}: {e}"),
    })?;
    let mut config = AssumeRoleConfig::new(&ec2.region, &publisher.role_arn, &session, base);
    config.external_id.clone_from(&ec2.external_id);
    config.session_duration = publisher.session_duration();
    config.policy = Some(publisher_session_policy(publisher, &ec2.region));
    config.sts_endpoint = Some(ec2.sts_endpoint_or_default());
    Ok(config)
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
/// per call; [`HttpClientFactory`] keeps it while the key is unchanged.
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

/// A static key `Provider`'s client and what it was built from.
struct KeyClient {
    fingerprint: [u8; KEY_FINGERPRINT_LEN],
    connection: ProviderConnection,
    client: Arc<dyn Ec2Api>,
}

/// Bytes of a SHA-256 digest.
const KEY_FINGERPRINT_LEN: usize = 32;

/// The SHA-256 of an access key, to tell a rotated key from the same one
/// without another copy of the secret. Each part is hashed with its length,
/// so no two keys share an input.
fn key_fingerprint(credentials: &Credentials) -> [u8; KEY_FINGERPRINT_LEN] {
    let mut hash = Sha256::new();
    for part in [
        credentials.access_key_id.as_str(),
        credentials.secret_access_key.as_str(),
        credentials.session_token.as_deref().unwrap_or_default(),
    ] {
        hash.update(part.len().to_be_bytes());
        hash.update(part.as_bytes());
    }
    hash.finalize().into()
}

/// `<namespace>/<name>` of `provider`.
fn provider_id(provider: &Provider) -> String {
    format!(
        "{}/{}",
        provider.namespace().unwrap_or_default(),
        provider.name_any()
    )
}

/// The real factory: signed HTTPS to EC2 with a web identity session.
///
/// Clients are cached by connection, so the STS session each caches
/// (refreshed at ten minutes of fifteen) survives across reconciles instead
/// of being exchanged on every one. A web identity `Provider` has no Secret
/// to rotate (ADR-0159): a changed connection is a different key, and the
/// kubelet-rotated token file is read again on every exchange. A static key
/// `Provider` (ADR-0185) has its Secret read again on every build and keeps
/// one client while the key and the connection are the same, so a rotated
/// key is used by the next request and an unchanged one costs one STS
/// session per session length, not one per reconcile.
pub struct HttpClientFactory {
    token_file: PathBuf,
    kube: kube::Client,
    clients: Mutex<BTreeMap<ClientKey, Arc<dyn Ec2Api>>>,
    /// The one key client of each static key `Provider`, by [`provider_id`].
    key_clients: Mutex<BTreeMap<String, KeyClient>>,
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
            key_clients: Mutex::new(BTreeMap::new()),
        }
    }
}

impl HttpClientFactory {
    /// The client for `provider` over `credentials`, the key just read from
    /// its Secret: the one it already has while neither the key nor the
    /// connection has changed, so an assumed session lasts its length rather
    /// than one reconcile; otherwise a new one in its place.
    ///
    /// # Errors
    /// As [`static_client`].
    fn key_client(&self, provider: &Provider, credentials: Credentials) -> Result<Arc<dyn Ec2Api>> {
        let fingerprint = key_fingerprint(&credentials);
        let connection = &provider.spec.connection;
        let mut clients = self
            .key_clients
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let id = provider_id(provider);
        if let Some(held) = clients.get(&id)
            && held.fingerprint == fingerprint
            && held.connection == *connection
        {
            return Ok(held.client.clone());
        }
        // Dropped first, so a refused connection leaves no old session.
        clients.remove(&id);
        let client = static_client(provider, credentials)?;
        clients.insert(
            id,
            KeyClient {
                fingerprint,
                connection: connection.clone(),
                client: client.clone(),
            },
        );
        Ok(client)
    }

    /// Forget `provider`'s key client, and with it the key and the session.
    fn drop_key_client(&self, provider: &Provider) {
        self.key_clients
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&provider_id(provider));
    }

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
            let credentials = self
                .read_credentials(provider)
                .await
                .inspect_err(|_| self.drop_key_client(provider))?;
            return self.key_client(provider, credentials);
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

    async fn publish_session(&self, provider: &Provider) -> Result<Option<SessionCredentials>> {
        if !is_static_key(&provider.spec.connection) {
            return Ok(None);
        }
        let ec2 = checked_ec2_connection(&provider.spec.connection)?;
        let Some(publisher) = ec2.publisher.as_ref() else {
            return Err(Error::Invalid {
                what: CONNECTION_FIELD,
                detail: "has no publisher to mint a publish session for".to_string(),
            });
        };
        let credentials = self.read_credentials(provider).await?;
        let base: Arc<dyn CredentialSource> = Arc::new(StaticSource::new(credentials));
        let config = publish_session_config(provider, publisher, base)?;
        let session = AssumeRoleSource::new(config)?.assume().await?;
        Ok(Some(session))
    }
}

/// A factory that always returns the API it was given: for tests and for
/// running the reconcilers against `FakeEc2`. It still checks the
/// connection, as the real factory does.
#[derive(Clone)]
pub struct StaticClientFactory {
    api: Arc<dyn Ec2Api>,
    session: Option<SessionCredentials>,
}

impl StaticClientFactory {
    /// Wrap `api`.
    pub fn new(api: Arc<dyn Ec2Api>) -> Self {
        Self { api, session: None }
    }

    /// The session a static key `Provider`'s publish Job is handed.
    #[must_use]
    pub fn with_publish_session(mut self, session: SessionCredentials) -> Self {
        self.session = Some(session);
        self
    }
}

#[async_trait]
impl Ec2ClientFactory for StaticClientFactory {
    async fn build(&self, provider: &Provider) -> Result<Arc<dyn Ec2Api>> {
        checked_ec2_connection(&provider.spec.connection)?;
        Ok(self.api.clone())
    }

    async fn publish_session(&self, provider: &Provider) -> Result<Option<SessionCredentials>> {
        checked_ec2_connection(&provider.spec.connection)?;
        if !is_static_key(&provider.spec.connection) {
            return Ok(None);
        }
        Ok(self.session.clone())
    }
}

#[cfg(test)]
#[path = "client_tests.rs"]
mod client_tests;
