// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Publishing a finished build artifact to the artifact store (ADR-0190
//! Decisions 2, 3, 8 and 9).
//!
//! A host-resident provider (Cloud Hypervisor) cannot mount the artifacts
//! PVC and fetches a gzipped copy from a serving pod instead. When the store
//! claim is configured, a `Ready` build with a measured checksum and a
//! `cloud-hypervisor` `Url` source gets a Job beside the PVC that runs
//! `banlieue imagebuilder publish`. The Job writes a JSON result as its
//! termination message; the reconciler checks every field it can against what
//! the build already recorded before recording it as
//! `VMImage.status.buildArtifact.served`. The controller never reads the
//! bytes.
//!
//! Everything here is pure; the reconciler does the API calls.

use std::collections::BTreeSet;

use banlieue_api::banlieue::{
    BuildArtifactStatus, ImageSource, ServedArtifactPhase, ServedArtifactStatus,
};
use banlieue_provider_sdk::naming::truncate_with_hash;
use k8s_openapi::api::batch::v1::Job;
use k8s_openapi::api::core::v1::Toleration;
use serde_json::{Value, json};

use super::job::{JobParts, job_parts};
use super::push::needs_push;
use crate::file_digest::SHA256_PREFIX;
use crate::store_publish::{Published, is_store_file_name, store_file_name};

/// Suffix of the publish Job's name, after the `OSArtifact`'s.
const PUBLISH_JOB_SUFFIX: &str = "-publish";

/// Where the artifacts PVC is mounted in the publish Job.
const ARTIFACTS_MOUNT_PATH: &str = "/artifacts";
/// Where the artifact store is mounted in the publish Job.
pub const STORE_MOUNT_PATH: &str = "/store";

const VOLUME_ARTIFACTS: &str = "artifacts";
const VOLUME_STORE: &str = "store";

/// The distroless nonroot uid (and group) the banlieue image runs as. The
/// pod's `fsGroup` is the same, so the user can write a shared volume.
const NONROOT_ID: i64 = 65532;

/// A hex SHA-256 is this long.
const SHA256_HEX_LEN: usize = 64;

/// Whether this image is published to the store: the store claim is set and
/// a source is a `cloud-hypervisor` `Url` (the only consumer that cannot
/// mount the PVC). With no claim nothing is published and every install
/// without the store is unchanged.
#[must_use]
pub fn needs_publish(sources: &[ImageSource], store_claim: Option<&str>) -> bool {
    store_claim.is_some_and(|c| !c.is_empty()) && needs_push(sources)
}

/// Deterministic publish Job name for an `OSArtifact`.
#[must_use]
pub fn publish_job_name(os_artifact_name: &str) -> String {
    truncate_with_hash(&format!("{os_artifact_name}{PUBLISH_JOB_SUFFIX}"))
}

/// Everything one publish Job needs.
#[derive(Debug)]
pub struct PublishJobInputs<'a> {
    /// From [`publish_job_name`].
    pub job_name: &'a str,
    /// The build namespace, where both volumes are.
    pub namespace: &'a str,
    /// `VMImage` name: the file's name starts with it.
    pub vmimage: &'a str,
    /// The artifact store PVC.
    pub store_claim: &'a str,
    /// The `Ready` build artifact, with `checksum` set.
    pub artifact: &'a BuildArtifactStatus,
    /// The live `OSArtifact`'s uid: the Job's owner.
    pub os_artifact_uid: &'a str,
    /// The banlieue image the Job runs.
    pub image: &'a str,
    /// Every store file some `VMImage` names, which the sweep keeps.
    pub keep: &'a [String],
    /// Taints the Job may tolerate; placement follows the PVC.
    pub tolerations: &'a [Toleration],
}

/// Build the publish Job.
///
/// No ServiceAccount token (the Job never talks to the API server), the
/// artifacts PVC read-only, the store read-write, a read-only root
/// filesystem and no privilege. Owned by the `OSArtifact` so a rebuild
/// garbage-collects it (ADR-0027). No `ttlSecondsAfterFinished`: the
/// termination message is the Job's only output and must outlive the
/// reconcile that reads it.
#[must_use]
pub fn build_publish_job(inputs: &PublishJobInputs<'_>) -> Value {
    let PublishJobInputs {
        job_name,
        namespace,
        vmimage,
        store_claim,
        artifact,
        os_artifact_uid,
        image,
        keep,
        tolerations,
    } = *inputs;

    let JobParts {
        pvc,
        file,
        labels,
        owner_references,
    } = job_parts("artifact-publish", vmimage, artifact, os_artifact_uid);

    let mut args = vec![
        "imagebuilder".to_string(),
        "publish".to_string(),
        "--source".to_string(),
        format!("{ARTIFACTS_MOUNT_PATH}/{file}"),
        "--store-dir".to_string(),
        STORE_MOUNT_PATH.to_string(),
        "--vmimage".to_string(),
        vmimage.to_string(),
        "--expect-sha256".to_string(),
        artifact.checksum.clone().unwrap_or_default(),
    ];
    for name in keep {
        args.push("--keep".to_string());
        args.push(name.clone());
    }

    json!({
        "apiVersion": "batch/v1",
        "kind": "Job",
        "metadata": {
            "name": job_name,
            "namespace": namespace,
            "labels": labels,
            "ownerReferences": owner_references,
        },
        "spec": {
            // A retry rewrites the same file name atomically.
            "backoffLimit": 1,
            "template": {
                "metadata": { "labels": labels },
                "spec": {
                    "restartPolicy": "Never",
                    "automountServiceAccountToken": false,
                    "tolerations": (!tolerations.is_empty())
                        .then(|| serde_json::to_value(tolerations).unwrap_or(Value::Null)),
                    "securityContext": {
                        "runAsNonRoot": true,
                        "runAsUser": NONROOT_ID,
                        "runAsGroup": NONROOT_ID,
                        "fsGroup": NONROOT_ID,
                        "seccompProfile": { "type": "RuntimeDefault" }
                    },
                    "containers": [{
                        "name": "publish",
                        "image": image,
                        "args": args,
                        "volumeMounts": [
                            { "name": VOLUME_ARTIFACTS, "mountPath": ARTIFACTS_MOUNT_PATH, "readOnly": true },
                            { "name": VOLUME_STORE, "mountPath": STORE_MOUNT_PATH },
                        ],
                        "securityContext": {
                            "allowPrivilegeEscalation": false,
                            "readOnlyRootFilesystem": true,
                            "capabilities": { "drop": ["ALL"] }
                        }
                    }],
                    "volumes": [
                        { "name": VOLUME_ARTIFACTS,
                          "persistentVolumeClaim": { "claimName": pvc, "readOnly": true } },
                        { "name": VOLUME_STORE,
                          "persistentVolumeClaim": { "claimName": store_claim } },
                    ],
                }
            }
        }
    })
}

