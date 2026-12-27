// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! `VMImage` reconciler: the AMI a `VMImage` boots from on EC2.
//!
//! - **`Template`**: the source's `ref` is the ID of an AMI an admin
//!   published by hand (`ami-` and 8 or 17 hex digits). Admin-asserted, like
//!   Azure's `Template` and a Proxmox template VMID, and **regional**: one row
//!   per `Provider` with `zones` empty, which the scheduler reads as ready in
//!   every zone. The provider reads the AMI with `DescribeImages` and records
//!   what the controller and scheduler decide on in the row's `ec2`
//!   attributes: architecture, root device name, boot mode and TPM support
//!   (roadmap 24 phase E). An AMI EC2 does not know (or this identity may not
//!   see), one not `available`, one not EBS-backed, or one of an
//!   architecture banlieue does not run is refused with a named reason.
//!   Throttling and other transient failures keep the row as it was, so a
//!   ready image never flips to not ready on a slow EC2. banlieue never
//!   touches the AMI (ADR-0028), so the `VMImage` gets no finalizer.
//! - **`Url`**: published into an AMI named exactly like the `VMImage`
//!   (ADR-0162 Decision 9). Per `Provider`, the reconciler reads the AMI of
//!   that name, looks at its publish Job in the build namespace, and lets
//!   [`ami::decide_publish`] say what to do: create the Job, delete a
//!   finished one so the next pass recreates it, or nothing. The Job runs
//!   `banlieue provider ec2 image-publish` as the publisher ServiceAccount,
//!   which assumes the `Provider`'s `spec.connection.ec2.publisher` role. A
//!   usable AMI is then read like a `Template` one, so the row records the
//!   same attributes. The row is not ready with a named reason while the
//!   provider has no publish image (`PublishNotEnabled`), the `Provider`
//!   declares no publisher (`PublisherNotConfigured`), the shared build is
//!   not done, or the Job is running or failed. The `VMImage` carries
//!   [`VM_IMAGE_FINALIZER`] until a delete Job has removed the AMI and the
//!   snapshot it published; one switched away from `Url` is released and
//!   what was published stays in EC2 with its ownership tags.
//!   A `Provider` that authenticates with a static access key
//!   (`credentialsRef` and `roleArn`, ADR-0185) publishes too (ADR-0192): the
//!   provider assumes the publisher role with the key, once per Job, and the
//!   Job receives only that short-lived session, never the key.
//! - Every other kind: not ready, `UnsupportedSourceKind`.

use std::sync::Arc;

use banlieue_api::aws;
use banlieue_api::banlieue::vmimage::{MAX_EC2_IMAGE_ATTRIBUTE_LEN, MAX_EC2_ROOT_DEVICE_NAME_LEN};
use banlieue_api::banlieue::{
    Ec2ImageArchitecture, Ec2ImageAttributes, ImagePerProviderStatus, ImageSource, ImageSourceKind,
    OsFamily, Provider, VMImage,
};
use banlieue_aws::Ec2Api;
use banlieue_aws::types::{ARCH_ARM64_MAC, ImageInfo};
use banlieue_provider_sdk::finalizer::{ensure_finalizer, remove_finalizer};
use banlieue_provider_sdk::reconciler::{
    list_providers_of_class, providers_in_scope, requeue_default, requeue_long, serves,
};
use banlieue_provider_sdk::ssa::{
    FIELD_MANAGER_PROVIDER_EC2, apply_status, is_not_found, status_field_manager,
};
use banlieue_provider_sdk::status::{image_row, provider_rows_status};
use k8s_openapi::api::batch::v1::Job;
use k8s_openapi::api::core::v1::Pod;
use kube::{
    ResourceExt,
    api::{Api, DeleteParams, ListParams, Patch, PatchParams},
    runtime::controller::Action,
};
use tracing::{info, warn};

use super::ami::{self, JobAction, classify_ami, decide_delete, decide_publish, gate_build};
use super::publish_job::{self, JobInputs, JobOutput, JobState, Mode};
use crate::context::Context;
use crate::error::Result;
use crate::reconciler::provider::PROVIDER_CLASS_NAME;

/// Finalizer on a `VMImage` with an `ec2` `Url` source: held until what it
/// published (the AMI and its snapshot) is deleted (ADR-0162 Decision 8).
/// Distinct from the other backends', so each releases only its own.
pub const VM_IMAGE_FINALIZER: &str = "banlieue.io/vmimage-ec2";
/// The label Kubernetes puts on a Job's pods.
const JOB_NAME_LABEL: &str = "batch.kubernetes.io/job-name";

