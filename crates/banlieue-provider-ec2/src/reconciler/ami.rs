// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! The decisions behind publishing a `VMImage`'s `Url` source as an AMI
//! (ADR-0162 Decisions 8 and 9), as pure functions, the counterpart of
//! Azure's `gallery.rs`.
//!
//! The `VMImage`'s name is the AMI's name, exactly. Per `Provider` the
//! reconciler reads the AMI of that name ([`classify_ami`]), looks at its
//! publish Job, and asks [`decide_publish`] what to do:
//!
//! | AMI of that name | Publish Job | Action | Row |
//! | --- | --- | --- | --- |
//! | ours, this digest (or none to compare), `available` | any | none | ready, `Reconciled` |
//! | ours, `pending` | any | none | `ImagePending` |
//! | ours, `available`, another digest (a rebuild) | absent | create | ready (old AMI), `Publishing` |
//! | ours, `available`, another digest | running | none | ready (old AMI), `Publishing` |
//! | not ours (a hand-registered AMI) | any | none | ready, `ExistingName` (used as it is, never claimed) |
//! | none | absent | create | `Publishing` |
//! | none, or a rebuild | running | none | `Publishing` |
//! | none, or a rebuild | succeeded | delete Job, recreated next pass | `Publishing` |
//! | none, or a rebuild | failed, retry due | delete Job, recreated next pass | `Publishing` |
//! | none, or a rebuild | failed, not due | none | `PublishFailed` |
//!
//! A ready row's `sourceDigest` is the digest of the AMI it resolves to
//! ([`ami_source_digest`]): the old build's during a rebuild, none for an AMI
//! banlieue did not publish. The controller boots a `Url` image only when that
//! digest is the current build's, so a rebuild's old AMI keeps running guests
//! but launches nothing new, and a foreign AMI is never booted for a build.
//!
//! Nothing here talks to Kubernetes or AWS.

use banlieue_api::banlieue::{BuildArtifactKind, BuildArtifactPhase, BuildArtifactStatus};
use banlieue_aws::publish::ImageSummary;
use banlieue_aws::tags::{TAG_OWNER_UID, digest_from_description};

use super::publish_job::JobState;

/// The algorithm prefix of a digest.
pub const SHA256_PREFIX: &str = "sha256:";
/// Hex characters in a SHA-256 digest.
const SHA256_HEX_LEN: usize = 64;

/// Stable `reason` strings for a `Url` row.
pub mod reasons {
    /// The AMI for the current build exists and is ours.
    pub const RECONCILED: &str = "Reconciled";
    /// The `Provider` declares no `publisher`.
    pub const PUBLISHER_NOT_CONFIGURED: &str = "PublisherNotConfigured";
    /// The `Provider` authenticates with a static access key
    /// (`credentialsRef`), which a publish Job cannot be given (ADR-0185
    /// Decision 6).
    pub const STATIC_KEY_NO_PUBLISH: &str = "StaticKeyPublishUnsupported";
    /// The provider was started without a publish image.
    pub const PUBLISH_NOT_ENABLED: &str = "PublishNotEnabled";
    /// `status.buildArtifact` is missing, `Pending` or `Building`.
    pub const BUILD_PENDING: &str = "BuildPending";
    /// `status.buildArtifact.phase` is `Failed`.
    pub const BUILD_FAILED: &str = "BuildFailed";
    /// The shared build is an ISO, which a cloud cannot boot.
    pub const BUILD_KIND_UNSUPPORTED: &str = "BuildKindUnsupported";
    /// The AMI could not be looked up.
    pub const LOOKUP_FAILED: &str = "LookupFailed";
    /// An AMI of this name exists that banlieue did not publish: used as it is.
    pub const EXISTING_NAME: &str = "ExistingName";
    /// The AMI exists and is not `available` yet.
    pub const IMAGE_PENDING: &str = "ImagePending";
    /// A publish Job is making (or about to make) the AMI.
    pub const PUBLISHING: &str = "Publishing";
    /// The publish Job gave up; it is retried after a back-off.
    pub const PUBLISH_FAILED: &str = "PublishFailed";
}

/// A build ready to publish.
#[derive(Debug)]
pub struct ReadyBuild<'a> {
    /// The build's status.
    pub artifact: &'a BuildArtifactStatus,
    /// The 64 hex characters of its SHA-256, when the builder measured one.
    pub hex: Option<String>,
    /// Whether the image needs NitroTPM (first-boot sealing, ADR-0088).
    pub tpm: bool,
}

