// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! The Lambda MicroVMs wire protocol: REST-JSON requests and responses
//! (ADR-0168, ADR-0169 Decisions 3, 5 and 7, roadmap 25 phase B).
//!
//! Lambda MicroVMs is a REST-JSON service under API version `2025-09-09`
//! at the regional Lambda endpoint, `https://lambda.<region>.amazonaws.com`,
//! signed with SigV4 under the name [`LAMBDA_SERVICE`]. Every MicroVM and
//! image path starts `/2025-09-09/`; tags use Lambda's older
//! `/2017-03-31/tags/{ARN}` paths. A request with input carries a JSON body
//! and `Content-Type: application/json`; one without (a get, a list, a
//! suspend, a delete) has an empty body and no content type. Errors carry
//! their type in the `x-amzn-errortype` header and a JSON body with
//! `message`; throttling may carry `Retry-After` (the model's
//! `retryAfterSeconds`). Timestamps are epoch seconds, as numbers.
//!
//! This module holds the pure half: each operation's request
//! ([`RestRequest`]), checked before anything is sent, and each response
//! read into typed values. [`crate::lambda_client::LambdaMicrovmsClient`]
//! sends them; [`crate::fake_lambda_microvms::FakeLambdaMicrovms`] answers
//! them in memory.
//!
//! What was measured in roadmap 25 phase 0 and holds here: an image is
//! named by its **ARN** (the service refuses a bare name with
//! `ValidationException: Invalid ARN format`), a MicroVM ID is
//! `microvm-<uuid>`, the run hook payload is at most 4,096 characters, a
//! MicroVM lives 1 to 28,800 seconds, and a MicroVM cannot be tagged.
//!
//! `CreateMicrovmAuthToken` and `CreateMicrovmShellAuthToken` are not
//! here: banlieue never mints a token into a MicroVM (ADR-0168 Decision 3,
//! ADR-0169 Decision 7).

use std::collections::BTreeMap;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::client::validate_region;
use crate::error::{AwsFault, Error, Result, classify};
use crate::tags::validate_tags;

/// Lambda's SigV4 signing name, which Lambda MicroVMs shares.
pub const LAMBDA_SERVICE: &str = "lambda";
/// The Lambda MicroVMs API version every MicroVM and image path starts
/// with.
pub const API_VERSION: &str = "2025-09-09";
/// A REST-JSON body's content type.
pub const REST_JSON_CONTENT_TYPE: &str = "application/json";
/// The response header naming a REST-JSON error's type.
pub const ERROR_TYPE_HEADER: &str = "x-amzn-errortype";
/// The response header carrying the request ID.
pub const REQUEST_ID_HEADER: &str = "x-amzn-requestid";
/// The response header carrying `retryAfterSeconds` on a throttled or
/// failed answer.
pub const RETRY_AFTER_HEADER: &str = "retry-after";

/// The longest run hook payload, in characters (model and measured: 4,096
/// accepted, 5,000 refused).
pub const MAX_RUN_HOOK_PAYLOAD_CHARS: usize = 4096;
/// The shortest `maximumDurationInSeconds`.
pub const MIN_MAXIMUM_DURATION_SECONDS: u32 = 1;
/// The longest `maximumDurationInSeconds`: eight hours, not adjustable.
pub const MAX_MAXIMUM_DURATION_SECONDS: u32 = 28_800;
/// The shortest `idlePolicy.maxIdleDurationSeconds`.
pub const MIN_MAX_IDLE_DURATION_SECONDS: u32 = 60;
/// The longest `clientToken`, in characters.
pub const MAX_CLIENT_TOKEN_LEN: usize = 128;
/// The longest identifier in a path (a MicroVM ID, an image ARN).
pub const MAX_IDENTIFIER_LEN: usize = 256;
/// The most network connectors of each direction on one MicroVM.
pub const MAX_NETWORK_CONNECTORS: usize = 10;
/// The longest image name, in characters.
pub const MAX_IMAGE_NAME_LEN: usize = 64;
/// The longest code artifact URI.
pub const MAX_CODE_ARTIFACT_URI_LEN: usize = 2048;
/// The most environment variables on an image.
pub const MAX_ENVIRONMENT_VARIABLES: usize = 100;
/// The longest environment variable name.
pub const MAX_ENVIRONMENT_KEY_LEN: usize = 256;
/// The longest environment variable value.
pub const MAX_ENVIRONMENT_VALUE_LEN: usize = 4096;
/// The longest a runtime hook (`run`, `resume`, `suspend`, `terminate`)
/// may take, in seconds.
pub const MAX_RUNTIME_HOOK_TIMEOUT_SECONDS: u32 = 60;
/// The longest a build hook (`ready`, `validate`) may take, in seconds.
pub const MAX_BUILD_HOOK_TIMEOUT_SECONDS: u32 = 3600;
/// The largest page a list asks for.
pub const MAX_PAGE_RESULTS: u32 = 50;

const MICROVMS_PATH: &str = "/2025-09-09/microvms";
const IMAGES_PATH: &str = "/2025-09-09/microvm-images";
const MANAGED_IMAGES_PATH: &str = "/2025-09-09/managed-microvm-images";
const TAGS_PATH: &str = "/2017-03-31/tags";
const VERSIONS_SEGMENT: &str = "versions";
const SUSPEND_SEGMENT: &str = "suspend";
const RESUME_SEGMENT: &str = "resume";

const GET: &str = "GET";
const POST: &str = "POST";
const PUT: &str = "PUT";
const DELETE: &str = "DELETE";

const Q_MAX_RESULTS: &str = "maxResults";
const Q_NEXT_TOKEN: &str = "nextToken";
const Q_IMAGE_IDENTIFIER: &str = "imageIdentifier";
const Q_IMAGE_VERSION: &str = "imageVersion";
const Q_NAME_FILTER: &str = "nameFilter";
const Q_TAG_KEYS: &str = "tagKeys";

/// `arn:<partition>:lambda:<region>:<account>:microvm-image:<name>`.
const ARN_PREFIX: &str = "arn";
const ARN_SEPARATOR: char = ':';
const ARN_PARTS: usize = 7;
const ARN_SERVICE_INDEX: usize = 2;
const ARN_REGION_INDEX: usize = 3;
const ARN_ACCOUNT_INDEX: usize = 4;
const ARN_RESOURCE_TYPE_INDEX: usize = 5;
const ARN_RESOURCE_INDEX: usize = 6;
const IMAGE_RESOURCE_TYPE: &str = "microvm-image";
/// AWS-managed base images are owned by this account name.
const AWS_OWNED_ACCOUNT: &str = "aws";
const ACCOUNT_ID_DIGITS: usize = 12;
const S3_URI_SCHEME: &str = "s3://";
/// An error type may end with `:<url>` or start with `<namespace>#`.
const ERROR_TYPE_URL_SEPARATOR: char = ':';
const ERROR_TYPE_NAMESPACE_SEPARATOR: char = '#';
const MILLIS_PER_SECOND: f64 = 1000.0;

/// The regional Lambda endpoint Lambda MicroVMs answers on,
/// `https://lambda.<region>.amazonaws.com/` (`.com.cn` in China).
///
/// # Errors
/// [`Error::Invalid`] when `region` is not an AWS region name.
pub fn lambda_endpoint(region: &str) -> Result<String> {
    validate_region(region)?;
    let suffix = if region.starts_with("cn-") {
        "amazonaws.com.cn"
    } else {
        "amazonaws.com"
    };
    Ok(format!("https://{LAMBDA_SERVICE}.{region}.{suffix}/"))
}

