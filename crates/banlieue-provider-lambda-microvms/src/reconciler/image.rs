// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! `VMImage` reconciler: the Lambda MicroVM images a `VMImage` boots from
//! (ADR-0169 Decision 5, roadmap 25 phase E).
//!
//! One row per `lambda-microvms` `Provider` this workload serves, each
//! recording in `lambdaMicrovms` one image per size the `Provider` maps
//! ([`image_plan::mapped_sizes`]): the controller boots the entry for the
//! size its `VMClass` maps to.
//!
//! - **`Template`**: `ref` is the ARN of an image an admin built. The
//!   provider reads it (`ListMicrovmImages` by name, then its newest built
//!   version) and records it under that version's size, which must be one
//!   the `Provider` maps. It is never deleted: no finalizer.
//! - **`BuildContext`**: published by a Job per `Provider`
//!   ([`super::publish_job`]) when the provider has a publish image and the
//!   `Provider` declares `connection.lambdaMicrovms.publisher`; otherwise the
//!   row says `PublishNotEnabled` or `PublisherNotConfigured`. The Job
//!   builds only the sizes that are stale ([`image_plan::stale_sizes`]) and
//!   reports the images it built in its termination message, which this
//!   reconciler records. A rebuilt context is a new version of each image;
//!   the version it replaces is recorded in `supersededRefs` and pruned by
//!   another Job once no `LambdaMicrovmMachine` names it. The `VMImage`
//!   carries [`LAMBDA_MICROVMS_VM_IMAGE_FINALIZER`], added before the first
//!   publish, until a delete Job has removed the images banlieue built.
//!
//! For both kinds the pinned base image version is read
//! ([`image_plan::base_check`]): `DEPRECATED` sets the `VMImage` condition
//! `BaseImageDeprecated` and the row stays ready; `RECALLED` or gone sets
//! `BaseImageUnavailable` and the row is not ready. A `VMImage` whose
//! architecture is not the `Provider`'s is never ready there.
//!
//! Throttling and other transient failures keep the row as it was, so a
//! ready image never flips to not ready on a slow service.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use banlieue_api::aws;
use banlieue_api::banlieue::{
    Architecture, ImagePerProviderStatus, ImageSource, ImageSourceKind,
    LAMBDA_MICROVMS_VM_IMAGE_FINALIZER, LambdaMicrovmImages, LambdaMicrovmsConnection,
    LambdaMicrovmsPublisher, Provider, VMImage, vmimage_condition_types,
};
use banlieue_api::infrastructure::LambdaMicrovmMachine;
use banlieue_aws::LambdaMicrovmsApi;
use banlieue_provider_sdk::finalizer::{ensure_finalizer, remove_finalizer};
use banlieue_provider_sdk::reconciler::{
    list_providers_of_class, providers_in_scope, requeue_default, requeue_long, serves,
};
use banlieue_provider_sdk::ssa::{
    FIELD_MANAGER_PROVIDER_LAMBDA_MICROVMS, apply_status, is_not_found, status_field_manager,
};
use banlieue_provider_sdk::status::{
    condition_status, image_row, provider_rows_status, set_condition,
};
use k8s_openapi::api::batch::v1::Job;
use k8s_openapi::api::core::v1::Pod;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::Condition;
use kube::{
    ResourceExt,
    api::{Api, DeleteParams, ListParams, Patch, PatchParams},
    runtime::controller::Action,
};
use tracing::{info, warn};

use super::image_plan::{
    self, BaseCheck, JobAction, PrunePlan, aws_architecture, base_check, covers, decide_cleanup,
    decide_publish, deletable_images, managed_base_image_arn, mapped_sizes, merge_published,
    prune_plans, reasons, stale_sizes, template_entry, without_pruned,
};
use super::publish_job::{
    self, ContextSource, JobInputs, JobOutput, JobState, Mode, PublishRequest, Work, discriminator,
};
use crate::context::{Context, PublishConfig};
use crate::error::Result;
use crate::reconciler::provider::PROVIDER_CLASS_NAME;

