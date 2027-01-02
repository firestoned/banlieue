// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! The EC2 image publish Job's manifest, name, state and output (ADR-0162
//! Decision 9, roadmap 24 phase D), the counterpart of Azure's.
//!
//! A `VMImage` with an `ec2` `Url` source is published by a Job in the
//! imagebuild namespace (ADR-0016), never by the runtime provider: the Job
//! runs `banlieue provider ec2 image-publish` as its own ServiceAccount, with
//! the build volume mounted read-only, under the publisher role the `Provider`
//! declares in `spec.connection.ec2.publisher` (ADR-0159 Decision 3). The same
//! command in `delete` mode removes what an owner published, for a deleted
//! `VMImage`.
//!
//! Everything here is pure: the reconciler applies the manifest and feeds back
//! the Job and its pod's termination message.

use std::collections::BTreeMap;

use banlieue_api::banlieue::{
    Architecture, BuildArtifactStatus, Ec2Connection, Ec2Publisher, Provider, VMImage,
};
use banlieue_aws::sts::SessionCredentials;
use banlieue_provider_sdk::k8s_name::collision_safe_name;
use banlieue_provider_sdk::status::condition_status;
use k8s_openapi::api::batch::v1::Job;
use k8s_openapi::api::core::v1::Toleration;
use kube::{Resource, ResourceExt};
use serde_json::{Value, json};

/// Label every publish and delete Job carries naming its `VMImage`, so the Job
/// watch maps a Job's change back to the image.
pub const LABEL_VMIMAGE: &str = "banlieue.io/vmimage";
/// `app.kubernetes.io/component` of the Job's pod.
pub const COMPONENT: &str = "ec2-publish";
/// Label key of the component.
pub const LABEL_COMPONENT: &str = "app.kubernetes.io/component";
/// Label key naming the application.
const LABEL_NAME: &str = "app.kubernetes.io/name";
/// Value of [`LABEL_NAME`].
const APP_NAME: &str = "banlieue";
/// Label naming the Job's mode, `publish` or `delete`.
pub const LABEL_MODE: &str = "banlieue.io/publish-mode";
/// The label selector the provider's Job watch uses.
#[must_use]
pub fn job_watch_selector() -> String {
    format!("{LABEL_COMPONENT}={COMPONENT}")
}

/// The ServiceAccount the Job runs as, in the imagebuild namespace. Its
/// subject is what the publisher role's trust policy names.
pub const DEFAULT_PUBLISHER_SERVICE_ACCOUNT: &str = "banlieue-ec2-publisher";
/// Where the artifacts volume is mounted, read-only.
pub const ARTIFACTS_MOUNT_PATH: &str = "/artifacts";
/// Directory of the projected ServiceAccount token.
pub const TOKEN_MOUNT_PATH: &str = "/var/run/secrets/aws/tokens";
/// The projected token's file name, and its volume's name.
pub const TOKEN_FILE: &str = "aws-identity-token";
/// The audience STS requires on a web identity token (ADR-0159).
pub const TOKEN_AUDIENCE: &str = "sts.amazonaws.com";
/// Lifetime of the projected token; the kubelet refreshes it.
pub const TOKEN_EXPIRATION_SECS: i64 = 3600;
/// Scratch space, so the root filesystem can be read-only.
const TMP_MOUNT_PATH: &str = "/tmp";
/// Hard stop for one Job: the upload is bound by the uplink and the import
/// took about 680 s for 8 GiB in the trial. A Job that hits it fails and the
/// next one adopts whatever is in flight. Four hours.
pub const ACTIVE_DEADLINE_SECS: i64 = 14_400;
/// Retries inside one Job; the provider's own retry covers the rest.
pub const BACKOFF_LIMIT: i32 = 1;
/// How long a finished Job is kept, for its termination message and logs.
pub const TTL_SECONDS_AFTER_FINISHED: i64 = 86_400;
/// How long a failed Job is left before it is deleted and recreated.
pub const PUBLISH_RETRY_AFTER_SECS: i64 = 600;
/// The Job's memory request: a 10 GiB publish peaked at 394 MiB live
/// (2027-01-01). No limit, so a larger one is not killed mid-upload.
const PUBLISH_MEMORY_REQUEST: &str = "512Mi";
/// The distroless image's non-root user.
const NONROOT_UID: i64 = 65532;
/// Kubernetes `Job` condition type of a Job that has given up.
const JOB_CONDITION_FAILED: &str = "Failed";

/// What the Job does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Publish the build as an AMI.
    Publish,
    /// Remove what this `VMImage` published.
    Delete,
}

impl Mode {
    /// The `--mode` value.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Publish => "publish",
            Self::Delete => "delete",
        }
    }
}