/// Stable `reason` strings for `ImagePerProviderStatus.reason`. A `Url`
/// source's are in [`super::ami::reasons`].
pub mod reasons {
    /// The reference is an AMI ID.
    pub const RECONCILED: &str = "Reconciled";
    /// `ref` is not an AMI ID.
    pub const INVALID_REF: &str = "InvalidRef";
    /// Only `Template` and `Url` sources are served on EC2.
    pub const UNSUPPORTED_SOURCE_KIND: &str = "UnsupportedSourceKind";
    /// EC2 does not know the AMI, or this identity may not see it.
    pub const AMI_NOT_FOUND: &str = "AmiNotFound";
    /// The AMI's state is not `available` (`pending`, `failed`,
    /// `deregistered`, ...).
    pub const AMI_NOT_AVAILABLE: &str = "AmiNotAvailable";
    /// The AMI is instance-store backed; banlieue launches EBS only.
    pub const AMI_NOT_EBS_BACKED: &str = "AmiNotEbsBacked";
    /// The AMI's architecture is not `x86_64`, `arm64` or `arm64_mac`.
    pub const AMI_ARCHITECTURE_UNSUPPORTED: &str = "AmiArchitectureUnsupported";
    /// The AMI is macOS and `spec.osFamily` is not `macos`, or the reverse.
    pub const AMI_OS_FAMILY_MISMATCH: &str = "AmiOsFamilyMismatch";
    /// The AMI's root device name is not a `/dev/` device name.
    pub const AMI_ROOT_DEVICE_INVALID: &str = "AmiRootDeviceInvalid";
    /// The AMI could not be read yet (throttled, EC2 or the network
    /// failing) and no earlier reading exists.
    pub const AMI_UNVERIFIED: &str = "AmiUnverified";
    /// EC2 refused to describe the AMI (policy, credentials, a malformed
    /// ID).
    pub const AMI_DESCRIBE_FAILED: &str = "AmiDescribeFailed";
}

/// EC2's `architecture` of an `amd64` image.
const EC2_ARCH_X86_64: &str = "x86_64";
/// EC2's `architecture` of an `arm64` image.
const EC2_ARCH_ARM64: &str = "arm64";
/// The prefix of a device name.
const DEVICE_PREFIX: &str = "/dev/";

/// The first source declared for class `ec2`.
#[must_use]
pub fn find_ec2_source(sources: &[ImageSource]) -> Option<&ImageSource> {
    sources
        .iter()
        .find(|s| s.provider_class == PROVIDER_CLASS_NAME)
}

/// The row for `provider` and `source`, decided from the source alone.
///
/// A `Template` whose `ref` is an AMI ID is ready with that ID (trimmed) as
/// `resolvedRef`; a `Template` with any other `ref` is `InvalidRef`; every
/// other kind is `UnsupportedSourceKind`.
#[must_use]
pub fn row_for(provider: &Provider, source: &ImageSource) -> ImagePerProviderStatus {
    if source.kind != ImageSourceKind::Template {
        return image_row(
            provider,
            false,
            reasons::UNSUPPORTED_SOURCE_KIND,
            Some(format!(
                "EC2 takes a Template source (the ID of a hand-published AMI); publishing a \
                 {:?} source into an AMI is roadmap 24 phase D",
                source.kind
            )),
        );
    }
    let ami = source.reference.trim();
    if !aws::is_ami_id(ami) {
        return image_row(
            provider,
            false,
            reasons::INVALID_REF,
            Some(format!(
                "ref {:?} is not an AMI ID (ami- and 8 or 17 hex digits)",
                source.reference
            )),
        );
    }
    ImagePerProviderStatus {
        resolved_ref: Some(ami.to_string()),
        ..image_row(provider, true, reasons::RECONCILED, None)
    }
}

/// The recorded architecture of EC2's `architecture`, or `None` for one
/// banlieue does not run (`i386`, and `x86_64_mac`: ADR-0196 covers Apple
/// silicon only). `arm64_mac` is never read as Linux `arm64`.
fn architecture_of(ec2: &str) -> Option<Ec2ImageArchitecture> {
    match ec2 {
        EC2_ARCH_X86_64 => Some(Ec2ImageArchitecture::Amd64),
        EC2_ARCH_ARM64 => Some(Ec2ImageArchitecture::Arm64),
        ARCH_ARM64_MAC => Some(Ec2ImageArchitecture::Arm64Mac),
        _ => None,
    }
}

