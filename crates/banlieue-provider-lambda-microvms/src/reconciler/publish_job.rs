// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! The Lambda MicroVM image Job's manifest, name, state and output
//! (ADR-0169 Decision 5, roadmap 25 phase E), the counterpart of EC2's.
//!
//! A `VMImage` with a `lambda-microvms` `BuildContext` source is published by
//! a Job in the build namespace, never by the runtime provider: the Job runs
//! `banlieue provider lambda-microvms publish-image` as its own
//! ServiceAccount ([`DEFAULT_PUBLISHER_SERVICE_ACCOUNT`]), under the
//! publisher role the `Provider` declares in
//! `spec.connection.lambdaMicrovms.publisher` (ADR-0162 Decision 1). The same
//! command in `prune` mode deletes the versions a rebuild superseded, and in
//! `delete` mode the images of a deleted `VMImage`.
//!
//! The Job fetches the context itself (an HTTPS URL or an OCI artifact by
//! digest), so it mounts no build volume: only scratch space and the
//! projected ServiceAccount token it exchanges at STS.
//!
//! Everything here is pure: the reconciler applies the manifest and feeds back
//! the Job and its pod's termination message. The flags and the three output
//! shapes are the phase E contract with the Job command; nothing here depends
//! on that command's Rust types.

use std::collections::BTreeMap;

use banlieue_api::banlieue::{
    Architecture, LambdaMicrovmImages, LambdaMicrovmsConnection, LambdaMicrovmsPublisher,
    MicrovmBuildSpec, Provider, VMImage,
};
use banlieue_provider_sdk::k8s_name::collision_safe_name;
use banlieue_provider_sdk::status::condition_status;
use k8s_openapi::api::batch::v1::Job;
use k8s_openapi::api::core::v1::Toleration;
use kube::{Resource, ResourceExt};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// Label every publish, prune and delete Job carries naming its `VMImage`,
/// so the Job watch maps a Job's change back to the image.
pub const LABEL_VMIMAGE: &str = "banlieue.io/vmimage";
/// `app.kubernetes.io/component` of the Job and its pod.
pub const COMPONENT: &str = "lambda-microvms-publish";
/// Label key of the component.
pub const LABEL_COMPONENT: &str = "app.kubernetes.io/component";
/// Label key naming the application.
const LABEL_NAME: &str = "app.kubernetes.io/name";
/// Value of [`LABEL_NAME`].
const APP_NAME: &str = "banlieue";
/// Label naming the Job's mode: `publish`, `prune` or `delete`.
pub const LABEL_MODE: &str = "banlieue.io/publish-mode";

/// The label selector the provider's Job watch uses.
#[must_use]
pub fn job_watch_selector() -> String {
    format!("{LABEL_COMPONENT}={COMPONENT}")
}

/// The ServiceAccount the Job runs as, in the build namespace. Its subject
/// is what the publisher role's trust policy names. Holds no Kubernetes RBAC
/// and mounts no API server token.
pub const DEFAULT_PUBLISHER_SERVICE_ACCOUNT: &str = "banlieue-lambda-microvms-publisher";
/// Directory of the projected ServiceAccount token.
pub const TOKEN_MOUNT_PATH: &str = "/var/run/secrets/aws/tokens";
/// The projected token's file name, and its volume's name.
pub const TOKEN_FILE: &str = "aws-identity-token";
/// The audience STS requires on a web identity token (ADR-0159).
pub const TOKEN_AUDIENCE: &str = "sts.amazonaws.com";
/// Lifetime of the projected token; the kubelet refreshes it.
pub const TOKEN_EXPIRATION_SECS: i64 = 3600;
/// Scratch space (the downloaded context), so the root filesystem can be
/// read-only.
const TMP_MOUNT_PATH: &str = "/tmp";
/// Name of the scratch volume.
const TMP_VOLUME: &str = "tmp";
/// Hard stop for one Job: a build per size, each waiting for the guest's
/// `/ready` hook and the snapshot. Two hours; a Job that hits it fails and
/// the next one adopts what the service already built.
pub const ACTIVE_DEADLINE_SECS: i64 = 7_200;
/// Retries inside one Job; the provider's own retry covers the rest.
pub const BACKOFF_LIMIT: i32 = 1;
/// How long a finished Job is kept, for its termination message and logs.
pub const TTL_SECONDS_AFTER_FINISHED: i64 = 86_400;
/// How long a failed Job is left before it is deleted and recreated.
pub const PUBLISH_RETRY_AFTER_SECS: i64 = 600;
/// The distroless image's non-root user.
const NONROOT_UID: i64 = 65532;
/// Kubernetes `Job` condition type of a Job that has given up.
const JOB_CONDITION_FAILED: &str = "Failed";
/// Hex characters of the hash that tells one Job's inputs from another's.
const DISCRIMINATOR_HEX_LEN: usize = 16;
/// Prefix of every Job name: the class, short.
const JOB_NAME_PREFIX: &str = "lmvm";

