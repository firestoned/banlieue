// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Publishing a build context as Lambda MicroVM images (ADR-0169 Decision 5,
//! roadmap 25 phase E): the workflow the publish Job runs, as a library over
//! [`LambdaMicrovmsApi`], [`S3Api`] and [`ContextFetcher`] so it is tested
//! against the fakes.
//!
//! One [`publish`] takes one build context (a zip with a `Dockerfile` at its
//! root) to one MicroVM image per size, **adopting** what a restarted Job
//! finds done or in flight. Every name, key and token is derived from the
//! `Provider`, the `VMImage`, the size and the context digest:
//!
//! 1. the pinned base image version is checked: unknown, gone or `RECALLED`
//!    is [`PublishError::BaseImageUnavailable`] before anything is built (a
//!    policy that refuses the read leaves the check to the build);
//! 2. for each size, the image of the derived name ([`image_name`]) is
//!    looked up. One that is not this `Provider`'s and this `VMImage`'s
//!    ([`TAG_PROVIDER`], [`TAG_OWNER_UID`]) is [`PublishError::NotOwned`] and
//!    left alone. One tagged with this digest whose newest version built
//!    from the same base, size and architecture is **reused**; one whose
//!    newest version for this digest is still building is **waited for**;
//! 3. otherwise the context is staged once, for every size that needs it:
//!    skipped when `s3://<bucket>/<provider>/sha256-<hex>.zip` already
//!    exists, else fetched, its SHA-256 checked against the declared digest
//!    **before any upload**, and sent as a multipart upload;
//! 4. a missing image is created, an existing one updated: a rebuilt context
//!    is a new **version** of the same image, never an overwrite. Each call
//!    carries a client token derived from the build's inputs, so a restarted
//!    Job that repeats it gets the version it started rather than another.
//!    An update the service refuses because the image is busy (a build, or a
//!    version delete settling) waits for the image and is sent again. After
//!    an update the digest and size tags are rewritten, never the ownership
//!    tags;
//! 5. every version started or adopted is polled until `SUCCESSFUL`
//!    (bounded by [`Timings::build_deadline`]); `FAILED` is
//!    [`PublishError::BuildFailed`]. A version found `FAILED` at the start of
//!    a run is rebuilt with a fresh token, so a new Job retries;
//! 6. the staging object is deleted once every size has built. After a
//!    failure it is kept, so the retry does not fetch again.
//!
//! [`prune`] deletes the superseded versions of an image, and [`delete`]
//! all but the last version and then the image (which takes the last one
//! with it), each only for an image tagged with this `Provider`
//! ([`TAG_PROVIDER`]) **and** this `VMImage` ([`TAG_OWNER_UID`]): any other,
//! a hand-built `Template` image included, is [`PublishError::NotOwned`] and
//! left alone. The service keeps an image `UPDATING` for a while after each
//! version delete and refuses another meanwhile, so both wait for the image
//! before every delete.

use std::collections::BTreeMap;
use std::time::Duration;

use async_trait::async_trait;
use banlieue_api::banlieue::{LambdaMicrovmImage, LambdaMicrovmImages};
use banlieue_aws::LambdaMicrovmsApi;
use banlieue_aws::lambda_microvms::base_version_covers;
use banlieue_aws::lambda_microvms::{
    Architecture, CreateMicrovmImageRequest, HookState, Hooks, ManagedImageVersionStatus,
    MicrovmHooks, MicrovmImage, MicrovmImageConfig, MicrovmImageHooks, MicrovmImageState,
    MicrovmImageVersion, MicrovmImageVersionState, UpdateMicrovmImageRequest, is_image_name,
};
use banlieue_aws::s3::S3Api;
use banlieue_aws::tags::{OwnershipTags, TAG_OWNER_UID, TAG_PROVIDER, TAG_SOURCE_SHA256};
use banlieue_provider_sdk::artifact::hex_encode;
use sha2::{Digest, Sha256};
use tokio::time::Instant;
use tracing::{info, warn};

/// The kind recorded in the ownership tags of every image a publish creates.
pub const OWNER_KIND_VMIMAGE: &str = "VMImage";
/// The tag naming the size (baseline memory in MiB) an image was built for.
pub const TAG_SIZE: &str = "banlieue-size";
/// Between reads of a build in flight.
pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(15);
/// How long one version may take to build: the service allows an hour for
/// the build's `/ready` hook alone, plus the container build before it.
pub const DEFAULT_BUILD_DEADLINE: Duration = Duration::from_secs(90 * 60);
/// The largest build context fetched, in bytes (512 MiB): a context is a
/// `Dockerfile` and what it copies, held in memory by the Job.
pub const MAX_CONTEXT_BYTES: u64 = 512 * 1024 * 1024;
/// S3 multipart part size (16 MiB; S3's floor for all but the last is 5 MiB).
pub const STAGING_PART_BYTES: usize = 16 * 1024 * 1024;
/// Hex characters of a SHA-256.
pub const SHA256_HEX_LEN: usize = 64;
/// How a digest is written on a `VMImage` row.
pub const SHA256_PREFIX: &str = "sha256:";
/// Hex characters of the name hash in [`image_name`].
const NAME_HASH_HEX: usize = 12;
/// What every image name starts with.
const IMAGE_NAME_PREFIX: &str = "banlieue";
/// The image name's separator.
const NAME_SEPARATOR: char = '-';
/// The longest image name the service accepts.
const MAX_IMAGE_NAME_LEN: usize = banlieue_aws::lambda_microvms::MAX_IMAGE_NAME_LEN;
/// The staging object's extension.
const STAGING_EXTENSION: &str = ".zip";
/// The managed base images' owner in an image ARN.
const AWS_OWNED_ACCOUNT: &str = "aws";
/// Region prefixes of the AWS partitions other than `aws`.
const CHINA_REGION_PREFIX: &str = "cn-";
const GOV_CLOUD_REGION_PREFIX: &str = "us-gov-";
const PARTITION_AWS: &str = "aws";
const PARTITION_CHINA: &str = "aws-cn";
const PARTITION_GOV_CLOUD: &str = "aws-us-gov";
/// HTTP status of a read the policy refuses.
const STATUS_FORBIDDEN: u16 = 403;
/// The image description every published image carries.
const IMAGE_DESCRIPTION: &str = "banlieue VMImage";
/// Separates the inputs hashed into a client token.
const TOKEN_FIELD_SEPARATOR: char = '\n';

