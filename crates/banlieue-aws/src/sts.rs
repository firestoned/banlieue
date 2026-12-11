// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! STS `AssumeRoleWithWebIdentity` and `AssumeRole`, as pure pieces (ADR-0159, ADR-0174
//! Decision 6).
//!
//! The provider's projected ServiceAccount token (audience
//! `sts.amazonaws.com`) is posted to the regional STS endpoint, unsigned:
//! the token is the credential. STS answers with a role session (an access
//! key, its secret and a session token) that lives
//! [`SESSION_DURATION`], STS's floor, so a copied session is good for at
//! most fifteen minutes. [`crate::auth::WebIdentitySource`] makes the call
//! and caches the session; this module builds the request body and reads
//! the answer.
//!
//! STS speaks the Query protocol, as EC2 does, with its own pinned
//! [`STS_API_VERSION`].

use std::fmt;
use std::time::Duration;

use jiff::Timestamp;
use serde::Deserialize;

use crate::client::validate_region;
use crate::error::{Error, Result};
use crate::query::QueryParams;
use crate::sigv4::Credentials;

/// STS's Query API version, pinned.
pub const STS_API_VERSION: &str = "2011-06-15";
/// `AssumeRoleWithWebIdentity`.
pub const ACTION_ASSUME_ROLE_WITH_WEB_IDENTITY: &str = "AssumeRoleWithWebIdentity";
/// `AssumeRole`: the call a long-lived access key makes (ADR-0185 Decision 2).
pub const ACTION_ASSUME_ROLE: &str = "AssumeRole";
/// The session length asked for: STS's floor, and the default (ADR-0174
/// Decision 6). Nothing shorter is accepted.
pub const SESSION_DURATION: Duration = Duration::from_secs(900);
/// STS's ceiling on `DurationSeconds` (a role's own maximum may be lower).
pub const MAX_SESSION_DURATION: Duration = Duration::from_secs(43_200);
/// STS's shortest `RoleSessionName`.
pub const MIN_ROLE_SESSION_NAME_LEN: usize = 2;
/// STS's longest `RoleSessionName`.
pub const MAX_ROLE_SESSION_NAME_LEN: usize = 64;
/// STS's shortest `ExternalId`.
pub const MIN_EXTERNAL_ID_LEN: usize = 2;
/// STS's longest `ExternalId`.
pub const MAX_EXTERNAL_ID_LEN: usize = 1224;
/// The longest inline session policy STS accepts as plain text (2048
/// characters; the packed-size limit is checked by STS itself).
pub const MAX_SESSION_POLICY_LEN: usize = 2048;

/// STS's shortest `WebIdentityToken`.
const MIN_WEB_IDENTITY_TOKEN_LEN: usize = 4;
/// STS's longest `WebIdentityToken`.
const MAX_WEB_IDENTITY_TOKEN_LEN: usize = 20_000;
/// STS's shortest `RoleArn`.
const MIN_ROLE_ARN_LEN: usize = 20;
/// STS's longest `RoleArn`.
const MAX_ROLE_ARN_LEN: usize = 2048;
/// What `[\w+=,.@-]` allows besides ASCII letters and digits.
const ROLE_SESSION_NAME_SYMBOLS: [char; 7] = ['_', '+', '=', ',', '.', '@', '-'];
/// What `[\w+=,.@:\/-]` allows in an `ExternalId` besides letters and digits.
const EXTERNAL_ID_SYMBOLS: [char; 9] = ['_', '+', '=', ',', '.', '@', ':', '/', '-'];
/// Joins a `Provider`'s namespace and name in its session name, as the
/// ownership tags join them.
const SESSION_NAME_SEPARATOR: char = '.';

const P_ROLE_ARN: &str = "RoleArn";
const P_ROLE_SESSION_NAME: &str = "RoleSessionName";
const P_WEB_IDENTITY_TOKEN: &str = "WebIdentityToken";
const P_DURATION_SECONDS: &str = "DurationSeconds";
const P_EXTERNAL_ID: &str = "ExternalId";
const P_POLICY: &str = "Policy";
const REDACTED: &str = "<redacted>";

/// The regional STS endpoint, `https://sts.<region>.amazonaws.com/`.
///
/// # Errors
/// [`Error::Invalid`] when `region` is not an AWS region name.
pub fn sts_endpoint(region: &str) -> Result<String> {
    validate_region(region)?;
    Ok(format!("https://sts.{region}.amazonaws.com/"))
}

