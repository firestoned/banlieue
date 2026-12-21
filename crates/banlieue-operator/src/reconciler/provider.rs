// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! The `Provider` → workload reconciler.
//!
//! For every `Provider`, resolve its `ProviderClass` and server-side-apply the
//! per-instance workload (ADR-0003). Deletion is handled by a finalizer rather
//! than owner references alone, because the ClusterRoleBinding is cluster-scoped
//! and a namespaced owner cannot garbage-collect it.
//!
//! This controller writes **only** `Provider.status.workload`. It never touches
//! `status.conditions` — that list is owned by the provider's own field manager,
//! and a plain list without `x-kubernetes-list-type: map` cannot be merged
//! per-entry by two managers (ADR-0012).

use std::sync::Arc;

use banlieue_api::banlieue::{
    EC2_HOSTS_FINALIZER, Provider, ProviderClass, ProviderClassSpec, ProviderConnection,
    ProviderDeployment, ProviderSpec, ProviderWorkloadStatus, WorkloadMode,
};
use banlieue_provider_sdk::finalizer::{ensure_finalizer, remove_finalizer};
use banlieue_provider_sdk::reconciler::{requeue_default, requeue_on_error};
use banlieue_provider_sdk::ssa::{
    apply_status, delete_ignoring_404, is_not_found, server_side_apply,
};
use k8s_openapi::api::apps::v1::Deployment;
use k8s_openapi::api::coordination::v1::Lease;
use k8s_openapi::api::core::v1::ServiceAccount;
use k8s_openapi::api::rbac::v1::{ClusterRoleBinding, Role, RoleBinding};
use k8s_openapi::jiff::Timestamp;
use kube::api::{DeleteParams, ListParams};
use kube::runtime::controller::Action;
use kube::{Api, Resource, ResourceExt};
use serde_json::json;
use tracing::{debug, info, warn};

use crate::context::Context;
use crate::error::{Error, Result};
use crate::events;
use crate::heartbeat::{self, Transition};
use crate::naming::{cluster_scoped_name, owned_by_selector, workload_name};
use crate::workload::{
    ARTIFACT_FETCH_BACKEND, WorkloadInputs, WorkloadSet, artifact_role_name, build_workload,
    job_rules, jobs_role_name, owner_reference, shared_cluster_role_binding_name,
    wants_shared_cluster_role,
};

/// Finalizer held on every `Provider` this operator manages.
///
/// Present solely so the cluster-scoped ClusterRoleBinding (and, when a class
/// pins `workloadNamespace` away from the Provider, the other unowned objects)
/// can be removed before the Provider disappears.
pub const FINALIZER: &str = "banlieue.io/provider-workload";

/// Field manager for everything this operator writes.
pub const FIELD_MANAGER: &str = "banlieue.io/operator";

/// Why a `Provider` is intentionally not being reconciled into a workload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    /// `Provider.spec.paused` is set.
    ProviderPaused,
    /// The referenced `ProviderClass.spec.paused` is set.
    ClassPaused,
}

impl SkipReason {
    /// Human-readable explanation for logs.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ProviderPaused => "Provider.spec.paused is set",
            Self::ClassPaused => "ProviderClass.spec.paused is set",
        }
    }
}

/// Whether reconciliation is suspended, and by which object.
///
/// A paused `Provider` wins over a paused class: it is the more specific
/// signal, and naming it points the reader at the object actually edited.
#[must_use]
pub fn skip_reason(provider: &ProviderSpec, class: &ProviderClassSpec) -> Option<SkipReason> {
    if provider.paused {
        return Some(SkipReason::ProviderPaused);
    }
    if class.paused {
        return Some(SkipReason::ClassPaused);
    }
    None
}

/// The `--watch-namespace-selector` value for a Provider's workload, from its
/// `spec.namespaceSelector` (ADR-0133 Decision 11).
///
/// `None` when the backend cannot serve shared namespaces (its binary does not
/// parse the flag, and the pod would fail at startup), or the Provider declares
/// no selector, or an empty one: an empty
/// selector serves nothing (banlieue never defaults to every namespace), and a
/// blank flag would mean "unset", so it renders no flag at all and the provider
/// serves its home namespace only.
#[must_use]
pub fn watch_namespace_selector(spec: &ProviderSpec, backend: &str) -> Option<String> {
    if !banlieue_provider_sdk::scope::supports_shared_provider(backend) {
        return None;
    }
    banlieue_provider_sdk::scope::selector_to_string(spec.namespace_selector.as_ref()?)
}