/// The `--architecture` value of an `arm64` image.
pub const ARCH_ARM64: &str = "arm64";
/// The `--architecture` value of an `amd64` image.
pub const ARCH_AMD64: &str = "amd64";

/// The `error` codes a failed Job reports (the phase E contract).
pub mod error_codes {
    /// A flag was missing or malformed.
    pub const INVALID_ARGUMENT: &str = "InvalidArgument";
    /// The context could not be fetched.
    pub const SOURCE_FETCH_FAILED: &str = "SourceFetchFailed";
    /// The fetched context's digest is not the pinned one.
    pub const CHECKSUM_MISMATCH: &str = "ChecksumMismatch";
    /// The context could not be staged in the bucket.
    pub const STAGING_FAILED: &str = "StagingFailed";
    /// AWS refused the publisher role.
    pub const ACCESS_DENIED: &str = "AccessDenied";
    /// An image or version quota is spent.
    pub const QUOTA_EXCEEDED: &str = "QuotaExceeded";
    /// A version's build ended `FAILED`.
    pub const BUILD_FAILED: &str = "BuildFailed";
    /// A version did not finish building in time.
    pub const BUILD_TIMED_OUT: &str = "BuildTimedOut";
    /// The pinned base image version is recalled or gone.
    pub const BASE_IMAGE_UNAVAILABLE: &str = "BaseImageUnavailable";
    /// An image to prune or delete is not this `Provider`'s.
    pub const NOT_OWNED: &str = "NotOwned";
    /// Any other service error.
    pub const API_ERROR: &str = "ApiError";

    /// Every code, in the contract's order.
    pub const ALL: &[&str] = &[
        INVALID_ARGUMENT,
        SOURCE_FETCH_FAILED,
        CHECKSUM_MISMATCH,
        STAGING_FAILED,
        ACCESS_DENIED,
        QUOTA_EXCEEDED,
        BUILD_FAILED,
        BUILD_TIMED_OUT,
        BASE_IMAGE_UNAVAILABLE,
        NOT_OWNED,
        API_ERROR,
    ];
}

/// What the Job does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Build the context into one image per size (a new version on a new
    /// digest).
    Publish,
    /// Delete an image's superseded versions.
    Prune,
    /// Delete every version of the images, then the images.
    Delete,
}

impl Mode {
    /// The `--mode` value.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Publish => "publish",
            Self::Prune => "prune",
            Self::Delete => "delete",
        }
    }
}

/// The first [`DISCRIMINATOR_HEX_LEN`] hex characters of a SHA-256 over
/// `parts`, each terminated by a NUL so `["ab", "c"]` and `["a", "bc"]`
/// differ. Pure.
#[must_use]
pub fn discriminator(parts: &[&str]) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update(part.as_bytes());
        hasher.update([0u8]);
    }
    let hex: String = hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    hex.chars().take(DISCRIMINATOR_HEX_LEN).collect()
}

/// Deterministic Job name for one `(mode, Provider, VMImage, discriminator)`.
/// The discriminator is [`PublishRequest::discriminator`] for a publish (so
/// a new digest, size set or base is a new Job), the prune's own for a
/// prune, and the `VMImage`'s UID for a delete. Collision-safe when
/// truncated.
#[must_use]
pub fn job_name(mode: Mode, provider: &Provider, vmimage: &str, discriminator: &str) -> String {
    let namespace = provider.namespace().unwrap_or_default();
    let name = provider.name_any();
    collision_safe_name(&[
        JOB_NAME_PREFIX,
        mode.as_str(),
        &namespace,
        &name,
        vmimage,
        discriminator,
    ])
}

/// Where the Job fetches the build context from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ContextSource {
    /// An `https://` URL, verified against the source's `checksum`.
    Url(String),
    /// An OCI artifact pinned by digest, `<repository>@sha256:<hex>`.
    Oci(String),
}

/// What one publish builds: the context, its digest, how to build it and
/// the sizes to build it at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublishRequest {
    /// Where the context is.
    pub source: ContextSource,
    /// `sha256:<hex>`: the source's `checksum` for a URL, the ref's digest
    /// for an OCI artifact.
    pub checksum: String,
    /// The source's `microvm` block.
    pub microvm: MicrovmBuildSpec,
    /// The `Provider`'s architecture.
    pub architecture: Architecture,
    /// The sizes (MiB) to build, ascending: only those not yet recorded at
    /// this digest and base.
    pub sizes: Vec<u32>,
}