// ----- errors -----------------------------------------------------------------

/// The termination message's error code (the phase E contract).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorCode {
    /// A flag is missing or malformed, or the service refused a value.
    InvalidArgument,
    /// The build context could not be fetched.
    SourceFetchFailed,
    /// The context is not the one the digest declares: nothing was sent.
    ChecksumMismatch,
    /// The context could not be staged in S3.
    StagingFailed,
    /// STS, S3 or the service refused the identity or the action.
    AccessDenied,
    /// An account quota (images, versions) is full.
    QuotaExceeded,
    /// A version's build failed.
    BuildFailed,
    /// A version did not build within the deadline.
    BuildTimedOut,
    /// The pinned base image version is unknown, gone or recalled.
    BaseImageUnavailable,
    /// The image is not this `Provider`'s (or this `VMImage`'s).
    NotOwned,
    /// Any other service failure.
    ApiError,
}

impl ErrorCode {
    /// The code as the termination message writes it.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InvalidArgument => "InvalidArgument",
            Self::SourceFetchFailed => "SourceFetchFailed",
            Self::ChecksumMismatch => "ChecksumMismatch",
            Self::StagingFailed => "StagingFailed",
            Self::AccessDenied => "AccessDenied",
            Self::QuotaExceeded => "QuotaExceeded",
            Self::BuildFailed => "BuildFailed",
            Self::BuildTimedOut => "BuildTimedOut",
            Self::BaseImageUnavailable => "BaseImageUnavailable",
            Self::NotOwned => "NotOwned",
            Self::ApiError => "ApiError",
        }
    }
}

/// What can stop a publish, a prune or a delete.
#[derive(Debug, thiserror::Error)]
pub enum PublishError {
    /// A flag is missing or malformed, or a request was refused before
    /// sending.
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
    /// The context could not be fetched.
    #[error("fetching the build context: {0}")]
    SourceFetchFailed(String),
    /// The context is not the one the digest declares.
    #[error("the build context's SHA-256 is {actual}, not the declared {expected}")]
    ChecksumMismatch {
        /// The declared digest (hex).
        expected: String,
        /// What the context hashes to (hex).
        actual: String,
    },
    /// S3 failed staging the context.
    #[error("staging the build context: {0}")]
    StagingFailed(String),
    /// The identity or the action was refused.
    #[error("access denied: {0}")]
    AccessDenied(String),
    /// A quota is full.
    #[error("quota exceeded: {0}")]
    QuotaExceeded(String),
    /// A build failed; the message holds the service's reason.
    #[error("the image build failed: {0}")]
    BuildFailed(String),
    /// A build outlived its deadline.
    #[error("timed out waiting for {0}")]
    BuildTimedOut(String),
    /// The base image version cannot be built on.
    #[error("the base image is unavailable: {0}")]
    BaseImageUnavailable(String),
    /// The image belongs to someone else.
    #[error("not owned: {0}")]
    NotOwned(String),
    /// Any other service failure.
    #[error("aws: {0}")]
    Api(String),
}

impl PublishError {
    /// The termination message's code for this error.
    #[must_use]
    pub fn code(&self) -> ErrorCode {
        match self {
            Self::InvalidArgument(_) => ErrorCode::InvalidArgument,
            Self::SourceFetchFailed(_) => ErrorCode::SourceFetchFailed,
            Self::ChecksumMismatch { .. } => ErrorCode::ChecksumMismatch,
            Self::StagingFailed(_) => ErrorCode::StagingFailed,
            Self::AccessDenied(_) => ErrorCode::AccessDenied,
            Self::QuotaExceeded(_) => ErrorCode::QuotaExceeded,
            Self::BuildFailed(_) => ErrorCode::BuildFailed,
            Self::BuildTimedOut(_) => ErrorCode::BuildTimedOut,
            Self::BaseImageUnavailable(_) => ErrorCode::BaseImageUnavailable,
            Self::NotOwned(_) => ErrorCode::NotOwned,
            Self::Api(_) => ErrorCode::ApiError,
        }
    }

    /// A Lambda MicroVMs (or STS) error, typed: refused identity or action
    /// is [`Self::AccessDenied`], a full quota [`Self::QuotaExceeded`], a
    /// request refused before sending [`Self::InvalidArgument`], anything
    /// else [`Self::Api`].
    #[must_use]
    pub fn from_aws(error: &banlieue_aws::Error) -> Self {
        use banlieue_aws::Error as E;
        let text = error.to_string();
        match error {
            E::Forbidden(_) | E::Unauthenticated(_) => Self::AccessDenied(text),
            E::QuotaExceeded(_) => Self::QuotaExceeded(text),
            E::Invalid(_) => Self::InvalidArgument(text),
            _ => Self::Api(text),
        }
    }

    /// An S3 error while staging: a refused identity or action is
    /// [`Self::AccessDenied`], anything else [`Self::StagingFailed`].
    #[must_use]
    pub fn from_s3(error: &banlieue_aws::Error) -> Self {
        use banlieue_aws::Error as E;
        match error {
            E::Forbidden(_) | E::Unauthenticated(_) => Self::AccessDenied(error.to_string()),
            _ => Self::StagingFailed(error.to_string()),
        }
    }
}