/// The label Kubernetes puts on a Job's pods.
const JOB_NAME_LABEL: &str = "batch.kubernetes.io/job-name";
/// Reason of a `BaseImageDeprecated` condition.
pub const CONDITION_REASON_DEPRECATED: &str = "BaseImageVersionDeprecated";
/// Reason of a `BaseImageUnavailable` condition.
pub const CONDITION_REASON_UNAVAILABLE: &str = "BaseImageVersionUnavailable";
/// Between the `Provider`s' messages in one condition.
const MESSAGE_SEPARATOR: &str = "; ";

/// The first source declared for class `lambda-microvms`.
#[must_use]
pub fn find_lambda_source(sources: &[ImageSource]) -> Option<&ImageSource> {
    sources
        .iter()
        .find(|s| s.provider_class == PROVIDER_CLASS_NAME)
}

/// Whether `error` may clear by waiting: throttling, a server error or no
/// answer. Everything else (policy, credentials, a malformed request) is a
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

/// What one `Provider`'s row came to.
#[derive(Clone, Debug, PartialEq)]
pub struct RowOutcome {
    /// The row to write.
    pub row: ImagePerProviderStatus,
    /// The base image check, for the `VMImage`'s conditions.
    pub base: BaseCheck,
    /// True when something is in flight or could not be read: look again
    /// soon.
    pub transient: bool,
}

impl RowOutcome {
    fn settled(row: ImagePerProviderStatus) -> Self {
        Self {
            row,
            base: BaseCheck::Unknown,
            transient: false,
        }
    }
}

/// The row with what `existing` recorded (entries, superseded versions,
/// resolved reference and digest) kept, `ready` only when `keep_ready` and
/// the existing row was ready, and `reason` and `message` new. Pure.
#[must_use]
pub fn held_row(
    provider: &Provider,
    existing: Option<&ImagePerProviderStatus>,
    keep_ready: bool,
    reason: &str,
    message: impl Into<String>,
) -> ImagePerProviderStatus {
    let fresh = image_row(provider, false, reason, Some(message.into()));
    let Some(old) = existing else {
        return fresh;
    };
    ImagePerProviderStatus {
        ready: keep_ready && old.ready,
        resolved_ref: old.resolved_ref.clone(),
        source_digest: old.source_digest.clone(),
        superseded_refs: old.superseded_refs.clone(),
        lambda_microvms: old.lambda_microvms.clone(),
        ..fresh
    }
}