impl PublishRequest {
    /// The hash of every input, so a different request is a different Job.
    #[must_use]
    pub fn discriminator(&self) -> String {
        let source = match &self.source {
            ContextSource::Url(u) | ContextSource::Oci(u) => u.as_str(),
        };
        let sizes: Vec<String> = self.sizes.iter().map(u32::to_string).collect();
        let hooks = hook_names(&self.microvm).join(",");
        let port = self.microvm.port.to_string();
        let timeout = self
            .microvm
            .ready_timeout_seconds
            .map(|t| t.to_string())
            .unwrap_or_default();
        discriminator(&[
            source,
            &self.checksum,
            &self.microvm.base_image,
            &self.microvm.base_image_version,
            &port,
            &hooks,
            &timeout,
            architecture_flag(&self.architecture),
            &sizes.join(","),
        ])
    }
}

/// What the Job does, with the inputs of its mode.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Work {
    /// Build the request.
    Publish(PublishRequest),
    /// Delete every version of `image_arn` but `keep`.
    Prune {
        /// The image.
        image_arn: String,
        /// The versions kept: the recorded one and every one a machine runs.
        keep: Vec<String>,
    },
    /// Delete these images, every version first.
    Delete {
        /// The images banlieue built for this `VMImage`.
        image_arns: Vec<String>,
    },
}

impl Work {
    /// The Job's mode.
    #[must_use]
    pub fn mode(&self) -> Mode {
        match self {
            Self::Publish(_) => Mode::Publish,
            Self::Prune { .. } => Mode::Prune,
            Self::Delete { .. } => Mode::Delete,
        }
    }
}

/// Everything one Job needs.
#[derive(Debug)]
pub struct JobInputs<'a> {
    /// From [`job_name`].
    pub job_name: &'a str,
    /// The build namespace.
    pub namespace: &'a str,
    /// The container image: banlieue's own.
    pub image: &'a str,
    /// The publisher ServiceAccount.
    pub service_account: &'a str,
    /// The `VMImage` (its name and UID name the images; it owns the Job).
    pub vmimage: &'a VMImage,
    /// The `Provider` it is published for.
    pub provider: &'a Provider,
    /// The `Provider`'s `spec.connection.lambdaMicrovms`.
    pub connection: &'a LambdaMicrovmsConnection,
    /// Its `publisher` block.
    pub publisher: &'a LambdaMicrovmsPublisher,
    /// What the Job does.
    pub work: &'a Work,
    /// Taints the Job may tolerate.
    pub tolerations: &'a [Toleration],
}

/// The `--architecture` value of `architecture`.
#[must_use]
pub fn architecture_flag(architecture: &Architecture) -> &'static str {
    match architecture {
        Architecture::Arm64 => ARCH_ARM64,
        Architecture::Amd64 => ARCH_AMD64,
    }
}

/// The `--hook` values the build spec enables, in a fixed order.
#[must_use]
pub fn hook_names(spec: &MicrovmBuildSpec) -> Vec<&'static str> {
    [
        (spec.hooks.run, "run"),
        (spec.hooks.suspend, "suspend"),
        (spec.hooks.resume, "resume"),
        (spec.hooks.terminate, "terminate"),
    ]
    .into_iter()
    .filter_map(|(on, name)| on.then_some(name))
    .collect()
}

/// The `--vmimage` value: the `VMImage`'s name. `VMImage` is
/// cluster-scoped, so there is no namespace half.
#[must_use]
pub fn vmimage_flag(vmimage: &VMImage) -> String {
    vmimage.name_any()
}