fn aws(error: banlieue_aws::Error) -> PublishError {
    PublishError::from_aws(&error)
}

fn s3_error(error: banlieue_aws::Error) -> PublishError {
    PublishError::from_s3(&error)
}

// ----- the context ------------------------------------------------------------

/// Where the build context comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ContextSource {
    /// An `https://` URL, checked against the declared digest.
    Https(String),
    /// An OCI artifact pinned by digest (`<repository>@sha256:<hex>`).
    Oci(String),
}

/// Fetches a build context into memory.
#[async_trait]
pub trait ContextFetcher: Send + Sync {
    /// The context's bytes.
    ///
    /// # Errors
    /// [`PublishError::SourceFetchFailed`] when it cannot be fetched or is
    /// larger than [`MAX_CONTEXT_BYTES`]; [`PublishError::InvalidArgument`]
    /// for a source this fetcher does not take.
    async fn fetch(&self, source: &ContextSource) -> Result<Vec<u8>, PublishError>;
}

/// The SHA-256 of `bytes`, lowercase hex.
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex_encode(&Sha256::digest(bytes))
}

/// `checksum` as 64 lowercase hex characters: a `sha256:` prefix and any
/// case are accepted.
///
/// # Errors
/// [`PublishError::InvalidArgument`] when what remains is not 64 hex
/// characters.
pub fn normalize_checksum(checksum: &str) -> Result<String, PublishError> {
    let trimmed = checksum.trim();
    let hex = trimmed
        .strip_prefix(SHA256_PREFIX)
        .unwrap_or(trimmed)
        .to_ascii_lowercase();
    if hex.len() != SHA256_HEX_LEN || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(PublishError::InvalidArgument(
            "--checksum must be sha256: and 64 hex characters".to_string(),
        ));
    }
    Ok(hex)
}

// ----- names ------------------------------------------------------------------

/// The AWS partition of `region`.
#[must_use]
pub fn partition_of(region: &str) -> &'static str {
    if region.starts_with(CHINA_REGION_PREFIX) {
        return PARTITION_CHINA;
    }
    if region.starts_with(GOV_CLOUD_REGION_PREFIX) {
        return PARTITION_GOV_CLOUD;
    }
    PARTITION_AWS
}

/// The ARN of the AWS-managed base image `base_image` in `region`:
/// `arn:<partition>:lambda:<region>:aws:microvm-image:<base_image>`.
#[must_use]
pub fn managed_base_image_arn(region: &str, base_image: &str) -> String {
    format!(
        "arn:{}:lambda:{region}:{AWS_OWNED_ACCOUNT}:microvm-image:{base_image}",
        partition_of(region)
    )
}

/// The `banlieue-provider` tag value of the `Provider`
/// `provider_namespace/provider`: `<namespace>.<name>`.
#[must_use]
pub fn provider_tag(provider_namespace: &str, provider: &str) -> String {
    format!("{provider_namespace}.{provider}")
}

/// The image name for one size of one `VMImage` on one `Provider`:
/// `banlieue-<VMImage name>-<size>-<hash>`, at most 64 characters of
/// `[a-zA-Z0-9-]`. The name part is cut to fit; the hash (12 hex of the
/// SHA-256 of the `Provider` and the cluster-scoped `VMImage`'s name) keeps
/// two `VMImage`s, or two `Provider`s, from sharing a name. Deterministic,
/// so a restarted Job finds the image it created.
#[must_use]
pub fn image_name(
    provider_namespace: &str,
    provider: &str,
    vmimage_name: &str,
    size: u32,
) -> String {
    let identity = format!("{provider_namespace}/{provider}/{vmimage_name}");
    let hash: String = sha256_hex(identity.as_bytes())
        .chars()
        .take(NAME_HASH_HEX)
        .collect();
    let tail = format!("{NAME_SEPARATOR}{size}{NAME_SEPARATOR}{hash}");
    let head = format!("{IMAGE_NAME_PREFIX}{NAME_SEPARATOR}");
    let room = MAX_IMAGE_NAME_LEN.saturating_sub(head.len() + tail.len());
    let middle: String = vmimage_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c
            } else {
                NAME_SEPARATOR
            }
        })
        .take(room)
        .collect();
    let middle = middle.trim_end_matches(NAME_SEPARATOR);
    if middle.is_empty() {
        return format!("{IMAGE_NAME_PREFIX}{tail}");
    }
    format!("{head}{middle}{tail}")
}

/// The staging key for the context with digest `hex`, under the `Provider`'s
/// own prefix: `<provider>/sha256-<hex>.zip`.
#[must_use]
pub fn staging_key(provider: &str, hex: &str) -> String {
    format!("{provider}/sha256-{hex}{STAGING_EXTENSION}")
}

// ----- the plan ---------------------------------------------------------------

/// Which runtime hooks the guest serves.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RuntimeHooks {
    /// `/run`.
    pub run: bool,
    /// `/suspend`.
    pub suspend: bool,
    /// `/resume`.
    pub resume: bool,
    /// `/terminate`.
    pub terminate: bool,
}

