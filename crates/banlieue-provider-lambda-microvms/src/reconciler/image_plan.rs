// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! The decisions behind a `VMImage`'s Lambda MicroVM images (ADR-0169
//! Decision 5), as pure functions, the counterpart of EC2's `ami.rs`.
//!
//! # The sizes a `Provider` maps
//!
//! The launch takes no size: a MicroVM's size is its image's (ADR-0168
//! Decision 8), so one image is built per size. The sizes are the distinct
//! values of `spec.capabilities.instanceSizes` that are MicroVM sizes
//! ([`mapped_sizes`]), exactly what the controller looks up: it maps a
//! `VirtualMachine`'s `VMClass` through the same `instanceSizes` entry
//! (`lambda_microvm_size_for`) and boots the row's entry for that size. A
//! class whose mapping is not a MicroVM size is refused on the `Provider`
//! and gets no image. An entry recorded for a size the `Provider` no longer
//! maps stays recorded, so the `VMImage`'s deletion still removes it.
//!
//! # Publishing
//!
//! A size is **stale** ([`stale_sizes`]) when no entry is recorded for it,
//! or its entry was built from another context digest or another base
//! version. Only stale sizes are published, so a size added to the
//! `Provider` builds one image and leaves the others alone, and a new digest
//! rebuilds each as a new version of the same image. [`decide_publish`] then
//! says what to do with the publish Job:
//!
//! | Stale sizes | Publish Job | Action | Reason |
//! | --- | --- | --- | --- |
//! | none | any | none | `Reconciled` |
//! | some | absent | create | `Publishing` |
//! | some | running | none | `Publishing` |
//! | some | succeeded, output read | none; the entries are recorded | `Reconciled` |
//! | some | succeeded, no output | delete, recreated next pass | `Publishing` |
//! | some | failed, retry due | delete, recreated next pass | `Publishing` |
//! | some | failed, not due | none | the Job's error code, else `PublishFailed` |
//!
//! While a rebuild runs, the previous entries stay recorded and the row stays
//! ready, so new machines boot the previous version until the new one is
//! recorded; a failed publish makes the row not ready, as on EC2.
//!
//! # Superseded versions
//!
//! Recording a new version for an image keeps the old one as
//! `<imageArn>:<version>` in the row's `supersededRefs` ([`merge_published`]).
//! Once nothing is stale, [`prune_plans`] picks, per image, the superseded
//! versions no `LambdaMicrovmMachine` names; a prune Job then deletes every
//! version but the recorded one and those machines still run
//! (`--keep-version`), and each pruned version leaves `supersededRefs`.
//!
//! # The base image
//!
//! [`base_check`] reads the pinned base version among the managed base
//! image's versions: `DEPRECATED` sets `BaseImageDeprecated` and the row stays
//! ready; `RECALLED`, gone, or not built for the `Provider`'s architecture
//! sets `BaseImageUnavailable` and the row is not ready.
//!
//! Nothing here talks to Kubernetes or AWS.

use std::collections::{BTreeMap, BTreeSet};

use banlieue_api::aws;
use banlieue_api::banlieue::{
    Architecture, ImageSource, LambdaMicrovmImage, LambdaMicrovmImages, Provider,
};
use banlieue_aws::lambda_microvms::{
    Architecture as AwsArchitecture, ManagedImageVersionStatus, ManagedMicrovmImageVersion,
    MicrovmImageVersion, base_version_covers,
};

use super::publish_job::{ContextSource, JobOutput, JobState, error_codes};

/// The algorithm prefix of a digest.
pub const SHA256_PREFIX: &str = "sha256:";
/// Between an OCI repository and its digest.
const OCI_DIGEST_SEPARATOR: char = '@';
/// The scheme of a context fetched by URL.
const HTTPS_PREFIX: &str = "https://";
/// Between an image ARN and a version in a `supersededRefs` entry.
const VERSION_SEPARATOR: char = ':';
/// The resource type in a MicroVM image ARN, before the name.
const IMAGE_RESOURCE_MARKER: &str = ":microvm-image:";
/// The account AWS-managed base images live in.
const AWS_OWNED_ACCOUNT: &str = "aws";