macro_rules! wire_enum {
    (
        $(#[$meta:meta])*
        $name:ident { $($(#[$vmeta:meta])* $variant:ident => $wire:literal),+ $(,)? }
    ) => {
        $(#[$meta])*
        #[derive(Clone, Debug, PartialEq, Eq, Hash)]
        pub enum $name {
            $($(#[$vmeta])* $variant,)+
            /// A value this client does not know, kept as the service sent it.
            Other(String),
        }

        impl $name {
            /// The value as the service writes it.
            #[must_use]
            pub fn as_str(&self) -> &str {
                match self {
                    $(Self::$variant => $wire,)+
                    Self::Other(other) => other,
                }
            }

            /// Reads the service's value; one this client does not know is
            /// kept as `Other`.
            #[must_use]
            pub fn from_wire(value: &str) -> Self {
                match value {
                    $($wire => Self::$variant,)+
                    other => Self::Other(other.to_string()),
                }
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl Serialize for $name {
            fn serialize<S: serde::Serializer>(
                &self,
                serializer: S,
            ) -> std::result::Result<S::Ok, S::Error> {
                serializer.serialize_str(self.as_str())
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(
                deserializer: D,
            ) -> std::result::Result<Self, D::Error> {
                let value = String::deserialize(deserializer)?;
                Ok(Self::from_wire(&value))
            }
        }
    };
}

wire_enum! {
    /// A MicroVM's state (`MicrovmState`).
    MicrovmState {
        /// Restoring the snapshot and running the `/run` hook.
        Pending => "PENDING",
        /// `/run` answered 200: ready (ADR-0168 Decision 4).
        Running => "RUNNING",
        /// Running the `/suspend` hook and checkpointing.
        Suspending => "SUSPENDING",
        /// Memory and disk checkpointed; no compute is billed.
        Suspended => "SUSPENDED",
        /// Running the `/terminate` hook.
        Terminating => "TERMINATING",
        /// Gone for good; it cannot restart.
        Terminated => "TERMINATED",
    }
}

impl MicrovmState {
    /// True for `TERMINATING` and `TERMINATED`: the MicroVM is ending or
    /// over, and holds no quota a new one could use.
    #[must_use]
    pub fn is_ending(&self) -> bool {
        matches!(self, Self::Terminating | Self::Terminated)
    }
}

wire_enum! {
    /// A MicroVM image's state (`MicrovmImageState`).
    MicrovmImageState {
        /// The first version is building.
        Creating => "CREATING",
        /// The first version built.
        Created => "CREATED",
        /// The first version failed to build.
        CreateFailed => "CREATE_FAILED",
        /// A new version is building.
        Updating => "UPDATING",
        /// The newest version built.
        Updated => "UPDATED",
        /// The newest version failed to build.
        UpdateFailed => "UPDATE_FAILED",
        /// Being deleted.
        Deleting => "DELETING",
        /// The delete failed.
        DeleteFailed => "DELETE_FAILED",
        /// Deleted.
        Deleted => "DELETED",
    }
}

wire_enum! {
    /// One image version's build state (`MicrovmImageVersionState`).
    MicrovmImageVersionState {
        /// Queued.
        Pending => "PENDING",
        /// Building.
        InProgress => "IN_PROGRESS",
        /// Built: MicroVMs can run it (when `ACTIVE`).
        Successful => "SUCCESSFUL",
        /// The build failed; `stateReason` says why.
        Failed => "FAILED",
        /// Being deleted.
        Deleting => "DELETING",
        /// Deleted.
        Deleted => "DELETED",
        /// The delete failed.
        DeleteFailed => "DELETE_FAILED",
    }
}

wire_enum! {
    /// Whether an image version may run (`MicrovmImageVersionStatus`).
    MicrovmImageVersionStatus {
        /// May run; new versions start active.
        Active => "ACTIVE",
        /// May not run.
        Inactive => "INACTIVE",
    }
}

wire_enum! {
    /// An AWS-managed base image version's status
    /// (`ManagedMicrovmImageVersionStatus`).
    ManagedImageVersionStatus {
        /// Current.
        Available => "AVAILABLE",
        /// Still builds and runs, on a schedule to expire.
        Deprecated => "DEPRECATED",
        /// Withdrawn at once.
        Recalled => "RECALLED",
    }
}

wire_enum! {
    /// A CPU architecture (`Architecture`).
    Architecture {
        /// Graviton (the default).
        Arm64 => "ARM_64",
        /// Intel, from managed base image version 3.
        X86_64 => "X86_64",
    }
}

wire_enum! {
    /// Whether a hook is called (`HookState`).
    HookState {
        /// Called.
        Enabled => "ENABLED",
        /// Not called.
        Disabled => "DISABLED",
    }
}

/// One operation's HTTP request, before signing: the path and query are
/// unencoded (the signer encodes them), the body is JSON or absent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RestRequest {
    /// The operation's name, for messages (`RunMicrovm`).
    pub operation: &'static str,
    /// `GET`, `POST`, `PUT` or `DELETE`.
    pub method: &'static str,
    /// The unencoded path (`/2025-09-09/microvms/microvm-...`).
    pub path: String,
    /// Unencoded query parameters; a key may repeat.
    pub query: Vec<(String, String)>,
    /// The JSON body, sent with [`REST_JSON_CONTENT_TYPE`]; `None` for an
    /// operation without input.
    pub body: Option<String>,
}

impl RestRequest {
    fn new(operation: &'static str, method: &'static str, path: String) -> Self {
        Self {
            operation,
            method,
            path,
            query: Vec::new(),
            body: None,
        }
    }

    fn with_query(mut self, key: &str, value: Option<&str>) -> Self {
        if let Some(value) = value {
            self.query.push((key.to_string(), value.to_string()));
        }
        self
    }

    fn with_body(mut self, body: &impl Serialize) -> Result<Self> {
        let json = serde_json::to_string(body)
            .map_err(|e| Error::Invalid(format!("{}: {e}", self.operation)))?;
        self.body = Some(json);
        Ok(self)
    }

    fn paged(self, next_token: Option<&str>) -> Self {
        self.with_query(Q_MAX_RESULTS, Some(&MAX_PAGE_RESULTS.to_string()))
            .with_query(Q_NEXT_TOKEN, next_token)
    }
}

// ----- checks ---------------------------------------------------------------

fn invalid(what: &str, why: &str) -> Error {
    Error::Invalid(format!("{what} {why}"))
}

/// Refuses anything that could change the path it is placed in: empty,
/// too long, `.` or `..`, or a character other than letters, digits and
/// `- _ . :`.
fn check_label(what: &str, value: &str) -> Result<()> {
    if value.is_empty() || value.len() > MAX_IDENTIFIER_LEN {
        return Err(invalid(
            what,
            &format!("must be 1 to {MAX_IDENTIFIER_LEN} characters"),
        ));
    }
    if value == "." || value == ".." {
        return Err(invalid(what, "must not be a dot segment"));
    }
    if let Some(c) = value
        .chars()
        .find(|c| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':')))
    {
        return Err(invalid(what, &format!("{value:?} contains {c:?}")));
    }
    Ok(())
}

/// Whether `name` is an image name: 1 to [`MAX_IMAGE_NAME_LEN`] of
/// `[a-zA-Z0-9-_]`.
#[must_use]
pub fn is_image_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_IMAGE_NAME_LEN
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Checks `arn` is a MicroVM image ARN,
/// `arn:<partition>:lambda:<region>:<account or aws>:microvm-image:<name>`.
/// The service refuses a bare name (measured), so the client does too.
///
/// # Errors
/// [`Error::Invalid`] naming what is wrong.
pub fn check_image_arn(arn: &str) -> Result<()> {
    let refuse = |why: &str| invalid(&format!("image identifier {arn:?}"), why);
    if arn.len() > MAX_IDENTIFIER_LEN {
        return Err(refuse("is too long"));
    }
    let parts: Vec<&str> = arn.split(ARN_SEPARATOR).collect();
    if parts.len() != ARN_PARTS || parts[0] != ARN_PREFIX {
        return Err(refuse("is not a MicroVM image ARN"));
    }
    if parts[1].is_empty() || parts[ARN_SERVICE_INDEX] != LAMBDA_SERVICE {
        return Err(refuse("is not a Lambda ARN"));
    }
    validate_region(parts[ARN_REGION_INDEX]).map_err(|_| refuse("names no region"))?;
    let account = parts[ARN_ACCOUNT_INDEX];
    let account_ok = account == AWS_OWNED_ACCOUNT
        || (account.len() == ACCOUNT_ID_DIGITS && account.bytes().all(|b| b.is_ascii_digit()));
    if !account_ok {
        return Err(refuse("names no account"));
    }
    if parts[ARN_RESOURCE_TYPE_INDEX] != IMAGE_RESOURCE_TYPE {
        return Err(refuse("is not a microvm-image"));
    }
    if !is_image_name(parts[ARN_RESOURCE_INDEX]) {
        return Err(refuse("has no valid image name"));
    }
    Ok(())
}

/// The image name an image ARN ends with.
#[must_use]
pub fn image_name_of(arn: &str) -> Option<&str> {
    check_image_arn(arn).ok()?;
    arn.rsplit(ARN_SEPARATOR).next()
}

fn check_microvm_id(id: &str) -> Result<()> {
    check_label("MicroVM ID", id)
}

fn check_version(version: &str) -> Result<()> {
    check_label("image version", version)
}

fn check_optional_text(what: &str, value: Option<&String>) -> Result<()> {
    match value {
        Some(v) if v.trim().is_empty() => Err(invalid(what, "must not be empty when set")),
        _ => Ok(()),
    }
}

fn check_connectors(what: &str, connectors: &[String]) -> Result<()> {
    if connectors.len() > MAX_NETWORK_CONNECTORS {
        return Err(invalid(
            what,
            &format!("holds more than {MAX_NETWORK_CONNECTORS}"),
        ));
    }
    if connectors.iter().any(|c| c.trim().is_empty()) {
        return Err(invalid(what, "holds an empty ARN"));
    }
    Ok(())
}

fn check_client_token(token: &str) -> Result<()> {
    if token.is_empty() || token.chars().count() > MAX_CLIENT_TOKEN_LEN {
        return Err(invalid(
            "clientToken",
            &format!("must be 1 to {MAX_CLIENT_TOKEN_LEN} characters"),
        ));
    }
    if !token.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(invalid("clientToken", "must be printable ASCII"));
    }
    Ok(())
}

// ----- MicroVMs ---------------------------------------------------------------

/// What a MicroVM does when nobody talks to it (`IdlePolicy`). All three
/// fields are required when the policy is present.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IdlePolicy {
    /// Seconds without inbound traffic before it suspends; at least
    /// [`MIN_MAX_IDLE_DURATION_SECONDS`].
    pub max_idle_duration_seconds: u32,
    /// Seconds suspended before it is terminated.
    pub suspended_duration_seconds: u32,
    /// Whether traffic to its endpoint resumes it.
    pub auto_resume_enabled: bool,
}

/// `RunMicrovm`'s input, as banlieue sends it: a client token and a
/// maximum duration on every launch (ADR-0168 Decision 5).
#[derive(Clone, Default, PartialEq, Eq)]
pub struct RunMicrovmRequest {
    /// The image's ARN.
    pub image_arn: String,
    /// The image version; absent runs the latest active one.
    pub image_version: Option<String>,
    /// The idempotency token: a retry with the same token and parameters
    /// is the same MicroVM.
    pub client_token: String,
    /// Delivered to the `/run` hook; at most
    /// [`MAX_RUN_HOOK_PAYLOAD_CHARS`] characters. Sensitive: never logged.
    pub run_hook_payload: Option<String>,
    /// Seconds the MicroVM may live, suspended time included.
    pub maximum_duration_seconds: u32,
    /// The idle policy; absent, it never suspends on its own.
    pub idle_policy: Option<IdlePolicy>,
    /// The role passed to the guest; absent, the guest holds no AWS
    /// credentials.
    pub execution_role_arn: Option<String>,
    /// A customer-managed key for the payload and snapshots.
    pub kms_key_identifier: Option<String>,
    /// Ingress network connector ARNs.
    pub ingress_network_connectors: Vec<String>,
    /// Egress network connector ARNs.
    pub egress_network_connectors: Vec<String>,
}

impl std::fmt::Debug for RunMicrovmRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunMicrovmRequest")
            .field("image_arn", &self.image_arn)
            .field("image_version", &self.image_version)
            .field("client_token", &self.client_token)
            .field(
                "run_hook_payload_chars",
                &self.run_hook_payload.as_ref().map(|p| p.chars().count()),
            )
            .field("maximum_duration_seconds", &self.maximum_duration_seconds)
            .field("idle_policy", &self.idle_policy)
            .field("execution_role_arn", &self.execution_role_arn)
            .field("kms_key_identifier", &self.kms_key_identifier)
            .field(
                "ingress_network_connectors",
                &self.ingress_network_connectors,
            )
            .field("egress_network_connectors", &self.egress_network_connectors)
            .finish()
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RunMicrovmBody<'a> {
    image_identifier: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    image_version: Option<&'a str>,
    client_token: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    run_hook_payload: Option<&'a str>,
    maximum_duration_in_seconds: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    idle_policy: Option<&'a IdlePolicy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    execution_role_arn: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    kms_key_identifier: Option<&'a str>,
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    ingress_network_connectors: &'a [String],
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    egress_network_connectors: &'a [String],
}

impl RunMicrovmRequest {
    /// Checks every rule the service enforces that can be checked here.
    ///
    /// # Errors
    /// [`Error::Invalid`] naming the first rule broken: an image that is
    /// not an ARN, a bad version or token, a payload over
    /// [`MAX_RUN_HOOK_PAYLOAD_CHARS`] characters, a duration outside
    /// [`MIN_MAXIMUM_DURATION_SECONDS`] to [`MAX_MAXIMUM_DURATION_SECONDS`],
    /// an idle timeout under [`MIN_MAX_IDLE_DURATION_SECONDS`], more than
    /// [`MAX_NETWORK_CONNECTORS`] connectors, or an empty optional field.
    pub fn validate(&self) -> Result<()> {
        check_image_arn(&self.image_arn)?;
        if let Some(version) = &self.image_version {
            check_version(version)?;
        }
        check_client_token(&self.client_token)?;
        if let Some(payload) = &self.run_hook_payload {
            let chars = payload.chars().count();
            if chars > MAX_RUN_HOOK_PAYLOAD_CHARS {
                return Err(invalid(
                    "runHookPayload",
                    &format!("has {chars} characters; at most {MAX_RUN_HOOK_PAYLOAD_CHARS}"),
                ));
            }
        }
        if !(MIN_MAXIMUM_DURATION_SECONDS..=MAX_MAXIMUM_DURATION_SECONDS)
            .contains(&self.maximum_duration_seconds)
        {
            return Err(invalid(
                "maximumDurationInSeconds",
                &format!(
                    "{} is outside {MIN_MAXIMUM_DURATION_SECONDS} to {MAX_MAXIMUM_DURATION_SECONDS}",
                    self.maximum_duration_seconds
                ),
            ));
        }
        if let Some(policy) = &self.idle_policy
            && policy.max_idle_duration_seconds < MIN_MAX_IDLE_DURATION_SECONDS
        {
            return Err(invalid(
                "idlePolicy.maxIdleDurationSeconds",
                &format!("must be at least {MIN_MAX_IDLE_DURATION_SECONDS}"),
            ));
        }
        check_optional_text("executionRoleArn", self.execution_role_arn.as_ref())?;
        check_optional_text("kmsKeyIdentifier", self.kms_key_identifier.as_ref())?;
        check_connectors("ingressNetworkConnectors", &self.ingress_network_connectors)?;
        check_connectors("egressNetworkConnectors", &self.egress_network_connectors)
    }

    /// The JSON body `RunMicrovm` sends, unchecked: [`run_microvm`] checks
    /// first. The fake uses it to compare a reused token's parameters.
    ///
    /// # Errors
    /// [`Error::Invalid`] if it cannot be serialized.
    pub fn body(&self) -> Result<String> {
        serde_json::to_string(&self.wire()).map_err(|e| Error::Invalid(format!("RunMicrovm: {e}")))
    }

    fn wire(&self) -> RunMicrovmBody<'_> {
        RunMicrovmBody {
            image_identifier: &self.image_arn,
            image_version: self.image_version.as_deref(),
            client_token: &self.client_token,
            run_hook_payload: self.run_hook_payload.as_deref(),
            maximum_duration_in_seconds: self.maximum_duration_seconds,
            idle_policy: self.idle_policy.as_ref(),
            execution_role_arn: self.execution_role_arn.as_deref(),
            kms_key_identifier: self.kms_key_identifier.as_deref(),
            ingress_network_connectors: &self.ingress_network_connectors,
            egress_network_connectors: &self.egress_network_connectors,
        }
    }
}

/// `RunMicrovm`: `POST /2025-09-09/microvms`.
///
/// # Errors
/// [`Error::Invalid`] per [`RunMicrovmRequest::validate`], before anything
/// is sent.
pub fn run_microvm(request: &RunMicrovmRequest) -> Result<RestRequest> {
    request.validate()?;
    RestRequest::new("RunMicrovm", POST, MICROVMS_PATH.to_string()).with_body(&request.wire())
}

/// `GetMicrovm`: `GET /2025-09-09/microvms/{microvmIdentifier}`.
///
/// # Errors
/// [`Error::Invalid`] for an ID that could not sit in a path.
pub fn get_microvm(microvm_id: &str) -> Result<RestRequest> {
    check_microvm_id(microvm_id)?;
    Ok(RestRequest::new(
        "GetMicrovm",
        GET,
        format!("{MICROVMS_PATH}/{microvm_id}"),
    ))
}

/// `SuspendMicrovm`: `POST /2025-09-09/microvms/{microvmIdentifier}/suspend`,
/// no body.
///
/// # Errors
/// As [`get_microvm`].
pub fn suspend_microvm(microvm_id: &str) -> Result<RestRequest> {
    check_microvm_id(microvm_id)?;
    Ok(RestRequest::new(
        "SuspendMicrovm",
        POST,
        format!("{MICROVMS_PATH}/{microvm_id}/{SUSPEND_SEGMENT}"),
    ))
}

/// `ResumeMicrovm`: `POST /2025-09-09/microvms/{microvmIdentifier}/resume`,
/// no body.
///
/// # Errors
/// As [`get_microvm`].
pub fn resume_microvm(microvm_id: &str) -> Result<RestRequest> {
    check_microvm_id(microvm_id)?;
    Ok(RestRequest::new(
        "ResumeMicrovm",
        POST,
        format!("{MICROVMS_PATH}/{microvm_id}/{RESUME_SEGMENT}"),
    ))
}

/// `TerminateMicrovm`: `DELETE /2025-09-09/microvms/{microvmIdentifier}`.
///
/// # Errors
/// As [`get_microvm`].
pub fn terminate_microvm(microvm_id: &str) -> Result<RestRequest> {
    check_microvm_id(microvm_id)?;
    Ok(RestRequest::new(
        "TerminateMicrovm",
        DELETE,
        format!("{MICROVMS_PATH}/{microvm_id}"),
    ))
}

/// `ListMicrovms`' filters: the service filters by image and version only.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MicrovmFilter {
    /// Only MicroVMs of this image (its ARN).
    pub image_arn: Option<String>,
    /// Only MicroVMs of this version (with `image_arn`).
    pub image_version: Option<String>,
}

impl MicrovmFilter {
    /// Every MicroVM of `image_arn`.
    #[must_use]
    pub fn image(image_arn: &str) -> Self {
        Self {
            image_arn: Some(image_arn.to_string()),
            image_version: None,
        }
    }
}

/// One page of `ListMicrovms`: `GET /2025-09-09/microvms`.
///
/// # Errors
/// [`Error::Invalid`] for an image that is not an ARN, a bad version, or a
/// version without an image.
pub fn list_microvms(filter: &MicrovmFilter, next_token: Option<&str>) -> Result<RestRequest> {
    if let Some(arn) = &filter.image_arn {
        check_image_arn(arn)?;
    }
    if let Some(version) = &filter.image_version {
        if filter.image_arn.is_none() {
            return Err(invalid("imageVersion", "filters only with an image"));
        }
        check_version(version)?;
    }
    Ok(
        RestRequest::new("ListMicrovms", GET, MICROVMS_PATH.to_string())
            .paged(next_token)
            .with_query(Q_IMAGE_IDENTIFIER, filter.image_arn.as_deref())
            .with_query(Q_IMAGE_VERSION, filter.image_version.as_deref()),
    )
}

/// A MicroVM as `RunMicrovm` and `GetMicrovm` describe it.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Microvm {
    /// `microvm-<uuid>`.
    pub microvm_id: String,
    /// The state, as last read (eventually consistent).
    pub state: MicrovmState,
    /// Why it is in this state, when the service says.
    #[serde(default)]
    pub state_reason: Option<String>,
    /// Its HTTPS endpoint host, without a scheme (measured).
    #[serde(default, deserialize_with = "null_as_default")]
    pub endpoint: String,
    /// The image's ARN.
    #[serde(default, deserialize_with = "null_as_default")]
    pub image_arn: String,
    /// The image version it restored.
    #[serde(default, deserialize_with = "null_as_default")]
    pub image_version: String,
    /// The role passed to the guest.
    #[serde(default)]
    pub execution_role_arn: Option<String>,
    /// The idle policy.
    #[serde(default)]
    pub idle_policy: Option<IdlePolicy>,
    /// Seconds it may live.
    #[serde(
        default,
        rename = "maximumDurationInSeconds",
        deserialize_with = "null_as_default"
    )]
    pub maximum_duration_seconds: u32,
    /// When it started.
    #[serde(default, deserialize_with = "epoch_seconds")]
    pub started_at: Option<Timestamp>,
    /// When it terminated.
    #[serde(default, deserialize_with = "epoch_seconds")]
    pub terminated_at: Option<Timestamp>,
    /// The customer-managed key, when one was given.
    #[serde(default)]
    pub kms_key_identifier: Option<String>,
    /// Ingress network connector ARNs.
    #[serde(default, deserialize_with = "null_as_default")]
    pub ingress_network_connectors: Vec<String>,
    /// Egress network connector ARNs.
    #[serde(default, deserialize_with = "null_as_default")]
    pub egress_network_connectors: Vec<String>,
}