/// Everything one publish needs, from the Job's flags.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublishPlan {
    /// The region.
    pub region: String,
    /// The `Provider`'s namespace.
    pub provider_namespace: String,
    /// The `Provider`'s name.
    pub provider: String,
    /// The `VMImage`'s name.
    pub vmimage_name: String,
    /// The `VMImage`'s `metadata.uid`: the owner tag.
    pub vmimage_uid: String,
    /// Where the context comes from.
    pub source: ContextSource,
    /// The context's SHA-256, lowercase hex.
    pub checksum_hex: String,
    /// The admin's staging bucket.
    pub staging_bucket: String,
    /// The role the build assumes.
    pub build_role_arn: String,
    /// A customer-managed key for the image.
    pub kms_key_arn: Option<String>,
    /// The one architecture built.
    pub architecture: Architecture,
    /// The managed base image name (`al2023-1`).
    pub base_image: String,
    /// The base image version, pinned.
    pub base_image_version: String,
    /// The hooks' port.
    pub port: u16,
    /// The runtime hooks the guest serves.
    pub hooks: RuntimeHooks,
    /// Seconds the build waits for `/ready`; the service's default when
    /// unset.
    pub ready_timeout_seconds: Option<u32>,
    /// One image per size, baseline memory in MiB.
    pub sizes: Vec<u32>,
    /// The `Provider`'s extra tags; banlieue's own always win.
    pub extra_tags: BTreeMap<String, String>,
}

impl PublishPlan {
    /// Checks what the flags cannot: at least one size, none zero or
    /// repeated, a valid image name for each, and a source this Job can
    /// fetch.
    ///
    /// # Errors
    /// [`PublishError::InvalidArgument`] naming the first rule broken.
    pub fn validate(&self) -> Result<(), PublishError> {
        let invalid = |m: &str| Err(PublishError::InvalidArgument(m.to_string()));
        if self.sizes.is_empty() {
            return invalid("at least one --size is required");
        }
        let mut seen = std::collections::BTreeSet::new();
        for size in &self.sizes {
            if *size == 0 || !seen.insert(*size) {
                return invalid("each --size must be a distinct, non-zero MiB value");
            }
            if !is_image_name(&self.image_name(*size)) {
                return invalid("the VMImage and Provider names give no valid image name");
            }
        }
        if self.vmimage_uid.trim().is_empty() {
            return invalid("--vmimage-uid is required");
        }
        if let ContextSource::Oci(reference) = &self.source {
            return Err(PublishError::InvalidArgument(format!(
                "--source-oci {reference}: fetching a build context from an OCI registry is \
                 not supported yet; publish the context at an https:// URL and name it with \
                 --source-url and --checksum"
            )));
        }
        Ok(())
    }

    /// The image name for `size` ([`image_name`]).
    #[must_use]
    pub fn image_name(&self, size: u32) -> String {
        image_name(
            &self.provider_namespace,
            &self.provider,
            &self.vmimage_name,
            size,
        )
    }

    /// The `banlieue-provider` tag value.
    #[must_use]
    pub fn provider_tag(&self) -> String {
        provider_tag(&self.provider_namespace, &self.provider)
    }

    /// The staging key of this context.
    #[must_use]
    pub fn staging_key(&self) -> String {
        staging_key(&self.provider, &self.checksum_hex)
    }

    /// The base image's ARN.
    #[must_use]
    pub fn base_image_arn(&self) -> String {
        managed_base_image_arn(&self.region, &self.base_image)
    }

    /// Every tag on the image of `size`: the extra tags, then the ownership
    /// tags, the digest and the size, which always win.
    ///
    /// # Errors
    /// [`PublishError::InvalidArgument`] when an extra tag is refused (a
    /// `banlieue-` or `aws:` key, or one AWS would refuse).
    pub fn tags(&self, size: u32) -> Result<BTreeMap<String, String>, PublishError> {
        let size = size.to_string();
        OwnershipTags::new(
            &self.vmimage_uid,
            OWNER_KIND_VMIMAGE,
            &self.provider_namespace,
            &self.provider,
        )
        .merged_under(
            &banlieue_aws::tags::Ec2TagRules,
            &self.extra_tags,
            &[
                (TAG_SOURCE_SHA256, self.checksum_hex.as_str()),
                (TAG_SIZE, size.as_str()),
            ],
        )
        .map_err(|e| PublishError::InvalidArgument(e.to_string()))
    }

    /// The tags a new version of an existing image rewrites: the digest and
    /// the size. The ownership tags were set when the image was created and
    /// are never sent again, so the publisher's policy needs no grant to
    /// write them on an image that exists.
    #[must_use]
    pub fn retags(&self, size: u32) -> BTreeMap<String, String> {
        BTreeMap::from([
            (TAG_SOURCE_SHA256.to_string(), self.checksum_hex.clone()),
            (TAG_SIZE.to_string(), size.to_string()),
        ])
    }

    /// The hooks sent with every version.
    #[must_use]
    pub fn service_hooks(&self) -> Hooks {
        let state = |on: bool| {
            Some(if on {
                HookState::Enabled
            } else {
                HookState::Disabled
            })
        };
        Hooks {
            port: self.port,
            microvm: Some(MicrovmHooks {
                run: state(self.hooks.run),
                resume: state(self.hooks.resume),
                suspend: state(self.hooks.suspend),
                terminate: state(self.hooks.terminate),
                ..MicrovmHooks::default()
            }),
            image: Some(MicrovmImageHooks {
                ready: Some(HookState::Enabled),
                ready_timeout_seconds: self.ready_timeout_seconds,
                ..MicrovmImageHooks::default()
            }),
        }
    }

