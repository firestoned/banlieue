// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! The `VirtualMachineMove` reconciler (ADR-0127, Stage 1).
//!
//! A `Pending` move is admitted or rejected by [`super::move_admission::admit`]; an admitted one
//! is driven, one step per reconcile, by [`super::move_plan::next_step`], through each
//! `CloudHypervisorMachine`'s move fields. This module only gathers what those pure functions
//! read and applies what they decide.
//!
//! - The move fields of a machine (`spec.moveOut`, `spec.moveIn`) are written under the field
//!   manager [`FIELD_MANAGER_MOVER`], so the VM reconciler's own applies never remove them.
//! - The VM itself is never written here: the VM reconciler holds it while the move runs and
//!   switches it at commit (Decision 11), so `scheduled` and `infrastructureRef` keep one writer.
//! - Nothing is admitted unless the admission policy that keeps the move fields to the
//!   controller is bound in `Deny` (Decision 4): banlieue's policies are opt-in, and the mover
//!   fails closed without this one.

use std::sync::Arc;

use banlieue_api::banlieue::{
    MovePhase, Provider, RAW_MOVE_ENDPOINT, VMClass, VMImage, VirtualMachine, VirtualMachineMove,
    VirtualMachineMoveStatus, move_condition_types, move_reasons,
};
use banlieue_api::infrastructure::CloudHypervisorMachine;
use banlieue_provider_sdk::{
    finalizer::{ensure_finalizer, remove_finalizer},
    reconciler::{requeue_default, requeue_long, requeue_on_error},
    ssa::delete_ignoring_404,
};
use k8s_openapi::api::admissionregistration::v1::{
    ValidatingAdmissionPolicy, ValidatingAdmissionPolicyBinding,
};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::Time;
use kube::{
    ResourceExt,
    api::{Api, DeleteParams, ListParams, Patch, PatchParams},
    runtime::controller::Action,
};
use serde_json::{Value, json};
use tracing::{info, warn};

use super::infra::{build_cloud_hypervisor_machine, machine_name};
use super::move_admission::{MoveInputs, admit, admit_to, image_for_destination, ready_and_alive};
use super::move_plan::{PlanInputs, Step, destination_machine_name, into_destination, next_step};
use super::provider_lookup::{candidate_providers, placement_peers};
use super::scheduler::Decision;
use crate::context::Context;
use crate::error::{Error, Result};

/// Finalizer on every `VirtualMachineMove`: a move deleted mid-flight is aborted, or run to its
/// end once handing over, before it goes (Decision 2).
pub const MOVE_FINALIZER: &str = "banlieue.io/virtualmachinemove";

/// The admission policy, and its binding, that keep a `CloudHypervisorMachine`'s move fields
/// to the controller (`deploy/admission/cloudhypervisormachine-move-fields.yaml`).
pub const MOVE_FIELDS_POLICY: &str = "banlieue-cloudhypervisormachine-move-fields";

/// The field manager of a machine's move fields and of a destination machine's creation.
pub const FIELD_MANAGER_MOVER: &str = "banlieue.io/mover";

/// Whether `binding` puts the move-fields policy in force: it binds that policy, with `Deny`
/// among its actions, and the policy exists. A `Warn` or `Audit` binding, or a binding to a
/// missing policy, admits everything.
#[must_use]
pub fn binding_guards(
    binding: Option<&ValidatingAdmissionPolicyBinding>,
    policy_exists: bool,
) -> bool {
    policy_exists
        && binding.is_some_and(|b| {
            b.spec.policy_name == MOVE_FIELDS_POLICY
                && b.spec.validation_actions.iter().any(|a| a == "Deny")
        })
}

