// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Typed AWS errors (ADR-0174 Decision 2).
//!
//! EC2 reports failures as `<Response><Errors><Error><Code>` XML, STS as
//! `<ErrorResponse><Error>`, S3 as a bare `<Error>`, the JSON 1.1
//! services as `{"__type": ..., "message": ...}`, and Lambda MicroVMs
//! (REST-JSON) as an `x-amzn-errortype` header over the same JSON body. Whatever the shape, the
//! provider has to tell apart: throttled (wait), no capacity or the type not
//! offered in this zone (re-place, ADR-0173), quota exhausted
//! (unschedulable), a reused client token with different parameters (a bug),
//! not found (already gone, or not visible yet), a conflict with the
//! resource's current state, refused by policy, a credential AWS rejects,
//! and invalid (a bug or a bad spec).
//! [`classify`] makes that decision once, from the code and the HTTP status.

use std::time::Duration;

/// Error messages are cut to this many characters so a large body (an
/// encoded authorization message, an HTML error page) cannot flood logs or a
/// condition message.
pub const MAX_MESSAGE_LEN: usize = 512;

/// Where IAM starts the part of a refusal that is new on every call: a
/// console link and an authorization ID, or the older encoded message. What
/// comes before them (who, which action, why) is the same each time.
const PER_REQUEST_MARKERS: [&str; 2] =
    [" Go to https://", " Encoded authorization failure message:"];

const HTTP_CLIENT_ERROR_MIN: u16 = 400;
const HTTP_TOO_MANY_REQUESTS: u16 = 429;
const HTTP_SERVER_ERROR_MIN: u16 = 500;
const HTTP_SERVICE_UNAVAILABLE: u16 = 503;

/// Codes meaning "slow down" on any of the services banlieue calls.
const THROTTLED_CODES: [&str; 7] = [
    "RequestLimitExceeded",
    "Throttling",
    "ThrottlingException",
    "RequestThrottled",
    "RequestThrottledException",
    "TooManyRequestsException",
    "SlowDown",
];
/// Codes meaning the zone (or, for Lambda MicroVMs, the region) has no
/// capacity right now.
const INSUFFICIENT_CAPACITY_CODES: [&str; 4] = [
    "InsufficientInstanceCapacity",
    "InsufficientHostCapacity",
    "InsufficientCapacity",
    "InsufficientCapacityException",
];
/// EC2's codes for an instance type (or another feature) not offered in the
/// requested zone: of a launch, and of a Dedicated Host's allocation.
const UNSUPPORTED_CODES: [&str; 2] = ["Unsupported", "UnsupportedHostConfiguration"];
/// Codes meaning the one Dedicated Host named cannot take the instance (or
/// cannot be released) now: taken, of another type or zone, or not
/// `available`, as while it is scrubbed (ADR-0196). EC2's "Error codes" page
/// (read 2027-01-01) gives each one sentence:
///
/// - `InsufficientCapacityOnHost`: "There is not enough capacity on the
///   Dedicated Host to launch or start the instance."
/// - `IncompatibleHostRequirements`: "There are no available or compatible
///   Dedicated Hosts available on which to launch or start the instance."
/// - `UnavailableHostRequirements`: "There are no valid Dedicated Hosts
///   available on which you can launch an instance."
/// - `UnsupportedInstanceTypeOnHost`: "The instance type is not supported on
///   the Dedicated Host."
/// - `ZonesMismatched`: "The Availability Zone for the instance does not
///   match that of the Dedicated Host."
/// - `InvalidHostState`: "The Dedicated Host must be in the available state
///   to complete the operation."
///
/// None is the zone's refusal (the machine is not re-placed) and none is
/// permanent for the machine: it is about this host. The second and third do
/// not say whether waiting would do, so no code alone decides to give a host
/// up; `DescribeHosts` does.
const HOST_UNAVAILABLE_CODES: [&str; 6] = [
    "InsufficientCapacityOnHost",
    "IncompatibleHostRequirements",
    "UnavailableHostRequirements",
    "UnsupportedInstanceTypeOnHost",
    "ZonesMismatched",
    "InvalidHostState",
];
/// The sides at fault EC2 puts before some codes, as in
/// `Client.InvalidHost.Occupied`.
const FAULT_SIDE_PREFIXES: [&str; 2] = ["Client.", "Server."];
/// Codes meaning an account limit would be exceeded. Lambda MicroVMs
/// answers `ServiceQuotaExceededException` with HTTP 402.
const QUOTA_EXCEEDED_CODES: [&str; 4] = [
    "VcpuLimitExceeded",
    "HostLimitExceeded",
    "InstanceLimitExceeded",
    "ServiceQuotaExceededException",
];
/// A reused `ClientToken` with different parameters (seen live).
const IDEMPOTENT_MISMATCH_CODE: &str = "IdempotentParameterMismatch";
/// EC2's not-found codes all end with this (`InvalidInstanceID.NotFound`,
/// `InvalidAMIID.NotFound`, `InvalidSnapshot.NotFound`, ...).
const NOT_FOUND_SUFFIX: &str = ".NotFound";
/// Not-found codes that do not follow EC2's suffix. `NoSuchResourceException`
/// is Service Quotas' answer for a quota code the service does not have.
const NOT_FOUND_CODES: [&str; 6] = [
    "NoSuchKey",
    "NoSuchUpload",
    "NoSuchBucket",
    "NoSuchEntity",
    "ResourceNotFoundException",
    "NoSuchResourceException",
];
/// The request conflicts with the resource's current state: Lambda
/// MicroVMs' `ConflictException` (a suspend of a MicroVM that is not
/// running, say), the Lambda tag API's `ResourceConflictException`, and the
/// release of a Dedicated Host with an instance on it.
const CONFLICT_CODES: [&str; 3] = [
    "ConflictException",
    "ResourceConflictException",
    "InvalidHost.Occupied",
];
/// The identity is known, but policy does not allow the action.
const FORBIDDEN_CODES: [&str; 3] = [
    "UnauthorizedOperation",
    "AccessDenied",
    "AccessDeniedException",
];
/// The credential itself is refused: expired, unknown, or badly signed.
const UNAUTHENTICATED_CODES: [&str; 8] = [
    "AuthFailure",
    "UnrecognizedClientException",
    "ExpiredToken",
    "ExpiredTokenException",
    "InvalidClientTokenId",
    "SignatureDoesNotMatch",
    "InvalidIdentityToken",
    "IDPRejectedClaim",
];