/// Names of the ConfigMap and Secret (in that order) a Provider's CA bundle is
/// read from, if any.
///
/// Drives the `resourceNames` on the generated Role. An inline PEM needs no
/// grant at all — nothing is read from the API server.
#[must_use]
pub fn ca_bundle_refs(connection: &ProviderConnection) -> (Option<String>, Option<String>) {
    let Some(ca_bundle) = connection.ca_bundle.as_ref() else {
        return (None, None);
    };
    (
        ca_bundle.config_map_ref.as_ref().map(|s| s.name.clone()),
        ca_bundle.secret_ref.as_ref().map(|s| s.name.clone()),
    )
}

/// Build the status stanza describing a Provider's workload.
///
/// A missing Deployment, or one whose status the apiserver has not populated,
/// reads as zero ready replicas rather than being reported healthy.
#[must_use]
pub fn workload_status(
    deployment: Option<&Deployment>,
    namespace: &str,
    name: &str,
    observed_generation: Option<i64>,
) -> ProviderWorkloadStatus {
    let ready_replicas = deployment
        .and_then(|d| d.status.as_ref())
        .and_then(|s| s.ready_replicas)
        .unwrap_or(0);

    ProviderWorkloadStatus {
        mode: WorkloadMode::Managed,
        deployment_name: Some(name.to_string()),
        // The workload's ServiceAccount carries the workload's name (ADR-0126).
        service_account_name: Some(name.to_string()),
        namespace: namespace.to_string(),
        ready_replicas: Some(ready_replicas),
        observed_generation,
        ..Default::default()
    }
}

/// The status stanza for an External provider (ADR-0060 Decision 3): its
/// mode and the namespace its identity lives in, and nothing about a
/// Deployment — there is none. Whether the process is running is the
/// provider's own `Ready` condition and Lease to say.
#[must_use]
pub fn external_workload_status(
    namespace: &str,
    service_account: &str,
    observed_generation: Option<i64>,
) -> ProviderWorkloadStatus {
    ProviderWorkloadStatus {
        mode: WorkloadMode::External,
        deployment_name: None,
        service_account_name: Some(service_account.to_string()),
        namespace: namespace.to_string(),
        ready_replicas: None,
        observed_generation,
        ..Default::default()
    }
}

/// Why a class cannot produce a workload for its mode, if it cannot.
///
/// A Managed class needs an image to run; an External one runs nothing.
/// The class's own status reports this too (`providerclass::assess`); this
/// check stops the Provider reconciler from applying a half-built set.
#[must_use]
pub fn missing_image(class: &ProviderClassSpec) -> Option<&'static str> {
    (class.deployment_mode() == ProviderDeployment::Managed && class.image.is_none())
        .then_some("ProviderClass.spec.image is required for a Managed class")
}