/// Reconciles one `VirtualMachineMove`.
///
/// # Errors
/// A Kubernetes API error; the move is retried.
pub async fn reconcile(mv: Arc<VirtualMachineMove>, ctx: Arc<Context>) -> Result<Action> {
    let namespace = mv.namespace().ok_or(Error::Missing("namespace"))?;
    let deleting = mv.metadata.deletion_timestamp.is_some();
    if let Some(action) = ctx.skip_unserved(&namespace, deleting) {
        return Ok(action);
    }
    let api: Api<VirtualMachineMove> = Api::namespaced(ctx.client.clone(), &namespace);
    let phase = mv.status.as_ref().map(|s| s.phase).unwrap_or_default();
    if phase == MovePhase::Pending {
        if deleting {
            remove_finalizer(&api, mv.as_ref(), MOVE_FINALIZER).await?;
            return Ok(Action::await_change());
        }
        ensure_finalizer(&api, mv.as_ref(), MOVE_FINALIZER).await?;
        return admit_pending(&ctx, &api, &mv, &namespace).await;
    }
    drive(&ctx, &api, &mv, &namespace, deleting).await
}

/// Retries a failed reconcile after a pause.
#[must_use]
pub fn error_policy(_mv: Arc<VirtualMachineMove>, err: &Error, _ctx: Arc<Context>) -> Action {
    warn!(error = %err, "VirtualMachineMove reconcile failed");
    requeue_on_error()
}

/// Everything admission reads, owned.
struct World {
    vm: VirtualMachine,
    class: VMClass,
    image: VMImage,
    providers: Vec<banlieue_api::banlieue::Provider>,
    existing_vms: Vec<VirtualMachine>,
    classes: Vec<VMClass>,
    /// The version the guest's running VMM reports, from its machine's `status.vmmVersion`.
    source_vmm_version: Option<String>,
}

impl World {
    async fn load(ctx: &Context, namespace: &str, vm_name: &str) -> Result<Option<Self>> {
        let vm_api: Api<VirtualMachine> = Api::namespaced(ctx.client.clone(), namespace);
        let Some(vm) = vm_api.get_opt(vm_name).await? else {
            return Ok(None);
        };
        let class_api: Api<VMClass> = Api::all(ctx.client.clone());
        let image_api: Api<VMImage> = Api::all(ctx.client.clone());
        let class = class_api.get(&vm.spec.class_ref.name).await?;
        let image = image_api.get(&vm.spec.image_ref.name).await?;
        let candidates = candidate_providers(ctx, namespace).await?;
        let existing_vms = placement_peers(ctx, namespace, candidates.source).await?;
        let classes = class_api.list(&ListParams::default()).await?.items;
        // The guest's machine, by the name the VM records: what its running VMM reports.
        let machines: Api<CloudHypervisorMachine> = Api::namespaced(ctx.client.clone(), namespace);
        let source_vmm_version = match vm
            .status
            .as_ref()
            .and_then(|s| s.infrastructure_ref.as_ref())
        {
            Some(r) => machines
                .get_opt(&r.name)
                .await?
                .and_then(|m| m.status?.vmm_version),
            None => None,
        };
        Ok(Some(Self {
            vm,
            class,
            image,
            providers: candidates.providers,
            existing_vms,
            classes,
            source_vmm_version,
        }))
    }

    fn inputs<'a>(
        &'a self,
        mv: &'a VirtualMachineMove,
        moves: &'a [VirtualMachineMove],
        move_fields_guarded: bool,
    ) -> MoveInputs<'a> {
        MoveInputs {
            mv,
            vm: &self.vm,
            class: &self.class,
            image: &self.image,
            providers: &self.providers,
            existing_vms: &self.existing_vms,
            classes: &self.classes,
            moves,
            move_fields_guarded,
            source_vmm_version: self.source_vmm_version.as_deref(),
        }
    }
}