/// What AWS said about a failed request.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AwsFault {
    /// How long the service asked the caller to wait before retrying (the
    /// `Retry-After` header Lambda MicroVMs binds to `retryAfterSeconds`);
    /// `None` when it did not say.
    pub retry_after: Option<Duration>,
    /// HTTP status.
    pub status: u16,
    /// AWS error code; empty when the body had none.
    pub code: String,
    /// AWS message, cut to [`MAX_MESSAGE_LEN`].
    pub message: String,
    /// AWS request ID, for support cases and audit; empty when absent.
    pub request_id: String,
}

impl AwsFault {
    /// A fault with the message cut to [`MAX_MESSAGE_LEN`] characters.
    #[must_use]
    pub fn new(status: u16, code: &str, message: &str, request_id: &str) -> Self {
        Self {
            status,
            code: code.to_string(),
            message: truncate(message),
            request_id: request_id.to_string(),
            retry_after: None,
        }
    }

    /// The same fault with the wait the service asked for.
    #[must_use]
    pub fn with_retry_after(mut self, retry_after: Option<Duration>) -> Self {
        self.retry_after = retry_after;
        self
    }
}

impl std::fmt::Display for AwsFault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "HTTP {} {}: {}", self.status, self.code, self.message)?;
        if !self.request_id.is_empty() {
            f.write_str(&request_suffix(&self.request_id))?;
        }
        Ok(())
    }
}

/// What [`AwsFault`]'s `Display` appends for a fault that carries a request
/// ID, and what [`Error::status_message`] takes off again.
fn request_suffix(request_id: &str) -> String {
    format!(" (request {request_id})")
}