/// Reconcile one `Provider` into its workload.
///
/// # Errors
/// Returns an error if the API server rejects a read, apply, or delete.
pub async fn reconcile(provider: Arc<Provider>, ctx: Arc<Context>) -> Result<Action> {
    let name = provider.name_any();
    let namespace = provider
        .namespace()
        .ok_or(Error::Missing("Provider.metadata.namespace"))?;
    // ADR-0131: a Provider outside the served namespaces is left alone, before
    // any finalizer or workload is written. A deleting one is not skipped.
    let deleting = provider.meta().deletion_timestamp.is_some();
    if let Some(action) = ctx.skip_unserved(&namespace, deleting) {
        return Ok(action);
    }
    let providers: Api<Provider> = Api::namespaced(ctx.client.clone(), &namespace);

    if deleting {
        return cleanup(&provider, &providers, &ctx).await;
    }

    ensure_finalizer(&providers, provider.as_ref(), FINALIZER).await?;

    let class_name = &provider.spec.provider_class_ref.name;
    let classes: Api<ProviderClass> = Api::all(ctx.client.clone());
    let Some(class) = classes.get_opt(class_name).await? else {
        warn!(
            provider = %name,
            class = %class_name,
            "ProviderClass not found — cannot provision a workload"
        );
        emit(&ctx, &provider, events::class_not_found(class_name)).await;
        return Ok(requeue_default());
    };

    if let Some(why) = missing_image(&class.spec) {
        warn!(provider = %name, class = %class_name, "{why}");
        return Ok(requeue_default());
    }

    if let Some(reason) = skip_reason(&provider.spec, &class.spec) {
        info!(provider = %name, reason = reason.as_str(), "skipping workload reconcile");
        emit(&ctx, &provider, events::reconcile_skipped(reason)).await;
        // Deliberately the NORMAL requeue, not the long one. Nothing watches
        // `ProviderClass`, so a paused resource is only re-examined when this
        // timer fires — and with the 300s long requeue, un-pausing took up to
        // five minutes to take effect. A paused check is a cheap no-op, so the
        // slower interval bought nothing and cost responsiveness. Caught by the
        // kind e2e, which timed out waiting for an unpaused workload.
        return Ok(requeue_default());
    }

    apply_workload(&provider, &class, &namespace, &ctx).await?;
    let workload_namespace = class.spec.workload_namespace_or(&namespace).to_string();
    emit(
        &ctx,
        &provider,
        events::workload_applied(
            &workload_name(&class.name_any(), &name),
            &workload_namespace,
        ),
    )
    .await;

    for pruned in prune_orphans(&provider, &class, &namespace, &ctx).await? {
        emit(&ctx, &provider, events::workload_pruned(&pruned)).await;
    }

    let recheck_in = publish_status(&provider, &class, &namespace, &providers, &ctx).await?;

    // ADR-0102: back no later than the moment the heartbeat could go stale.
    Ok(Action::requeue(heartbeat::requeue_after(recheck_in)))
}

/// Publish an Event against `provider`.
///
/// Deliberately swallows failures: an Event is diagnostic output, and losing
/// one must never fail a reconcile that otherwise succeeded.
async fn emit(ctx: &Context, provider: &Provider, event: kube::runtime::events::Event) {
    let reason = event.reason.clone();
    if let Err(e) = ctx
        .recorder
        .publish(&event, &provider.object_ref(&()))
        .await
    {
        warn!(error = %e, %reason, "failed to publish event");
    }
}