/// The `VMImage` conditions about base images after this pass: those of
/// another type are not this provider's and are left out (server-side apply
/// keeps them). A check that is [`BaseCheck::Unknown`] for any `Provider`
/// keeps a recorded condition rather than clearing it. Pure.
#[must_use]
pub fn base_conditions(
    existing: &[Condition],
    checks: &[(String, BaseCheck)],
    generation: i64,
) -> Vec<Condition> {
    let ours = [
        vmimage_condition_types::BASE_IMAGE_DEPRECATED,
        vmimage_condition_types::BASE_IMAGE_UNAVAILABLE,
    ];
    let mut out: Vec<Condition> = existing
        .iter()
        .filter(|c| ours.contains(&c.type_.as_str()))
        .cloned()
        .collect();
    let mut deprecated = Vec::new();
    let mut unavailable = Vec::new();
    let mut unknown = false;
    for (provider, check) in checks {
        match check {
            BaseCheck::Deprecated { message } => deprecated.push(format!("{provider}: {message}")),
            BaseCheck::Unavailable { message } => {
                unavailable.push(format!("{provider}: {message}"));
            }
            BaseCheck::Unknown => unknown = true,
            BaseCheck::Available => {}
        }
    }
    for (type_, reason, messages) in [
        (
            vmimage_condition_types::BASE_IMAGE_DEPRECATED,
            CONDITION_REASON_DEPRECATED,
            deprecated,
        ),
        (
            vmimage_condition_types::BASE_IMAGE_UNAVAILABLE,
            CONDITION_REASON_UNAVAILABLE,
            unavailable,
        ),
    ] {
        if !messages.is_empty() {
            set_condition(
                &mut out,
                type_,
                condition_status::TRUE,
                reason,
                messages.join(MESSAGE_SEPARATOR),
                generation,
            );
            continue;
        }
        if !unknown {
            out.retain(|c| c.type_ != type_);
        }
    }
    out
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

/// `<namespace>/<name>` of a `Provider`, for messages.
fn provider_key(provider: &Provider) -> String {
    format!(
        "{}/{}",
        provider.namespace().unwrap_or_default(),
        provider.name_any()
    )
}

/// Read the pinned `version` of the managed base image `base_image_arn`.
/// A base image the service does not know is unavailable; any other failure
/// is [`BaseCheck::Unknown`].
pub async fn read_base(
    api: &dyn LambdaMicrovmsApi,
    base_image_arn: &str,
    version: &str,
    architecture: &Architecture,
) -> BaseCheck {
    match api
        .list_managed_microvm_image_versions(base_image_arn)
        .await
    {
        Ok(versions) => base_check(&versions, version, &aws_architecture(architecture)),
        Err(e) if e.is_not_found() => BaseCheck::Unavailable {
            message: format!("base image {base_image_arn} is not published (gone)"),
        },
        Err(e) => {
            warn!(error = %e, base = base_image_arn, "cannot read the base image's versions");
            BaseCheck::Unknown
        }
    }
}

/// A `Template` source's row: the named image's newest built version,
/// recorded under its size (see the module docs). Never deleted, so no
/// `sourceDigest`.
pub async fn template_row(
    api: &dyn LambdaMicrovmsApi,
    provider: &Provider,
    connection: &LambdaMicrovmsConnection,
    source: &ImageSource,
    existing: Option<&ImagePerProviderStatus>,
) -> RowOutcome {
    let refused = |reason: &str, message: String| {
        RowOutcome::settled(image_row(provider, false, reason, Some(message)))
    };
    let lookup_failed = |e: &banlieue_aws::Error, what: String| {
        let transient = is_transient(e);
        RowOutcome {
            row: held_row(
                provider,
                existing,
                transient,
                reasons::LOOKUP_FAILED,
                format!("{what}: {}", e.status_message()),
            ),
            base: BaseCheck::Unknown,
            transient,
        }
    };
    let sizes = mapped_sizes(provider);
    if sizes.is_empty() {
        return refused(
            reasons::NO_SIZES_MAPPED,
            "the Provider maps no VMClass to a MicroVM size (spec.capabilities.instanceSizes)"
                .to_string(),
        );
    }
    let arn = source.reference.trim();
    let Some(name) = image_name_of(arn) else {
        return refused(
            reasons::INVALID_SOURCE,
            format!("ref {:?} is not a MicroVM image ARN", source.reference),
        );
    };
    let listed = match api.list_microvm_images(Some(name)).await {
        Ok(listed) => listed,
        Err(e) => return lookup_failed(&e, format!("listing the image {arn}")),
    };
    let Some(found) = listed.into_iter().find(|i| i.image_arn == arn) else {
        return refused(
            reasons::IMAGE_NOT_FOUND,
            format!("the service does not know {arn}, or this Provider's role may not see it"),
        );
    };
    let Some(version) = found.latest_active_image_version else {
        return refused(
            reasons::IMAGE_NOT_BUILT,
            format!("{arn} has no version that built"),
        );
    };
    let built = match api.get_microvm_image_version(arn, &version).await {
        Ok(Some(v)) => v,
        Ok(None) => {
            return refused(
                reasons::IMAGE_NOT_FOUND,
                format!("{arn} version {version} is gone"),
            );
        }
        Err(e) => return lookup_failed(&e, format!("reading {arn} version {version}")),
    };
    let entry = match template_entry(
        arn,
        &built,
        &aws_architecture(&connection.architecture),
        &sizes,
    ) {
        Ok(entry) => entry,
        Err((reason, message)) => return refused(reason, message),
    };
    let base = match built.base_image_version.as_deref() {
        Some(base_version) => {
            read_base(
                api,
                &built.base_image_arn,
                base_version,
                &connection.architecture,
            )
            .await
        }
        None => BaseCheck::Unknown,
    };
    let (ready, reason, message) = match &base {
        BaseCheck::Unavailable { message } => (
            false,
            reasons::BASE_IMAGE_UNAVAILABLE,
            Some(message.clone()),
        ),
        _ => (true, reasons::RECONCILED, None),
    };
    RowOutcome {
        row: ImagePerProviderStatus {
            resolved_ref: Some(arn.to_string()),
            lambda_microvms: Some(LambdaMicrovmImages {
                images: vec![entry],
            }),
            ..image_row(provider, ready, reason, message)
        },
        base,
        transient: false,
    }
}

/// The image name of `arn`, when `arn` is a MicroVM image ARN.
fn image_name_of(arn: &str) -> Option<&str> {
    if !aws::is_microvm_image_arn(arn) {
        return None;
    }
    image_plan::image_name_of_arn(arn)
}

/// The entries of `images` the CRD accepts: an image ARN and a MicroVM
/// size. Anything else a Job reported is dropped (and logged), so one bad
/// entry never fails the whole status write.
fn accepted(images: &LambdaMicrovmImages) -> LambdaMicrovmImages {
    LambdaMicrovmImages {
        images: images
            .images
            .iter()
            .filter(|e| {
                let ok = aws::is_microvm_image_arn(&e.image_arn)
                    && banlieue_api::infrastructure::lambda_microvm_machine::is_size(e.size)
                    && !e.version.is_empty();
                if !ok {
                    warn!(arn = %e.image_arn, size = e.size, "the publish Job reported an entry that is not an image of a MicroVM size; dropped");
                }
                ok
            })
            .cloned()
            .collect(),
    }
}

/// The digest a row may claim: the context's, once every mapped size's entry
/// was built from it.
fn row_digest(images: &LambdaMicrovmImages, sizes: &[u32], digest: &str) -> Option<String> {
    sizes
        .iter()
        .all(|s| {
            images
                .image_for(*s)
                .is_some_and(|e| e.source_digest.as_deref() == Some(digest))
        })
        .then(|| digest.to_string())
}

/// The versions each image's `LambdaMicrovmMachine`s name (deleting ones
/// included), across what this provider serves.
async fn running_versions(ctx: &Context, home: &str) -> Result<BTreeMap<String, BTreeSet<String>>> {
    let api: Api<LambdaMicrovmMachine> = match ctx.scope() {
        Some(scope) => scope.api(&ctx.client),
        None => Api::namespaced(ctx.client.clone(), home),
    };
    let listed = api.list(&ListParams::default()).await?;
    let mut running: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for machine in listed.items {
        running
            .entry(machine.spec.image_arn.clone())
            .or_default()
            .insert(machine.spec.image_version.clone());
    }
    Ok(running)
}

/// A `BuildContext` source's row for `provider`: check, read the base,
/// decide about the publish Job, record what it built, and prune what it
/// superseded.
async fn build_row(
    ctx: &Context,
    image: &VMImage,
    source: &ImageSource,
    provider: &Provider,
    connection: &LambdaMicrovmsConnection,
) -> RowOutcome {
    let existing = existing_row(image, provider);
    let held = |keep_ready: bool, reason: &str, message: String| {
        RowOutcome::settled(held_row(provider, existing, keep_ready, reason, message))
    };
    let Some(config) = ctx.publish.as_ref() else {
        return held(
            true,
            reasons::PUBLISH_NOT_ENABLED,
            "start the provider with --publish-image (banlieue's own image) so it can publish this image".to_string(),
        );
    };
    let Some(publisher) = connection.publisher.as_ref() else {
        return held(
            true,
            reasons::PUBLISHER_NOT_CONFIGURED,
            "the Provider declares no spec.connection.lambdaMicrovms.publisher (role, staging bucket, build role)".to_string(),
        );
    };
    let (context, digest) = match image_plan::context_of(source) {
        Ok(c) => c,
        Err(message) => return held(false, reasons::INVALID_SOURCE, message),
    };
    if matches!(context, ContextSource::Oci(_)) {
        return held(
            false,
            reasons::OCI_CONTEXT_UNSUPPORTED,
            "the publish Job fetches a build context by https:// URL with checksum only; an OCI artifact reference is not published yet".to_string(),
        );
    }
    let Some(microvm) = source.microvm.clone() else {
        return held(
            false,
            reasons::INVALID_SOURCE,
            "a BuildContext source needs microvm".to_string(),
        );
    };
    let sizes = mapped_sizes(provider);
    if sizes.is_empty() {
        return held(
            false,
            reasons::NO_SIZES_MAPPED,
            "the Provider maps no VMClass to a MicroVM size (spec.capabilities.instanceSizes)"
                .to_string(),
        );
    }
    let api = match ctx.lambda.build(provider).await {
        Ok(api) => api,
        Err(e) => {
            return RowOutcome {
                transient: true,
                ..held(true, reasons::LOOKUP_FAILED, e.status_message())
            };
        }
    };
    let base = read_base(
        api.as_ref(),
        &managed_base_image_arn(&connection.region, &microvm.base_image),
        &microvm.base_image_version,
        &connection.architecture,
    )
    .await;
    if let BaseCheck::Unavailable { message } = &base {
        return RowOutcome {
            base: base.clone(),
            ..held(false, reasons::BASE_IMAGE_UNAVAILABLE, message.clone())
        };
    }

    let recorded = existing.and_then(|r| r.lambda_microvms.as_ref());
    let stale = stale_sizes(recorded, &sizes, &digest, &microvm.base_image_version);
    let request = PublishRequest {
        source: context,
        checksum: digest.clone(),
        microvm,
        architecture: connection.architecture.clone(),
        sizes: stale.clone(),
    };
    let name = image.name_any();
    let jobs: Api<Job> = Api::namespaced(ctx.client.clone(), &config.build_namespace);
    let job_name = publish_job::job_name(Mode::Publish, provider, &name, &request.discriminator());
    let mut job_state = JobState::Absent;
    let mut output = None;
    if !stale.is_empty() {
        let job = match jobs.get_opt(&job_name).await {
            Ok(j) => j,
            Err(e) => {
                return RowOutcome {
                    base,
                    transient: true,
                    ..held(
                        true,
                        reasons::PUBLISHING,
                        format!("reading publish Job {job_name}: {e}"),
                    )
                };
            }
        };
        job_state = publish_job::job_state(job.as_ref(), k8s_openapi::jiff::Timestamp::now());
        if job_state.is_finished() {
            output = job_output(ctx, &config.build_namespace, &job_name).await;
        }
    }
    let decision = decide_publish(&stale, &job_state, output.as_ref());
    let work = Work::Publish(request);
    let target = JobTarget {
        config,
        image,
        provider,
        connection,
        publisher,
    };
    let mut message = decision.message.clone();
    if let Err(e) = apply_job_action(&jobs, decision.action, &target.inputs(&job_name, &work)).await
    {
        message = Some(format!("publish Job {job_name}: {e}"));
    }

    let superseded = existing
        .map(|r| r.superseded_refs.clone())
        .unwrap_or_default();
    let (images, mut superseded) = match decision.published.as_ref() {
        Some(published) => merge_published(recorded, &superseded, &accepted(published)),
        None => (
            recorded
                .cloned()
                .unwrap_or(LambdaMicrovmImages { images: Vec::new() }),
            superseded,
        ),
    };
    let settled = stale_sizes(Some(&images), &sizes, &digest, &request_base(source)).is_empty();
    let mut in_flight = !settled || decision.action != JobAction::None;
    if settled && !superseded.is_empty() {
        let (left, pending) = prune(ctx, &target, &images, &superseded).await;
        superseded = left;
        in_flight |= pending;
    }

    let ready = covers(Some(&images), &sizes) && !decision.failed;
    let (reason, message) = if settled {
        (reasons::RECONCILED.to_string(), None)
    } else {
        (decision.reason.clone(), message)
    };
    let mut row = image_row(provider, ready, &reason, message);
    row.source_digest = row_digest(&images, &sizes, &digest);
    row.superseded_refs = superseded;
    row.lambda_microvms = (!images.images.is_empty()).then_some(images);
    RowOutcome {
        row,
        base,
        transient: in_flight,
    }
}

/// The pinned base version of a `BuildContext` source.
fn request_base(source: &ImageSource) -> String {
    source
        .microvm
        .as_ref()
        .map(|m| m.base_image_version.clone())
        .unwrap_or_default()
}

/// The Job settings and objects every Job of one row shares.
struct JobTarget<'a> {
    config: &'a PublishConfig,
    image: &'a VMImage,
    provider: &'a Provider,
    connection: &'a LambdaMicrovmsConnection,
    publisher: &'a LambdaMicrovmsPublisher,
}