/// Checks a `RoleSessionName` against STS's rules: 2 to 64 characters of
/// `[\w+=,.@-]` (ASCII letters, digits, `_`, `+`, `=`, `,`, `.`, `@`, `-`).
///
/// # Errors
/// [`Error::Invalid`] naming the rule broken.
pub fn validate_role_session_name(name: &str) -> Result<()> {
    let len = name.chars().count();
    if !(MIN_ROLE_SESSION_NAME_LEN..=MAX_ROLE_SESSION_NAME_LEN).contains(&len) {
        return Err(Error::Invalid(format!(
            "role session name {name:?} is {len} characters; STS takes \
             {MIN_ROLE_SESSION_NAME_LEN} to {MAX_ROLE_SESSION_NAME_LEN}"
        )));
    }
    let allowed = |c: char| c.is_ascii_alphanumeric() || ROLE_SESSION_NAME_SYMBOLS.contains(&c);
    if !name.chars().all(allowed) {
        return Err(Error::Invalid(format!(
            "role session name {name:?} holds a character outside [\\w+=,.@-]"
        )));
    }
    Ok(())
}

/// The session name for the `Provider` `provider_namespace/provider_name`:
/// `<namespace>.<name>`, so CloudTrail names the `Provider` that acted.
///
/// # Errors
/// [`Error::Invalid`] when the result breaks STS's rules
/// ([`validate_role_session_name`]), for example a name over 64
/// characters.
pub fn role_session_name(provider_namespace: &str, provider_name: &str) -> Result<String> {
    let name = format!("{provider_namespace}{SESSION_NAME_SEPARATOR}{provider_name}");
    validate_role_session_name(&name)?;
    Ok(name)
}

/// A session length STS and ADR-0174 accept.
fn check_duration(duration: Duration) -> Result<()> {
    if duration < SESSION_DURATION {
        return Err(Error::Invalid(format!(
            "session duration {}s is under STS's floor of {}s (ADR-0174 Decision 6)",
            duration.as_secs(),
            SESSION_DURATION.as_secs()
        )));
    }
    if duration > MAX_SESSION_DURATION {
        return Err(Error::Invalid(format!(
            "session duration {}s is over STS's ceiling of {}s",
            duration.as_secs(),
            MAX_SESSION_DURATION.as_secs()
        )));
    }
    Ok(())
}

/// An inline session policy STS would not refuse for its size: not blank and
/// at most [`MAX_SESSION_POLICY_LEN`] characters.
fn check_session_policy(policy: &str) -> Result<()> {
    let len = policy.chars().count();
    if policy.trim().is_empty() || len > MAX_SESSION_POLICY_LEN {
        return Err(Error::Invalid(format!(
            "session policy is {len} characters; STS takes 1 to {MAX_SESSION_POLICY_LEN}"
        )));
    }
    Ok(())
}

/// A role ARN within STS's length limits.
fn check_role_arn(role_arn: &str) -> Result<()> {
    let arn_len = role_arn.chars().count();
    if !(MIN_ROLE_ARN_LEN..=MAX_ROLE_ARN_LEN).contains(&arn_len) {
        return Err(Error::Invalid(format!(
            "role ARN is {arn_len} characters; STS takes {MIN_ROLE_ARN_LEN} to {MAX_ROLE_ARN_LEN}"
        )));
    }
    Ok(())
}

/// An `ExternalId` within STS's rules: 2 to 1224 characters of
/// `[\w+=,.@:/-]`. The message never quotes it.
fn check_external_id(external_id: &str) -> Result<()> {
    let len = external_id.chars().count();
    if !(MIN_EXTERNAL_ID_LEN..=MAX_EXTERNAL_ID_LEN).contains(&len) {
        return Err(Error::Invalid(format!(
            "external ID is {len} characters; STS takes {MIN_EXTERNAL_ID_LEN} to {MAX_EXTERNAL_ID_LEN}"
        )));
    }
    let allowed = |c: char| c.is_ascii_alphanumeric() || EXTERNAL_ID_SYMBOLS.contains(&c);
    if !external_id.chars().all(allowed) {
        return Err(Error::Invalid(
            "external ID holds a character outside [\\w+=,.@:/-]".to_string(),
        ));
    }
    Ok(())
}