/// Whether the move-fields policy is bound in `Deny` (Decision 4).
async fn move_fields_guarded(ctx: &Context) -> Result<bool> {
    let bindings: Api<ValidatingAdmissionPolicyBinding> = Api::all(ctx.client.clone());
    let policies: Api<ValidatingAdmissionPolicy> = Api::all(ctx.client.clone());
    let binding = bindings.get_opt(MOVE_FIELDS_POLICY).await?;
    let policy = policies.get_opt(MOVE_FIELDS_POLICY).await?;
    Ok(binding_guards(binding.as_ref(), policy.is_some()))
}

fn now() -> Time {
    Time(k8s_openapi::jiff::Timestamp::now())
}

fn admitted_condition(status: &str, reason: &str, message: &str) -> Value {
    json!({
        "type": move_condition_types::ADMITTED,
        "status": status,
        "reason": reason,
        "message": message,
        "lastTransitionTime": now(),
    })
}

async fn patch_move_status(api: &Api<VirtualMachineMove>, name: &str, status: Value) -> Result<()> {
    api.patch_status(
        name,
        &PatchParams::default(),
        &Patch::Merge(json!({ "status": status })),
    )
    .await?;
    Ok(())
}

async fn admit_pending(
    ctx: &Context,
    api: &Api<VirtualMachineMove>,
    mv: &VirtualMachineMove,
    namespace: &str,
) -> Result<Action> {
    let name = mv.name_any();
    let Some(world) = World::load(ctx, namespace, &mv.spec.vm_ref.name).await? else {
        let message = format!("VirtualMachine {} not found", mv.spec.vm_ref.name);
        patch_move_status(
            api,
            &name,
            json!({
                "phase": MovePhase::Rejected,
                "conditions": [admitted_condition("False", move_reasons::NOT_RUNNING, &message)],
                "completedAt": now(),
            }),
        )
        .await?;
        return Ok(requeue_long());
    };
    let guarded = move_fields_guarded(ctx).await?;
    let moves = api.list(&ListParams::default()).await?.items;
    match admit(&world.inputs(mv, &moves, guarded)) {
        Err(rejection) => {
            info!(r#move = %name, reason = rejection.reason, "move rejected");
            patch_move_status(
                api,
                &name,
                json!({
                    "phase": MovePhase::Rejected,
                    "conditions": [admitted_condition("False", rejection.reason, &rejection.message)],
                    "completedAt": now(),
                }),
            )
            .await?;
            Ok(requeue_long())
        }
        Ok(admitted) => {
            info!(
                r#move = %name,
                source = %admitted.source,
                destination = %admitted.destination.provider_name,
                "move admitted"
            );
            let message = format!(
                "moving from {} to {}",
                admitted.source, admitted.destination.provider_name
            );
            patch_move_status(
                api,
                &name,
                json!({
                    "phase": MovePhase::Preparing,
                    "source": admitted.source,
                    "destination": admitted.destination.provider_name,
                    "destinationPlacement": admitted.destination.to_scheduled_placement(now()),
                    "startedAt": now(),
                    "conditions": [admitted_condition("True", "Admitted", &message)],
                }),
            )
            .await?;
            Ok(requeue_default())
        }
    }
}

/// The source machine: the one whose `moveOut` names this move, or, before it is marked, the
/// Where the destination's host listens for moves: `raw.moveEndpoint` of the failure domain the
/// move recorded, on that host's own `Provider` (ADR-0180), which only that host writes.
fn published_endpoint<'a>(
    providers: &'a [Provider],
    status: &VirtualMachineMoveStatus,
) -> Option<&'a str> {
    let placement = status.destination_placement.as_ref()?;
    providers
        .iter()
        .find(|p| p.name_any() == placement.provider_name)?
        .status
        .as_ref()?
        .failure_domains
        .iter()
        .find(|fd| fd.name == placement.failure_domain)?
        .attributes
        .raw
        .get(RAW_MOVE_ENDPOINT)
        .map(String::as_str)
        .filter(|e| !e.is_empty())
}