impl Microvm {
    /// `startedAt` plus the maximum duration: when the service ends it.
    #[must_use]
    pub fn expires_at(&self) -> Option<Timestamp> {
        let started = self.started_at?;
        started
            .checked_add(jiff::SignedDuration::from_secs(i64::from(
                self.maximum_duration_seconds,
            )))
            .ok()
    }

    /// Whether it ended because it reached its maximum duration: it is
    /// ending, and it ended at or after [`Self::expires_at`]. The service
    /// documents no reason code for this (ADR-0169 Decision 2 `Expired`),
    /// so the times decide.
    #[must_use]
    pub fn reached_maximum_duration(&self) -> bool {
        if !self.state.is_ending() {
            return false;
        }
        match (self.terminated_at, self.expires_at()) {
            (Some(ended), Some(expires)) => ended >= expires,
            _ => false,
        }
    }
}

/// One MicroVM in a `ListMicrovms` page.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MicrovmItem {
    /// `microvm-<uuid>`.
    pub microvm_id: String,
    /// Its state.
    pub state: MicrovmState,
    /// The image's ARN.
    #[serde(default, deserialize_with = "null_as_default")]
    pub image_arn: String,
    /// The image version.
    #[serde(default, deserialize_with = "null_as_default")]
    pub image_version: String,
    /// When it started.
    #[serde(default, deserialize_with = "epoch_seconds")]
    pub started_at: Option<Timestamp>,
}