/// Whether `name` is `/dev/` and lowercase letters or digits, within the
/// recorded length.
fn is_device_name(name: &str) -> bool {
    name.len() <= MAX_EC2_ROOT_DEVICE_NAME_LEN as usize
        && name.strip_prefix(DEVICE_PREFIX).is_some_and(|dev| {
            !dev.is_empty()
                && dev
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
}

/// `value` when it fits the recorded length, else `None` (never truncated:
/// a cut value could read as another).
fn bounded(value: Option<&String>) -> Option<String> {
    value
        .filter(|v| v.len() <= MAX_EC2_IMAGE_ATTRIBUTE_LEN as usize)
        .cloned()
}

/// The row for `provider` and the AMI `ami` as `DescribeImages` reported it
/// (`None`: EC2 does not know it, or this identity may not see it). Pure.
#[must_use]
pub fn row_from_image(
    provider: &Provider,
    ami: &str,
    image: Option<&ImageInfo>,
) -> ImagePerProviderStatus {
    let refused = |reason: &str, message: String| image_row(provider, false, reason, Some(message));
    let Some(image) = image else {
        return refused(
            reasons::AMI_NOT_FOUND,
            format!("EC2 does not know {ami}, or this Provider's role may not see it"),
        );
    };
    if !image.is_available() {
        return refused(
            reasons::AMI_NOT_AVAILABLE,
            format!("{ami} is {}, not available", image.state),
        );
    }
    if !image.is_ebs_backed() {
        return refused(
            reasons::AMI_NOT_EBS_BACKED,
            format!(
                "{ami} has root device type {}; banlieue launches EBS-backed AMIs only",
                image.root_device_type
            ),
        );
    }
    let Some(architecture) = architecture_of(&image.architecture) else {
        return refused(
            reasons::AMI_ARCHITECTURE_UNSUPPORTED,
            format!(
                "{ami} is {}; banlieue runs x86_64 (amd64), arm64 and arm64_mac",
                image.architecture
            ),
        );
    };
    if !is_device_name(&image.root_device_name) {
        return refused(
            reasons::AMI_ROOT_DEVICE_INVALID,
            format!(
                "{ami} has root device {:?}, not a /dev/ device name",
                image.root_device_name
            ),
        );
    }
    ImagePerProviderStatus {
        resolved_ref: Some(ami.to_string()),
        min_os_disk_size_gib: image.root_volume_size_gib,
        ec2: Some(Ec2ImageAttributes {
            architecture,
            root_device_name: image.root_device_name.clone(),
            boot_mode: bounded(image.boot_mode.as_ref()),
            tpm_support: bounded(image.tpm_support.as_ref()),
            ena_support: image.ena_support,
        }),
        ..image_row(provider, true, reasons::RECONCILED, None)
    }
}

/// `row`, refused when the AMI it records is macOS and the image's
/// `os_family` is not, or the reverse. The scheduler places by `osFamily`
/// (ADR-0196 Decision 1), so a wrong one would allocate a Mac host for a
/// Linux AMI, or launch a macOS AMI on a Linux type.
#[must_use]
pub fn check_os_family(
    provider: &Provider,
    os_family: &OsFamily,
    row: ImagePerProviderStatus,
) -> ImagePerProviderStatus {
    let Some(attributes) = row.ec2.as_ref().filter(|_| row.ready) else {
        return row;
    };
    let mac_ami = attributes.architecture.is_mac();
    if mac_ami == (*os_family == OsFamily::Macos) {
        return row;
    }
    let message = if mac_ami {
        "the AMI is macOS (arm64_mac) but spec.osFamily is not macos"
    } else {
        "spec.osFamily is macos but the AMI is not a macOS one"
    };
    image_row(
        provider,
        false,
        reasons::AMI_OS_FAMILY_MISMATCH,
        Some(message.to_string()),
    )
}

/// Whether `error` may clear by waiting: throttling, an EC2 server error or
/// no answer. Everything else (policy, credentials, a malformed ID) is a
/// refusal the row reports.
#[must_use]
pub fn is_transient(error: &banlieue_aws::Error) -> bool {
    matches!(
        error,
        banlieue_aws::Error::Throttled(_)
            | banlieue_aws::Error::Server(_)
            | banlieue_aws::Error::Transport(_)
    )
}

/// What [`template_row`] decided.
#[derive(Clone, Debug, PartialEq)]
pub struct RowDecision {
    /// The row to write.
    pub row: ImagePerProviderStatus,
    /// True when EC2 could not answer for now: read again soon.
    pub transient: bool,
}

/// The row for `provider` and an `ec2` `source`: [`row_for`]'s checks, then
/// `DescribeImages` for a `Template` AMI ([`row_from_image`]).
///
/// On a transient failure ([`is_transient`]) the `existing` row is kept when
/// it is for the same AMI, so a ready image stays ready; with no such row the
/// result is a not-ready [`reasons::AMI_UNVERIFIED`] row.
pub async fn template_row(
    api: &dyn Ec2Api,
    provider: &Provider,
    source: &ImageSource,
    existing: Option<&ImagePerProviderStatus>,
) -> RowDecision {
    let checked = row_for(provider, source);
    let Some(ami) = checked.resolved_ref.clone() else {
        return RowDecision {
            row: checked,
            transient: false,
        };
    };
    match api.describe_image(&ami).await {
        Ok(image) => RowDecision {
            row: row_from_image(provider, &ami, image.as_ref()),
            transient: false,
        },
        Err(e) if is_transient(&e) => {
            warn!(error = %e, "DescribeImages failed for now; keeping the row as it was");
            let kept = existing
                .filter(|r| r.resolved_ref.as_deref() == Some(ami.as_str()))
                .cloned();
            RowDecision {
                row: kept.unwrap_or_else(|| {
                    image_row(
                        provider,
                        false,
                        reasons::AMI_UNVERIFIED,
                        Some(format!(
                            "{ami} could not be read yet: {}",
                            e.status_message()
                        )),
                    )
                }),
                transient: true,
            }
        }
        Err(e) => RowDecision {
            row: image_row(
                provider,
                false,
                reasons::AMI_DESCRIBE_FAILED,
                Some(format!(
                    "DescribeImages for {ami} was refused: {}",
                    e.status_message()
                )),
            ),
            transient: false,
        },
    }
}

/// This `VMImage`'s existing row for `provider`, if any.
fn existing_row<'a>(image: &'a VMImage, provider: &Provider) -> Option<&'a ImagePerProviderStatus> {
    let namespace = provider.namespace().unwrap_or_default();
    let name = provider.name_any();
    image
        .status
        .as_ref()?
        .per_provider
        .iter()
        .find(|r| r.provider_name == name && r.provider_namespace == namespace)
}