/// Whether `value` is a lowercase-or-uppercase hex SHA-256.
fn is_sha256_hex(value: &str) -> bool {
    value.len() == SHA256_HEX_LEN && value.chars().all(|c| c.is_ascii_hexdigit())
}

/// Read and check a publish Job's termination message.
///
/// Everything the controller can verify against what it already knows is
/// verified: the raw hash must be the build's measured checksum, the file
/// name must be exactly the one that hash implies for this `VMImage`, the
/// compressed hash must be a SHA-256 and both sizes non-zero. A confused or
/// compromised Job therefore cannot point a host at another name or hash.
///
/// # Errors
/// A message saying what was wrong.
pub fn parse_published(
    message: &str,
    vmimage: &str,
    artifact: &BuildArtifactStatus,
) -> Result<Published, String> {
    let published: Published =
        serde_json::from_str(message.trim()).map_err(|e| format!("not a result: {e}"))?;
    let measured = artifact
        .checksum
        .as_deref()
        .ok_or("the build has no measured checksum")?;
    let measured = measured.strip_prefix(SHA256_PREFIX).unwrap_or(measured);
    if !published.raw_sha256.eq_ignore_ascii_case(measured) {
        return Err(format!(
            "raw hash {} is not the build's {measured}",
            published.raw_sha256
        ));
    }
    let expected_file = store_file_name(vmimage, &published.raw_sha256);
    if published.file != expected_file || !is_store_file_name(&published.file) {
        return Err(format!(
            "file {:?} is not {expected_file:?}",
            published.file
        ));
    }
    if !is_sha256_hex(&published.compressed_sha256) {
        return Err("compressed hash is not a SHA-256".to_string());
    }
    if published.raw_size == 0 || published.compressed_size == 0 {
        return Err("a size is zero".to_string());
    }
    Ok(published)
}

/// A publish that has not finished.
#[must_use]
pub fn publishing(message: Option<&str>) -> ServedArtifactStatus {
    ServedArtifactStatus {
        phase: ServedArtifactPhase::Publishing,
        file: None,
        raw_sha256: None,
        raw_size: None,
        compressed_sha256: None,
        compressed_size: None,
        message: message.map(str::to_string),
    }
}

/// A `Failed` row with `message`.
#[must_use]
pub fn failed_status(message: &str) -> ServedArtifactStatus {
    ServedArtifactStatus {
        phase: ServedArtifactPhase::Failed,
        message: Some(message.to_string()),
        ..publishing(None)
    }
}

/// Map a publish Job, and its pod's termination message once it has one, to
/// the status row.
#[must_use]
pub fn served_status(
    vmimage: &str,
    artifact: &BuildArtifactStatus,
    job: &Job,
    termination_message: Option<&str>,
) -> ServedArtifactStatus {
    let status = job.status.as_ref();
    let succeeded = status.and_then(|s| s.succeeded).unwrap_or(0);
    let failed = status.and_then(|s| s.failed).unwrap_or(0);

    if succeeded > 0 {
        let Some(message) = termination_message else {
            return publishing(Some("publish Job succeeded; reading its result"));
        };
        return match parse_published(message, vmimage, artifact) {
            Ok(p) => ServedArtifactStatus {
                phase: ServedArtifactPhase::Ready,
                file: Some(p.file),
                raw_sha256: Some(p.raw_sha256),
                raw_size: Some(p.raw_size),
                compressed_sha256: Some(p.compressed_sha256),
                compressed_size: Some(p.compressed_size),
                message: None,
            },
            Err(why) => failed_status(&format!("publish Job reported {why}")),
        };
    }
    if failed > 0 {
        return failed_status("publish Job failed; see its pod's log");
    }
    publishing(None)
}

/// The store files some `VMImage` currently names, sorted and unique: what
/// the publish Job's sweep must keep.
#[must_use]
pub fn kept_files<'a>(served: impl Iterator<Item = &'a ServedArtifactStatus>) -> Vec<String> {
    served
        .filter_map(|s| s.file.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

#[cfg(test)]
#[path = "publish_tests.rs"]
mod publish_tests;