/// Everything that can go wrong talking to AWS.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Throttled: wait and retry ([`crate::retry`]).
    #[error("throttled by AWS: {0}")]
    Throttled(AwsFault),
    /// The zone has no capacity for the instance type right now (ADR-0173).
    #[error("insufficient capacity: {0}")]
    InsufficientCapacity(AwsFault),
    /// The instance type is not offered in the requested zone (ADR-0173).
    #[error("not offered here: {0}")]
    NotOffered(AwsFault),
    /// The Dedicated Host named cannot be used now (ADR-0196): waiting, or
    /// another host, may do. Not a zone failure.
    #[error("host unavailable: {0}")]
    HostUnavailable(AwsFault),
    /// An account limit (vCPU, instance or host quota) would be exceeded.
    #[error("quota exceeded: {0}")]
    QuotaExceeded(AwsFault),
    /// The same client token was used with different parameters.
    #[error("idempotent parameter mismatch: {0}")]
    IdempotentParameterMismatch(AwsFault),
    /// The resource does not exist, or (just after a create) is not visible
    /// yet: EC2 is eventually consistent (ADR-0174 Decision 2).
    #[error("not found: {0}")]
    NotFound(AwsFault),
    /// The request conflicts with the resource's current state (a suspend
    /// of a MicroVM that is not running, an update of an image whose build
    /// is still in progress).
    #[error("conflict: {0}")]
    Conflict(AwsFault),
    /// The identity is valid but policy refuses the action.
    #[error("forbidden: {0}")]
    Forbidden(AwsFault),
    /// The credential is refused: expired, unknown, or the signature does
    /// not match.
    #[error("unauthenticated: {0}")]
    Unauthenticated(AwsFault),
    /// Any other 4xx.
    #[error("invalid request: {0}")]
    InvalidRequest(AwsFault),
    /// Any other 5xx.
    #[error("AWS server error: {0}")]
    Server(AwsFault),
    /// A request banlieue refused to send: it would break a rule AWS or
    /// ADR-0174 sets (user data too large, a bad tag, a missing field).
    #[error("refused before sending: {0}")]
    Invalid(String),
    /// A response that could not be read (malformed XML or JSON, a missing
    /// element).
    #[error("could not decode the AWS response: {0}")]
    Decode(String),
    /// The request never got an HTTP answer (connect, TLS, timeout).
    #[error("transport: {0}")]
    Transport(String),
}

/// `Result` with this crate's [`Error`].
pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    /// True for an error a retry may fix by waiting ([`crate::retry`]).
    #[must_use]
    pub fn is_throttled(&self) -> bool {
        matches!(self, Self::Throttled(_))
    }

    /// True when the machine should be re-placed in another zone
    /// (ADR-0173): no capacity, or the type is not offered there.
    #[must_use]
    pub fn is_zone_unavailable(&self) -> bool {
        matches!(self, Self::InsufficientCapacity(_) | Self::NotOffered(_))
    }

    /// True when the Dedicated Host named cannot be used now (ADR-0196
    /// Decision 3). Whether to wait for it or to choose another is for
    /// `DescribeHosts` to say: another host may have to be paid for.
    #[must_use]
    pub fn is_host_unavailable(&self) -> bool {
        matches!(self, Self::HostUnavailable(_))
    }

    /// True when the resource is gone (or not visible yet).
    #[must_use]
    pub fn is_not_found(&self) -> bool {
        matches!(self, Self::NotFound(_))
    }

    /// True when the request conflicts with the resource's current state.
    #[must_use]
    pub fn is_conflict(&self) -> bool {
        matches!(self, Self::Conflict(_))
    }

    /// How long AWS asked the caller to wait before retrying, when it said.
    #[must_use]
    pub fn retry_after(&self) -> Option<Duration> {
        self.fault().and_then(|f| f.retry_after)
    }

    /// This error as a status condition message: the `Display` text without
    /// the AWS request ID and IAM's authorization ID.
    ///
    /// AWS gives every response a new request ID, and every refusal by IAM a
    /// new authorization ID (or encoded message), so a message that carries
    /// one changes on every failed call even when the failure is the same.
    /// Written into a status, that change is a watch event that wakes the
    /// reconciler at once, and a persistent failure is retried in a hot loop
    /// instead of on the error requeue. Logs keep the IDs (`Display`); every
    /// status message takes this instead, so the same failure twice is the
    /// same status and the second apply changes nothing.
    #[must_use]
    pub fn status_message(&self) -> String {
        let full = self.to_string();
        let Some(fault) = self.fault() else {
            return full;
        };
        let without_request = full
            .strip_suffix(&request_suffix(&fault.request_id))
            .unwrap_or(&full);
        let end = PER_REQUEST_MARKERS
            .iter()
            .filter_map(|marker| without_request.find(marker))
            .min()
            .unwrap_or(without_request.len());
        without_request[..end].to_string()
    }

    /// The AWS fault, when AWS answered.
    #[must_use]
    pub fn fault(&self) -> Option<&AwsFault> {
        match self {
            Self::Throttled(f)
            | Self::InsufficientCapacity(f)
            | Self::NotOffered(f)
            | Self::HostUnavailable(f)
            | Self::QuotaExceeded(f)
            | Self::IdempotentParameterMismatch(f)
            | Self::NotFound(f)
            | Self::Conflict(f)
            | Self::Forbidden(f)
            | Self::Unauthenticated(f)
            | Self::InvalidRequest(f)
            | Self::Server(f) => Some(f),
            Self::Invalid(_) | Self::Decode(_) | Self::Transport(_) => None,
        }
    }
}