/// Reconcile one `VMImage`: one row per `ec2` `Provider` this workload
/// serves. A `Template` source is read from EC2; a `Url` source is published
/// by a Job (ADR-0162 Decision 9) and finalized by another.
///
/// # Errors
/// [`crate::Error`] on Kubernetes API failure.
pub async fn reconcile(image: Arc<VMImage>, ctx: Arc<Context>) -> Result<Action> {
    let api: Api<VMImage> = Api::all(ctx.client.clone());
    if image.metadata.deletion_timestamp.is_some() {
        return finalize(&api, &image, &ctx).await;
    }
    let Some(source) = find_ec2_source(&image.spec.sources) else {
        return Ok(requeue_long());
    };
    let of_class =
        list_providers_of_class(&ctx.client, ctx.namespace.as_deref(), PROVIDER_CLASS_NAME).await?;
    let providers = providers_in_scope(of_class, ctx.provider_name.as_deref());
    if providers.is_empty() {
        info!("no ec2 Providers in scope; leaving status untouched");
        return Ok(requeue_long());
    }
    let is_url = source.kind == ImageSourceKind::Url;
    if is_url {
        ensure_finalizer(&api, image.as_ref(), VM_IMAGE_FINALIZER).await?;
    }
    let mut rows: Vec<ImagePerProviderStatus> = Vec::with_capacity(providers.len());
    let mut any_transient = false;
    for provider in &providers {
        if is_url {
            let row = url_row(&ctx, &image, provider).await;
            any_transient |= !row.ready || row.reason.as_deref() == Some(ami::reasons::PUBLISHING);
            rows.push(row);
            continue;
        }
        let existing = existing_row(&image, provider);
        let decision = match ctx.ec2.build(provider).await {
            Ok(api) => template_row(api.as_ref(), provider, source, existing).await,
            // No client (an unusable connection, STS unreachable): the
            // Provider's own status reports why; keep what was recorded.
            Err(e) => {
                warn!(error = %e, "no EC2 client for this Provider; keeping the row as it was");
                let checked = row_for(provider, source);
                RowDecision {
                    row: existing.cloned().unwrap_or_else(|| {
                        if checked.resolved_ref.is_none() {
                            return checked;
                        }
                        image_row(
                            provider,
                            false,
                            reasons::AMI_UNVERIFIED,
                            Some(format!(
                                "the AMI could not be read yet: {}",
                                e.status_message()
                            )),
                        )
                    }),
                    transient: true,
                }
            }
        };
        any_transient |= decision.transient;
        rows.push(check_os_family(
            provider,
            &image.spec.os_family,
            decision.row,
        ));
    }

    // ADR-0087 (Amendment 2026-11-01): started for one Provider, this
    // workload writes its row under that Provider's own manager.
    let namespace = providers
        .first()
        .and_then(ResourceExt::namespace)
        .unwrap_or_default();
    let field_manager = status_field_manager(
        FIELD_MANAGER_PROVIDER_EC2,
        ctx.provider_name.as_deref(),
        &namespace,
    );
    let status = provider_rows_status(rows, image.metadata.generation.unwrap_or(0));
    apply_status(&api, &image.name_any(), &field_manager, &status, true).await?;
    // A source switched away from Url: what was published stays in EC2 with its
    // ownership tags, and the finalizer has no work left to guard.
    if !is_url && image.finalizers().iter().any(|f| f == VM_IMAGE_FINALIZER) {
        remove_finalizer(&api, image.as_ref(), VM_IMAGE_FINALIZER).await?;
    }
    // A deregistered AMI is noticed on the long cadence; a publish in flight
    // or a throttled read is tried again soon (and a Job's change wakes it).
    Ok(if any_transient {
        requeue_default()
    } else {
        requeue_long()
    })
}