/// One `AssumeRoleWithWebIdentity` call. `Debug` redacts the token.
#[derive(Clone, Copy)]
pub struct AssumeRoleWithWebIdentity<'a> {
    /// The role to assume.
    pub role_arn: &'a str,
    /// The session name ([`role_session_name`]).
    pub role_session_name: &'a str,
    /// The projected ServiceAccount token. Never logged.
    pub web_identity_token: &'a str,
    /// The session length; at least [`SESSION_DURATION`].
    pub duration: Duration,
}

impl fmt::Debug for AssumeRoleWithWebIdentity<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AssumeRoleWithWebIdentity")
            .field("role_session_name", &self.role_session_name)
            .field("web_identity_token", &REDACTED)
            .field("duration", &self.duration)
            .finish_non_exhaustive()
    }
}

impl AssumeRoleWithWebIdentity<'_> {
    /// Refuses a call STS or ADR-0174 would refuse.
    ///
    /// # Errors
    /// [`Error::Invalid`] for a duration under [`SESSION_DURATION`] or over
    /// [`MAX_SESSION_DURATION`], a role ARN or token outside STS's length
    /// limits, or a session name [`validate_role_session_name`] refuses.
    /// No message carries the token.
    pub fn validate(&self) -> Result<()> {
        check_duration(self.duration)?;
        check_role_arn(self.role_arn)?;
        let token_len = self.web_identity_token.len();
        if !(MIN_WEB_IDENTITY_TOKEN_LEN..=MAX_WEB_IDENTITY_TOKEN_LEN).contains(&token_len) {
            return Err(Error::Invalid(format!(
                "web identity token is {token_len} bytes; STS takes \
                 {MIN_WEB_IDENTITY_TOKEN_LEN} to {MAX_WEB_IDENTITY_TOKEN_LEN}"
            )));
        }
        validate_role_session_name(self.role_session_name)
    }

    /// The form body: `Action`, `Version`, `RoleArn`, `RoleSessionName`,
    /// `WebIdentityToken` and `DurationSeconds`, encoded as every Query
    /// body is ([`QueryParams::encode`]).
    ///
    /// # Errors
    /// As [`Self::validate`].
    pub fn form(&self) -> Result<String> {
        self.validate()?;
        let mut params =
            QueryParams::with_version(ACTION_ASSUME_ROLE_WITH_WEB_IDENTITY, STS_API_VERSION);
        params.extend([
            (P_ROLE_ARN.to_string(), self.role_arn.to_string()),
            (
                P_ROLE_SESSION_NAME.to_string(),
                self.role_session_name.to_string(),
            ),
            (
                P_WEB_IDENTITY_TOKEN.to_string(),
                self.web_identity_token.to_string(),
            ),
            (
                P_DURATION_SECONDS.to_string(),
                self.duration.as_secs().to_string(),
            ),
        ])?;
        Ok(params.encode())
    }
}

/// One `AssumeRole` call, signed by the caller's long-lived key
/// (ADR-0185 Decision 2). `Debug` redacts the external ID.
#[derive(Clone, Copy)]
pub struct AssumeRole<'a> {
    /// The role to assume.
    pub role_arn: &'a str,
    /// The session name ([`role_session_name`]).
    pub role_session_name: &'a str,
    /// The role's `sts:ExternalId` condition, if its trust policy has one.
    pub external_id: Option<&'a str>,
    /// The session length; at least [`SESSION_DURATION`].
    pub duration: Duration,
    /// An inline session policy (ADR-0192): the session may do only what
    /// both the role's policy and this one allow. `None` sends none.
    pub policy: Option<&'a str>,
}

impl fmt::Debug for AssumeRole<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AssumeRole")
            .field("role_session_name", &self.role_session_name)
            .field("external_id", &self.external_id.map(|_| REDACTED))
            .field("duration", &self.duration)
            .finish_non_exhaustive()
    }
}