// ----- images -------------------------------------------------------------------

/// The runtime hooks (`MicrovmHooks`): each `ENABLED` or `DISABLED`, each
/// timeout 1 to [`MAX_RUNTIME_HOOK_TIMEOUT_SECONDS`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MicrovmHooks {
    /// `/run`, after the snapshot is restored.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run: Option<HookState>,
    /// `/run`'s timeout.
    #[serde(
        rename = "runTimeoutInSeconds",
        skip_serializing_if = "Option::is_none"
    )]
    pub run_timeout_seconds: Option<u32>,
    /// `/resume`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resume: Option<HookState>,
    /// `/resume`'s timeout.
    #[serde(
        rename = "resumeTimeoutInSeconds",
        skip_serializing_if = "Option::is_none"
    )]
    pub resume_timeout_seconds: Option<u32>,
    /// `/suspend`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suspend: Option<HookState>,
    /// `/suspend`'s timeout.
    #[serde(
        rename = "suspendTimeoutInSeconds",
        skip_serializing_if = "Option::is_none"
    )]
    pub suspend_timeout_seconds: Option<u32>,
    /// `/terminate`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub terminate: Option<HookState>,
    /// `/terminate`'s timeout.
    #[serde(
        rename = "terminateTimeoutInSeconds",
        skip_serializing_if = "Option::is_none"
    )]
    pub terminate_timeout_seconds: Option<u32>,
}