/// Deterministic Job name for one `(mode, Provider, VMImage, build)`. The
/// build's UID is in it so a rebuild is a new Job; collision-safe when
/// truncated.
#[must_use]
pub fn job_name(mode: Mode, provider: &Provider, vmimage: &str, build_uid: &str) -> String {
    let namespace = provider.namespace().unwrap_or_default();
    let name = provider.name_any();
    collision_safe_name(&["ec2", mode.as_str(), &namespace, &name, vmimage, build_uid])
}

/// Everything one publish or delete Job needs.
#[derive(Debug)]
pub struct JobInputs<'a> {
    /// From [`job_name`].
    pub job_name: &'a str,
    /// The imagebuild namespace.
    pub namespace: &'a str,
    /// The container image: banlieue's own.
    pub image: &'a str,
    /// The publisher ServiceAccount.
    pub service_account: &'a str,
    /// Publish or delete.
    pub mode: Mode,
    /// The `VMImage` published (its name is the AMI's name).
    pub vmimage: &'a VMImage,
    /// The `Provider` it is published for.
    pub provider: &'a Provider,
    /// The `Provider`'s `spec.connection.ec2`.
    pub ec2: &'a Ec2Connection,
    /// Its `publisher` block.
    pub publisher: &'a Ec2Publisher,
    /// Publish only: the build to upload.
    pub artifact: Option<&'a BuildArtifactStatus>,
    /// Publish: `sha256:<hex>` of the build when the builder measured it,
    /// else the Job hashes the disk. Delete: the one digest to remove, else
    /// everything the owner published.
    pub checksum: Option<&'a str>,
    /// Declare NitroTPM support (a `tpmEnabled` or `firstBootSealing` image).
    pub tpm: bool,
    /// Taints the Job may tolerate (placement follows the artifacts volume).
    pub tolerations: &'a [Toleration],
    /// The session the provider minted for this Job, for a `Provider` that
    /// authenticates with a static access key (ADR-0192): it replaces the
    /// projected token, and the Job does not assume a role itself. `None`
    /// for web identity.
    pub session: Option<&'a SessionCredentials>,
}

fn arch_flag(vmimage: &VMImage) -> &'static str {
    match vmimage.spec.architecture {
        Architecture::Amd64 => "x86-64",
        Architecture::Arm64 => "arm64",
    }
}

/// The Job's command line: `banlieue provider ec2 image-publish ...`.
#[must_use]
pub fn job_args(inputs: &JobInputs<'_>) -> Vec<String> {
    let mut args: Vec<String> = ["provider", "ec2", "image-publish"]
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    let mut flag = |name: &str, value: &str| {
        args.push(format!("--{name}"));
        args.push(value.to_string());
    };
    flag("mode", inputs.mode.as_str());
    flag("name", &inputs.vmimage.name_any());
    flag("owner-uid", &inputs.vmimage.uid().unwrap_or_default());
    flag(
        "provider-namespace",
        &inputs.provider.namespace().unwrap_or_default(),
    );
    flag("provider-name", &inputs.provider.name_any());
    flag("bucket", &inputs.publisher.staging_bucket);
    flag("role-name", &inputs.publisher.vm_import_role_name);
    if inputs.session.is_none() {
        flag("role-arn", &inputs.publisher.role_arn);
    }
    flag("arch", arch_flag(inputs.vmimage));
    let kms = inputs
        .publisher
        .kms_key_id
        .as_deref()
        .or(inputs.ec2.kms_key_id.as_deref());
    if let Some(kms) = kms {
        flag("kms-key-id", kms);
    }
    if inputs.mode == Mode::Publish {
        let file = inputs
            .artifact
            .and_then(|a| a.file.as_deref())
            .unwrap_or_default();
        flag("disk", &format!("{ARTIFACTS_MOUNT_PATH}/{file}"));
        if !inputs.ec2.tags.is_empty() {
            flag(
                "tags",
                &serde_json::to_string(&inputs.ec2.tags).unwrap_or_default(),
            );
        }
    }
    if let Some(checksum) = inputs.checksum {
        flag("checksum", checksum);
    }
    if inputs.mode == Mode::Publish && inputs.tpm {
        args.push("--tpm".to_string());
    }
    if inputs.mode == Mode::Publish && inputs.ec2.tag_source_digest {
        args.push("--tag-source-digest".to_string());
    }
    args
}

/// Labels on the Job and its pod.
fn labels(inputs: &JobInputs<'_>) -> BTreeMap<String, String> {
    BTreeMap::from([
        (LABEL_NAME.to_string(), APP_NAME.to_string()),
        (LABEL_COMPONENT.to_string(), COMPONENT.to_string()),
        (LABEL_VMIMAGE.to_string(), inputs.vmimage.name_any()),
        (LABEL_MODE.to_string(), inputs.mode.as_str().to_string()),
    ])
}