    /// The build configuration of `size`, with a client token derived from
    /// every input, what the tags are made from included, and `salt` (a
    /// failed version's number, so a retry after a failure is a new build).
    ///
    /// The owner's UID matters: the service remembers a token long after its
    /// image is deleted and refuses it with other parameters, so a `VMImage`
    /// made again under the same name must not send the old one's token.
    #[must_use]
    pub fn config(&self, size: u32, salt: &str) -> MicrovmImageConfig {
        let mut config = MicrovmImageConfig {
            base_image_arn: self.base_image_arn(),
            base_image_version: Some(self.base_image_version.clone()),
            build_role_arn: self.build_role_arn.clone(),
            code_artifact_uri: format!("s3://{}/{}", self.staging_bucket, self.staging_key()),
            architecture: Some(self.architecture.clone()),
            minimum_memory_mib: Some(size),
            description: Some(format!("{IMAGE_DESCRIPTION} {}", self.vmimage_name)),
            hooks: Some(self.service_hooks()),
            kms_key_identifier: self.kms_key_arn.clone(),
            ..MicrovmImageConfig::default()
        };
        let fields = [
            self.image_name(size),
            self.checksum_hex.clone(),
            format!("{config:?}"),
            self.vmimage_uid.clone(),
            self.provider_namespace.clone(),
            self.provider.clone(),
            format!("{:?}", self.extra_tags),
            salt.to_string(),
        ];
        let sep = TOKEN_FIELD_SEPARATOR.to_string();
        config.client_token = Some(sha256_hex(fields.join(&sep).as_bytes()));
        config
    }
}

/// How long to wait, and how often to look.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Timings {
    /// Between reads of a build in flight.
    pub poll_interval: Duration,
    /// How long one version may take to build.
    pub build_deadline: Duration,
}

impl Default for Timings {
    fn default() -> Self {
        Self {
            poll_interval: DEFAULT_POLL_INTERVAL,
            build_deadline: DEFAULT_BUILD_DEADLINE,
        }
    }
}

// ----- publish ----------------------------------------------------------------

/// What one size needs, decided from what exists.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Step {
    /// The version built for this digest: nothing to do.
    Reuse { arn: String, version: String },
    /// The version for this digest is building: wait for it.
    Wait { arn: String, version: String },
    /// No image: create one.
    Create,
    /// The image exists: a new version, with the token salted by `salt`.
    Update { arn: String, salt: String },
}

/// A version's number as a sortable pair (`2.0` is `(2, 0)`); anything else
/// sorts first.
fn version_key(version: &str) -> (u64, u64) {
    let mut parts = version.split('.');
    let major = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
    let minor = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
    (major, minor)
}

/// The newest of `versions`.
fn newest(versions: Vec<MicrovmImageVersion>) -> Option<MicrovmImageVersion> {
    versions
        .into_iter()
        .max_by_key(|v| version_key(&v.image_version))
}

/// Whether `version` was built from what `plan` asks for at `size` (the
/// fields the service reports back; absent ones are not held against it).
fn built_as_planned(version: &MicrovmImageVersion, plan: &PublishPlan, size: u32) -> bool {
    version
        .base_image_version
        .as_deref()
        .is_some_and(|recorded| base_version_covers(&plan.base_image_version, recorded))
        && version.minimum_memory_mib.is_none_or(|m| m == size)
        && (version.architectures.is_empty() || version.architectures.contains(&plan.architecture))
}

/// The image named `name`, if any, with its tags (read with `ListTags` when
/// the listing leaves them out).
async fn find_image(
    api: &dyn LambdaMicrovmsApi,
    name: &str,
) -> Result<Option<MicrovmImage>, PublishError> {
    let found = api
        .list_microvm_images(Some(name))
        .await
        .map_err(aws)?
        .into_iter()
        .find(|i| i.name == name);
    let Some(mut image) = found else {
        return Ok(None);
    };
    if image.tags.is_empty() {
        image.tags = api.list_tags(&image.image_arn).await.map_err(aws)?;
    }
    Ok(Some(image))
}

/// Refuses an image that is not this `Provider`'s and this `VMImage`'s.
fn check_ours(image: &MicrovmImage, plan: &PublishPlan) -> Result<(), PublishError> {
    let provider = image.tags.get(TAG_PROVIDER).map(String::as_str);
    let owner = image.tags.get(TAG_OWNER_UID).map(String::as_str);
    if provider == Some(plan.provider_tag().as_str()) && owner == Some(plan.vmimage_uid.as_str()) {
        return Ok(());
    }
    Err(PublishError::NotOwned(format!(
        "image {} exists and is not tagged {TAG_PROVIDER}={} and {TAG_OWNER_UID}={}; left alone",
        image.image_arn,
        plan.provider_tag(),
        plan.vmimage_uid
    )))
}

/// Decides what `size` needs.
async fn decide(
    api: &dyn LambdaMicrovmsApi,
    plan: &PublishPlan,
    size: u32,
) -> Result<Step, PublishError> {
    let Some(image) = find_image(api, &plan.image_name(size)).await? else {
        return Ok(Step::Create);
    };
    check_ours(&image, plan)?;
    let arn = image.image_arn.clone();
    let same_digest =
        image.tags.get(TAG_SOURCE_SHA256).map(String::as_str) == Some(plan.checksum_hex.as_str());
    if !same_digest {
        return Ok(Step::Update {
            arn,
            salt: String::new(),
        });
    }
    let versions = api.list_microvm_image_versions(&arn).await.map_err(aws)?;
    let Some(latest) = newest(versions) else {
        return Ok(Step::Update {
            arn,
            salt: String::new(),
        });
    };
    let version = latest.image_version.clone();
    match latest.state {
        MicrovmImageVersionState::Pending | MicrovmImageVersionState::InProgress => {
            Ok(Step::Wait { arn, version })
        }
        MicrovmImageVersionState::Successful
            if latest.is_runnable() && built_as_planned(&latest, plan, size) =>
        {
            Ok(Step::Reuse { arn, version })
        }
        MicrovmImageVersionState::Failed => {
            info!(image = %arn, %version, "the last build of this digest failed; building again");
            Ok(Step::Update { arn, salt: version })
        }
        _ => Ok(Step::Update {
            arn,
            salt: String::new(),
        }),
    }
}