/// The build hooks (`MicrovmImageHooks`): each timeout 1 to
/// [`MAX_BUILD_HOOK_TIMEOUT_SECONDS`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MicrovmImageHooks {
    /// `/ready`, before the snapshot.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ready: Option<HookState>,
    /// `/ready`'s timeout.
    #[serde(
        rename = "readyTimeoutInSeconds",
        skip_serializing_if = "Option::is_none"
    )]
    pub ready_timeout_seconds: Option<u32>,
    /// `/validate`, on a fresh MicroVM from the snapshot.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub validate: Option<HookState>,
    /// `/validate`'s timeout.
    #[serde(
        rename = "validateTimeoutInSeconds",
        skip_serializing_if = "Option::is_none"
    )]
    pub validate_timeout_seconds: Option<u32>,
}

/// An image's hooks (`Hooks`): the port they are called on and which run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Hooks {
    /// The hook port, 1 to 65535.
    pub port: u16,
    /// The runtime hooks.
    #[serde(rename = "microvmHooks", skip_serializing_if = "Option::is_none")]
    pub microvm: Option<MicrovmHooks>,
    /// The build hooks.
    #[serde(rename = "microvmImageHooks", skip_serializing_if = "Option::is_none")]
    pub image: Option<MicrovmImageHooks>,
}

fn check_timeout(what: &str, value: Option<u32>, max: u32) -> Result<()> {
    match value {
        Some(v) if v == 0 || v > max => Err(invalid(what, &format!("must be 1 to {max} seconds"))),
        _ => Ok(()),
    }
}

impl Hooks {
    fn validate(&self) -> Result<()> {
        if self.port == 0 {
            return Err(invalid("hooks.port", "must be 1 to 65535"));
        }
        if let Some(h) = &self.microvm {
            let max = MAX_RUNTIME_HOOK_TIMEOUT_SECONDS;
            check_timeout("runTimeoutInSeconds", h.run_timeout_seconds, max)?;
            check_timeout("resumeTimeoutInSeconds", h.resume_timeout_seconds, max)?;
            check_timeout("suspendTimeoutInSeconds", h.suspend_timeout_seconds, max)?;
            check_timeout(
                "terminateTimeoutInSeconds",
                h.terminate_timeout_seconds,
                max,
            )?;
        }
        if let Some(h) = &self.image {
            let max = MAX_BUILD_HOOK_TIMEOUT_SECONDS;
            check_timeout("readyTimeoutInSeconds", h.ready_timeout_seconds, max)?;
            check_timeout("validateTimeoutInSeconds", h.validate_timeout_seconds, max)?;
        }
        Ok(())
    }
}

/// What every image version is built from: the fields `CreateMicrovmImage`
/// and `UpdateMicrovmImage` share. An update is a PUT, so every field is
/// sent again each time.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MicrovmImageConfig {
    /// The AWS-managed base image's ARN (`...:aws:microvm-image:al2023-1`).
    pub base_image_arn: String,
    /// The base image version, pinned (ADR-0169 Decision 5).
    pub base_image_version: Option<String>,
    /// The role the build assumes.
    pub build_role_arn: String,
    /// The build context zip, `s3://<bucket>/<key>`.
    pub code_artifact_uri: String,
    /// The one architecture built.
    pub architecture: Option<Architecture>,
    /// The size: baseline memory in MiB (`resources.minimumMemoryInMiB`).
    pub minimum_memory_mib: Option<u32>,
    /// A description.
    pub description: Option<String>,
    /// The build's egress connector (at most one).
    pub build_egress_network_connector: Option<String>,
    /// Environment variables of the build and the guest.
    pub environment_variables: BTreeMap<String, String>,
    /// The hooks.
    pub hooks: Option<Hooks>,
    /// A customer-managed key.
    pub kms_key_identifier: Option<String>,
    /// The idempotency token.
    pub client_token: Option<String>,
}

#[derive(Serialize)]
struct CpuConfigurationBody<'a> {
    architecture: &'a Architecture,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ResourcesBody {
    #[serde(rename = "minimumMemoryInMiB")]
    minimum_memory_in_mib: u32,
}

#[derive(Serialize)]
struct CodeArtifactBody<'a> {
    uri: &'a str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ImageBody<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<&'a str>,
    base_image_arn: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    base_image_version: Option<&'a str>,
    build_role_arn: &'a str,
    code_artifact: CodeArtifactBody<'a>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    cpu_configurations: Vec<CpuConfigurationBody<'a>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    resources: Vec<ResourcesBody>,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<&'a str>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    egress_network_connectors: Vec<&'a str>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    environment_variables: &'a BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hooks: Option<&'a Hooks>,
    #[serde(skip_serializing_if = "Option::is_none")]
    kms_key_identifier: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    client_token: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tags: Option<&'a BTreeMap<String, String>>,
}

impl MicrovmImageConfig {
    /// Checks every rule the service enforces that can be checked here.
    ///
    /// # Errors
    /// [`Error::Invalid`] naming the first rule broken.
    pub fn validate(&self) -> Result<()> {
        check_image_arn(&self.base_image_arn)?;
        if let Some(version) = &self.base_image_version {
            check_version(version)?;
        }
        if self.build_role_arn.trim().is_empty() {
            return Err(invalid("buildRoleArn", "is required"));
        }
        let uri = &self.code_artifact_uri;
        if !uri.starts_with(S3_URI_SCHEME)
            || uri.len() <= S3_URI_SCHEME.len()
            || uri.len() > MAX_CODE_ARTIFACT_URI_LEN
        {
            return Err(invalid(
                "codeArtifact.uri",
                &format!("must be an s3:// URI of at most {MAX_CODE_ARTIFACT_URI_LEN} characters"),
            ));
        }
        if self.minimum_memory_mib == Some(0) {
            return Err(invalid("resources.minimumMemoryInMiB", "must not be 0"));
        }
        check_optional_text("description", self.description.as_ref())?;
        check_optional_text(
            "egressNetworkConnectors",
            self.build_egress_network_connector.as_ref(),
        )?;
        check_optional_text("kmsKeyIdentifier", self.kms_key_identifier.as_ref())?;
        if let Some(token) = &self.client_token {
            check_client_token(token)?;
        }
        if self.environment_variables.len() > MAX_ENVIRONMENT_VARIABLES {
            return Err(invalid(
                "environmentVariables",
                &format!("holds more than {MAX_ENVIRONMENT_VARIABLES}"),
            ));
        }
        for (key, value) in &self.environment_variables {
            if key.is_empty() || key.len() > MAX_ENVIRONMENT_KEY_LEN {
                return Err(invalid("environment variable name", "is empty or too long"));
            }
            if value.len() > MAX_ENVIRONMENT_VALUE_LEN {
                return Err(invalid(
                    &format!("environment variable {key}"),
                    "is too long",
                ));
            }
        }
        if let Some(hooks) = &self.hooks {
            hooks.validate()?;
        }
        Ok(())
    }