/// Stable `reason` strings for a `lambda-microvms` row.
pub mod reasons {
    /// Every mapped size has its image recorded.
    pub const RECONCILED: &str = "Reconciled";
    /// The provider was started without a publish image.
    pub const PUBLISH_NOT_ENABLED: &str = "PublishNotEnabled";
    /// The `Provider` declares no `connection.lambdaMicrovms.publisher`.
    pub const PUBLISHER_NOT_CONFIGURED: &str = "PublisherNotConfigured";
    /// The `VMImage`'s architecture is not the `Provider`'s, or the image
    /// named by a `Template` was not built for it.
    pub const ARCHITECTURE_MISMATCH: &str = "ArchitectureMismatch";
    /// The `Provider` maps no `VMClass` to a MicroVM size.
    pub const NO_SIZES_MAPPED: &str = "NoSizesMapped";
    /// The source breaks a rule of its own (an unpinned context, a `ref`
    /// that is not an image ARN).
    pub const INVALID_SOURCE: &str = "InvalidSource";
    /// A `BuildContext` pinned as an OCI artifact: the publish Job fetches
    /// HTTPS URLs only for now, so no Job is started that would fail.
    pub const OCI_CONTEXT_UNSUPPORTED: &str = "OciContextUnsupported";
    /// Only `BuildContext` and `Template` sources are served.
    pub const UNSUPPORTED_SOURCE_KIND: &str = "UnsupportedSourceKind";
    /// A publish Job is building (or about to build) an image.
    pub const PUBLISHING: &str = "Publishing";
    /// The publish Job failed with no error code read.
    pub const PUBLISH_FAILED: &str = "PublishFailed";
    /// The pinned base image version is recalled, gone, or not built for
    /// the architecture.
    pub const BASE_IMAGE_UNAVAILABLE: &str = "BaseImageUnavailable";
    /// The service could not be asked (no client, throttled, unreachable).
    pub const LOOKUP_FAILED: &str = "LookupFailed";
    /// A `Template` image the service does not know, or this role may not
    /// see.
    pub const IMAGE_NOT_FOUND: &str = "ImageNotFound";
    /// A `Template` image with no version that built.
    pub const IMAGE_NOT_BUILT: &str = "ImageNotBuilt";
    /// A `Template` image's version is not `SUCCESSFUL` and `ACTIVE`.
    pub const IMAGE_NOT_RUNNABLE: &str = "ImageNotRunnable";
    /// A `Template` image's version reports no size.
    pub const IMAGE_SIZE_UNKNOWN: &str = "ImageSizeUnknown";
    /// A `Template` image's size is not one the `Provider` maps.
    pub const SIZE_NOT_MAPPED: &str = "SizeNotMapped";
}

/// The distinct MicroVM sizes (MiB) the `Provider`'s `instanceSizes` map,
/// ascending (see the module docs).
#[must_use]
pub fn mapped_sizes(provider: &Provider) -> Vec<u32> {
    let capabilities = &provider.spec.capabilities;
    capabilities
        .instance_sizes
        .iter()
        .filter_map(|m| capabilities.lambda_microvm_size_for(&m.vm_class))
        .collect::<BTreeSet<u32>>()
        .into_iter()
        .collect()
}

/// The `banlieue-aws` architecture of a `Provider` architecture.
#[must_use]
pub fn aws_architecture(architecture: &Architecture) -> AwsArchitecture {
    match architecture {
        Architecture::Arm64 => AwsArchitecture::Arm64,
        Architecture::Amd64 => AwsArchitecture::X86_64,
    }
}

/// The ARN of the AWS-managed base image `name` in `region`:
/// `arn:<partition>:lambda:<region>:aws:microvm-image:<name>`.
#[must_use]
pub fn managed_base_image_arn(region: &str, name: &str) -> String {
    let partition = aws::partition_of_region(region);
    format!("arn:{partition}:lambda:{region}:{AWS_OWNED_ACCOUNT}:microvm-image:{name}")
}

/// The image name in a MicroVM image ARN (what follows `microvm-image:`).
#[must_use]
pub fn image_name_of_arn(arn: &str) -> Option<&str> {
    let (_, name) = arn.split_once(IMAGE_RESOURCE_MARKER)?;
    (!name.is_empty()).then_some(name)
}

/// The context a `BuildContext` source points at, and its digest, or why
/// the source is unusable (it breaks [`ImageSource::validate`]).
///
/// # Errors
/// The source's own validation message.
pub fn context_of(source: &ImageSource) -> Result<(ContextSource, String), String> {
    source.validate()?;
    let reference = source.reference.trim();
    if reference.starts_with(HTTPS_PREFIX) {
        let checksum = source
            .checksum
            .clone()
            .ok_or_else(|| "a BuildContext URL needs checksum".to_string())?;
        return Ok((ContextSource::Url(reference.to_string()), checksum));
    }
    let (_, digest) = reference
        .rsplit_once(OCI_DIGEST_SEPARATOR)
        .ok_or_else(|| format!("ref {reference:?} is not pinned by digest"))?;
    Ok((
        ContextSource::Oci(reference.to_string()),
        digest.to_string(),
    ))
}