/// Checks the pinned base image version can be built on. A policy that
/// refuses the read leaves the check to the build.
async fn check_base(api: &dyn LambdaMicrovmsApi, plan: &PublishPlan) -> Result<(), PublishError> {
    let base = plan.base_image_arn();
    let versions = match api.list_managed_microvm_image_versions(&base).await {
        Ok(versions) => versions,
        Err(e) if e.is_not_found() => {
            return Err(PublishError::BaseImageUnavailable(format!(
                "base image {} does not exist in {}",
                plan.base_image, plan.region
            )));
        }
        Err(e) if e.fault().is_some_and(|f| f.status == STATUS_FORBIDDEN) => {
            warn!(error = %e, "the policy refuses reading the base image's versions; the build will check");
            return Ok(());
        }
        Err(e) => return Err(aws(e)),
    };
    let unavailable = |why: &str| {
        Err(PublishError::BaseImageUnavailable(format!(
            "base image {} version {} {why}",
            plan.base_image, plan.base_image_version
        )))
    };
    let Some(found) = versions
        .iter()
        .find(|v| v.image_version == plan.base_image_version)
    else {
        return unavailable("does not exist");
    };
    if found.status == Some(ManagedImageVersionStatus::Recalled) {
        return unavailable("is recalled");
    }
    if !found.architectures.is_empty() && !found.architectures.contains(&plan.architecture) {
        return unavailable(&format!("is not built for {}", plan.architecture));
    }
    if found.status == Some(ManagedImageVersionStatus::Deprecated) {
        warn!(base = %plan.base_image, version = %plan.base_image_version, "the base image version is deprecated");
    }
    Ok(())
}

/// Stages the context: nothing when the object is there; otherwise fetched,
/// its digest checked before anything is sent, and uploaded.
async fn stage(
    s3: &dyn S3Api,
    fetcher: &dyn ContextFetcher,
    plan: &PublishPlan,
) -> Result<(), PublishError> {
    let key = plan.staging_key();
    match s3.object_size(&key).await {
        Ok(Some(_)) => {
            info!(%key, "the build context is already staged; not fetching it");
            return Ok(());
        }
        Ok(None) => {}
        Err(e) if e.fault().is_some_and(|f| f.status == STATUS_FORBIDDEN) => {
            warn!("the policy refuses reading the staging object; uploading it");
        }
        Err(e) => return Err(s3_error(e)),
    }
    let context = fetcher.fetch(&plan.source).await?;
    let actual = sha256_hex(&context);
    if actual != plan.checksum_hex {
        return Err(PublishError::ChecksumMismatch {
            expected: plan.checksum_hex.clone(),
            actual,
        });
    }
    if context.is_empty() {
        return Err(PublishError::SourceFetchFailed(
            "the build context is empty".to_string(),
        ));
    }
    upload(s3, &key, context).await?;
    info!(%key, "the build context is staged");
    Ok(())
}

/// A multipart upload of `body` to `key`. An upload left in flight by an
/// earlier run is aborted first: a context is small, so it is sent again.
async fn upload(s3: &dyn S3Api, key: &str, body: Vec<u8>) -> Result<(), PublishError> {
    match s3.find_multipart_upload(key).await {
        Ok(Some(stale)) => s3
            .abort_multipart_upload(key, &stale)
            .await
            .map_err(s3_error)?,
        Ok(None) => {}
        Err(e) if e.fault().is_some_and(|f| f.status == STATUS_FORBIDDEN) => {}
        Err(e) => return Err(s3_error(e)),
    }
    let upload_id = s3.create_multipart_upload(key).await.map_err(s3_error)?;
    let mut parts = Vec::new();
    for (number, chunk) in (1u32..).zip(body.chunks(STAGING_PART_BYTES)) {
        let etag = s3
            .upload_part(key, &upload_id, number, chunk.to_vec())
            .await
            .map_err(s3_error)?;
        parts.push((number, etag));
    }
    s3.complete_multipart_upload(key, &upload_id, &parts)
        .await
        .map_err(s3_error)
}

/// The version a create or update started.
fn started_version(image: &MicrovmImage) -> Result<String, PublishError> {
    image.image_version.clone().ok_or_else(|| {
        PublishError::Api(format!(
            "the service named no version for {}",
            image.image_arn
        ))
    })
}

/// Whether image `arn` is building or settling (`CREATING`, `UPDATING`).
async fn image_busy(api: &dyn LambdaMicrovmsApi, arn: &str) -> Result<bool, PublishError> {
    Ok(api
        .get_microvm_image(arn)
        .await
        .map_err(aws)?
        .is_some_and(|image| {
            matches!(
                image.state,
                MicrovmImageState::Creating | MicrovmImageState::Updating
            )
        }))
}

/// Waits until image `arn` is neither building nor settling from a version
/// delete.
async fn await_idle(
    api: &dyn LambdaMicrovmsApi,
    arn: &str,
    timings: Timings,
) -> Result<(), PublishError> {
    let until = Instant::now() + timings.build_deadline;
    loop {
        let Some(image) = api.get_microvm_image(arn).await.map_err(aws)? else {
            return Ok(());
        };
        if !matches!(
            image.state,
            MicrovmImageState::Creating | MicrovmImageState::Updating
        ) {
            return Ok(());
        }
        if Instant::now() >= until {
            return Err(PublishError::BuildTimedOut(format!(
                "the build in flight on {arn} to finish"
            )));
        }
        tokio::time::sleep(timings.poll_interval).await;
    }
}