impl JobTarget<'_> {
    /// The inputs of a Job named `job_name` doing `work`.
    fn inputs<'b>(&'b self, job_name: &'b str, work: &'b Work) -> JobInputs<'b> {
        JobInputs {
            job_name,
            namespace: &self.config.build_namespace,
            image: &self.config.image,
            service_account: &self.config.service_account,
            vmimage: self.image,
            provider: self.provider,
            connection: self.connection,
            publisher: self.publisher,
            work,
            tolerations: &self.config.tolerations,
        }
    }
}

/// Run the prunes due for this row. Returns the superseded versions left
/// and whether a prune is still in flight. A machine listing that fails
/// skips every prune: a version would otherwise read as unused.
async fn prune(
    ctx: &Context,
    target: &JobTarget<'_>,
    images: &LambdaMicrovmImages,
    superseded: &[String],
) -> (Vec<String>, bool) {
    let home = target.provider.namespace().unwrap_or_default();
    let running = match running_versions(ctx, &home).await {
        Ok(r) => r,
        Err(e) => {
            warn!(error = %e, "prune skipped: cannot list LambdaMicrovmMachines");
            return (superseded.to_vec(), true);
        }
    };
    let jobs: Api<Job> = Api::namespaced(ctx.client.clone(), &target.config.build_namespace);
    let mut left = superseded.to_vec();
    let mut pending = false;
    for plan in prune_plans(Some(images), superseded, &running) {
        match run_prune(&jobs, target, &plan).await {
            Ok(true) => left = without_pruned(&left, &plan),
            Ok(false) => pending = true,
            Err(e) => {
                warn!(error = %e, image = %plan.image_arn, "prune Job could not be run");
                pending = true;
            }
        }
    }
    (left, pending)
}