/// The row when nothing new can be decided: a ready row stays as it was, with
/// the new message; otherwise a not-ready row naming `reason`.
fn holding_row(
    provider: &Provider,
    existing: Option<&ImagePerProviderStatus>,
    reason: &str,
    message: impl Into<String>,
) -> ImagePerProviderStatus {
    let message = Some(message.into());
    match existing {
        Some(row) if row.ready => ImagePerProviderStatus {
            reason: Some(reason.to_string()),
            message,
            ..row.clone()
        },
        _ => image_row(provider, false, reason, message),
    }
}

/// A `Template` source naming `ami_id`, so [`template_row`] reads the AMI and
/// records its attributes exactly as for a hand-published one.
fn template_source_for(ami_id: &str) -> ImageSource {
    ImageSource {
        provider_class: PROVIDER_CLASS_NAME.to_string(),
        kind: ImageSourceKind::Template,
        reference: ami_id.to_string(),
        import_from: None,
        checksum: None,
        microvm: None,
    }
}

/// A `Url` source's row for `provider`: read the AMI named like the `VMImage`,
/// look at its publish Job, decide ([`decide_publish`]), carry the decision
/// out, and report.
async fn url_row(ctx: &Context, image: &VMImage, provider: &Provider) -> ImagePerProviderStatus {
    let existing = existing_row(image, provider);
    let Some(config) = ctx.publish.as_ref() else {
        return holding_row(
            provider,
            existing,
            ami::reasons::PUBLISH_NOT_ENABLED,
            "start the provider with --publish-image (banlieue's own image) so it can publish this image",
        );
    };
    let Some(ec2) = provider.spec.connection.ec2.as_ref() else {
        return holding_row(
            provider,
            existing,
            ami::reasons::PUBLISHER_NOT_CONFIGURED,
            "the Provider declares no spec.connection.ec2",
        );
    };
    let Some(publisher) = ec2.publisher.as_ref() else {
        return holding_row(
            provider,
            existing,
            ami::reasons::PUBLISHER_NOT_CONFIGURED,
            "the Provider declares no spec.connection.ec2.publisher (role, staging bucket, VM Import role)",
        );
    };
    let artifact = image
        .status
        .as_ref()
        .and_then(|s| s.build_artifact.as_ref());
    let build = match gate_build(artifact) {
        Ok(b) => b,
        Err((reason, message)) => return holding_row(provider, existing, reason, message),
    };
    let api = match ctx.ec2.build(provider).await {
        Ok(a) => a,
        Err(e) => {
            return holding_row(
                provider,
                existing,
                ami::reasons::LOOKUP_FAILED,
                e.status_message(),
            );
        }
    };
    let name = image.name_any();
    let read = match api.find_image_by_name(&name).await {
        Ok(r) => r,
        Err(e) => {
            return holding_row(
                provider,
                existing,
                ami::reasons::LOOKUP_FAILED,
                format!("reading the AMI named {name}: {}", e.status_message()),
            );
        }
    };
    let state = classify_ami(
        read.as_ref(),
        &image.uid().unwrap_or_default(),
        build.hex.as_deref(),
    );

    let jobs: Api<Job> = Api::namespaced(ctx.client.clone(), &config.build_namespace);
    let build_uid = build.artifact.os_artifact_uid.clone().unwrap_or_default();
    let job_name = publish_job::job_name(Mode::Publish, provider, &name, &build_uid);
    let job = match jobs.get_opt(&job_name).await {
        Ok(j) => j,
        Err(e) => {
            return holding_row(
                provider,
                existing,
                ami::reasons::PUBLISHING,
                format!("reading publish Job {job_name}: {e}"),
            );
        }
    };
    let job_state = publish_job::job_state(job.as_ref(), k8s_openapi::jiff::Timestamp::now());
    let decision = decide_publish(&state, &job_state);

    let digest = build.digest();
    let inputs = JobInputs {
        job_name: &job_name,
        namespace: &config.build_namespace,
        image: &config.image,
        service_account: &config.service_account,
        mode: Mode::Publish,
        vmimage: image,
        provider,
        ec2,
        publisher,
        artifact: Some(build.artifact),
        checksum: digest.as_deref(),
        tpm: build.tpm,
        tolerations: &config.tolerations,
        session: None,
    };
    let mut message = decision.message.clone();
    if let Err(e) = apply_job_action(ctx, &jobs, decision.action, inputs).await {
        message = Some(format!("publish Job {job_name}: {}", e.status_message()));
    }
    if matches!(job_state, JobState::Succeeded | JobState::Failed { .. })
        && let Some(JobOutput::Error { code, message: m }) =
            job_output(ctx, &config.build_namespace, &job_name).await
        && !decision.ready
    {
        message = Some(format!(
            "{}; last error {code}: {m}",
            message.unwrap_or_default()
        ));
    }

    // A usable AMI is read like a hand-published one, so its attributes (the
    // architecture, TPM support, root device, minimum disk) are recorded.
    let Some(ami_id) = decision.image_id.as_deref() else {
        return image_row(provider, decision.ready, decision.reason, message);
    };
    let mut row = template_row(
        api.as_ref(),
        provider,
        &template_source_for(ami_id),
        existing,
    )
    .await
    .row;
    if decision.reason != ami::reasons::RECONCILED {
        row.reason = Some(decision.reason.to_string());
        row.message = message;
    }
    // The digest of the AMI this row resolves to, never the build's: the
    // controller boots only a row whose digest is the current build's.
    row.source_digest = ami::ami_source_digest(&state);
    row
}