/// Starts the build `step` asks for; returns the image and its version.
async fn start(
    api: &dyn LambdaMicrovmsApi,
    plan: &PublishPlan,
    size: u32,
    step: Step,
    timings: Timings,
) -> Result<(String, String), PublishError> {
    match step {
        Step::Reuse { arn, version } | Step::Wait { arn, version } => Ok((arn, version)),
        Step::Create => {
            let request = CreateMicrovmImageRequest {
                name: plan.image_name(size),
                tags: plan.tags(size)?,
                config: plan.config(size, ""),
            };
            let image = api.create_microvm_image(&request).await.map_err(aws)?;
            let version = started_version(&image)?;
            info!(image = %image.image_arn, %version, size, "image created");
            Ok((image.image_arn, version))
        }
        Step::Update { arn, salt } => {
            let request = UpdateMicrovmImageRequest {
                image_arn: arn.clone(),
                config: plan.config(size, &salt),
            };
            let image = match api.update_microvm_image(&request).await {
                Ok(image) => image,
                Err(e) => {
                    // A busy image is refused with a conflict or, measured,
                    // a validation error: ask the image rather than the text.
                    if !e.is_conflict() && !image_busy(api, &arn).await? {
                        return Err(aws(e));
                    }
                    info!(image = %arn, "the image is busy; waiting for it");
                    await_idle(api, &arn, timings).await?;
                    api.update_microvm_image(&request).await.map_err(aws)?
                }
            };
            let version = started_version(&image)?;
            // The digest moves to the new version.
            api.tag_resource(&arn, &plan.retags(size))
                .await
                .map_err(aws)?;
            info!(image = %arn, %version, size, "image version started");
            Ok((arn, version))
        }
    }
}

/// Polls version `version` of `arn` until it is `SUCCESSFUL`.
async fn await_version(
    api: &dyn LambdaMicrovmsApi,
    arn: &str,
    version: &str,
    timings: Timings,
) -> Result<MicrovmImageVersion, PublishError> {
    let until = Instant::now() + timings.build_deadline;
    loop {
        if let Some(v) = api
            .get_microvm_image_version(arn, version)
            .await
            .map_err(aws)?
        {
            match v.state {
                MicrovmImageVersionState::Successful => return Ok(v),
                MicrovmImageVersionState::Failed => {
                    return Err(PublishError::BuildFailed(format!(
                        "{arn} version {version}: {}",
                        v.state_reason.as_deref().unwrap_or("no reason given")
                    )));
                }
                MicrovmImageVersionState::Deleting
                | MicrovmImageVersionState::Deleted
                | MicrovmImageVersionState::DeleteFailed => {
                    return Err(PublishError::BuildFailed(format!(
                        "{arn} version {version} is {} while building",
                        v.state
                    )));
                }
                _ => {}
            }
        }
        if Instant::now() >= until {
            return Err(PublishError::BuildTimedOut(format!(
                "{arn} version {version} to build"
            )));
        }
        tokio::time::sleep(timings.poll_interval).await;
    }
}

/// Publishes `plan`: one image per size, built from the context (see the
/// module docs for the order and what is adopted).
///
/// # Errors
/// Any [`PublishError`]; what was created stays, for the retry to adopt.
pub async fn publish(
    api: &dyn LambdaMicrovmsApi,
    s3: &dyn S3Api,
    fetcher: &dyn ContextFetcher,
    plan: &PublishPlan,
    timings: Timings,
) -> Result<LambdaMicrovmImages, PublishError> {
    plan.validate()?;
    check_base(api, plan).await?;

    let mut steps = Vec::with_capacity(plan.sizes.len());
    for size in &plan.sizes {
        steps.push((*size, decide(api, plan, *size).await?));
    }
    let builds = steps
        .iter()
        .any(|(_, step)| matches!(step, Step::Create | Step::Update { .. }));
    if builds {
        stage(s3, fetcher, plan).await?;
    }

    let mut started = Vec::with_capacity(steps.len());
    for (size, step) in steps {
        let (arn, version) = start(api, plan, size, step, timings).await?;
        started.push((size, arn, version));
    }

    let mut images = Vec::with_capacity(started.len());
    for (size, arn, version) in started {
        let built = await_version(api, &arn, &version, timings).await?;
        info!(image = %arn, %version, size, "image version built");
        images.push(LambdaMicrovmImage {
            size,
            image_arn: arn,
            version,
            source_digest: Some(format!("{SHA256_PREFIX}{}", plan.checksum_hex)),
            base_version: built
                .base_image_version
                .or_else(|| Some(plan.base_image_version.clone())),
        });
    }

    if builds && let Err(e) = s3.delete_object(&plan.staging_key()).await {
        warn!(error = %e, "could not delete the staging object; it is left for the bucket's lifecycle");
    }
    Ok(LambdaMicrovmImages { images })
}

// ----- prune and delete -------------------------------------------------------

/// What a prune or delete removed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Deleted {
    /// Versions deleted.
    pub versions: usize,
    /// Images deleted.
    pub images: usize,
}

/// Whose images a prune or delete may touch: this `Provider`'s, built for
/// this `VMImage`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImageOwner<'a> {
    /// The [`TAG_PROVIDER`] value, [`provider_tag`].
    pub provider_tag: &'a str,
    /// The `VMImage`'s `metadata.uid`, the [`TAG_OWNER_UID`] value.
    pub vmimage_uid: &'a str,
}

/// The image `arn` with its tags, when it exists and is `owner`'s;
/// `Ok(None)` when it is gone.
async fn owned_image(
    api: &dyn LambdaMicrovmsApi,
    arn: &str,
    owner: &ImageOwner<'_>,
) -> Result<Option<MicrovmImage>, PublishError> {
    banlieue_aws::lambda_microvms::check_image_arn(arn).map_err(aws)?;
    let Some(mut image) = api.get_microvm_image(arn).await.map_err(aws)? else {
        return Ok(None);
    };
    if image.tags.is_empty() {
        image.tags = match api.list_tags(arn).await {
            Ok(tags) => tags,
            Err(e) if e.is_not_found() => return Ok(None),
            Err(e) => return Err(aws(e)),
        };
    }
    let provider = image.tags.get(TAG_PROVIDER).map(String::as_str);
    let uid = image.tags.get(TAG_OWNER_UID).map(String::as_str);
    if owner.vmimage_uid.is_empty()
        || provider != Some(owner.provider_tag)
        || uid != Some(owner.vmimage_uid)
    {
        return Err(PublishError::NotOwned(format!(
            "image {arn} is not tagged {TAG_PROVIDER}={} and {TAG_OWNER_UID}={}; left alone",
            owner.provider_tag, owner.vmimage_uid
        )));
    }
    Ok(Some(image))
}