/// The Job's owner. A publish Job is owned by the `OSArtifact` whose volume it
/// mounts, so a rebuild garbage-collects it (ADR-0027); a delete Job mounts
/// nothing and is owned by its `VMImage`, which the finalizer keeps until the
/// Job has finished.
fn owner_references(inputs: &JobInputs<'_>) -> Option<Value> {
    if inputs.mode == Mode::Publish {
        let artifact = inputs.artifact?;
        return banlieue_provider_sdk::osartifact::owner_references(
            &artifact.os_artifact_ref,
            artifact.os_artifact_uid.as_deref(),
        );
    }
    let uid = inputs.vmimage.uid()?;
    Some(json!([{
        "apiVersion": VMImage::api_version(&()),
        "kind": VMImage::kind(&()),
        "name": inputs.vmimage.name_any(),
        "uid": uid,
    }]))
}

/// The container's environment. Web identity: the region and the projected
/// token the Job exchanges at STS (ADR-0159). A static key `Provider`
/// (ADR-0192): the region and the short-lived session the provider minted,
/// as literal values, because admission refuses a Secret for a provider's
/// Job; the access key itself is never here. Nothing comes from a Secret.
fn env(inputs: &JobInputs<'_>) -> Vec<Value> {
    if let Some(session) = inputs.session {
        let credentials = &session.credentials;
        let mut env = vec![
            json!({ "name": "AWS_REGION", "value": inputs.ec2.region }),
            json!({ "name": "AWS_ACCESS_KEY_ID", "value": credentials.access_key_id }),
            json!({ "name": "AWS_SECRET_ACCESS_KEY", "value": credentials.secret_access_key }),
        ];
        if let Some(token) = &credentials.session_token {
            env.push(json!({ "name": "AWS_SESSION_TOKEN", "value": token }));
        }
        return env;
    }
    vec![
        json!({ "name": "AWS_REGION", "value": inputs.ec2.region }),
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
/// read-only root filesystem and no API server token (it never calls the API
/// server); a publish Job mounts the build volume read-only; a web identity
/// Job mounts a projected token, a static key one carries its session in its
/// environment (ADR-0192); no Job reads a Secret.
#[must_use]
pub fn build_job(inputs: &JobInputs<'_>) -> Value {
    let labels = labels(inputs);
    let mut mounts = vec![json!({ "name": "tmp", "mountPath": TMP_MOUNT_PATH })];
    let mut volumes = vec![json!({ "name": "tmp", "emptyDir": {} })];
    if inputs.session.is_none() {
        mounts.push(json!({ "name": TOKEN_FILE, "mountPath": TOKEN_MOUNT_PATH, "readOnly": true }));
        volumes.push(token_volume());
    }
    if inputs.mode == Mode::Publish {
        let pvc = inputs
            .artifact
            .and_then(|a| a.pvc_ref.as_ref())
            .map(|r| r.name.clone())
            .unwrap_or_default();
        mounts.push(
            json!({ "name": "artifacts", "mountPath": ARTIFACTS_MOUNT_PATH, "readOnly": true }),
        );
        volumes.push(json!({
            "name": "artifacts",
            "persistentVolumeClaim": { "claimName": pvc, "readOnly": true },
        }));
    }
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
            "resources": { "requests": { "memory": PUBLISH_MEMORY_REQUEST } },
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
    /// An AMI was published (or adopted).
    Published {
        /// The AMI.
        image_id: String,
        /// Its root snapshot.
        snapshot_id: String,
        /// How much of the work was already done (`Nothing`, `Image`, ...).
        resumed: String,
    },
    /// What the owner published was removed.
    Deleted {
        /// AMIs deregistered.
        images: u64,
        /// Snapshots deleted.
        snapshots: u64,
    },
    /// The Job failed.
    Error {
        /// The error code (`PublishFailed`).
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
    if let (Some(images), Some(snapshots)) = (
        value.get("deletedImages").and_then(Value::as_u64),
        value.get("deletedSnapshots").and_then(Value::as_u64),
    ) {
        return Some(JobOutput::Deleted { images, snapshots });
    }
    Some(JobOutput::Published {
        image_id: value.get("imageId")?.as_str()?.to_string(),
        snapshot_id: value.get("snapshotId")?.as_str()?.to_string(),
        resumed: value
            .get("resumed")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
    })
}

#[cfg(test)]
#[path = "publish_job_tests.rs"]
mod publish_job_tests;