impl ReadyBuild<'_> {
    /// `sha256:<hex>`, when known.
    #[must_use]
    pub fn digest(&self) -> Option<String> {
        self.hex.as_ref().map(|h| format!("{SHA256_PREFIX}{h}"))
    }
}

/// The measured SHA-256 of a build as hex, when it is one.
fn hex_of(checksum: &str) -> Option<String> {
    let hex = checksum
        .trim()
        .strip_prefix(SHA256_PREFIX)?
        .to_ascii_lowercase();
    (hex.len() == SHA256_HEX_LEN && hex.bytes().all(|b| b.is_ascii_hexdigit())).then_some(hex)
}

/// Whether the build can be published: `Ok` with what the Job needs, else the
/// reason and message to hold the row with. A build with no checksum (an older
/// image builder) is allowed: the Job hashes the disk itself.
///
/// # Errors
/// `(reason, message)` for a build that is missing, pending, failed, an ISO,
/// or without a file.
pub fn gate_build(
    artifact: Option<&BuildArtifactStatus>,
) -> Result<ReadyBuild<'_>, (&'static str, String)> {
    let Some(artifact) = artifact else {
        return Err((
            reasons::BUILD_PENDING,
            "no build has started yet".to_string(),
        ));
    };
    match artifact.phase {
        BuildArtifactPhase::Pending | BuildArtifactPhase::Building => {
            return Err((
                reasons::BUILD_PENDING,
                "the image is still being built".to_string(),
            ));
        }
        BuildArtifactPhase::Failed => {
            return Err((
                reasons::BUILD_FAILED,
                format!(
                    "the image build failed: {}",
                    artifact.message.as_deref().unwrap_or("no detail")
                ),
            ));
        }
        BuildArtifactPhase::Ready => {}
    }
    if artifact.kind != BuildArtifactKind::CloudImage {
        return Err((
            reasons::BUILD_KIND_UNSUPPORTED,
            "an ISO build cannot be published as an AMI; EC2 needs the raw cloudImage".to_string(),
        ));
    }
    if artifact.file.as_deref().is_none_or(str::is_empty) {
        return Err((
            reasons::BUILD_PENDING,
            "the build has not named its file yet".to_string(),
        ));
    }
    Ok(ReadyBuild {
        artifact,
        hex: artifact.checksum.as_deref().and_then(hex_of),
        tpm: artifact.first_boot_sealing_layer,
    })
}

/// What exists under the `VMImage`'s name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AmiState {
    /// No AMI of that name.
    Missing,
    /// An AMI this `VMImage` published. `digest_matches` is whether it is of
    /// the current build, `None` when there is no digest to compare.
    Ours {
        /// The AMI.
        image: ImageSummary,
        /// Whether its digest tag is the build's.
        digest_matches: Option<bool>,
    },
    /// An AMI of that name banlieue did not publish for this owner.
    Foreign {
        /// The AMI.
        image: ImageSummary,
    },
}

/// Classify `read` for the owner `owner_uid` and the build's digest `hex`.
#[must_use]
pub fn classify_ami(read: Option<&ImageSummary>, owner_uid: &str, hex: Option<&str>) -> AmiState {
    let Some(image) = read else {
        return AmiState::Missing;
    };
    if image.tags.get(TAG_OWNER_UID).map(String::as_str) != Some(owner_uid) {
        return AmiState::Foreign {
            image: image.clone(),
        };
    }
    let digest_matches =
        hex.map(|h| digest_from_description(&image.description).as_deref() == Some(h));
    AmiState::Ours {
        image: image.clone(),
        digest_matches,
    }
}

/// The digest a row may claim for the AMI it resolves to: the one banlieue
/// wrote into that AMI's description when it published it, as
/// `sha256:<hex>`.
///
/// Never the current build's digest: during a rebuild the AMI of this name is
/// still the previous build's, and the controller boots a `Url` image only
/// when the row's digest is the build's, so claiming the build's digest would
/// boot the old disk as the new one. An AMI banlieue did not publish
/// ([`AmiState::Foreign`]) claims none, whatever its description says.
#[must_use]
pub fn ami_source_digest(state: &AmiState) -> Option<String> {
    let AmiState::Ours { image, .. } = state else {
        return None;
    };
    digest_from_description(&image.description).map(|hex| format!("{SHA256_PREFIX}{hex}"))
}

/// What to do with the publish Job.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobAction {
    /// Leave it.
    None,
    /// Create it.
    Create,
    /// Delete it; it is recreated on the next pass if still needed.
    Delete,
}