/// What the pinned base image version is, as the service lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BaseCheck {
    /// `AVAILABLE` for the architecture.
    Available,
    /// `DEPRECATED`: launches still work; rebuild on a newer one.
    Deprecated {
        /// What to tell the owner.
        message: String,
    },
    /// `RECALLED`, gone, or not built for the architecture.
    Unavailable {
        /// What to tell the owner.
        message: String,
    },
    /// Not read this pass (no client, throttled, refused): whatever was
    /// recorded stands.
    Unknown,
}

/// Judge the pinned `version` of the base image among its `versions` for
/// `architecture`. Pure. The service lists versions by major (`4`) and a
/// built image records the resolved one (`4.2`): an exact listing wins,
/// else the listed major of `version`.
#[must_use]
pub fn base_check(
    versions: &[ManagedMicrovmImageVersion],
    version: &str,
    architecture: &AwsArchitecture,
) -> BaseCheck {
    let found = versions
        .iter()
        .find(|v| v.image_version == version)
        .or_else(|| {
            versions
                .iter()
                .find(|v| base_version_covers(&v.image_version, version))
        });
    let Some(found) = found else {
        return BaseCheck::Unavailable {
            message: format!("base image version {version} is not published (gone)"),
        };
    };
    if !found.architectures.is_empty() && !found.architectures.contains(architecture) {
        return BaseCheck::Unavailable {
            message: format!(
                "base image version {version} is not built for {}",
                architecture.as_str()
            ),
        };
    }
    match found.status {
        Some(ManagedImageVersionStatus::Recalled) => BaseCheck::Unavailable {
            message: format!("base image version {version} is RECALLED"),
        },
        Some(ManagedImageVersionStatus::Deprecated) => BaseCheck::Deprecated {
            message: format!(
                "base image version {version} is DEPRECATED: rebuild on a newer one before it expires"
            ),
        },
        _ => BaseCheck::Available,
    }
}

/// The sizes among `sizes` whose recorded entry is missing, or was built
/// from another digest or from a base version `base_version` does not cover
/// (a major pin, `4`, covers the `4.2` the service records). Pure.
#[must_use]
pub fn stale_sizes(
    recorded: Option<&LambdaMicrovmImages>,
    sizes: &[u32],
    digest: &str,
    base_version: &str,
) -> Vec<u32> {
    sizes
        .iter()
        .copied()
        .filter(|size| {
            !recorded.and_then(|r| r.image_for(*size)).is_some_and(|e| {
                e.source_digest.as_deref() == Some(digest)
                    && e.base_version
                        .as_deref()
                        .is_some_and(|recorded| base_version_covers(base_version, recorded))
            })
        })
        .collect()
}

/// Whether every size in `sizes` has an entry in `recorded`. Pure.
#[must_use]
pub fn covers(recorded: Option<&LambdaMicrovmImages>, sizes: &[u32]) -> bool {
    !sizes.is_empty()
        && sizes
            .iter()
            .all(|s| recorded.and_then(|r| r.image_for(*s)).is_some())
}

/// `<imageArn>:<version>`, a `supersededRefs` entry.
#[must_use]
pub fn superseded_ref(image_arn: &str, version: &str) -> String {
    format!("{image_arn}{VERSION_SEPARATOR}{version}")
}

/// The image ARN and version of a `supersededRefs` entry. An image ARN has
/// no `:` in its name, so the version is what follows the last one.
#[must_use]
pub fn parse_superseded_ref(entry: &str) -> Option<(&str, &str)> {
    let (arn, version) = entry.rsplit_once(VERSION_SEPARATOR)?;
    (image_name_of_arn(arn).is_some() && !version.is_empty()).then_some((arn, version))
}

/// `recorded` with `published` merged in by size, and the `supersededRefs`
/// after it: every version an entry replaces is added (once), sorted. Pure.
#[must_use]
pub fn merge_published(
    recorded: Option<&LambdaMicrovmImages>,
    superseded: &[String],
    published: &LambdaMicrovmImages,
) -> (LambdaMicrovmImages, Vec<String>) {
    let mut by_size: BTreeMap<u32, LambdaMicrovmImage> = recorded
        .map(|r| r.images.iter().map(|e| (e.size, e.clone())).collect())
        .unwrap_or_default();
    let mut refs: BTreeSet<String> = superseded.iter().cloned().collect();
    for entry in &published.images {
        if let Some(old) = by_size.get(&entry.size)
            && (old.image_arn != entry.image_arn || old.version != entry.version)
        {
            refs.insert(superseded_ref(&old.image_arn, &old.version));
        }
        by_size.insert(entry.size, entry.clone());
    }
    // A version recorded again is no longer superseded.
    for entry in by_size.values() {
        refs.remove(&superseded_ref(&entry.image_arn, &entry.version));
    }
    (
        LambdaMicrovmImages {
            images: by_size.into_values().collect(),
        },
        refs.into_iter().collect(),
    )
}