    fn wire<'a>(
        &'a self,
        name: Option<&'a str>,
        tags: Option<&'a BTreeMap<String, String>>,
    ) -> ImageBody<'a> {
        ImageBody {
            name,
            base_image_arn: &self.base_image_arn,
            base_image_version: self.base_image_version.as_deref(),
            build_role_arn: &self.build_role_arn,
            code_artifact: CodeArtifactBody {
                uri: &self.code_artifact_uri,
            },
            cpu_configurations: self
                .architecture
                .iter()
                .map(|architecture| CpuConfigurationBody { architecture })
                .collect(),
            resources: self
                .minimum_memory_mib
                .map(|mib| ResourcesBody {
                    minimum_memory_in_mib: mib,
                })
                .into_iter()
                .collect(),
            description: self.description.as_deref(),
            egress_network_connectors: self
                .build_egress_network_connector
                .as_deref()
                .into_iter()
                .collect(),
            environment_variables: &self.environment_variables,
            hooks: self.hooks.as_ref(),
            kms_key_identifier: self.kms_key_identifier.as_deref(),
            client_token: self.client_token.as_deref(),
            tags,
        }
    }
}

/// `CreateMicrovmImage`'s input: a new image and its first version.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CreateMicrovmImageRequest {
    /// The image name, unique in the account and region.
    pub name: String,
    /// The image's tags: the ownership tags (ADR-0168 Decision 5).
    pub tags: BTreeMap<String, String>,
    /// What the version is built from.
    pub config: MicrovmImageConfig,
}

/// `UpdateMicrovmImage`'s input: a new version of an existing image.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UpdateMicrovmImageRequest {
    /// The image's ARN.
    pub image_arn: String,
    /// What the new version is built from.
    pub config: MicrovmImageConfig,
}

/// `CreateMicrovmImage`: `POST /2025-09-09/microvm-images` (HTTP 201).
///
/// # Errors
/// [`Error::Invalid`] for a name that is not 1 to [`MAX_IMAGE_NAME_LEN`]
/// of `[a-zA-Z0-9-_]`, a tag AWS refuses, or per
/// [`MicrovmImageConfig::validate`].
pub fn create_microvm_image(request: &CreateMicrovmImageRequest) -> Result<RestRequest> {
    if !is_image_name(&request.name) {
        return Err(invalid(
            &format!("image name {:?}", request.name),
            &format!("must be 1 to {MAX_IMAGE_NAME_LEN} of [a-zA-Z0-9-_]"),
        ));
    }
    validate_tags(&request.tags)?;
    request.config.validate()?;
    let tags = (!request.tags.is_empty()).then_some(&request.tags);
    RestRequest::new("CreateMicrovmImage", POST, IMAGES_PATH.to_string())
        .with_body(&request.config.wire(Some(&request.name), tags))
}

/// `UpdateMicrovmImage`: `PUT /2025-09-09/microvm-images/{imageIdentifier}`;
/// builds a new version.
///
/// # Errors
/// [`Error::Invalid`] for an image that is not an ARN, or per
/// [`MicrovmImageConfig::validate`].
pub fn update_microvm_image(request: &UpdateMicrovmImageRequest) -> Result<RestRequest> {
    check_image_arn(&request.image_arn)?;
    request.config.validate()?;
    RestRequest::new(
        "UpdateMicrovmImage",
        PUT,
        format!("{IMAGES_PATH}/{}", request.image_arn),
    )
    .with_body(&request.config.wire(None, None))
}

/// `GetMicrovmImage`: `GET /2025-09-09/microvm-images/{imageIdentifier}`.
///
/// # Errors
/// [`Error::Invalid`] for an image that is not an ARN.
pub fn get_microvm_image(image_arn: &str) -> Result<RestRequest> {
    check_image_arn(image_arn)?;
    Ok(RestRequest::new(
        "GetMicrovmImage",
        GET,
        format!("{IMAGES_PATH}/{image_arn}"),
    ))
}

/// `DeleteMicrovmImage`: `DELETE /2025-09-09/microvm-images/{imageIdentifier}`.
///
/// # Errors
/// As [`get_microvm_image`].
pub fn delete_microvm_image(image_arn: &str) -> Result<RestRequest> {
    check_image_arn(image_arn)?;
    Ok(RestRequest::new(
        "DeleteMicrovmImage",
        DELETE,
        format!("{IMAGES_PATH}/{image_arn}"),
    ))
}

/// One page of `ListMicrovmImages`: `GET /2025-09-09/microvm-images`,
/// optionally by a name substring.
///
/// # Errors
/// [`Error::Invalid`] for an empty filter.
pub fn list_microvm_images(
    name_filter: Option<&str>,
    next_token: Option<&str>,
) -> Result<RestRequest> {
    if name_filter.is_some_and(str::is_empty) {
        return Err(invalid("nameFilter", "must not be empty when set"));
    }
    Ok(
        RestRequest::new("ListMicrovmImages", GET, IMAGES_PATH.to_string())
            .paged(next_token)
            .with_query(Q_NAME_FILTER, name_filter),
    )
}

/// `GetMicrovmImageVersion`:
/// `GET /2025-09-09/microvm-images/{imageIdentifier}/versions/{imageVersion}`.
///
/// # Errors
/// [`Error::Invalid`] for an image that is not an ARN or a bad version.
pub fn get_microvm_image_version(image_arn: &str, version: &str) -> Result<RestRequest> {
    check_image_arn(image_arn)?;
    check_version(version)?;
    Ok(RestRequest::new(
        "GetMicrovmImageVersion",
        GET,
        format!("{IMAGES_PATH}/{image_arn}/{VERSIONS_SEGMENT}/{version}"),
    ))
}

/// `DeleteMicrovmImageVersion`:
/// `DELETE /2025-09-09/microvm-images/{imageIdentifier}/versions/{imageVersion}`.
///
/// # Errors
/// As [`get_microvm_image_version`].
pub fn delete_microvm_image_version(image_arn: &str, version: &str) -> Result<RestRequest> {
    check_image_arn(image_arn)?;
    check_version(version)?;
    Ok(RestRequest::new(
        "DeleteMicrovmImageVersion",
        DELETE,
        format!("{IMAGES_PATH}/{image_arn}/{VERSIONS_SEGMENT}/{version}"),
    ))
}

/// One page of `ListMicrovmImageVersions`:
/// `GET /2025-09-09/microvm-images/{imageIdentifier}/versions`.
///
/// # Errors
/// As [`get_microvm_image`].
pub fn list_microvm_image_versions(
    image_arn: &str,
    next_token: Option<&str>,
) -> Result<RestRequest> {
    check_image_arn(image_arn)?;
    Ok(RestRequest::new(
        "ListMicrovmImageVersions",
        GET,
        format!("{IMAGES_PATH}/{image_arn}/{VERSIONS_SEGMENT}"),
    )
    .paged(next_token))
}

/// One page of `ListManagedMicrovmImageVersions`:
/// `GET /2025-09-09/managed-microvm-images/{imageIdentifier}/versions`.
///
/// # Errors
/// As [`get_microvm_image`].
pub fn list_managed_microvm_image_versions(
    base_image_arn: &str,
    next_token: Option<&str>,
) -> Result<RestRequest> {
    check_image_arn(base_image_arn)?;
    Ok(RestRequest::new(
        "ListManagedMicrovmImageVersions",
        GET,
        format!("{MANAGED_IMAGES_PATH}/{base_image_arn}/{VERSIONS_SEGMENT}"),
    )
    .paged(next_token))
}