/// VM's current machine (unless the VM already points at the destination).
async fn find_source(
    machines: &Api<CloudHypervisorMachine>,
    vm: Option<&VirtualMachine>,
    move_id: &str,
    destination: &str,
) -> Result<Option<CloudHypervisorMachine>> {
    let all = machines.list(&ListParams::default()).await?.items;
    if let Some(m) = all.iter().find(|m| {
        m.spec
            .move_out
            .as_ref()
            .is_some_and(|o| o.move_id == move_id)
    }) {
        return Ok(Some(m.clone()));
    }
    let Some(current) = vm.map(machine_name).filter(|n| n != destination) else {
        return Ok(None);
    };
    Ok(all.into_iter().find(|m| m.name_any() == current))
}

/// A merge patch of a machine's move fields, under [`FIELD_MANAGER_MOVER`].
async fn patch_machine(
    machines: &Api<CloudHypervisorMachine>,
    name: &str,
    spec: Value,
) -> Result<()> {
    let params = PatchParams {
        field_manager: Some(FIELD_MANAGER_MOVER.to_string()),
        ..PatchParams::default()
    };
    machines
        .patch(name, &params, &Patch::Merge(json!({ "spec": spec })))
        .await?;
    Ok(())
}

#[allow(clippy::too_many_lines)] // one arm per step, each a single write
async fn drive(
    ctx: &Context,
    api: &Api<VirtualMachineMove>,
    mv: &VirtualMachineMove,
    namespace: &str,
    deleting: bool,
) -> Result<Action> {
    let name = mv.name_any();
    let move_id = mv.metadata.uid.clone().unwrap_or_default();
    let status = mv.status.clone().unwrap_or_default();
    let vm_name = mv.spec.vm_ref.name.clone();
    let machines: Api<CloudHypervisorMachine> = Api::namespaced(ctx.client.clone(), namespace);
    let vm_api: Api<VirtualMachine> = Api::namespaced(ctx.client.clone(), namespace);
    let vm = vm_api.get_opt(&vm_name).await?;
    let destination_name = destination_machine_name(&vm_name, &move_id);
    let destination = machines.get_opt(&destination_name).await?;
    let source = find_source(&machines, vm.as_ref(), &move_id, &destination_name).await?;
    let providers = candidate_providers(ctx, namespace).await?.providers;
    let alive = |provider: Option<&String>| {
        provider
            .and_then(|n| providers.iter().find(|p| &p.name_any() == n))
            .is_some_and(ready_and_alive)
    };
    let vm_on_destination = vm
        .as_ref()
        .and_then(|v| v.status.as_ref()?.infrastructure_ref.as_ref())
        .is_some_and(|r| r.name == destination_name);
    let step = next_step(&PlanInputs {
        mv,
        source: source.as_ref(),
        destination: destination.as_ref(),
        source_alive: alive(status.source.as_ref()),
        destination_alive: alive(status.destination.as_ref()),
        vm_on_destination,
        deleting,
        destination_endpoint: published_endpoint(&providers, &status),
    });
    match &step {
        Step::Wait | Step::Done | Step::SwitchVm => {}
        Step::SetPeers { .. } => {
            info!(r#move = %name, "copying each host's certificate to the other")
        }
        other => info!(r#move = %name, step = ?other, "move step"),
    }
    match step {
        Step::Wait => {
            report_progress(api, &name, &status, source.as_ref(), &move_id).await?;
            Ok(requeue_default())
        }
        // The VM reconciler switches the VM; this move waits for it (Decision 11).
        Step::SwitchVm => Ok(requeue_default()),
        Step::Done => Ok(requeue_long()),
        Step::ClearMoveOut => {
            let source = source.ok_or(Error::Missing("source machine"))?;
            info!(r#move = %name, machine = %source.name_any(), "clearing an earlier move's moveOut");
            patch_machine(&machines, &source.name_any(), json!({ "moveOut": null })).await?;
            Ok(requeue_default())
        }
        Step::SetMoveOut => {
            let source = source.ok_or(Error::Missing("source machine"))?;
            patch_machine(
                &machines,
                &source.name_any(),
                json!({ "moveOut": { "moveId": move_id } }),
            )
            .await?;
            Ok(requeue_default())
        }
        Step::CreateDestination => {
            let source = source.ok_or(Error::Missing("source machine"))?;
            match destination_machine(ctx, api, mv, namespace, &source, &move_id).await? {
                Ok(machine) => {
                    machines
                        .patch(
                            &destination_name,
                            &PatchParams::apply(FIELD_MANAGER_MOVER).force(),
                            &Patch::Apply(&machine),
                        )
                        .await?;
                    Ok(requeue_default())
                }
                Err(message) => {
                    abort(
                        api,
                        &machines,
                        &name,
                        Some(&source),
                        None,
                        &move_id,
                        &message,
                    )
                    .await
                }
            }
        }
        Step::SetPeers {
            source_peer,
            destination_peer,
        } => {
            let source = source.ok_or(Error::Missing("source machine"))?;
            patch_machine(
                &machines,
                &source.name_any(),
                json!({ "moveOut": { "moveId": move_id, "peer": source_peer } }),
            )
            .await?;
            patch_machine(
                &machines,
                &destination_name,
                json!({ "moveIn": { "moveId": move_id, "peer": destination_peer } }),
            )
            .await?;
            Ok(requeue_default())
        }
        Step::EnterPhase(phase) => {
            patch_move_status(api, &name, json!({ "phase": phase })).await?;
            Ok(requeue_default())
        }
        Step::Cutover => {
            let source = source.ok_or(Error::Missing("source machine"))?;
            patch_machine(
                &machines,
                &source.name_any(),
                json!({ "moveOut": { "moveId": move_id, "cutover": true } }),
            )
            .await?;
            patch_move_status(api, &name, json!({ "phase": MovePhase::HandingOver })).await?;
            Ok(requeue_default())
        }
        Step::Commit => {
            patch_machine(
                &machines,
                &destination_name,
                json!({ "moveIn": { "moveId": move_id, "commit": true } }),
            )
            .await?;
            Ok(requeue_default())
        }
        Step::DeleteSource => {
            let source = source.ok_or(Error::Missing("source machine"))?;
            delete_ignoring_404(&machines, &source.name_any(), &DeleteParams::default()).await?;
            Ok(requeue_default())
        }
        Step::Succeed => {
            info!(r#move = %name, destination = ?status.destination, "move succeeded");
            patch_move_status(
                api,
                &name,
                json!({ "phase": MovePhase::Succeeded, "completedAt": now() }),
            )
            .await?;
            Ok(requeue_long())
        }
        Step::Abort { message } => {
            abort(
                api,
                &machines,
                &name,
                source.as_ref(),
                destination.as_ref(),
                &move_id,
                &message,
            )
            .await
        }
        Step::RemoveFinalizer => {
            remove_finalizer(api, mv, MOVE_FINALIZER).await?;
            Ok(Action::await_change())
        }
    }
}

/// Builds the destination machine: the decision for the destination the move was admitted to,
/// rebuilt now, through the normal Cloud Hypervisor builder, then made the move's destination.
/// `Ok(Err(message))` when the destination no longer qualifies: before commit, the move aborts.
async fn destination_machine(
    ctx: &Context,
    api: &Api<VirtualMachineMove>,
    mv: &VirtualMachineMove,
    namespace: &str,
    source: &CloudHypervisorMachine,
    move_id: &str,
) -> Result<std::result::Result<CloudHypervisorMachine, String>> {
    let Some(destination) = mv.status.as_ref().and_then(|s| s.destination.clone()) else {
        return Ok(Err("the move records no destination".into()));
    };
    let Some(world) = World::load(ctx, namespace, &mv.spec.vm_ref.name).await? else {
        return Ok(Err(format!(
            "VirtualMachine {} is gone",
            mv.spec.vm_ref.name
        )));
    };
    let guarded = move_fields_guarded(ctx).await?;
    let moves = api.list(&ListParams::default()).await?.items;
    let decision: Decision = match admit_to(&world.inputs(mv, &moves, guarded), &destination) {
        Ok(a) => a.destination,
        Err(r) => return Ok(Err(format!("{}: {}", r.reason, r.message))),
    };
    let Some(provider) = world
        .providers
        .iter()
        .find(|p| p.name_any() == decision.provider_name)
    else {
        return Ok(Err(format!("Provider {destination} is gone")));
    };
    let image = image_for_destination(
        &world.image,
        provider,
        Some(source.spec.boot_source.image.as_str()),
    );
    let built = match build_cloud_hypervisor_machine(
        &world.vm,
        &world.class,
        &image,
        &decision,
        provider,
        source.spec.user_data.as_deref(),
    ) {
        Ok(m) => m,
        Err(e) => return Ok(Err(e.to_string())),
    };
    Ok(Ok(into_destination(
        built,
        source,
        &mv.spec.vm_ref.name,
        move_id,
    )))
}

/// Aborts before commit (Decision 12): the source resumes its guest, the destination machine
/// goes with everything it received, and the move is `Failed`, reason `Aborted`.
/// The spec patch that tells the source to give up, when the source's `moveOut` is this move's.
/// A source marked by another move, or by none, is not this move's to abort: writing this
/// move's id there would be refused (`moveOut.moveId` is immutable) and leave the move unable
/// to finish.
#[must_use]
pub fn source_abort_patch(source: &CloudHypervisorMachine, move_id: &str) -> Option<Value> {
    source
        .spec
        .move_out
        .as_ref()
        .filter(|m| m.move_id == move_id)
        .map(|_| json!({ "moveOut": { "moveId": move_id, "abort": true } }))
}

async fn abort(
    api: &Api<VirtualMachineMove>,
    machines: &Api<CloudHypervisorMachine>,
    name: &str,
    source: Option<&CloudHypervisorMachine>,
    destination: Option<&CloudHypervisorMachine>,
    move_id: &str,
    message: &str,
) -> Result<Action> {
    warn!(r#move = %name, reason = move_reasons::ABORTED, message, "move aborted");
    if let Some((source, patch)) = source.and_then(|s| Some((s, source_abort_patch(s, move_id)?))) {
        patch_machine(machines, &source.name_any(), patch).await?;
    }
    if let Some(destination) = destination {
        delete_ignoring_404(machines, &destination.name_any(), &DeleteParams::default()).await?;
    }
    patch_move_status(
        api,
        name,
        json!({
            "phase": MovePhase::Failed,
            "completedAt": now(),
            "conditions": [{
                "type": "Failed",
                "status": "True",
                "reason": move_reasons::ABORTED,
                "message": message,
                "lastTransitionTime": now(),
            }],
        }),
    )
    .await?;
    Ok(requeue_long())
}

/// Copies the source's byte counters onto the move while it copies.
async fn report_progress(
    api: &Api<VirtualMachineMove>,
    name: &str,
    status: &banlieue_api::banlieue::VirtualMachineMoveStatus,
    source: Option<&CloudHypervisorMachine>,
    move_id: &str,
) -> Result<()> {
    let Some(out) = source
        .and_then(|m| m.status.as_ref()?.move_out.as_ref())
        .filter(|o| o.move_id == move_id)
    else {
        return Ok(());
    };
    if out.bytes_total == status.bytes_total && out.bytes_sent == status.bytes_sent {
        return Ok(());
    }
    patch_move_status(
        api,
        name,
        json!({ "bytesTotal": out.bytes_total, "bytesSent": out.bytes_sent }),
    )
    .await
}

#[cfg(test)]
#[path = "virtualmachinemove_tests.rs"]
mod virtualmachinemove_tests;