/// What to do with a Job.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobAction {
    /// Leave it.
    None,
    /// Create it.
    Create,
    /// Delete it; it is recreated on the next pass if still needed.
    Delete,
}

/// A publish decision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublishDecision {
    /// What to do with the publish Job.
    pub action: JobAction,
    /// The row's reason.
    pub reason: String,
    /// The row's message.
    pub message: Option<String>,
    /// The entries a finished Job built, to record now.
    pub published: Option<LambdaMicrovmImages>,
    /// Whether the publish failed (the row is not ready).
    pub failed: bool,
}

/// The row reason of a Job error `code`: the code itself when it is one of
/// the contract's, else [`reasons::PUBLISH_FAILED`].
#[must_use]
pub fn reason_for_code(code: &str) -> &str {
    error_codes::ALL
        .iter()
        .find(|c| **c == code)
        .copied()
        .unwrap_or(reasons::PUBLISH_FAILED)
}

/// Decide about the publish Job, given the stale sizes, the Job's state and
/// what a finished Job reported. Pure.
#[must_use]
pub fn decide_publish(
    stale: &[u32],
    job: &JobState,
    output: Option<&JobOutput>,
) -> PublishDecision {
    let decision = |action, reason: &str, message: Option<String>| PublishDecision {
        action,
        reason: reason.to_string(),
        message,
        published: None,
        failed: false,
    };
    if stale.is_empty() {
        return decision(JobAction::None, reasons::RECONCILED, None);
    }
    let sizes = stale
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    match job {
        JobState::Absent => decision(
            JobAction::Create,
            reasons::PUBLISHING,
            Some(format!("publishing MicroVM images of sizes {sizes} MiB")),
        ),
        JobState::Running => decision(
            JobAction::None,
            reasons::PUBLISHING,
            Some(format!("the publish Job is building sizes {sizes} MiB")),
        ),
        JobState::Succeeded => match output {
            Some(JobOutput::Published(images)) => PublishDecision {
                published: Some(images.clone()),
                ..decision(JobAction::None, reasons::RECONCILED, None)
            },
            _ => decision(
                JobAction::Delete,
                reasons::PUBLISHING,
                Some(
                    "the publish Job finished but reported no images; publishing again".to_string(),
                ),
            ),
        },
        JobState::Failed { retry_due: true } => decision(
            JobAction::Delete,
            reasons::PUBLISHING,
            Some("the publish Job failed; retrying".to_string()),
        ),
        JobState::Failed { retry_due: false } => {
            let (reason, detail) = match output {
                Some(JobOutput::Error { code, message }) => {
                    (reason_for_code(code), format!(": {code}: {message}"))
                }
                _ => (reasons::PUBLISH_FAILED, String::new()),
            };
            PublishDecision {
                failed: true,
                ..decision(
                    JobAction::None,
                    reason,
                    Some(format!(
                        "the publish Job failed{detail}; it is retried after a back-off"
                    )),
                )
            }
        }
    }
}

/// One prune: the image, the versions kept and the superseded versions it
/// removes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrunePlan {
    /// The image.
    pub image_arn: String,
    /// Every version kept, sorted: the recorded one and those a machine
    /// names.
    pub keep: Vec<String>,
    /// The superseded versions no machine names, sorted: they leave
    /// `supersededRefs` once the prune succeeds.
    pub remove: Vec<String>,
}