/// The Job's command line:
/// `banlieue provider lambda-microvms publish-image ...`.
#[must_use]
pub fn job_args(inputs: &JobInputs<'_>) -> Vec<String> {
    let mut args: Vec<String> = ["provider", "lambda-microvms", "publish-image"]
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    let mut flag = |name: &str, value: &str| {
        args.push(format!("--{name}"));
        args.push(value.to_string());
    };
    flag("mode", inputs.work.mode().as_str());
    flag("region", &inputs.connection.region);
    flag("role-arn", &inputs.publisher.role_arn);
    if let Some(sts) = inputs.connection.sts_endpoint.as_deref() {
        flag("sts-endpoint", sts);
    }
    flag("provider", &inputs.provider.name_any());
    flag(
        "provider-namespace",
        &inputs.provider.namespace().unwrap_or_default(),
    );
    // Every mode: a publish tags this owner, a prune or delete touches only
    // images tagged with it.
    flag("vmimage-uid", &inputs.vmimage.uid().unwrap_or_default());
    match inputs.work {
        Work::Publish(request) => {
            flag("vmimage", &vmimage_flag(inputs.vmimage));
            match &request.source {
                ContextSource::Url(url) => flag("source-url", url),
                ContextSource::Oci(reference) => flag("source-oci", reference),
            }
            flag("checksum", &request.checksum);
            flag("staging-bucket", &inputs.publisher.staging_bucket);
            flag("build-role-arn", &inputs.publisher.build_role_arn);
            if let Some(kms) = inputs.connection.kms_key_arn.as_deref() {
                flag("kms-key-arn", kms);
            }
            flag("architecture", architecture_flag(&request.architecture));
            flag("base-image", &request.microvm.base_image);
            flag("base-image-version", &request.microvm.base_image_version);
            flag("port", &request.microvm.port.to_string());
            for hook in hook_names(&request.microvm) {
                flag("hook", hook);
            }
            if let Some(timeout) = request.microvm.ready_timeout_seconds {
                flag("ready-timeout-seconds", &timeout.to_string());
            }
            for size in &request.sizes {
                flag("size", &size.to_string());
            }
            for (key, value) in &inputs.connection.extra_tags {
                flag("extra-tag", &format!("{key}={value}"));
            }
        }
        Work::Prune { image_arn, keep } => {
            flag("image-arn", image_arn);
            for version in keep {
                flag("keep-version", version);
            }
        }
        Work::Delete { image_arns } => {
            for arn in image_arns {
                flag("image-arn", arn);
            }
        }
    }
    args
}

/// Labels on the Job and its pod.
fn labels(inputs: &JobInputs<'_>) -> BTreeMap<String, String> {
    BTreeMap::from([
        (LABEL_NAME.to_string(), APP_NAME.to_string()),
        (LABEL_COMPONENT.to_string(), COMPONENT.to_string()),
        (LABEL_VMIMAGE.to_string(), inputs.vmimage.name_any()),
        (
            LABEL_MODE.to_string(),
            inputs.work.mode().as_str().to_string(),
        ),
    ])
}

/// The Job's owner: its `VMImage`, in every mode. The Job mounts no build
/// volume, so there is no `OSArtifact` to own it; the `VMImage`'s finalizer
/// keeps it until a delete Job has finished, and its deletion then
/// garbage-collects every Job.
fn owner_references(inputs: &JobInputs<'_>) -> Option<Value> {
    let uid = inputs.vmimage.uid()?;
    Some(json!([{
        "apiVersion": VMImage::api_version(&()),
        "kind": VMImage::kind(&()),
        "name": inputs.vmimage.name_any(),
        "uid": uid,
    }]))
}

/// The container's environment: the region, and the projected token the Job
/// exchanges at STS (ADR-0159). Nothing comes from a Secret.
fn env(inputs: &JobInputs<'_>) -> Vec<Value> {
    vec![
        json!({ "name": "AWS_REGION", "value": inputs.connection.region }),
        json!({
            "name": "AWS_WEB_IDENTITY_TOKEN_FILE",
            "value": format!("{TOKEN_MOUNT_PATH}/{TOKEN_FILE}"),
        }),
    ]
}

/// The projected ServiceAccount token, audience [`TOKEN_AUDIENCE`].
fn token_volume() -> Value {
    json!({
        "name": TOKEN_FILE,
        "projected": { "sources": [{ "serviceAccountToken": {
            "audience": TOKEN_AUDIENCE,
            "expirationSeconds": TOKEN_EXPIRATION_SECS,
            "path": TOKEN_FILE,
        }}]},
    })
}