/// The versions of `arn`, oldest first; none when the image is gone.
async fn versions_of(
    api: &dyn LambdaMicrovmsApi,
    arn: &str,
) -> Result<Vec<MicrovmImageVersion>, PublishError> {
    let mut versions = match api.list_microvm_image_versions(arn).await {
        Ok(versions) => versions,
        Err(e) if e.is_not_found() => return Ok(Vec::new()),
        Err(e) => return Err(aws(e)),
    };
    versions.sort_by_key(|v| version_key(&v.image_version));
    Ok(versions)
}

/// Deletes version `version` of `arn` once the image is idle. A conflict
/// (the image went busy between the read and the delete) waits once more.
async fn delete_version(
    api: &dyn LambdaMicrovmsApi,
    arn: &str,
    version: &str,
    timings: Timings,
) -> Result<(), PublishError> {
    await_idle(api, arn, timings).await?;
    match api.delete_microvm_image_version(arn, version).await {
        Ok(()) => Ok(()),
        Err(e) if e.is_conflict() => {
            await_idle(api, arn, timings).await?;
            api.delete_microvm_image_version(arn, version)
                .await
                .map_err(aws)
        }
        Err(e) => Err(aws(e)),
    }
}

/// Deletes image `arn` once it is idle, taking its last version with it.
async fn delete_image(
    api: &dyn LambdaMicrovmsApi,
    arn: &str,
    timings: Timings,
) -> Result<(), PublishError> {
    await_idle(api, arn, timings).await?;
    match api.delete_microvm_image(arn).await {
        Ok(()) => Ok(()),
        Err(e) if e.is_conflict() => {
            await_idle(api, arn, timings).await?;
            api.delete_microvm_image(arn).await.map_err(aws)
        }
        Err(e) => Err(aws(e)),
    }
}

/// Deletes every version of `arn` except those in `keep` and those still
/// building, when the image is `owner`'s, waiting for the image between
/// deletes.
///
/// # Errors
/// [`PublishError::InvalidArgument`] for no version to keep, none of them
/// existing (nothing is deleted then) or an ARN that is not one;
/// [`PublishError::NotOwned`] for an image of someone else's; any service
/// error.
pub async fn prune(
    api: &dyn LambdaMicrovmsApi,
    owner: &ImageOwner<'_>,
    arn: &str,
    keep: &[String],
    timings: Timings,
) -> Result<Deleted, PublishError> {
    if keep.is_empty() {
        return Err(PublishError::InvalidArgument(
            "prune needs at least one --keep-version".to_string(),
        ));
    }
    let mut deleted = Deleted::default();
    if owned_image(api, arn, owner).await?.is_none() {
        return Ok(deleted);
    }
    let versions = versions_of(api, arn).await?;
    if !versions.iter().any(|v| keep.contains(&v.image_version)) {
        return Err(PublishError::InvalidArgument(format!(
            "none of the versions to keep ({}) exists on {arn}; nothing pruned",
            keep.join(", ")
        )));
    }
    for version in versions {
        if keep.contains(&version.image_version)
            || matches!(
                version.state,
                MicrovmImageVersionState::Pending | MicrovmImageVersionState::InProgress
            )
        {
            continue;
        }
        delete_version(api, arn, &version.image_version, timings).await?;
        info!(image = %arn, version = %version.image_version, "superseded version deleted");
        deleted.versions += 1;
    }
    Ok(deleted)
}

/// Deletes each image of `arns` that is `owner`'s: all but its last
/// version, waiting for the image between deletes, then the image, which
/// takes the last version with it. An image that is gone is success; one of
/// someone else's is left alone, the others are still deleted, and the run
/// ends [`PublishError::NotOwned`].
///
/// # Errors
/// [`PublishError::InvalidArgument`] for no ARN or one that is not an
/// image ARN; [`PublishError::NotOwned`]; any service error.
pub async fn delete(
    api: &dyn LambdaMicrovmsApi,
    owner: &ImageOwner<'_>,
    arns: &[String],
    timings: Timings,
) -> Result<Deleted, PublishError> {
    if arns.is_empty() {
        return Err(PublishError::InvalidArgument(
            "delete needs at least one --image-arn".to_string(),
        ));
    }
    let mut deleted = Deleted::default();
    let mut refused = Vec::new();
    for arn in arns {
        let image = match owned_image(api, arn, owner).await {
            Ok(Some(image)) => image,
            Ok(None) => continue,
            Err(PublishError::NotOwned(why)) => {
                warn!(image = %arn, "{why}");
                refused.push(why);
                continue;
            }
            Err(e) => return Err(e),
        };
        let mut versions = versions_of(api, arn).await?;
        let last = versions.pop();
        for version in versions {
            delete_version(api, arn, &version.image_version, timings).await?;
            deleted.versions += 1;
        }
        delete_image(api, &image.image_arn, timings).await?;
        deleted.versions += usize::from(last.is_some());
        info!(image = %arn, "image deleted");
        deleted.images += 1;
    }
    if !refused.is_empty() {
        return Err(PublishError::NotOwned(refused.join("; ")));
    }
    Ok(deleted)
}

#[cfg(test)]
#[path = "publish_tests.rs"]
mod publish_tests;