/// The prunes due, one per image (see the module docs). `running` maps an
/// image ARN to the versions `LambdaMicrovmMachine`s name. An image with no
/// recorded version is left to the `VMImage`'s deletion: a prune keeps at
/// least one version. Pure.
#[must_use]
pub fn prune_plans(
    recorded: Option<&LambdaMicrovmImages>,
    superseded: &[String],
    running: &BTreeMap<String, BTreeSet<String>>,
) -> Vec<PrunePlan> {
    let mut by_image: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for (arn, version) in superseded.iter().filter_map(|s| parse_superseded_ref(s)) {
        by_image.entry(arn).or_default().insert(version);
    }
    let empty = BTreeSet::new();
    by_image
        .into_iter()
        .filter_map(|(arn, versions)| {
            let in_use = running.get(arn).unwrap_or(&empty);
            let remove: Vec<String> = versions
                .iter()
                .filter(|v| !in_use.contains(**v))
                .map(|v| (*v).to_string())
                .collect();
            if remove.is_empty() {
                return None;
            }
            let mut keep: BTreeSet<String> = in_use.clone();
            recorded
                .into_iter()
                .flat_map(|r| r.images.iter())
                .filter(|e| e.image_arn == arn)
                .for_each(|e| {
                    keep.insert(e.version.clone());
                });
            if keep.is_empty() {
                return None;
            }
            Some(PrunePlan {
                image_arn: arn.to_string(),
                keep: keep.into_iter().collect(),
                remove,
            })
        })
        .collect()
}

/// `superseded` without the `(image, version)` pairs `plan` removed.
#[must_use]
pub fn without_pruned(superseded: &[String], plan: &PrunePlan) -> Vec<String> {
    superseded
        .iter()
        .filter(|s| {
            parse_superseded_ref(s)
                .is_none_or(|(arn, v)| arn != plan.image_arn || !plan.remove.iter().any(|r| r == v))
        })
        .cloned()
        .collect()
}

/// The images a delete Job removes for a `VMImage`: every recorded entry
/// banlieue built (with a `sourceDigest`; a `Template` entry has none and is
/// never deleted) and every image a superseded version belongs to, once
/// each, sorted. Pure.
#[must_use]
pub fn deletable_images(
    recorded: Option<&LambdaMicrovmImages>,
    superseded: &[String],
) -> Vec<String> {
    let mut arns: BTreeSet<String> = recorded
        .into_iter()
        .flat_map(|r| r.images.iter())
        .filter(|e| e.source_digest.is_some())
        .map(|e| e.image_arn.clone())
        .collect();
    arns.extend(
        superseded
            .iter()
            .filter_map(|s| parse_superseded_ref(s))
            .map(|(arn, _)| arn.to_string()),
    );
    arns.into_iter().collect()
}

/// What to do about a prune or delete Job.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CleanupDecision {
    /// What to do with the Job.
    pub action: JobAction,
    /// Whether the Job's work is done.
    pub done: bool,
}

/// Decide about a prune or delete Job. Pure.
#[must_use]
pub fn decide_cleanup(job: &JobState) -> CleanupDecision {
    let (action, done) = match job {
        JobState::Absent => (JobAction::Create, false),
        JobState::Running | JobState::Failed { retry_due: false } => (JobAction::None, false),
        JobState::Succeeded => (JobAction::None, true),
        JobState::Failed { retry_due: true } => (JobAction::Delete, false),
    };
    CleanupDecision { action, done }
}

/// The entry a `Template` image's built `version` gives, or the reason and
/// message it is refused with. Pure.
///
/// # Errors
/// `(reason, message)` for a version that cannot run, is of another
/// architecture, reports no size, or is of a size the `Provider` does not
/// map.
pub fn template_entry(
    image_arn: &str,
    version: &MicrovmImageVersion,
    architecture: &AwsArchitecture,
    sizes: &[u32],
) -> Result<LambdaMicrovmImage, (&'static str, String)> {
    if !version.is_runnable() {
        return Err((
            reasons::IMAGE_NOT_RUNNABLE,
            format!(
                "{image_arn} version {} is {}, not SUCCESSFUL and ACTIVE",
                version.image_version,
                version.state.as_str()
            ),
        ));
    }
    if !version.architectures.is_empty() && !version.architectures.contains(architecture) {
        return Err((
            reasons::ARCHITECTURE_MISMATCH,
            format!(
                "{image_arn} version {} is not built for {}, this Provider's architecture",
                version.image_version,
                architecture.as_str()
            ),
        ));
    }
    let Some(size) = version.minimum_memory_mib else {
        return Err((
            reasons::IMAGE_SIZE_UNKNOWN,
            format!(
                "{image_arn} version {} reports no size",
                version.image_version
            ),
        ));
    };
    if !sizes.contains(&size) {
        return Err((
            reasons::SIZE_NOT_MAPPED,
            format!("{image_arn} is a {size} MiB image; this Provider maps sizes {sizes:?}"),
        ));
    }
    Ok(LambdaMicrovmImage {
        size,
        image_arn: image_arn.to_string(),
        version: version.image_version.clone(),
        source_digest: None,
        base_version: version.base_image_version.clone(),
    })
}

#[cfg(test)]
#[path = "image_plan_tests.rs"]
mod image_plan_tests;