#[derive(Serialize)]
struct TagBody<'a> {
    #[serde(rename = "Tags")]
    tags: &'a BTreeMap<String, String>,
}

/// `TagResource`: `POST /2017-03-31/tags/{ARN}` with `{"Tags": {...}}`
/// (HTTP 204). Only an image can be tagged: a MicroVM has no ARN.
///
/// # Errors
/// [`Error::Invalid`] for an ARN that is not an image's, no tags, or a tag
/// AWS refuses.
pub fn tag_resource(image_arn: &str, tags: &BTreeMap<String, String>) -> Result<RestRequest> {
    check_image_arn(image_arn)?;
    if tags.is_empty() {
        return Err(invalid("TagResource", "needs at least one tag"));
    }
    validate_tags(tags)?;
    RestRequest::new("TagResource", POST, format!("{TAGS_PATH}/{image_arn}"))
        .with_body(&TagBody { tags })
}

/// `UntagResource`: `DELETE /2017-03-31/tags/{ARN}?tagKeys=...` (HTTP 204).
///
/// # Errors
/// [`Error::Invalid`] for an ARN that is not an image's, or no keys.
pub fn untag_resource(image_arn: &str, keys: &[String]) -> Result<RestRequest> {
    check_image_arn(image_arn)?;
    if keys.is_empty() || keys.iter().any(String::is_empty) {
        return Err(invalid("UntagResource", "needs at least one non-empty key"));
    }
    let mut request = RestRequest::new("UntagResource", DELETE, format!("{TAGS_PATH}/{image_arn}"));
    for key in keys {
        request = request.with_query(Q_TAG_KEYS, Some(key));
    }
    Ok(request)
}

/// `ListTags`: `GET /2017-03-31/tags/{ARN}`.
///
/// # Errors
/// [`Error::Invalid`] for an ARN that is not an image's.
pub fn list_tags(image_arn: &str) -> Result<RestRequest> {
    check_image_arn(image_arn)?;
    Ok(RestRequest::new(
        "ListTags",
        GET,
        format!("{TAGS_PATH}/{image_arn}"),
    ))
}

// ----- responses ----------------------------------------------------------------

/// A MicroVM image, from `CreateMicrovmImage`, `UpdateMicrovmImage`,
/// `GetMicrovmImage` or a `ListMicrovmImages` page.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MicrovmImage {
    /// The image name.
    #[serde(default)]
    pub name: String,
    /// The image ARN.
    pub image_arn: String,
    /// The image's state.
    pub state: MicrovmImageState,
    /// The newest version that built.
    #[serde(default)]
    pub latest_active_image_version: Option<String>,
    /// The newest version that failed.
    #[serde(default)]
    pub latest_failed_image_version: Option<String>,
    /// The version a create or update started (absent on a get or list).
    #[serde(default)]
    pub image_version: Option<String>,
    /// When it was created.
    #[serde(default, deserialize_with = "epoch_seconds")]
    pub created_at: Option<Timestamp>,
    /// When it last changed.
    #[serde(default, deserialize_with = "epoch_seconds")]
    pub updated_at: Option<Timestamp>,
    /// Its tags.
    #[serde(default, deserialize_with = "null_as_default")]
    pub tags: BTreeMap<String, String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawResources {
    #[serde(rename = "minimumMemoryInMiB")]
    minimum_memory_in_mib: Option<u32>,
}

#[derive(Deserialize)]
struct RawCpuConfiguration {
    architecture: Architecture,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawImageVersion {
    image_arn: String,
    image_version: String,
    state: MicrovmImageVersionState,
    status: Option<MicrovmImageVersionStatus>,
    #[serde(default)]
    state_reason: Option<String>,
    #[serde(default, deserialize_with = "null_as_default")]
    base_image_arn: String,
    #[serde(default)]
    base_image_version: Option<String>,
    #[serde(default, deserialize_with = "null_as_default")]
    build_role_arn: String,
    #[serde(default, deserialize_with = "epoch_seconds")]
    created_at: Option<Timestamp>,
    #[serde(default, deserialize_with = "epoch_seconds")]
    updated_at: Option<Timestamp>,
    #[serde(default, deserialize_with = "null_as_default")]
    resources: Vec<RawResources>,
    #[serde(default, deserialize_with = "null_as_default")]
    cpu_configurations: Vec<RawCpuConfiguration>,
    #[serde(default, deserialize_with = "null_as_default")]
    tags: BTreeMap<String, String>,
}

/// One version of an image, from `GetMicrovmImageVersion` or a
/// `ListMicrovmImageVersions` page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MicrovmImageVersion {
    /// The image ARN.
    pub image_arn: String,
    /// The version (`1.0`).
    pub image_version: String,
    /// The build state.
    pub state: MicrovmImageVersionState,
    /// Whether it may run.
    pub status: Option<MicrovmImageVersionStatus>,
    /// Why it is in this state (a failed build's reason).
    pub state_reason: Option<String>,
    /// The base image ARN it was built on.
    pub base_image_arn: String,
    /// The base image version.
    pub base_image_version: Option<String>,
    /// The build role.
    pub build_role_arn: String,
    /// The size, baseline memory in MiB.
    pub minimum_memory_mib: Option<u32>,
    /// The architectures built.
    pub architectures: Vec<Architecture>,
    /// When it was created.
    pub created_at: Option<Timestamp>,
    /// When it last changed.
    pub updated_at: Option<Timestamp>,
    /// Its tags.
    pub tags: BTreeMap<String, String>,
}

impl MicrovmImageVersion {
    /// Whether a MicroVM can run it: built and active.
    #[must_use]
    pub fn is_runnable(&self) -> bool {
        self.state == MicrovmImageVersionState::Successful
            && self.status == Some(MicrovmImageVersionStatus::Active)
    }
}