/// Delete objects that belong to this Provider but are no longer part of its
/// current workload.
///
/// ADR-0007 deliberately ships the `providerClassRef` immutability policy as
/// *optional* hardening and states the controller must not depend on it,
/// "falling back to the controller's delete-and-recreate semantics". This is
/// those semantics.
///
/// Without it, editing `spec.providerClassRef` on a cluster that never applied
/// `deploy/admission/` changes the derived name, so a second workload appears
/// while the first keeps running — two provider pods for one backend, both
/// holding credentials. The stale ClusterRoleBinding is worse: nothing owns it,
/// and a name-based cleanup computed from the *current* class could never find
/// it again, so it would leak permanently.
///
/// Selection is by label, pinned to both provider name and namespace, and
/// searches **every** namespace — a class change can move the workload
/// namespace too, so scoping the search to the current one would miss the
/// orphan entirely.
async fn prune_orphans(
    provider: &Provider,
    class: &ProviderClass,
    provider_namespace: &str,
    ctx: &Context,
) -> Result<Vec<String>> {
    let name = provider.name_any();
    let selector = owned_by_selector(provider_namespace, &name);

    let external = class.spec.deployment_mode() == ProviderDeployment::External;
    let identity = vec![workload_name(&class.name_any(), &name)];
    // External deploys nothing: any Deployment left from a Managed past is
    // an orphan to remove, not something to keep.
    let keep_deployments = if external {
        Vec::new()
    } else {
        identity.clone()
    };
    // Roles and RoleBindings come in pairs for Managed: the controller's, and
    // the read-only import identity's (ADR-0016 §4). External has no import.
    let mut keep_rbac = identity.clone();
    if !external {
        keep_rbac.push(format!(
            "{}-import",
            workload_name(&class.name_any(), &name)
        ));
    }
    // The Job Role and RoleBinding in the build namespace, for a Managed
    // backend that runs Jobs; a class change to one that runs none prunes them.
    if !external && job_rules(&class.spec.backend).is_some() {
        keep_rbac.push(jobs_role_name(&class.name_any(), provider_namespace, &name));
    }
    // The port-forward Role and RoleBinding in the build namespace, for an
    // External Cloud Hypervisor Provider only (ADR-0190 Decision 5).
    if external && class.spec.backend == ARTIFACT_FETCH_BACKEND {
        keep_rbac.push(artifact_role_name(
            &class.name_any(),
            provider_namespace,
            &name,
        ));
    }
    let mut keep_cluster_scoped = vec![cluster_scoped_name(
        &class.name_any(),
        provider_namespace,
        &name,
    )];
    // The opt-in shared-serving binding stays only while the Provider still
    // declares a selector; dropping the selector prunes it (ADR-0134).
    if wants_shared_cluster_role(
        &class.spec.backend,
        watch_namespace_selector(&provider.spec, &class.spec.backend).as_deref(),
    ) {
        keep_cluster_scoped.push(shared_cluster_role_binding_name(
            &class.name_any(),
            provider_namespace,
            &name,
        ));
    }

    let mut pruned = Vec::new();
    pruned.extend(prune_namespaced::<Deployment>(ctx, &selector, &keep_deployments).await?);
    pruned.extend(prune_namespaced::<ServiceAccount>(ctx, &selector, &identity).await?);
    pruned.extend(prune_namespaced::<Role>(ctx, &selector, &keep_rbac).await?);
    pruned.extend(prune_namespaced::<RoleBinding>(ctx, &selector, &keep_rbac).await?);
    pruned.extend(prune_cluster_role_bindings(ctx, &selector, &keep_cluster_scoped).await?);

    // One name may appear for several kinds; the caller emits one Event per
    // distinct workload, not per object.
    pruned.sort_unstable();
    pruned.dedup();
    Ok(pruned)
}

/// Delete every namespaced object of kind `K` matching `selector`, except those
/// named in `keep`. An empty `keep` deletes all of them.
///
/// A **set**, not a single name: one Provider legitimately owns more than one
/// Role — the controller's and the import identity's (ADR-0016 §4). When this
/// took a single name the pruner deleted the import Role and RoleBinding
/// moments after the reconciler created them, on every pass, forever.
async fn prune_namespaced<K>(ctx: &Context, selector: &str, keep: &[String]) -> Result<Vec<String>>
where
    K: kube::Resource<Scope = k8s_openapi::NamespaceResourceScope, DynamicType = ()>
        + Clone
        + std::fmt::Debug
        + serde::de::DeserializeOwned,
{
    let all: Api<K> = Api::all(ctx.client.clone());
    let found = all.list(&ListParams::default().labels(selector)).await?;
    let mut removed = Vec::new();

    for object in found.items {
        let object_name = object.name_any();
        if keep.iter().any(|k| k == &object_name) {
            continue;
        }
        let Some(object_namespace) = object.namespace() else {
            continue;
        };
        let api: Api<K> = Api::namespaced(ctx.client.clone(), &object_namespace);
        delete_ignoring_404(&api, &object_name, &DeleteParams::default()).await?;
        info!(
            kind = std::any::type_name::<K>(),
            namespace = %object_namespace,
            name = %object_name,
            "pruned workload object no longer part of this Provider"
        );
        removed.push(object_name);
    }
    Ok(removed)
}

/// The cluster-scoped half of [`prune_namespaced`].
async fn prune_cluster_role_bindings(
    ctx: &Context,
    selector: &str,
    keep: &[String],
) -> Result<Vec<String>> {
    let api: Api<ClusterRoleBinding> = Api::all(ctx.client.clone());
    let found = api.list(&ListParams::default().labels(selector)).await?;
    let mut removed = Vec::new();

    for binding in found.items {
        let binding_name = binding.name_any();
        if keep.contains(&binding_name) {
            continue;
        }
        delete_ignoring_404(&api, &binding_name, &DeleteParams::default()).await?;
        info!(name = %binding_name, "pruned orphaned ClusterRoleBinding");
        removed.push(binding_name);
    }
    Ok(removed)
}