/// One prune Job: create it, wait for it, retry it. `Ok(true)` once it has
/// succeeded.
async fn run_prune(jobs: &Api<Job>, target: &JobTarget<'_>, plan: &PrunePlan) -> Result<bool> {
    let disc = discriminator(&[
        &plan.image_arn,
        &plan.keep.join(","),
        &plan.remove.join(","),
    ]);
    let job_name = publish_job::job_name(
        Mode::Prune,
        target.provider,
        &target.image.name_any(),
        &disc,
    );
    let job = jobs.get_opt(&job_name).await?;
    let state = publish_job::job_state(job.as_ref(), k8s_openapi::jiff::Timestamp::now());
    let decision = decide_cleanup(&state);
    let work = Work::Prune {
        image_arn: plan.image_arn.clone(),
        keep: plan.keep.clone(),
    };
    apply_job_action(jobs, decision.action, &target.inputs(&job_name, &work)).await?;
    Ok(decision.done)
}

/// Reconcile one `VMImage`: one row per `lambda-microvms` `Provider` this
/// workload serves, and the base image conditions.
///
/// # Errors
/// [`crate::Error`] on Kubernetes API failure.
pub async fn reconcile(image: Arc<VMImage>, ctx: Arc<Context>) -> Result<Action> {
    let api: Api<VMImage> = Api::all(ctx.client.clone());
    if image.metadata.deletion_timestamp.is_some() {
        return finalize(&api, &image, &ctx).await;
    }
    let holds_finalizer = image
        .finalizers()
        .iter()
        .any(|f| f == LAMBDA_MICROVMS_VM_IMAGE_FINALIZER);
    let Some(source) = find_lambda_source(&image.spec.sources) else {
        // No lambda-microvms source any more: what was published stays with
        // its ownership tags, and the finalizer has nothing left to guard.
        if holds_finalizer {
            remove_finalizer(&api, image.as_ref(), LAMBDA_MICROVMS_VM_IMAGE_FINALIZER).await?;
        }
        return Ok(requeue_long());
    };
    let of_class =
        list_providers_of_class(&ctx.client, ctx.namespace.as_deref(), PROVIDER_CLASS_NAME).await?;
    let providers = providers_in_scope(of_class, ctx.provider_name.as_deref());
    if providers.is_empty() {
        info!("no lambda-microvms Providers in scope; leaving status untouched");
        return Ok(requeue_long());
    }
    let is_build = source.kind == ImageSourceKind::BuildContext;
    if is_build {
        ensure_finalizer(&api, image.as_ref(), LAMBDA_MICROVMS_VM_IMAGE_FINALIZER).await?;
    }

    let mut rows = Vec::with_capacity(providers.len());
    let mut checks = Vec::with_capacity(providers.len());
    let mut any_transient = false;
    for provider in &providers {
        let outcome = provider_row(&ctx, &image, source, provider).await;
        any_transient |= outcome.transient;
        checks.push((provider_key(provider), outcome.base));
        rows.push(outcome.row);
    }

    let namespace = providers
        .first()
        .and_then(ResourceExt::namespace)
        .unwrap_or_default();
    let field_manager = status_field_manager(
        FIELD_MANAGER_PROVIDER_LAMBDA_MICROVMS,
        ctx.provider_name.as_deref(),
        &namespace,
    );
    let generation = image.metadata.generation.unwrap_or(0);
    let mut status = provider_rows_status(rows, generation);
    let existing_conditions = image
        .status
        .as_ref()
        .map(|s| s.conditions.clone())
        .unwrap_or_default();
    status.conditions = base_conditions(&existing_conditions, &checks, generation);
    apply_status(&api, &image.name_any(), &field_manager, &status, true).await?;
    // A source switched to Template: what was published stays with its
    // ownership tags, and the finalizer has nothing left to guard.
    if !is_build && holds_finalizer {
        remove_finalizer(&api, image.as_ref(), LAMBDA_MICROVMS_VM_IMAGE_FINALIZER).await?;
    }
    Ok(if any_transient {
        requeue_default()
    } else {
        requeue_long()
    })
}