/// Build the Job manifest. The pod runs non-root with no privilege, a
/// read-only root filesystem and no API server token (it never calls the
/// API server); it mounts scratch space and the projected token, and reads
/// no Secret.
#[must_use]
pub fn build_job(inputs: &JobInputs<'_>) -> Value {
    let labels = labels(inputs);
    let mounts = vec![
        json!({ "name": TMP_VOLUME, "mountPath": TMP_MOUNT_PATH }),
        json!({ "name": TOKEN_FILE, "mountPath": TOKEN_MOUNT_PATH, "readOnly": true }),
    ];
    let volumes = vec![
        json!({ "name": TMP_VOLUME, "emptyDir": {} }),
        token_volume(),
    ];
    let mut pod_spec = json!({
        "restartPolicy": "Never",
        "serviceAccountName": inputs.service_account,
        "automountServiceAccountToken": false,
        "securityContext": {
            "runAsNonRoot": true,
            "runAsUser": NONROOT_UID,
            "seccompProfile": { "type": "RuntimeDefault" },
        },
        "containers": [{
            "name": "publish",
            "image": inputs.image,
            "args": job_args(inputs),
            "env": env(inputs),
            "volumeMounts": mounts,
            "terminationMessagePolicy": "FallbackToLogsOnError",
            "securityContext": {
                "allowPrivilegeEscalation": false,
                "readOnlyRootFilesystem": true,
                "capabilities": { "drop": ["ALL"] },
            },
        }],
        "volumes": volumes,
    });
    if !inputs.tolerations.is_empty() {
        pod_spec["tolerations"] =
            serde_json::to_value(inputs.tolerations).unwrap_or_else(|_| json!([]));
    }
    json!({
        "apiVersion": "batch/v1",
        "kind": "Job",
        "metadata": {
            "name": inputs.job_name,
            "namespace": inputs.namespace,
            "labels": labels,
            "ownerReferences": owner_references(inputs),
        },
        "spec": {
            "backoffLimit": BACKOFF_LIMIT,
            "activeDeadlineSeconds": ACTIVE_DEADLINE_SECS,
            "ttlSecondsAfterFinished": TTL_SECONDS_AFTER_FINISHED,
            "template": {
                "metadata": { "labels": labels },
                "spec": pod_spec,
            },
        },
    })
}

/// Where a Job stands, as the decisions need it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JobState {
    /// No Job by that name.
    Absent,
    /// Created and not finished.
    Running,
    /// Finished successfully.
    Succeeded,
    /// Gave up. `retry_due` once its `Failed` condition is at least
    /// [`PUBLISH_RETRY_AFTER_SECS`] old.
    Failed {
        /// Whether to delete and recreate it now.
        retry_due: bool,
    },
}

impl JobState {
    /// Whether the Job has finished, either way.
    #[must_use]
    pub fn is_finished(&self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed { .. })
    }
}

/// Classify `job` at `now`. Pure.
#[must_use]
pub fn job_state(job: Option<&Job>, now: k8s_openapi::jiff::Timestamp) -> JobState {
    let Some(job) = job else {
        return JobState::Absent;
    };
    let Some(status) = job.status.as_ref() else {
        return JobState::Running;
    };
    if status.succeeded.unwrap_or(0) > 0 {
        return JobState::Succeeded;
    }
    let failed_at = status
        .conditions
        .as_deref()
        .unwrap_or_default()
        .iter()
        .filter(|c| c.type_ == JOB_CONDITION_FAILED && c.status == condition_status::TRUE)
        .find_map(|c| c.last_transition_time.as_ref());
    match failed_at {
        Some(at) => JobState::Failed {
            retry_due: now.as_second() - at.0.as_second() >= PUBLISH_RETRY_AFTER_SECS,
        },
        None => JobState::Running,
    }
}

/// What the Job reported on its last line (its pod's termination message).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JobOutput {
    /// A publish built these images (one entry per size it was asked for).
    Published(LambdaMicrovmImages),
    /// A prune or delete removed this much.
    Removed {
        /// Image versions deleted.
        versions: u64,
        /// Images deleted.
        images: u64,
    },
    /// The Job failed.
    Error {
        /// One of [`error_codes::ALL`] (or a code a newer Job knows).
        code: String,
        /// The message.
        message: String,
    },
}

/// Parse a termination message. `None` for anything that is not one of the
/// three JSON shapes (a log tail, from `FallbackToLogsOnError`). Pure.
#[must_use]
pub fn parse_output(message: &str) -> Option<JobOutput> {
    let value: Value = serde_json::from_str(message.trim().lines().last()?).ok()?;
    if let Some(code) = value.get("error") {
        return Some(JobOutput::Error {
            code: code.as_str().unwrap_or_default().to_string(),
            message: value
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        });
    }
    if let (Some(versions), Some(images)) = (
        value.get("deletedVersions").and_then(Value::as_u64),
        value.get("deletedImages").and_then(Value::as_u64),
    ) {
        return Some(JobOutput::Removed { versions, images });
    }
    value.get("images")?.as_array()?;
    serde_json::from_value::<LambdaMicrovmImages>(value)
        .ok()
        .map(JobOutput::Published)
}

#[cfg(test)]
#[path = "publish_job_tests.rs"]
mod publish_job_tests;