/// Server-side apply every object backing this Provider.
async fn apply_workload(
    provider: &Provider,
    class: &ProviderClass,
    provider_namespace: &str,
    ctx: &Context,
) -> Result<()> {
    let workload_namespace = class
        .spec
        .workload_namespace_or(provider_namespace)
        .to_string();
    let (ca_config_map, ca_secret) = ca_bundle_refs(&provider.spec.connection);
    let namespace_selector = watch_namespace_selector(&provider.spec, &class.spec.backend);
    let owner = provider
        .meta()
        .uid
        .as_ref()
        .map(|uid| owner_reference(&provider.name_any(), uid));

    let inputs = WorkloadInputs {
        class_name: &class.name_any(),
        class: &class.spec,
        provider_name: &provider.name_any(),
        provider_namespace,
        workload_namespace: &workload_namespace,
        credentials_secret: provider.spec.connection.credentials_secret(),
        build_toleration: &ctx.build_toleration,
        lambda_microvms_quota: Some(&ctx.lambda_microvms_quota),
        ca_bundle_config_map: ca_config_map.as_deref(),
        ca_bundle_secret: ca_secret.as_deref(),
        watch_namespace_selector: namespace_selector.as_deref(),
        azure_openbao: provider
            .spec
            .connection
            .azure
            .as_ref()
            .and_then(|azure| azure.openbao.as_ref()),
        owner,
    };
    let set = build_workload(&inputs, &ctx.imagebuild_namespace);

    // External keeps its ServiceAccount with the Provider (workload.rs).
    let service_account_namespace = set
        .service_account
        .metadata
        .namespace
        .clone()
        .unwrap_or_else(|| workload_namespace.clone());
    let service_accounts: Api<ServiceAccount> =
        Api::namespaced(ctx.client.clone(), &service_account_namespace);
    let deployments: Api<Deployment> = Api::namespaced(ctx.client.clone(), &workload_namespace);
    let roles: Api<Role> = Api::namespaced(ctx.client.clone(), provider_namespace);
    let role_bindings: Api<RoleBinding> = Api::namespaced(ctx.client.clone(), provider_namespace);
    let cluster_role_bindings: Api<ClusterRoleBinding> = Api::all(ctx.client.clone());

    // Order matters: the identity and its permissions must exist before the
    // pod that uses them, or the provider starts up unable to read anything.
    server_side_apply(&service_accounts, FIELD_MANAGER, &set.service_account).await?;
    server_side_apply(&roles, FIELD_MANAGER, &set.role).await?;
    server_side_apply(&role_bindings, FIELD_MANAGER, &set.role_binding).await?;
    // The import identity: read-only, cross-namespace, so the import Job can
    // reach this Provider and its credentials from the build namespace
    // (ADR-0016 §4).
    if let Some(import_role) = &set.import_role {
        server_side_apply(&roles, FIELD_MANAGER, import_role).await?;
    }
    if let Some(import_role_binding) = &set.import_role_binding {
        server_side_apply(&role_bindings, FIELD_MANAGER, import_role_binding).await?;
    }
    // The provider's Job access, a Role in the build namespace (never the
    // shared ClusterRole, where Job create would reach every namespace).
    apply_jobs_rbac(&set, ctx).await?;
    server_side_apply(
        &cluster_role_bindings,
        FIELD_MANAGER,
        &set.cluster_role_binding,
    )
    .await?;
    if let Some(shared) = &set.shared_cluster_role_binding {
        server_side_apply(&cluster_role_bindings, FIELD_MANAGER, shared).await?;
    }
    if let Some(deployment) = &set.deployment {
        server_side_apply(&deployments, FIELD_MANAGER, deployment).await?;
    }

    debug!(
        provider = %provider.name_any(),
        namespace = %workload_namespace,
        workload = %set.service_account.name_any(),
        external = set.deployment.is_none(),
        "workload applied"
    );
    Ok(())
}