/// A decision: the Job action and the row's shape.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublishDecision {
    /// What to do with the Job.
    pub action: JobAction,
    /// Whether the row is ready.
    pub ready: bool,
    /// The row's reason.
    pub reason: &'static str,
    /// The row's message.
    pub message: Option<String>,
    /// The AMI the row resolves to, when one is usable now.
    pub image_id: Option<String>,
}

/// The decision for the Job when the AMI is missing or stale.
fn job_decision(job: &JobState) -> (JobAction, &'static str, Option<String>) {
    match job {
        JobState::Absent => (
            JobAction::Create,
            reasons::PUBLISHING,
            Some("publishing the image as an AMI".into()),
        ),
        JobState::Running => (
            JobAction::None,
            reasons::PUBLISHING,
            Some("the publish Job is running".into()),
        ),
        JobState::Succeeded => (
            JobAction::Delete,
            reasons::PUBLISHING,
            Some("the publish Job finished but no current AMI exists; publishing again".into()),
        ),
        JobState::Failed { retry_due: true } => (
            JobAction::Delete,
            reasons::PUBLISHING,
            Some("the publish Job failed; retrying".into()),
        ),
        JobState::Failed { retry_due: false } => (
            JobAction::None,
            reasons::PUBLISH_FAILED,
            Some("the publish Job failed; it is retried after a back-off".into()),
        ),
    }
}

/// Decide what to do. Pure.
#[must_use]
pub fn decide_publish(state: &AmiState, job: &JobState) -> PublishDecision {
    match state {
        AmiState::Foreign { image } => PublishDecision {
            action: JobAction::None,
            ready: image.is_available(),
            reason: if image.is_available() {
                reasons::EXISTING_NAME
            } else {
                reasons::IMAGE_PENDING
            },
            message: Some(
                "an AMI of this name exists that banlieue did not publish: used as it is".into(),
            ),
            image_id: image.is_available().then(|| image.image_id.clone()),
        },
        AmiState::Ours {
            image,
            digest_matches,
        } if *digest_matches != Some(false) => {
            if image.is_available() {
                return PublishDecision {
                    action: JobAction::None,
                    ready: true,
                    reason: reasons::RECONCILED,
                    message: None,
                    image_id: Some(image.image_id.clone()),
                };
            }
            PublishDecision {
                action: JobAction::None,
                ready: false,
                reason: reasons::IMAGE_PENDING,
                message: Some(format!("{} is not available yet", image.image_id)),
                image_id: None,
            }
        }
        AmiState::Ours { image, .. } => {
            // A rebuild: the old AMI keeps launching until the Job swaps it.
            let (action, reason, message) = job_decision(job);
            PublishDecision {
                action,
                ready: image.is_available() && reason != reasons::PUBLISH_FAILED,
                reason,
                message: Some(format!(
                    "the image was rebuilt: {}",
                    message.unwrap_or_default()
                )),
                image_id: image.is_available().then(|| image.image_id.clone()),
            }
        }
        AmiState::Missing => {
            let (action, reason, message) = job_decision(job);
            PublishDecision {
                action,
                ready: false,
                reason,
                message,
                image_id: None,
            }
        }
    }
}

/// What the finalizer does about a delete Job.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeleteDecision {
    /// What to do with the Job.
    pub action: JobAction,
    /// Whether what the `VMImage` published is gone, so the finalizer may go.
    pub done: bool,
    /// The row's message.
    pub message: String,
}

/// Decide what to do about the Job that deletes what a `VMImage` published
/// (ADR-0162 Decision 8). Pure.
#[must_use]
pub fn decide_delete(job: &JobState) -> DeleteDecision {
    let (action, done, message) = match job {
        JobState::Absent => (
            JobAction::Create,
            false,
            "deleting the AMI and snapshot this image published",
        ),
        JobState::Running => (JobAction::None, false, "the delete Job is running"),
        JobState::Succeeded => (
            JobAction::None,
            true,
            "what this image published is deleted",
        ),
        JobState::Failed { retry_due: true } => {
            (JobAction::Delete, false, "the delete Job failed; retrying")
        }
        JobState::Failed { retry_due: false } => (
            JobAction::None,
            false,
            "the delete Job failed; it is retried after a back-off, and the image is kept until it succeeds",
        ),
    };
    DeleteDecision {
        action,
        done,
        message: message.to_string(),
    }
}

#[cfg(test)]
#[path = "ami_tests.rs"]
mod ami_tests;