/// Classifies an AWS fault by its code first, then its HTTP status.
///
/// A known code wins over the status (EC2 answers `RequestLimitExceeded`
/// with 503, `Unsupported` with 400); an unknown code falls back to the
/// status class. A `Client.` or `Server.` prefix is not part of the code;
/// the fault keeps it.
#[must_use]
pub fn classify(fault: AwsFault) -> Error {
    let code = FAULT_SIDE_PREFIXES
        .iter()
        .find_map(|side| fault.code.strip_prefix(side))
        .unwrap_or(&fault.code);
    if THROTTLED_CODES.contains(&code) {
        return Error::Throttled(fault);
    }
    if INSUFFICIENT_CAPACITY_CODES.contains(&code) {
        return Error::InsufficientCapacity(fault);
    }
    if UNSUPPORTED_CODES.contains(&code) {
        return Error::NotOffered(fault);
    }
    if HOST_UNAVAILABLE_CODES.contains(&code) {
        return Error::HostUnavailable(fault);
    }
    if QUOTA_EXCEEDED_CODES.contains(&code) {
        return Error::QuotaExceeded(fault);
    }
    if code == IDEMPOTENT_MISMATCH_CODE {
        return Error::IdempotentParameterMismatch(fault);
    }
    if code.ends_with(NOT_FOUND_SUFFIX) || NOT_FOUND_CODES.contains(&code) {
        return Error::NotFound(fault);
    }
    if CONFLICT_CODES.contains(&code) {
        return Error::Conflict(fault);
    }
    if FORBIDDEN_CODES.contains(&code) {
        return Error::Forbidden(fault);
    }
    if UNAUTHENTICATED_CODES.contains(&code) {
        return Error::Unauthenticated(fault);
    }
    if fault.status == HTTP_TOO_MANY_REQUESTS || fault.status == HTTP_SERVICE_UNAVAILABLE {
        return Error::Throttled(fault);
    }
    if fault.status >= HTTP_SERVER_ERROR_MIN {
        return Error::Server(fault);
    }
    if fault.status >= HTTP_CLIENT_ERROR_MIN {
        return Error::InvalidRequest(fault);
    }
    // A non-error status with an error body: treat as a server fault rather
    // than silently as success.
    Error::Server(fault)
}

/// Cuts `message` to [`MAX_MESSAGE_LEN`] characters, on a character
/// boundary.
fn truncate(message: &str) -> String {
    message.chars().take(MAX_MESSAGE_LEN).collect()
}

/// What a refused `RunInstances` means (ADR-0158 Decision 7): no capacity
/// or the type not offered in the zone is the zone's; the vCPU or instance
/// quota is the account's; throttling, a Dedicated Host that cannot take the
/// instance now, a 5xx, the transport, a body that did not parse and the
/// credential may pass soon; anything else is a refusal.
impl banlieue_cloud::create_retry::CreateFailure for Error {
    fn create_failure(&self) -> banlieue_cloud::create_retry::CreateFailureClass {
        use banlieue_cloud::create_retry::CreateFailureClass;
        if self.is_zone_unavailable() {
            return CreateFailureClass::ZoneUnavailable;
        }
        match self {
            Self::QuotaExceeded(_) => CreateFailureClass::QuotaExceeded,
            Self::Throttled(_)
            | Self::HostUnavailable(_)
            | Self::Server(_)
            | Self::Transport(_)
            | Self::Decode(_)
            | Self::Unauthenticated(_) => CreateFailureClass::Transient,
            _ => CreateFailureClass::Refused,
        }
    }
}

#[cfg(test)]
#[path = "error_tests.rs"]
mod error_tests;