impl AssumeRole<'_> {
    /// Refuses a call STS would refuse.
    ///
    /// # Errors
    /// [`Error::Invalid`] for a duration outside STS's range, a role ARN
    /// outside its length limits, a session name [`validate_role_session_name`]
    /// refuses, or an external ID outside its rules.
    pub fn validate(&self) -> Result<()> {
        check_duration(self.duration)?;
        check_role_arn(self.role_arn)?;
        validate_role_session_name(self.role_session_name)?;
        self.policy.map_or(Ok(()), check_session_policy)?;
        self.external_id.map_or(Ok(()), check_external_id)
    }

    /// The form body: `Action`, `Version`, `RoleArn`, `RoleSessionName`,
    /// `DurationSeconds` and, when set, `ExternalId` and `Policy`.
    ///
    /// # Errors
    /// As [`Self::validate`].
    pub fn form(&self) -> Result<String> {
        self.validate()?;
        let mut params = QueryParams::with_version(ACTION_ASSUME_ROLE, STS_API_VERSION);
        params.extend([
            (P_ROLE_ARN.to_string(), self.role_arn.to_string()),
            (
                P_ROLE_SESSION_NAME.to_string(),
                self.role_session_name.to_string(),
            ),
            (
                P_DURATION_SECONDS.to_string(),
                self.duration.as_secs().to_string(),
            ),
        ])?;
        if let Some(external_id) = self.external_id {
            params.extend([(P_EXTERNAL_ID.to_string(), external_id.to_string())])?;
        }
        if let Some(policy) = self.policy {
            params.extend([(P_POLICY.to_string(), policy.to_string())])?;
        }
        Ok(params.encode())
    }
}

/// A role session: the credentials to sign with, and when they expire.
#[derive(Clone, Debug)]
pub struct SessionCredentials {
    /// Access key, secret and session token; `Debug` redacts the last two.
    pub credentials: Credentials,
    /// When STS stops honouring them.
    pub expiration: Timestamp,
}

#[derive(Deserialize, Default)]
struct RawCredentials {
    #[serde(rename = "AccessKeyId", default)]
    access_key_id: Option<String>,
    #[serde(rename = "SecretAccessKey", default)]
    secret_access_key: Option<String>,
    #[serde(rename = "SessionToken", default)]
    session_token: Option<String>,
    #[serde(rename = "Expiration", default)]
    expiration: Option<String>,
}

#[derive(Deserialize)]
struct RawResult {
    #[serde(rename = "Credentials", default)]
    credentials: Option<RawCredentials>,
}

/// `<AssumeRoleWithWebIdentityResponse>` or `<AssumeRoleResponse>`; the
/// root's name is not read.
#[derive(Deserialize)]
struct RawResponse {
    #[serde(
        rename = "AssumeRoleWithWebIdentityResult",
        alias = "AssumeRoleResult",
        default
    )]
    result: Option<RawResult>,
}

/// Reads the session from a successful `AssumeRoleWithWebIdentity` or
/// `AssumeRole` response (`<Action>Result/Credentials`).
///
/// # Errors
/// [`Error::Decode`] for malformed XML, a missing or empty `AccessKeyId`,
/// `SecretAccessKey`, `SessionToken` or `Expiration`, or an `Expiration`
/// that is not RFC 3339. No message carries the secret or the token.
pub fn parse_assume_role_response(body: &str) -> Result<SessionCredentials> {
    // The parser's own message may quote the document: never pass it on.
    let raw: RawResponse = quick_xml::de::from_str(body)
        .map_err(|_| Error::Decode("STS response is not well-formed".to_string()))?;
    let credentials = raw
        .result
        .and_then(|r| r.credentials)
        .ok_or_else(|| missing("Credentials"))?;
    let access_key_id = required(credentials.access_key_id, "AccessKeyId")?;
    let secret_access_key = required(credentials.secret_access_key, "SecretAccessKey")?;
    let session_token = required(credentials.session_token, "SessionToken")?;
    let expiration_text = required(credentials.expiration, "Expiration")?;
    let expiration = expiration_text
        .parse::<Timestamp>()
        .map_err(|e| Error::Decode(format!("STS response: Expiration {expiration_text:?}: {e}")))?;
    Ok(SessionCredentials {
        credentials: Credentials::new(access_key_id, secret_access_key, Some(session_token)),
        expiration,
    })
}

fn required(value: Option<String>, element: &str) -> Result<String> {
    value
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .ok_or_else(|| missing(element))
}

fn missing(element: &str) -> Error {
    Error::Decode(format!("STS response: no {element} in the response"))
}

#[cfg(test)]
#[path = "sts_tests.rs"]
mod sts_tests;