impl From<RawImageVersion> for MicrovmImageVersion {
    fn from(raw: RawImageVersion) -> Self {
        Self {
            image_arn: raw.image_arn,
            image_version: raw.image_version,
            state: raw.state,
            status: raw.status,
            state_reason: raw.state_reason,
            base_image_arn: raw.base_image_arn,
            base_image_version: raw.base_image_version,
            build_role_arn: raw.build_role_arn,
            minimum_memory_mib: raw.resources.iter().find_map(|r| r.minimum_memory_in_mib),
            architectures: raw
                .cpu_configurations
                .into_iter()
                .map(|c| c.architecture)
                .collect(),
            created_at: raw.created_at,
            updated_at: raw.updated_at,
            tags: raw.tags,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawManagedVersion {
    image_arn: String,
    image_version: String,
    #[serde(default)]
    status: Option<ManagedImageVersionStatus>,
    #[serde(default, deserialize_with = "null_as_default")]
    supported_cpu_configurations: Vec<RawCpuConfiguration>,
    #[serde(default, deserialize_with = "epoch_seconds")]
    created_at: Option<Timestamp>,
    #[serde(default, deserialize_with = "epoch_seconds")]
    updated_at: Option<Timestamp>,
}

/// One version of an AWS-managed base image.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManagedMicrovmImageVersion {
    /// The base image ARN.
    pub image_arn: String,
    /// The version.
    pub image_version: String,
    /// `AVAILABLE`, `DEPRECATED` or `RECALLED`.
    pub status: Option<ManagedImageVersionStatus>,
    /// The architectures it supports.
    pub architectures: Vec<Architecture>,
    /// When it was published.
    pub created_at: Option<Timestamp>,
    /// When it last changed.
    pub updated_at: Option<Timestamp>,
}

impl From<RawManagedVersion> for ManagedMicrovmImageVersion {
    fn from(raw: RawManagedVersion) -> Self {
        Self {
            image_arn: raw.image_arn,
            image_version: raw.image_version,
            status: raw.status,
            architectures: raw
                .supported_cpu_configurations
                .into_iter()
                .map(|c| c.architecture)
                .collect(),
            created_at: raw.created_at,
            updated_at: raw.updated_at,
        }
    }
}

/// A page of a list: its `items` and the `nextToken` (absent or null at
/// the end).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Page<T> {
    /// This page's items.
    pub items: Vec<T>,
    /// The token for the next page.
    pub next_token: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawPage<T> {
    #[serde(default = "Vec::new")]
    items: Vec<T>,
    #[serde(default)]
    next_token: Option<String>,
}

fn decode<T: serde::de::DeserializeOwned>(operation: &str, body: &str) -> Result<T> {
    serde_json::from_str(body).map_err(|e| Error::Decode(format!("{operation}: {e}")))
}

fn page<R: serde::de::DeserializeOwned, T: From<R>>(
    operation: &str,
    body: &str,
) -> Result<Page<T>> {
    let raw: RawPage<R> = decode(operation, body)?;
    Ok(Page {
        items: raw.items.into_iter().map(T::from).collect(),
        next_token: raw.next_token.filter(|t| !t.is_empty()),
    })
}

/// The MicroVM in a `RunMicrovm` or `GetMicrovm` response.
///
/// # Errors
/// [`Error::Decode`] for malformed JSON or a missing `microvmId` or
/// `state`.
pub fn parse_microvm(body: &str) -> Result<Microvm> {
    decode("GetMicrovm", body)
}

/// A `ListMicrovms` page.
///
/// # Errors
/// [`Error::Decode`] for malformed JSON.
pub fn parse_microvm_page(body: &str) -> Result<Page<MicrovmItem>> {
    page::<MicrovmItem, MicrovmItem>("ListMicrovms", body)
}

/// The image in a create, update or get response.
///
/// # Errors
/// [`Error::Decode`] for malformed JSON or a missing `imageArn` or `state`.
pub fn parse_microvm_image(body: &str) -> Result<MicrovmImage> {
    decode("MicrovmImage", body)
}

/// A `ListMicrovmImages` page.
///
/// # Errors
/// [`Error::Decode`] for malformed JSON.
pub fn parse_microvm_image_page(body: &str) -> Result<Page<MicrovmImage>> {
    page::<MicrovmImage, MicrovmImage>("ListMicrovmImages", body)
}

/// The version in a `GetMicrovmImageVersion` response.
///
/// # Errors
/// [`Error::Decode`] for malformed JSON or a missing required member.
pub fn parse_microvm_image_version(body: &str) -> Result<MicrovmImageVersion> {
    decode::<RawImageVersion>("GetMicrovmImageVersion", body).map(MicrovmImageVersion::from)
}

/// A `ListMicrovmImageVersions` page.
///
/// # Errors
/// [`Error::Decode`] for malformed JSON.
pub fn parse_microvm_image_version_page(body: &str) -> Result<Page<MicrovmImageVersion>> {
    page::<RawImageVersion, MicrovmImageVersion>("ListMicrovmImageVersions", body)
}

/// A `ListManagedMicrovmImageVersions` page.
///
/// # Errors
/// [`Error::Decode`] for malformed JSON.
pub fn parse_managed_image_version_page(body: &str) -> Result<Page<ManagedMicrovmImageVersion>> {
    page::<RawManagedVersion, ManagedMicrovmImageVersion>("ListManagedMicrovmImageVersions", body)
}

#[derive(Deserialize)]
struct RawTags {
    #[serde(rename = "Tags", default, deserialize_with = "null_as_default")]
    tags: BTreeMap<String, String>,
}

/// The tags in a `ListTags` response.
///
/// # Errors
/// [`Error::Decode`] for malformed JSON.
pub fn parse_tags(body: &str) -> Result<BTreeMap<String, String>> {
    decode::<RawTags>("ListTags", body).map(|r| r.tags)
}

/// Separates a base image version's major from its minor (`4.2`).
const BASE_MINOR_SEPARATOR: char = '.';

/// Whether a base image version as pinned or listed (`pinned`) covers one as
/// a built version records it (`recorded`). The service lists and takes base
/// versions by major (`4`) and records the resolved `major.minor` (`4.2`), so
/// `4` covers `4.2`; an exact match always covers, and a pinned `4.2` covers
/// only `4.2`.
#[must_use]
pub fn base_version_covers(pinned: &str, recorded: &str) -> bool {
    if pinned.is_empty() {
        return false;
    }
    pinned == recorded
        || recorded
            .strip_prefix(pinned)
            .is_some_and(|rest| rest.starts_with(BASE_MINOR_SEPARATOR))
}

/// Reads a JSON `null` as the type's default: the service sends `"tags":null`
/// (and other nulls) on a version that is still building.
fn null_as_default<'de, D, T>(deserializer: D) -> std::result::Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

/// Reads epoch seconds (a JSON number, possibly fractional, or null).
fn epoch_seconds<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<Timestamp>, D::Error> {
    let Some(seconds) = Option::<f64>::deserialize(deserializer)? else {
        return Ok(None);
    };
    if !seconds.is_finite() {
        return Err(serde::de::Error::custom("timestamp is not finite"));
    }
    // Finite; `as` saturates for values far outside jiff's range, which
    // `from_millisecond` then refuses.
    let millis = (seconds * MILLIS_PER_SECOND).round() as i64;
    Timestamp::from_millisecond(millis)
        .map(Some)
        .map_err(serde::de::Error::custom)
}

// ----- errors ---------------------------------------------------------------------

/// The response headers a REST-JSON error is read from.
#[derive(Clone, Copy, Debug, Default)]
pub struct ErrorHeaders<'a> {
    /// `x-amzn-errortype`.
    pub error_type: Option<&'a str>,
    /// `x-amzn-requestid`.
    pub request_id: Option<&'a str>,
    /// `Retry-After`, in seconds.
    pub retry_after: Option<&'a str>,
}

#[derive(Deserialize, Default)]
struct RawRestError {
    #[serde(default)]
    code: Option<String>,
    #[serde(rename = "__type", default)]
    error_type: Option<String>,
    #[serde(default)]
    message: Option<String>,
    #[serde(rename = "Message", default)]
    message_upper: Option<String>,
    #[serde(rename = "errorMessage", default)]
    error_message: Option<String>,
    #[serde(rename = "retryAfterSeconds", default)]
    retry_after_seconds: Option<u64>,
}

/// An error type without a trailing `:<url>` or a leading `<namespace>#`.
fn sanitize_error_type(raw: &str) -> &str {
    let code = raw
        .split(ERROR_TYPE_URL_SEPARATOR)
        .next()
        .unwrap_or_default();
    code.rsplit(ERROR_TYPE_NAMESPACE_SEPARATOR)
        .next()
        .unwrap_or_default()
        .trim()
}

/// The typed error for a failed REST-JSON call, through [`classify`]: the
/// type from `x-amzn-errortype`, else the body's `code` or `__type`; the
/// message from `message` (or `Message`, `errorMessage`); the wait from
/// `Retry-After`, else the body's `retryAfterSeconds`. A body that is not
/// JSON still gives an error classified by the status.
#[must_use]
pub fn parse_rest_json_error(status: u16, headers: ErrorHeaders<'_>, body: &str) -> Error {
    let raw: RawRestError = serde_json::from_str(body).unwrap_or_default();
    let code = headers
        .error_type
        .map(str::to_string)
        .or(raw.code)
        .or(raw.error_type)
        .map(|c| sanitize_error_type(&c).to_string())
        .unwrap_or_default();
    let message = raw
        .message
        .or(raw.message_upper)
        .or(raw.error_message)
        .unwrap_or_else(|| body.trim().to_string());
    let retry_after = headers
        .retry_after
        .and_then(|v| v.trim().parse::<u64>().ok())
        .or(raw.retry_after_seconds)
        .map(std::time::Duration::from_secs);
    classify(
        AwsFault::new(
            status,
            &code,
            message.trim(),
            headers.request_id.unwrap_or_default(),
        )
        .with_retry_after(retry_after),
    )
}

#[cfg(test)]
#[path = "lambda_microvms_tests.rs"]
mod lambda_microvms_tests;