/// Carry out a Job action. Server-side apply creates (or adopts) the Job; a
/// delete is in the background and a 404 is success. A `Create` for a static
/// key `Provider` first mints the Job's session (ADR-0192), once, so a Job
/// that is merely observed never costs an STS call.
///
/// # Errors
/// The session's ([`Ec2ClientFactory::publish_session`](crate::client::Ec2ClientFactory::publish_session)),
/// or the API server's.
async fn apply_job_action(
    ctx: &Context,
    jobs: &Api<Job>,
    action: JobAction,
    mut inputs: JobInputs<'_>,
) -> Result<()> {
    match action {
        JobAction::None => Ok(()),
        JobAction::Create => {
            let session = ctx.ec2.publish_session(inputs.provider).await?;
            inputs.session = session.as_ref();
            let manifest = publish_job::build_job(&inputs);
            jobs.patch(
                inputs.job_name,
                &PatchParams::apply(FIELD_MANAGER_PROVIDER_EC2).force(),
                &Patch::Apply(&manifest),
            )
            .await?;
            info!(
                job = inputs.job_name,
                mode = inputs.mode.as_str(),
                "image Job applied"
            );
            Ok(())
        }
        JobAction::Delete => {
            match jobs
                .delete(inputs.job_name, &DeleteParams::background())
                .await
            {
                Ok(_) => {}
                Err(e) if is_not_found(&e) => {}
                Err(e) => return Err(e.into()),
            }
            info!(job = inputs.job_name, "image Job deleted, to be recreated");
            Ok(())
        }
    }
}