/// One `Provider`'s row: the checks every kind shares, then the kind's own.
async fn provider_row(
    ctx: &Context,
    image: &VMImage,
    source: &ImageSource,
    provider: &Provider,
) -> RowOutcome {
    let existing = existing_row(image, provider);
    let refused = |reason: &str, message: String| {
        RowOutcome::settled(held_row(provider, existing, false, reason, message))
    };
    let Some(connection) = provider.spec.connection.lambda_microvms.as_ref() else {
        return refused(
            reasons::LOOKUP_FAILED,
            "the Provider declares no spec.connection.lambdaMicrovms".to_string(),
        );
    };
    if image.spec.architecture != connection.architecture {
        return refused(
            reasons::ARCHITECTURE_MISMATCH,
            format!(
                "the image is {}; this Provider runs {} only",
                publish_job::architecture_flag(&image.spec.architecture),
                publish_job::architecture_flag(&connection.architecture)
            ),
        );
    }
    match source.kind {
        ImageSourceKind::BuildContext => build_row(ctx, image, source, provider, connection).await,
        ImageSourceKind::Template => match ctx.lambda.build(provider).await {
            Ok(api) => template_row(api.as_ref(), provider, connection, source, existing).await,
            Err(e) => RowOutcome {
                transient: true,
                ..RowOutcome::settled(held_row(
                    provider,
                    existing,
                    true,
                    reasons::LOOKUP_FAILED,
                    e.status_message(),
                ))
            },
        },
        _ => refused(
            reasons::UNSUPPORTED_SOURCE_KIND,
            format!(
                "a lambda-microvms source is a BuildContext or a Template, not {:?}",
                source.kind
            ),
        ),
    }
}