/// Server-side apply the provider's build-namespace Roles and RoleBindings:
/// its Job grant, when its backend runs Jobs, and an External Cloud
/// Hypervisor host's port-forward grant (ADR-0190 Decision 5).
///
/// A missing build namespace is not an error: it exists once the imagebuilder
/// is installed (ADR-0016), and until then the provider has no artifact to
/// import, publish or fetch, so nothing to do with the grant. The reconcile
/// carries on with a warning, and a later one applies the grant.
async fn apply_jobs_rbac(set: &WorkloadSet, ctx: &Context) -> Result<()> {
    let pairs = [
        (&set.jobs_role, &set.jobs_role_binding),
        (&set.artifact_role, &set.artifact_role_binding),
    ];
    for (role, binding) in pairs {
        let (Some(role), Some(binding)) = (role, binding) else {
            continue;
        };
        apply_build_namespace_pair(role, binding, ctx).await?;
    }
    Ok(())
}

/// Apply one Role and its RoleBinding in the build namespace, tolerating a
/// namespace that does not exist yet.
async fn apply_build_namespace_pair(
    role: &Role,
    binding: &RoleBinding,
    ctx: &Context,
) -> Result<()> {
    let roles: Api<Role> = Api::namespaced(ctx.client.clone(), &ctx.imagebuild_namespace);
    let bindings: Api<RoleBinding> = Api::namespaced(ctx.client.clone(), &ctx.imagebuild_namespace);
    let applied = match server_side_apply(&roles, FIELD_MANAGER, role).await {
        Ok(_) => server_side_apply(&bindings, FIELD_MANAGER, binding)
            .await
            .map(|_| ()),
        Err(e) => Err(e),
    };
    match applied {
        Ok(()) => Ok(()),
        Err(banlieue_provider_sdk::Error::Kube(e)) if is_not_found(&e) => {
            warn!(
                namespace = %ctx.imagebuild_namespace,
                role = %role.name_any(),
                "build namespace not found; the provider's build-namespace Role waits for it"
            );
            Ok(())
        }
        Err(e) => Err(e.into()),
    }
}

/// Mirror the workload's readiness and the provider's heartbeat into
/// `Provider.status.workload`. Returns how long until the heartbeat could
/// change on its own (ADR-0102).
async fn publish_status(
    provider: &Provider,
    class: &ProviderClass,
    provider_namespace: &str,
    providers: &Api<Provider>,
    ctx: &Context,
) -> Result<std::time::Duration> {
    let mut status = if class.spec.deployment_mode() == ProviderDeployment::External {
        external_workload_status(
            provider_namespace,
            &workload_name(&class.name_any(), &provider.name_any()),
            provider.meta().generation,
        )
    } else {
        let workload_namespace = class.spec.workload_namespace_or(provider_namespace);
        let name = workload_name(&class.name_any(), &provider.name_any());
        let deployments: Api<Deployment> = Api::namespaced(ctx.client.clone(), workload_namespace);
        let deployment = deployments.get_opt(&name).await?;
        workload_status(
            deployment.as_ref(),
            workload_namespace,
            &name,
            provider.meta().generation,
        )
    };

    // ADR-0102: the provider's own Lease says whether it is running. It lives
    // where its workload does, under its workload name, for Managed and
    // External alike; one `get`, no watch.
    let lease_name = workload_name(&class.name_any(), &provider.name_any());
    let leases: Api<Lease> = Api::namespaced(ctx.client.clone(), &status.namespace);
    let lease = leases.get_opt(&lease_name).await?;
    let reading = heartbeat::evaluate(lease.as_ref(), Timestamp::now(), ctx.provider_stale_after);
    let previous = provider
        .status
        .as_ref()
        .and_then(|s| s.workload.as_ref())
        .and_then(|w| w.heartbeat);
    match heartbeat::transition(previous, reading.heartbeat) {
        Some(Transition::WentStale) => {
            let last = reading
                .last_heartbeat_time
                .as_ref()
                .map(|t| t.0.to_string());
            warn!(provider = %provider.name_any(), lease = %lease_name, "provider heartbeat is stale");
            emit(
                ctx,
                provider,
                events::heartbeat_stale(&lease_name, last.as_deref()),
            )
            .await;
        }
        Some(Transition::Restored) => {
            info!(provider = %provider.name_any(), lease = %lease_name, "provider heartbeat restored");
            emit(ctx, provider, events::heartbeat_restored(&lease_name)).await;
        }
        None => {}
    }
    status.heartbeat = Some(reading.heartbeat);
    status.last_heartbeat_time = reading.last_heartbeat_time;

    // Patch only `status.workload`; `status.conditions` stays owned by the
    // provider's own field manager (ADR-0012).
    apply_status(
        providers,
        &provider.name_any(),
        FIELD_MANAGER,
        &json!({ "workload": status }),
        true,
    )
    .await?;

    Ok(reading.recheck_in)
}