/// The termination message of a finished Job's pod, parsed. `None` when the
/// pod is gone or its message is not one of the Job's JSON lines.
async fn job_output(ctx: &Context, namespace: &str, job_name: &str) -> Option<JobOutput> {
    let pods: Api<Pod> = Api::namespaced(ctx.client.clone(), namespace);
    let listed = pods
        .list(&ListParams::default().labels(&format!("{JOB_NAME_LABEL}={job_name}")))
        .await
        .map_err(|e| warn!(job = job_name, error = %e, "cannot read the Job's pods"))
        .ok()?;
    listed.items.iter().rev().find_map(|pod| {
        pod.status
            .as_ref()?
            .container_statuses
            .as_ref()?
            .iter()
            .find_map(|c| {
                let message = c.state.as_ref()?.terminated.as_ref()?.message.as_deref()?;
                publish_job::parse_output(message)
            })
    })
}

/// A deleted `VMImage` with an `ec2` `Url` source: for each `Provider` this
/// workload serves, run the delete Job (the AMI and snapshot this image
/// published) and keep the finalizer until it has succeeded. A `Provider` that
/// is gone, or no longer declares a publisher, holds nothing: what it
/// published stays in EC2 with its ownership tags (ADR-0028).
async fn finalize(api: &Api<VMImage>, image: &VMImage, ctx: &Context) -> Result<Action> {
    if !image.finalizers().iter().any(|f| f == VM_IMAGE_FINALIZER) {
        return Ok(requeue_long());
    }
    info!("finalizing VMImage: deleting the AMI and snapshot it published");
    let Some(config) = ctx.publish.as_ref() else {
        warn!("publishing is not enabled; releasing the VMImage with its AMI left in EC2");
        remove_finalizer(api, image, VM_IMAGE_FINALIZER).await?;
        return Ok(requeue_long());
    };
    let scope = ctx.provider_name.as_deref();
    let rows = image
        .status
        .as_ref()
        .map(|s| s.per_provider.clone())
        .unwrap_or_default();
    let mut pending = false;
    for row in rows.iter().filter(|r| serves(scope, &r.provider_name)) {
        let providers: Api<Provider> = Api::namespaced(ctx.client.clone(), &row.provider_namespace);
        let Some(provider) = providers.get_opt(&row.provider_name).await? else {
            warn!(provider = %row.provider_name, "Provider gone; what it published stays in EC2");
            continue;
        };
        let (Some(ec2), Some(publisher)) = (
            provider.spec.connection.ec2.as_ref(),
            provider
                .spec
                .connection
                .ec2
                .as_ref()
                .and_then(|e| e.publisher.as_ref()),
        ) else {
            warn!(provider = %row.provider_name, "no publisher declared; what it published stays in EC2");
            continue;
        };
        let jobs: Api<Job> = Api::namespaced(ctx.client.clone(), &config.build_namespace);
        let name = image.name_any();
        let job_name = publish_job::job_name(
            Mode::Delete,
            &provider,
            &name,
            &image.uid().unwrap_or_default(),
        );
        let job = jobs.get_opt(&job_name).await?;
        let job_state = publish_job::job_state(job.as_ref(), k8s_openapi::jiff::Timestamp::now());
        let decision = decide_delete(&job_state);
        let inputs = JobInputs {
            job_name: &job_name,
            namespace: &config.build_namespace,
            image: &config.image,
            service_account: &config.service_account,
            mode: Mode::Delete,
            vmimage: image,
            provider: &provider,
            ec2,
            publisher,
            artifact: None,
            checksum: None,
            tpm: false,
            tolerations: &config.tolerations,
            session: None,
        };
        apply_job_action(ctx, &jobs, decision.action, inputs).await?;
        if !decision.done {
            pending = true;
            info!(provider = %row.provider_name, message = %decision.message, "delete in progress");
        }
    }
    if pending {
        return Ok(requeue_default());
    }
    remove_finalizer(api, image, VM_IMAGE_FINALIZER).await?;
    Ok(requeue_long())
}

#[cfg(test)]
#[path = "image_tests.rs"]
mod image_tests;