/// Carry out a Job action. Server-side apply creates (or adopts) the Job; a
/// delete is in the background and a 404 is success.
async fn apply_job_action(
    jobs: &Api<Job>,
    action: JobAction,
    inputs: &JobInputs<'_>,
) -> Result<()> {
    match action {
        JobAction::None => Ok(()),
        JobAction::Create => {
            let manifest = publish_job::build_job(inputs);
            jobs.patch(
                inputs.job_name,
                &PatchParams::apply(FIELD_MANAGER_PROVIDER_LAMBDA_MICROVMS).force(),
                &Patch::Apply(&manifest),
            )
            .await?;
            info!(
                job = inputs.job_name,
                mode = inputs.work.mode().as_str(),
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

/// A deleted `VMImage`: for each `Provider` this workload serves whose row
/// records images banlieue built, run the delete Job and keep the finalizer
/// until it has succeeded. A `Provider` that is gone, or no longer declares
/// a publisher, holds nothing: what it published stays with its ownership
/// tags. A `Template` image is never deleted.
async fn finalize(api: &Api<VMImage>, image: &VMImage, ctx: &Context) -> Result<Action> {
    if !image
        .finalizers()
        .iter()
        .any(|f| f == LAMBDA_MICROVMS_VM_IMAGE_FINALIZER)
    {
        return Ok(requeue_long());
    }
    info!("finalizing VMImage: deleting the MicroVM images it published");
    let Some(config) = ctx.publish.as_ref() else {
        warn!("publishing is not enabled; releasing the VMImage with its images left in place");
        remove_finalizer(api, image, LAMBDA_MICROVMS_VM_IMAGE_FINALIZER).await?;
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
        let image_arns = deletable_images(row.lambda_microvms.as_ref(), &row.superseded_refs);
        if image_arns.is_empty() {
            continue;
        }
        let providers: Api<Provider> = Api::namespaced(ctx.client.clone(), &row.provider_namespace);
        let Some(provider) = providers.get_opt(&row.provider_name).await? else {
            warn!(provider = %row.provider_name, "Provider gone; what it published stays in place");
            continue;
        };
        let Some(connection) = provider.spec.connection.lambda_microvms.as_ref() else {
            continue;
        };
        let Some(publisher) = connection.publisher.as_ref() else {
            warn!(provider = %row.provider_name, "no publisher declared; what it published stays in place");
            continue;
        };
        let jobs: Api<Job> = Api::namespaced(ctx.client.clone(), &config.build_namespace);
        let job_name = publish_job::job_name(
            Mode::Delete,
            &provider,
            &image.name_any(),
            &image.uid().unwrap_or_default(),
        );
        let job = jobs.get_opt(&job_name).await?;
        let state = publish_job::job_state(job.as_ref(), k8s_openapi::jiff::Timestamp::now());
        let decision = decide_cleanup(&state);
        let work = Work::Delete { image_arns };
        let target = JobTarget {
            config,
            image,
            provider: &provider,
            connection,
            publisher,
        };
        apply_job_action(&jobs, decision.action, &target.inputs(&job_name, &work)).await?;
        if !decision.done {
            pending = true;
            info!(provider = %row.provider_name, job = %job_name, "delete in progress");
        }
    }
    if pending {
        return Ok(requeue_default());
    }
    remove_finalizer(api, image, LAMBDA_MICROVMS_VM_IMAGE_FINALIZER).await?;
    Ok(requeue_long())
}

#[cfg(test)]
#[path = "image_tests.rs"]
mod image_tests;