/// Delete what owner references cannot, then release the finalizer.
/// Whether a deleting `Provider`'s workload must keep running: the EC2
/// provider still holds Mac Dedicated Hosts and its finalizer
/// [`EC2_HOSTS_FINALIZER`] (ADR-0196 Decision 4). Removing the workload then
/// would leave each host billing with nothing left to release it. Pure.
#[must_use]
pub fn waits_for_hosts(provider: &Provider) -> bool {
    provider
        .finalizers()
        .iter()
        .any(|f| f == EC2_HOSTS_FINALIZER)
}

/// How often a deleting `Provider` that still holds hosts is looked at
/// again. A host lives at least 24 hours, so this needs no urgency; the
/// finalizer's removal is a change, which wakes the reconcile anyway.
pub const HOSTS_WAIT_REQUEUE: std::time::Duration = std::time::Duration::from_secs(300);

async fn cleanup(provider: &Provider, providers: &Api<Provider>, ctx: &Context) -> Result<Action> {
    let name = provider.name_any();
    let namespace = provider
        .namespace()
        .ok_or(Error::Missing("Provider.metadata.namespace"))?;
    if waits_for_hosts(provider) {
        info!(
            provider = %name,
            "workload kept: the provider still holds Dedicated Hosts (finalizer {EC2_HOSTS_FINALIZER})"
        );
        return Ok(Action::requeue(HOSTS_WAIT_REQUEUE));
    }
    // Delete by LABEL, not by a recomputed name. A name derived from the
    // Provider's current `providerClassRef` cannot find objects created under a
    // previous class, so a name-based cleanup would leak exactly the objects
    // that owner references also cannot reach — the cluster-scoped
    // ClusterRoleBinding above all. Searching by label across all namespaces
    // also covers a workload namespace that moved.
    //
    // Owner references still garbage-collect the same-namespace objects; this
    // is belt-and-braces for them and the only mechanism for the rest.
    let selector = owned_by_selector(&namespace, &name);

    prune_cluster_role_bindings(ctx, &selector, &[]).await?;
    // Deleting the Provider: keep nothing, including the import identity's
    // Role and RoleBinding.
    prune_namespaced::<Deployment>(ctx, &selector, &[]).await?;
    prune_namespaced::<ServiceAccount>(ctx, &selector, &[]).await?;
    prune_namespaced::<Role>(ctx, &selector, &[]).await?;
    prune_namespaced::<RoleBinding>(ctx, &selector, &[]).await?;

    info!(provider = %name, "workload cleaned up");
    emit(
        ctx,
        provider,
        events::workload_deleted(&workload_name(
            &provider.spec.provider_class_ref.name,
            &name,
        )),
    )
    .await;
    remove_finalizer(providers, provider, FINALIZER).await?;
    Ok(Action::await_change())
}

/// Requeue policy for a failed reconcile.
#[must_use]
pub fn error_policy(_provider: Arc<Provider>, error: &Error, _ctx: Arc<Context>) -> Action {
    warn!(error = %error, "provider workload reconcile failed");
    requeue_on_error()
}

#[cfg(test)]
#[path = "provider_tests.rs"]
mod provider_tests;
