// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! `VirtualMachine` reconciler — Phase 1A iteration 2.
//!
//! Reconcile loop:
//!
//! 0. If `spec.paused` → report `Paused=True` / `Ready=False` and do nothing
//!    else — including the deletion path, per the CAPI paused convention a
//!    paused resource is not finalized either (it stays `Terminating` until
//!    unpaused). Same in-band pause as `VSphereCluster` (ADR-0002).
//! 1. If `deletion_timestamp` is set → finalize path (drop finalizer; iter 3
//!    will add cascade-wait on the owned infra CR).
//! 2. Ensure the controller finalizer (`banlieue.io/virtualmachine`).
//! 3. Resolve cluster-scoped refs (`VMClass`, `VMImage`).
//! 4. List `Provider`s and sibling `VirtualMachine`s in the VM's namespace.
//!    Reject a `VMClass`/`VMImage` pairing that cannot work (ADR-0048), and
//!    a static address another VM already claims (ADR-0083), both before
//!    scheduling, so neither reaches a provider.
//! 5. Call [`schedule`] (pure function) → [`Decision`].
//! 6. SSA the provider-specific infra CR (currently `VSphereMachine`),
//!    owner-referenced to the parent VM.
//! 7. Read back the infra CR and mirror its status onto the VM via
//!    [`mirror_status_from_infra`].
//! 8. Patch the VM's status (conditions + `scheduled` + `infrastructureRef`).
//!
//! Errors set a `Scheduled=False` condition with a stable reason
//! (see `super::scheduler::reasons`) and trigger a short requeue. Real
//! Kubernetes errors propagate up to the error_policy.

use std::sync::Arc;

use banlieue_api::banlieue::DEFAULT_USER_DATA_KEY;
use banlieue_api::banlieue::{
    InstallMode, Provider, ScheduledPlacement, VMClass, VMImage, VirtualMachine,
    VirtualMachineMove, VirtualMachineStatus,
};
use banlieue_api::common::{
    InitializationStatus, LocalObjectReference as _PlaceholderLocalRef, TypedObjectReference,
    condition_types,
};
use banlieue_api::infrastructure::{
    AzureVirtualMachine, CloudHypervisorMachine, EC2Machine, LambdaMicrovmMachine, LibvirtMachine,
    ProxmoxMachine, VSphereMachine,
};
use banlieue_provider_sdk::{
    finalizer::{ensure_finalizer, remove_finalizer},
    guestdata::{GuestDataContext, render_placeholders},
    reconciler::{requeue_default, requeue_long, requeue_on_error},
    ssa::{
        FIELD_MANAGER_CONTROLLER, apply_status, delete_ignoring_404, is_not_found,
        server_side_apply,
    },
    status::{condition_status, set_condition},
};
use k8s_openapi::api::core::v1::{ConfigMap, Secret};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{Condition, Time};
use kube::{
    Resource, ResourceExt,
    api::{Api, DeleteParams, ListParams, Patch, PatchParams},
    runtime::controller::Action,
};
use serde_json::json;
use tracing::{debug, info, warn};

use super::address_conflict::{
    DuplicateAddress, REASON_DUPLICATE_ADDRESS, contending_vms, find_duplicate_address,
    held_addresses,
};
use super::infra::{
    InfraBuildError, InfraKind, build_azure_virtual_machine, build_cloud_hypervisor_machine,
    build_ec2_machine, build_libvirt_machine, build_proxmox_machine, build_vsphere_machine,
    class_for_build, install_mode, keep_devices, keep_enclave, machine_name,
};
use super::lambda_microvm::build_lambda_microvm_machine;
use super::migration::{
    MESSAGE_PLACEMENT_INVALID, MigrationAction, PlacementDriftReason, REASON_PLACEMENT_INVALID,
    evaluate, recreate_status,
};
use super::move_plan::{
    Hold, clear_finished_move, destination_machine_name, held_status, move_hold,
};
use super::placement_failure::{
    allocation_failure, merge_exclusions, moves, record_failure, replaced_status,
    replacement_exclusions, scheduling_exclusions, zone_skip_exclusions,
};
use super::provider_lookup::{candidate_providers, placement_peers};
use super::scheduler::{ScheduleError, schedule_avoiding, schedule_excluding};
use super::status_mirror::{InfraMachineRead, mirror_onto_vm, mirror_status_from_infra};
use crate::context::Context;
use crate::error::{Error, Result};

// (Silence the SDK re-export-induced unused warning on the
// `LocalObjectReference` placeholder import.)
#[allow(dead_code)]
type _Anchor = _PlaceholderLocalRef;

/// Finalizer set on every `VirtualMachine` reconciled by this controller.
pub const VM_FINALIZER: &str = "banlieue.io/virtualmachine";

/// Condition type reflecting the in-band pause state (`spec.paused`).
/// Mirrors the CAPI `Paused` condition; same convention as
/// `VSphereCluster` (ADR-0002) and `ProviderClass` (ADR-0012).
pub const CONDITION_PAUSED: &str = "Paused";

/// Stable `reason` on the `Paused` / `Ready` conditions while paused.
pub const REASON_PAUSED: &str = "Paused";

/// Build the status a paused `VirtualMachine` reports: `Paused=True`,
/// `Ready=False reason=Paused`, with everything previously mirrored
/// (`scheduled`, `addresses`, `observedPowerState`, …) carried forward
/// unchanged — the whole-status SSA rule ([`patch_status`]'s doc comment)
/// applies to the paused patch too, or pausing a VM would retract this
/// manager's ownership of every mirrored field. Pure.
#[must_use]
pub fn paused_status(
    current: Option<&VirtualMachineStatus>,
    generation: i64,
) -> VirtualMachineStatus {
    let mut status = current.cloned().unwrap_or_default();
    set_condition(
        &mut status.conditions,
        CONDITION_PAUSED,
        condition_status::TRUE,
        REASON_PAUSED,
        "reconciliation paused via spec.paused",
        generation,
    );
    set_condition(
        &mut status.conditions,
        condition_types::READY,
        condition_status::FALSE,
        REASON_PAUSED,
        "reconciliation paused",
        generation,
    );
    status.observed_generation = Some(generation);
    status
}

/// Remove the `Paused` condition. Applied inside the [`patch_status`]
/// funnel, which only ever runs while *not* paused — so unpausing needs no
/// dedicated resume path, and the condition disappears on resume rather
/// than flipping to `False` (the same semantics `VSphereCluster` gets from
/// rebuilding its condition list fresh each pass). Pure.
pub fn clear_paused(conditions: &mut Vec<Condition>) {
    conditions.retain(|c| c.type_ != CONDITION_PAUSED);
}

/// Condition reason for a `VMClass`/`VMImage` pairing that cannot work
/// (ADR-0048).
pub const REASON_IMAGE_CLASS_MISMATCH: &str = "ImageClassMismatch";

/// Condition reason for a `VirtualMachine` whose image declares
/// `firstBootSealing` while `banlieue-controller` runs with
/// `--enable-first-boot-sealing=false` (ADR-0088 Decision 7, as amended).
pub const REASON_FIRST_BOOT_SEALING_DISABLED: &str = "FirstBootSealingDisabled";

/// A class/image pairing the controller refuses: the `Ready` condition's
/// reason and message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PairingRefusal {
    /// Stable condition reason ([`REASON_IMAGE_CLASS_MISMATCH`] or
    /// [`REASON_FIRST_BOOT_SEALING_DISABLED`]).
    pub reason: &'static str,
    /// The whole diagnosis, naming the fields and the remedy.
    pub message: &'static str,
}

const MESSAGE_TPM_IMMEDIATE: &str = "VMClass.tpmEnabled requires a VMImage with installMode: Deferred, \
     or an Immediate image that declares spec.firstBootSealing; an Immediate \
     (pre-installed) template is otherwise not encrypted per VM, because its \
     disk was installed before any per-VM vTPM existed (ADR-0040, ADR-0048, \
     ADR-0088)";

const MESSAGE_SEALING_WITHOUT_TPM: &str = "VMImage.spec.firstBootSealing requires a VMClass with tpmEnabled: true; \
     a clone with no vTPM cannot seal and halts on every boot (ADR-0088)";

const MESSAGE_SEALING_DISABLED: &str = "VMImage.spec.firstBootSealing is declared but banlieue-controller runs \
     with --enable-first-boot-sealing=false (BANLIEUE_ENABLE_FIRST_BOOT_SEALING), \
     so the pairing is refused rather than ignored (ADR-0088)";

/// `Some(refusal)` when this class/image pairing cannot be what it claims
/// (ADR-0048, replaced by ADR-0088 Decision 3 behind its flag).
///
/// | `tpm_enabled` | `mode` | `first_boot_sealing` | result |
/// |---|---|---|---|
/// | any | any | declared, `sealing_enabled` false | refused, `FirstBootSealingDisabled` |
/// | true | `Immediate` | absent | refused: silently plaintext |
/// | true | `Immediate` | declared | allowed: sealed per clone on first boot |
/// | true | `Deferred` / `Manual` | any | allowed (ADR-0040) |
/// | false | any | declared | refused: every boot would halt |
/// | false | any | absent | allowed |
///
/// # Arguments
/// * `tpm_enabled` - `VMClass.spec.tpmEnabled`
/// * `mode` - the image's install mode (`Immediate` when it has no template)
/// * `first_boot_sealing` - whether `VMImage.spec.firstBootSealing` is set
/// * `sealing_enabled` - the controller's `--enable-first-boot-sealing`
///
/// The rest of this comment is ADR-0048's rationale for the first refusal:
///
/// Kairos partition encryption is install-phase-only: `kcrypt` seals LUKS
/// keys to the TPM during `kairos-agent install`, so the sealing can only
/// happen on a disk written *after* a per-VM vTPM exists (ADR-0040). An
/// [`InstallMode::Immediate`] template is installed once, centrally, and then
/// cloned — there is no per-clone install, so `install.encrypted_partitions`
/// has nothing to seal against. The combination clones fine, attaches a vTPM,
/// and silently encrypts nothing.
///
/// [`InstallMode::Manual`] passes deliberately: ADR-0040 defines it as
/// identical mechanics to [`InstallMode::Deferred`] for a build that is not
/// Kairos-driven, so a per-VM vTPM *does* exist when the disk is written.
/// banlieue cannot verify what such an image actually does with it, and
/// rejecting it would leave non-Kairos encrypted images no path at all.
///
/// Pure and backend-neutral — it reads only provider-agnostic fields, so
/// every backend is constrained identically without participating.
#[must_use]
pub fn image_class_mismatch(
    tpm_enabled: bool,
    mode: InstallMode,
    first_boot_sealing: bool,
    sealing_enabled: bool,
) -> Option<PairingRefusal> {
    let refuse = |reason, message| Some(PairingRefusal { reason, message });
    if first_boot_sealing && !sealing_enabled {
        return refuse(REASON_FIRST_BOOT_SEALING_DISABLED, MESSAGE_SEALING_DISABLED);
    }
    if first_boot_sealing && !tpm_enabled {
        return refuse(REASON_IMAGE_CLASS_MISMATCH, MESSAGE_SEALING_WITHOUT_TPM);
    }
    if tpm_enabled && mode == InstallMode::Immediate && !first_boot_sealing {
        return refuse(REASON_IMAGE_CLASS_MISMATCH, MESSAGE_TPM_IMMEDIATE);
    }
    None
}

/// Top-level reconcile entrypoint registered with [`kube::runtime::Controller`].
///
/// # Errors
/// Propagates SDK / kube errors; the controller's `error_policy` decides how
/// long to back off before retrying.
pub async fn reconcile(vm: Arc<VirtualMachine>, ctx: Arc<Context>) -> Result<Action> {
    let namespace = vm.namespace().ok_or(Error::Missing("namespace"))?;
    if let Some(action) = ctx.skip_unserved(&namespace, vm.metadata.deletion_timestamp.is_some()) {
        // Silent at `info` on purpose (a tenant outside the selector is normal), but at
        // `debug` "invoked and skipped" is distinguishable from "never invoked" (ADR-0145).
        tracing::debug!(
            namespace = %namespace,
            name = %vm.name_any(),
            "VirtualMachine is in a namespace this controller does not serve; leaving it alone"
        );
        return Ok(action);
    }
    let name = vm.name_any();
    let generation = vm.metadata.generation.unwrap_or(0);

    let span = tracing::info_span!(
        "reconcile",
        kind = "VirtualMachine",
        namespace = %namespace,
        name = %name,
        generation,
    );
    let _enter = span.enter();
    info!("reconciling VirtualMachine");

    let vm_api: Api<VirtualMachine> = Api::namespaced(ctx.client.clone(), &namespace);
    let infra_apis = InfraApis::namespaced(&ctx.client, &namespace);

    // Checked before the deletion path on purpose: per the CAPI paused
    // convention a paused resource is not reconciled *at all*, deletion
    // included — an operator who paused a VM ahead of backend maintenance
    // must not have a stray `kubectl delete` tear the guest down mid-window.
    // The finalizer keeps the object visible until it is unpaused.
    if vm.spec.paused {
        info!("VirtualMachine is paused — skipping reconciliation");
        patch_status_raw(
            &vm_api,
            &name,
            &paused_status(vm.status.as_ref(), generation),
        )
        .await?;
        return Ok(requeue_long());
    }

    if vm.metadata.deletion_timestamp.is_some() {
        return finalize_vm(&vm_api, &infra_apis, &vm).await;
    }

    ensure_finalizer(&vm_api, vm.as_ref(), VM_FINALIZER).await?;

    // ---- A move holds the VM where it is (ADR-0127 Decision 11) ---------
    // While an admitted move runs, this pass neither schedules nor applies: the move owns
    // where the VM is, and drift answered with a recreate would undo it. This pass mirrors
    // the current machine, shows the move, and at commit switches the VM to the destination
    // in its own status write, so `scheduled` and `infrastructureRef` keep one writer.
    if let Some(action) = hold_for_move(
        &ctx,
        &vm_api,
        &infra_apis,
        &vm,
        &namespace,
        &name,
        generation,
    )
    .await?
    {
        return Ok(action);
    }
    // Nothing holds the VM: a move that held it is over, so its `Migrating` goes with this
    // pass's status write.
    let vm = {
        let mut released = (*vm).clone();
        if released.status.as_mut().is_some_and(clear_finished_move) {
            Arc::new(released)
        } else {
            vm
        }
    };

    // ---- Resolve refs ---------------------------------------------------
    let class_api: Api<VMClass> = Api::all(ctx.client.clone());
    let image_api: Api<VMImage> = Api::all(ctx.client.clone());

    let class = class_api.get(&vm.spec.class_ref.name).await?;
    let image = image_api.get(&vm.spec.image_ref.name).await?;
    // The VM's own namespace first, then the provider namespace (ADR-0133).
    let candidates = candidate_providers(&ctx, &namespace).await?;
    let providers = candidates.providers;
    let sibling_vms = placement_peers(&ctx, &namespace, candidates.source).await?;

    // ---- Validate the class/image pairing (ADR-0048) --------------------
    //
    // Checked here because this is the first point at which BOTH objects are
    // in hand — `tpmEnabled` lives on the VMClass and `installMode` on the
    // VMImage, so no admission policy can see the combination. Checked
    // *before* scheduling so a VM that can never be what it claims to be
    // never reaches a provider: a provider handed this machine would
    // cheerfully build the unencrypted thing.
    // No `template` means a `Template`/`BackingFile` source — a pre-built
    // disk, with no build step at all. That is a pre-laid disk in exactly
    // the sense ADR-0040 rules out, so it takes `InstallMode`'s own default
    // (`Immediate`) and is rejected on the same grounds. Fail closed: the
    // error of rejecting a sealable image is visible and fixable, while the
    // error of accepting an unsealable one is silent (ADR-0048 Decision 6).
    let install_mode = install_mode(&image);

    // ADR-0088: an image that declares first-boot sealing changes the table,
    // and only when the controller was started with the feature on.
    if let Some(refusal) = image_class_mismatch(
        class.spec.tpm_enabled,
        install_mode,
        image.spec.first_boot_sealing.is_some(),
        ctx.first_boot_sealing,
    ) {
        warn!(
            class = %vm.spec.class_ref.name,
            image = %vm.spec.image_ref.name,
            reason = refusal.reason,
            "class/image pairing refused"
        );
        patch_image_class_mismatch(&vm_api, &vm, &name, generation, refusal).await?;
        return Ok(requeue_long());
    }

    // ---- Duplicate static address (ADR-0083) -----------------------------
    //
    // Before scheduling, so a contested address never reaches a provider. A
    // VM with no static override did not choose its address and is never
    // checked. Scope is whatever this controller watches: cluster-wide, or
    // its `--namespace`.
    if !vm.spec.network_overrides.is_empty()
        && let Some(dup) = duplicate_address(&ctx, &class_api, &vm, &class).await?
    {
        warn!(
            address = %dup.address,
            network_class = %dup.network_class,
            "static address already claimed by another VirtualMachine"
        );
        block_on_duplicate_address(&vm_api, &infra_apis, &vm, &name, generation, &dup).await?;
        return Ok(requeue_default());
    }

    // ---- Schedule ------------------------------------------------------
    // Every placed VM's size, for the capacity fit (ADR-0107). VMClasses
    // are cluster-scoped and few, so one list per scheduling pass.
    let classes = class_api.list(&ListParams::default()).await?.items;
    // A VM whose infra CR exists keeps that CR's Provider while its own
    // `status.scheduled` is not yet readable: a pass that read the VM before
    // the previous pass's status write landed must not place it elsewhere.
    let recorded = vm.status.as_ref().and_then(|s| s.scheduled.as_ref());
    let existing_machine = if recorded.is_none() {
        existing_machine_placement(&infra_apis, &machine_name(&vm)).await?
    } else {
        None
    };
    let providers = placement_candidates(providers, recorded, existing_machine.as_ref());
    // Failure domains that refused this VM lately are avoided (ADR-0173),
    // except its own recorded placement, which its infra CR speaks for.
    let now = k8s_openapi::jiff::Timestamp::now();
    let placement_failures = vm
        .status
        .as_ref()
        .map(|s| s.placement_failures.clone())
        .unwrap_or_default();
    // Zones a Provider skips for this class's size because they refused it
    // for another machine lately (ADR-0178), with the same exception.
    let fleet_skips = zone_skip_exclusions(&providers, &class.name_any(), now);
    let excluded = merge_exclusions(
        scheduling_exclusions(&placement_failures, recorded, now),
        fleet_skips.clone(),
        recorded,
    );
    let decision = match schedule_excluding(
        &vm,
        &class,
        &image,
        &providers,
        &sibling_vms,
        &classes,
        &excluded,
    ) {
        Ok(d) => d,
        Err(err) => {
            warn!(?err, "scheduling failed; surfacing condition");
            patch_scheduling_failure(&vm_api, &vm, &name, generation, &err).await?;
            return Ok(requeue_default());
        }
    };

    // Look up the chosen provider; threaded into the infra builder so future
    // providers can pull spec-level fields like the API
    // endpoint or SSH transport from it.
    let chosen_provider = providers
        .iter()
        .find(|p| p.name_any() == decision.provider_name)
        .ok_or(Error::Missing("chosen provider not found in listing"))?;

    // Which infra CR this VM becomes. A provider class with no builder here
    // is reported rather than ignored: the alternative is a VirtualMachine
    // that schedules successfully and then silently never gets an infra CR.
    let Some(infra_kind) = InfraKind::from_provider_class(&decision.provider_class) else {
        warn!(
            provider_class = %decision.provider_class,
            "no infrastructure builder for this provider class"
        );
        patch_infra_build_failure(
            &vm_api,
            &vm,
            &name,
            generation,
            &format!(
                "provider class '{}' has no infrastructure builder in banlieue-controller",
                decision.provider_class
            ),
        )
        .await?;
        return Ok(requeue_long());
    };

    // ---- Migration sub-loop --------------------------------------------
    // Compare the fresh scheduler decision against the previously-recorded
    // placement and act per VirtualMachine.spec.migrationPolicy.
    let migration_action = evaluate(&vm, &decision);
    match &migration_action {
        MigrationAction::InPlace => {
            // No drift (or first schedule) — fall through to the apply path.
        }
        MigrationAction::StickToOld => {
            // migrationPolicy=Never; leave the existing infra CR untouched
            // and report the drift as a (passive) PlacementValid=True. We
            // still mirror status from whatever is already on the infra CR.
            info!("placement drift but migrationPolicy=Never; sticking to old placement");
            return mirror_only_path(&vm_api, &infra_apis, infra_kind, &vm, &name).await;
        }
        MigrationAction::SurfaceOnly { reason } => {
            // migrationPolicy=Manual without the annotation. Set
            // PlacementValid=False; do NOT delete the infra CR yet.
            warn!(
                reason = reason.reason(),
                "placement drift; manual migration required (set annotation banlieue.io/migrate=true)"
            );
            patch_placement_invalid(&vm_api, &vm, &name, generation, reason).await?;
            return Ok(requeue_default());
        }
        MigrationAction::Recreate { reason } => {
            // migrationPolicy=Automatic (or Manual + annotation). Record the
            // new placement, then delete the existing infra CR; once it is
            // gone a later pass, finding no drift against the recorded
            // placement, creates a fresh one there. Recording first is what
            // makes this converge: with `scheduled` left on the old
            // placement every pass saw the same drift and deleted again.
            // This is the recreate-only path; live migration is Phase 2 work.
            info!(
                reason = reason.reason(),
                to = %decision.failure_domain_name,
                provider = %decision.provider_name,
                "placement drift; recreating infra CR for new placement"
            );
            let next = recreate_status(
                &vm.status.clone().unwrap_or_default(),
                &decision,
                reason,
                generation,
                Time(k8s_openapi::jiff::Timestamp::now()),
            );
            patch_status(&vm_api, &name, &next).await?;
            delete_existing_infra(&infra_apis, infra_kind, &machine_name(&vm)).await?;
            return Ok(requeue_default());
        }
    }

    // ---- Wait out a terminating infra CR --------------------------------
    // After a recreate or a re-placement (ADR-0173) deletes the infra CR, the
    // new one has the same name: applying it now would patch the object
    // still being finalized, which then vanishes with the patch. Its
    // deletion wakes this VM (it owns the CR), so wait for that.
    let current_infra = owned_infra_state(&infra_apis, infra_kind, &machine_name(&vm)).await;
    if waits_for_infra(current_infra) {
        debug!("infra CR still terminating; waiting before applying the new one");
        return Ok(requeue_default());
    }

    let infra_exists = current_infra == InfraState::Present;

    // ---- A machine that has ended for good is only mirrored (ADR-0169) --
    // A Lambda MicroVM that expired or failed is never relaunched in place:
    // nothing is rebuilt or applied, and the mirror reports its reason. Its
    // owner (a pool, or a person) decides what next.
    let terminal =
        terminal_machine(&infra_apis, infra_kind, &machine_name(&vm), infra_exists).await?;
    if terminal.is_some() {
        debug!("the machine has ended for good; mirroring it without rebuilding");
    }

    // ---- Resolve + render userData (ADR-0025) ---------------------------
    // Read here, not in the provider: banlieue-controller has a namespaced
    // Secret Role for this in each namespace that needs one
    // (deploy/controller/rbac/role.yaml for banlieue-system; a tenant
    // namespace gets a copy, ADR-0130); the provider deliberately has none.
    // Not for a machine that has ended: nothing will be built from it.
    let rendered_user_data = if terminal.is_some() {
        None
    } else {
        match resolve_rendered_user_data(&ctx, &namespace, &name, &vm).await {
            Ok(u) => u,
            Err(e) => {
                warn!(error = %e, "userData resolution failed");
                patch_infra_build_failure(&vm_api, &vm, &name, generation, &e.to_string()).await?;
                return Ok(requeue_on_error());
            }
        }
    };

    // ---- Devices are fixed when the machine is created (ADR-0136) ------
    // An existing infra CR is rebuilt from the class without devices, and a
    // Cloud Hypervisor machine keeps the devices it was created with: a
    // later edit to the class or the Provider's mappings must not fail the
    // apply of the immutable field, or refuse a running VM elsewhere.
    let existing_devices = if infra_kind == InfraKind::CloudHypervisor && infra_exists {
        infra_apis
            .cloud_hypervisor
            .get_opt(&machine_name(&vm))
            .await?
            .map(|m| m.spec.devices)
    } else {
        None
    };
    // ADR-0187 Decision 1: an EC2 machine's enclave is frozen the same way,
    // so it keeps the one it was launched with. The freeze holds only when
    // the machine was read here ([`builds_frozen`]).
    let existing_ec2 = if infra_kind == InfraKind::Ec2 && infra_exists {
        infra_apis.ec2.get_opt(&machine_name(&vm)).await?
    } else {
        None
    };
    let build_class = class_for_build(
        &class,
        builds_frozen(infra_kind, infra_exists, existing_ec2.is_some()),
    );

    // ---- Build + SSA the infra CR --------------------------------------
    // Both arms end at the same place: an applied object behind
    // `InfraMachineRead`, so everything below this match is backend-blind.
    // `$build` builds the kind's infra CR, which is applied through the
    // `InfraApis` field `$api`; `$field` is the kind's log field.
    macro_rules! build_and_apply {
        ($build:ident, $api:ident, $field:ident, $kind:literal) => {
            match $build(
                &vm,
                &build_class,
                &image,
                &decision,
                chosen_provider,
                rendered_user_data.as_deref(),
            ) {
                Err(e) => Err(e),
                Ok(infra) => {
                    let m = server_side_apply(&infra_apis.$api, FIELD_MANAGER_CONTROLLER, &infra)
                        .await?;
                    debug!($field = %m.name_any(), concat!("applied ", $kind, " via SSA"));
                    Ok(Box::new(m) as Box<dyn InfraMachineRead + Send>)
                }
            }
        };
    }
    let applied = match (terminal, infra_kind) {
        (Some(machine), _) => Ok(machine),
        (None, InfraKind::VSphere) => {
            build_and_apply!(
                build_vsphere_machine,
                vsphere,
                vsphere_machine,
                "VSphereMachine"
            )
        }
        (None, InfraKind::Libvirt) => {
            build_and_apply!(
                build_libvirt_machine,
                libvirt,
                libvirt_machine,
                "LibvirtMachine"
            )
        }
        (None, InfraKind::CloudHypervisor) => {
            match build_cloud_hypervisor_machine(
                &vm,
                &build_class,
                &image,
                &decision,
                chosen_provider,
                rendered_user_data.as_deref(),
            ) {
                Err(e) => Err(e),
                Ok(mut infra) => {
                    keep_devices(&mut infra, existing_devices);
                    let m = server_side_apply(
                        &infra_apis.cloud_hypervisor,
                        FIELD_MANAGER_CONTROLLER,
                        &infra,
                    )
                    .await?;
                    debug!(cloud_hypervisor_machine = %m.name_any(), "applied CloudHypervisorMachine via SSA");
                    Ok(Box::new(m) as Box<dyn InfraMachineRead + Send>)
                }
            }
        }
        (None, InfraKind::Proxmox) => {
            build_and_apply!(
                build_proxmox_machine,
                proxmox,
                proxmox_machine,
                "ProxmoxMachine"
            )
        }
        (None, InfraKind::Azure) => {
            build_and_apply!(
                build_azure_virtual_machine,
                azure,
                azure_virtual_machine,
                "AzureVirtualMachine"
            )
        }
        (None, InfraKind::Ec2) => {
            match build_ec2_machine(
                &vm,
                &build_class,
                &image,
                &decision,
                chosen_provider,
                rendered_user_data.as_deref(),
            )
            .and_then(|mut infra| keep_enclave(&mut infra, existing_ec2.as_ref()).map(|()| infra))
            {
                Err(e) => Err(e),
                Ok(infra) => {
                    let m = server_side_apply(&infra_apis.ec2, FIELD_MANAGER_CONTROLLER, &infra)
                        .await?;
                    debug!(ec2_machine = %m.name_any(), "applied EC2Machine via SSA");
                    Ok(Box::new(m) as Box<dyn InfraMachineRead + Send>)
                }
            }
        }
        (None, InfraKind::LambdaMicrovm) => {
            build_and_apply!(
                build_lambda_microvm_machine,
                lambda_microvm,
                lambda_microvm_machine,
                "LambdaMicrovmMachine"
            )
        }
    };
    let applied = match applied {
        Ok(m) => m,
        Err(e) => {
            // An image ref goes missing while its VMImage republishes; the
            // image only creates a machine, so a running one is left as it is
            // and mirrored rather than reported as a build failure.
            let existing = get_infra(&infra_apis, infra_kind, &machine_name(&vm)).await?;
            match existing {
                Some(m) if keeps_provisioned_infra(&e, Some(m.initialization())) => {
                    debug!(
                        reason = %e,
                        "image ref not resolved; leaving the provisioned infra CR as it is"
                    );
                    m as Box<dyn InfraMachineRead + Send>
                }
                _ => {
                    warn!(error = %e, "infra builder failed; reporting Scheduled=False");
                    patch_infra_build_failure(&vm_api, &vm, &name, generation, &e.to_string())
                        .await?;
                    return Ok(requeue_on_error());
                }
            }
        }
    };

    // ---- Allocation failure: re-place a machine that never ran (ADR-0173) --
    // The provider reports a zone that refused the machine; the controller,
    // the only placer, moves it when another placement fits. Not a
    // migration: no VM ran, so `migrationPolicy` has nothing to protect.
    let mut placement_failures = placement_failures;
    if applied.initialization().provisioned == Some(true) {
        placement_failures.clear();
    }
    if let Some(recorded) = recorded
        && let Some(failure) = allocation_failure(applied.as_ref(), recorded)
    {
        if record_failure(&mut placement_failures, &recorded.provider_name, &failure) {
            warn!(
                provider = %recorded.provider_name,
                failure_domain = %failure.failure_domain,
                message = %failure.message,
                "the backend refused the machine in its failure domain"
            );
        }
        let excluded = merge_exclusions(
            replacement_exclusions(&placement_failures, &recorded.provider_name, &failure, now),
            fleet_skips,
            None,
        );
        match schedule_avoiding(
            &vm,
            &class,
            &image,
            &providers,
            &sibling_vms,
            &classes,
            &excluded,
        ) {
            Ok(replacement) if moves(&replacement, recorded) => {
                info!(
                    from = %failure.failure_domain,
                    to = %replacement.failure_domain_name,
                    provider = %replacement.provider_name,
                    "re-placing a machine its backend refused"
                );
                let next = replaced_status(
                    &vm.status.clone().unwrap_or_default(),
                    placement_failures,
                    &replacement,
                    &failure,
                    generation,
                    Time(now),
                );
                // The new placement is recorded before the refused infra CR
                // goes, so the memory survives whatever happens next.
                patch_status(&vm_api, &name, &next).await?;
                delete_existing_infra(&infra_apis, infra_kind, &machine_name(&vm)).await?;
                return Ok(requeue_default());
            }
            Ok(_) | Err(_) => debug!(
                failure_domain = %failure.failure_domain,
                "no other placement fits; the provider retries in place after its back-off"
            ),
        }
    }

    // ---- Status mirror -------------------------------------------------
    // `mirror_status_from_infra`'s aggregate Ready computation reads the
    // `Scheduled` *condition* off `current.conditions` — not
    // `status.scheduled` (the struct patched below) — but the only two
    // places that ever set that condition are the failure paths
    // (`patch_scheduling_failure`, `patch_infra_build_failure`), both
    // `False`. Nothing on the success path ever set it `True`, so `Ready`
    // stayed stuck at `Scheduling` forever even once `status.scheduled` was
    // populated and `InfrastructureReady` was `True` (found live: two VMs
    // fully up and reachable in vCenter, `VirtualMachine.status` still
    // reporting `Ready=False reason=Scheduling`). Set it here, on the
    // pre-mirror `current` snapshot — not after calling `mirror_onto_vm` —
    // so the aggregate computation inside `mirror_status_from_infra`
    // actually sees it this same pass, rather than one reconcile late.
    // Reaching this line only happens via `schedule()` returning
    // `Ok(decision)` above, so it's always correct to set this here.
    let mut current_status = vm.status.clone().unwrap_or_default();
    set_condition(
        &mut current_status.conditions,
        condition_types::SCHEDULED,
        condition_status::TRUE,
        "Scheduled",
        "VirtualMachine scheduled successfully",
        generation,
    );
    let mut next_status = mirror_status_from_infra(&current_status, applied.as_ref(), generation);
    // `scheduledAt` is when the decision was made, so an unchanged decision keeps its time:
    // re-stamping it each pass rewrote every VM on every reconcile, and each write woke the next
    // reconcile (a loop of about 25 events a second over 77 VMs).
    next_status.scheduled = Some(decision.to_scheduled_placement_keeping(
        current_status.scheduled.as_ref(),
        Time(k8s_openapi::jiff::Timestamp::now()),
    ));
    // The infra CR was just applied with these addresses: from now on they
    // are held (ADR-0083). Written only here, carried forward everywhere else.
    next_status.held_addresses = held_addresses(&vm, &class);
    next_status.placement_failures = placement_failures;
    // Every infra kind lives in the same API group, so only `kind` varies. The
    // name is the machine this VM owns, never reset to the VM's own: a moved
    // VM keeps pointing at its move's destination (ADR-0127 Decision 4).
    next_status.infrastructure_ref = Some(TypedObjectReference {
        api_group: VSphereMachine::group(&()).to_string(),
        kind: infra_kind.kind_name().to_string(),
        name: machine_name(&vm),
        namespace: Some(namespace.clone()),
    });

    patch_status(&vm_api, &name, &next_status).await?;

    Ok(requeue_default())
}

/// Where an existing infra CR says its machine was placed: the Provider in
/// its `spec.providerRef` and the failure domain in its `spec.failureDomain`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MachinePlacement {
    /// The Provider the machine names.
    pub provider: String,
    /// The failure domain the machine names, when it records one.
    pub failure_domain: Option<String>,
}

/// The Providers this pass may place the VM on. Every candidate, unless the
/// VM's infra CR already exists while its placement is not yet recorded on the
/// VM: then only the Provider that CR names, when it is still a candidate,
/// and of that Provider's failure domains only the one the CR names, when the
/// Provider still publishes it.
///
/// The reconciler applies the infra CR first and writes `status.scheduled`
/// after it, and the apply wakes the VM again. A pass that reads the VM from a
/// cache the status write has not reached sees no placement; scheduled afresh,
/// anti-affinity or the spread can choose another Provider, or another failure
/// domain of the same Provider, and re-applying the infra CR moved its
/// `providerRef` (or, on a cloud, its `zone` and `subnetId`) from under a
/// guest the backend had already started. A recorded placement is left to the
/// migration policy, as before.
#[must_use]
pub(crate) fn placement_candidates(
    providers: Vec<Provider>,
    recorded: Option<&ScheduledPlacement>,
    existing: Option<&MachinePlacement>,
) -> Vec<Provider> {
    match (recorded, existing) {
        (None, Some(existing)) if providers.iter().any(|p| p.name_any() == existing.provider) => {
            providers
                .into_iter()
                .filter(|p| p.name_any() == existing.provider)
                .map(|p| pin_failure_domain(p, existing.failure_domain.as_deref()))
                .collect()
        }
        _ => providers,
    }
}

/// `provider` with its published failure domains narrowed to `pinned`, when
/// it names one the Provider still publishes; otherwise unchanged, so a
/// domain that has gone is left to the scheduler as a gone Provider is.
fn pin_failure_domain(mut provider: Provider, pinned: Option<&str>) -> Provider {
    let Some(pinned) = pinned else {
        return provider;
    };
    let Some(status) = provider.status.as_mut() else {
        return provider;
    };
    if status.failure_domains.iter().any(|fd| fd.name == pinned) {
        status.failure_domains.retain(|fd| fd.name == pinned);
    }
    provider
}

/// Where the infra CR this VM owns, of whichever kind, says its machine was
/// placed, if it exists. One GET per kind, made only while the VM records no
/// placement.
async fn existing_machine_placement(
    apis: &InfraApis,
    name: &str,
) -> Result<Option<MachinePlacement>> {
    for kind in [
        InfraKind::CloudHypervisor,
        InfraKind::Libvirt,
        InfraKind::VSphere,
        InfraKind::Proxmox,
        InfraKind::Azure,
        InfraKind::Ec2,
        InfraKind::LambdaMicrovm,
    ] {
        if let Some(m) = get_infra(apis, kind, name).await?
            && let Some(p) = m.provider_name()
        {
            return Ok(Some(MachinePlacement {
                provider: p.to_string(),
                failure_domain: m.spec_failure_domain().map(str::to_string),
            }));
        }
    }
    Ok(None)
}

/// Drift-but-Never path: don't touch the infra CR, just mirror its status
/// and keep the existing `status.scheduled` intact. The `PlacementValid`
/// condition is intentionally NOT set to False here because the spec says
/// drift is acceptable for this VM.
async fn mirror_only_path(
    vm_api: &Api<VirtualMachine>,
    apis: &InfraApis,
    infra_kind: InfraKind,
    vm: &VirtualMachine,
    name: &str,
) -> Result<Action> {
    let infra = get_infra(apis, infra_kind, &machine_name(vm)).await?;
    let Some(infra) = infra else {
        // The infra CR vanished out from under us (manual delete, GC
        // cascade, etc). Drop back to the normal apply path on the
        // next reconcile.
        return Ok(requeue_on_error());
    };
    // mirror_status_from_infra leaves `scheduled`/`infrastructureRef`
    // untouched from `current` — exactly the "keep the existing placement"
    // contract this path wants — so `next_status` already carries them
    // forward unchanged; nothing extra to set here.
    let next_status = mirror_onto_vm(vm, infra.as_ref());
    patch_status(vm_api, name, &next_status).await?;
    Ok(requeue_default())
}

/// Holds a VM an admitted move is moving (ADR-0127 Decision 11): writes the mirror of its
/// current machine with the move's conditions, or the switch to the destination, and returns
/// the action. `None` when no admitted, unfinished move names the VM, or when the cluster serves
/// no `VirtualMachineMove`.
async fn hold_for_move(
    ctx: &Context,
    vm_api: &Api<VirtualMachine>,
    apis: &InfraApis,
    vm: &VirtualMachine,
    namespace: &str,
    name: &str,
    generation: i64,
) -> Result<Option<Action>> {
    let move_api: Api<VirtualMachineMove> = Api::namespaced(ctx.client.clone(), namespace);
    let all = match move_api.list(&ListParams::default()).await {
        Ok(list) => list.items,
        Err(e) if is_not_found(&e) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    if !all.iter().any(|m| m.spec.vm_ref.name == name) {
        return Ok(None);
    }
    let destination = match all.iter().find(|m| {
        m.spec.vm_ref.name == name
            && m.status
                .as_ref()
                .is_some_and(|s| !s.phase.is_terminal() && s.destination.is_some())
    }) {
        Some(m) => {
            let machine =
                destination_machine_name(name, m.metadata.uid.as_deref().unwrap_or_default());
            apis.cloud_hypervisor.get_opt(&machine).await?
        }
        None => None,
    };
    let hold = move_hold(vm, &all, destination.as_ref());
    if hold == Hold::None {
        return Ok(None);
    }
    let base = match get_infra(apis, InfraKind::CloudHypervisor, &machine_name(vm)).await? {
        Some(infra) => mirror_onto_vm(vm, infra.as_ref()),
        None => vm.status.clone().unwrap_or_default(),
    };
    if let Hold::Switch { machine, .. } = &hold {
        info!(destination = %machine, "move committed and running; switching the VM to its new host");
    }
    patch_status(vm_api, name, &held_status(base, &hold, generation)).await?;
    Ok(Some(requeue_default()))
}

/// Every infra kind, in the order the controller checks them.
const INFRA_KINDS: [InfraKind; INFRA_KIND_COUNT] = [
    InfraKind::VSphere,
    InfraKind::Libvirt,
    InfraKind::CloudHypervisor,
    InfraKind::Proxmox,
    InfraKind::Azure,
    InfraKind::Ec2,
    InfraKind::LambdaMicrovm,
];

/// How many infra kinds there are: the length of [`INFRA_KINDS`] and of the
/// state array [`plan_finalize`] decides from.
const INFRA_KIND_COUNT: usize = 7;

/// Evaluate `$body` with `$api` bound to the typed [`Api`] in `$apis` for the
/// [`InfraKind`] `$kind`. A macro because each kind's `Api<K>` is a different
/// type, so no one function body can name them all.
macro_rules! with_infra_api {
    ($apis:expr, $kind:expr, |$api:ident| $body:expr) => {
        match $kind {
            InfraKind::VSphere => {
                let $api = &$apis.vsphere;
                $body
            }
            InfraKind::Libvirt => {
                let $api = &$apis.libvirt;
                $body
            }
            InfraKind::CloudHypervisor => {
                let $api = &$apis.cloud_hypervisor;
                $body
            }
            InfraKind::Proxmox => {
                let $api = &$apis.proxmox;
                $body
            }
            InfraKind::Azure => {
                let $api = &$apis.azure;
                $body
            }
            InfraKind::Ec2 => {
                let $api = &$apis.ec2;
                $body
            }
            InfraKind::LambdaMicrovm => {
                let $api = &$apis.lambda_microvm;
                $body
            }
        }
    };
}

/// The [`InfraState`] of this VM's own infra CR of `infra_kind`, named
/// `name`.
async fn owned_infra_state(apis: &InfraApis, infra_kind: InfraKind, name: &str) -> InfraState {
    with_infra_api!(apis, infra_kind, |api| {
        infra_state(api, name, infra_kind.kind_name()).await
    })
}

/// Whether the apply step must wait before building the infra CR: only
/// while the VM's existing infra CR is still being finalized. Applying the
/// new one then would patch an object about to vanish; its deletion wakes
/// the VM. Absent, present and unknown proceed (an unknown lookup is the
/// apply's own error to report).
#[must_use]
fn waits_for_infra(state: InfraState) -> bool {
    state == InfraState::Terminating
}

/// Whether the infra CR is built from the class with its create-time fields
/// frozen ([`class_for_build`]).
///
/// An EC2 machine's enclave is not rebuilt but copied from the live object
/// ([`keep_enclave`], ADR-0187 Decision 1), so for EC2 the freeze holds only
/// when that object was read: a machine deleted between the existence check
/// and the read is then built afresh from the class. Built from the frozen
/// class with nothing to copy, a `nitroEnclave` class would be applied as a
/// plain machine. Other kinds keep the existence check alone.
///
/// # Arguments
/// * `kind` - the infra CR kind being built
/// * `infra_exists` - whether the infra CR was found, not terminating
/// * `existing_ec2_read` - whether the EC2 machine was read back for the build
#[must_use]
fn builds_frozen(kind: InfraKind, infra_exists: bool, existing_ec2_read: bool) -> bool {
    infra_exists && (kind != InfraKind::Ec2 || existing_ec2_read)
}

/// Whether a failed infra build should leave the VM's existing infra CR as
/// it is and carry on mirroring it, instead of reporting `InfraBuildFailed`.
///
/// Only for an error that waits on the image
/// ([`InfraBuildError::waits_for_image`]: [`InfraBuildError::MissingResolvedImageRef`],
/// its Lambda MicroVM counterpart [`InfraBuildError::MissingMicrovmImage`], or
/// [`InfraBuildError::MissingEnclaveMeasurements`]) on an infra CR that
/// reports `provisioned`: a `VMImage` that is republishing (a new build, a
/// new gallery version) has no ready row for a while, and the image is used
/// only to create a machine, so a running one does not need it. Everything
/// else the apply would change waits until the image is ready again. A
/// machine not yet provisioned still waits for its image, and every other
/// build error is still reported.
///
/// # Arguments
/// * `error` - why the builder failed
/// * `existing` - the existing infra CR's `status.initialization`, if any
#[must_use]
fn keeps_provisioned_infra(
    error: &InfraBuildError,
    existing: Option<&InitializationStatus>,
) -> bool {
    error.waits_for_image() && existing.is_some_and(|init| init.provisioned == Some(true))
}

/// The VM's existing machine of `kind`, when it has ended for good (a Lambda
/// MicroVM with a `terminationReason`, ADR-0169 Decision 2): such a machine
/// is mirrored, never rebuilt or re-applied. `None` for every other kind,
/// when the machine does not exist, or while it lives. One GET, made only
/// for a kind whose machines can end.
async fn terminal_machine(
    apis: &InfraApis,
    kind: InfraKind,
    name: &str,
    exists: bool,
) -> Result<Option<Box<dyn InfraMachineRead + Send>>> {
    if kind != InfraKind::LambdaMicrovm || !exists {
        return Ok(None);
    }
    Ok(get_infra(apis, kind, name)
        .await?
        .filter(|m| m.termination().is_some())
        .map(|m| m as Box<dyn InfraMachineRead + Send>))
}

/// Delete the owned infra CR of `infra_kind` by name. 404 is treated as
/// success so the call is idempotent across retries.
async fn delete_existing_infra(apis: &InfraApis, infra_kind: InfraKind, name: &str) -> Result<()> {
    with_infra_api!(apis, infra_kind, |api| {
        delete_ignoring_404(api, name, &DeleteParams::default()).await?
    });
    Ok(())
}

/// The infra CR of `kind` named `name`, behind [`InfraMachineRead`]; `None`
/// when there is none.
async fn get_infra(
    apis: &InfraApis,
    kind: InfraKind,
    name: &str,
) -> Result<Option<Box<dyn InfraMachineRead + Send + Sync>>> {
    Ok(with_infra_api!(apis, kind, |api| {
        api.get_opt(name)
            .await?
            .map(|m| Box::new(m) as Box<dyn InfraMachineRead + Send + Sync>)
    }))
}

/// The typed API for every infra kind, in one namespace.
///
/// One value to pass around instead of one parameter per backend, so a new
/// backend is a field here rather than a new argument on every function
/// that might touch an infra CR.
struct InfraApis {
    vsphere: Api<VSphereMachine>,
    libvirt: Api<LibvirtMachine>,
    cloud_hypervisor: Api<CloudHypervisorMachine>,
    proxmox: Api<ProxmoxMachine>,
    azure: Api<AzureVirtualMachine>,
    ec2: Api<EC2Machine>,
    lambda_microvm: Api<LambdaMicrovmMachine>,
}

impl InfraApis {
    fn namespaced(client: &kube::Client, namespace: &str) -> Self {
        Self {
            vsphere: Api::namespaced(client.clone(), namespace),
            libvirt: Api::namespaced(client.clone(), namespace),
            cloud_hypervisor: Api::namespaced(client.clone(), namespace),
            proxmox: Api::namespaced(client.clone(), namespace),
            azure: Api::namespaced(client.clone(), namespace),
            ec2: Api::namespaced(client.clone(), namespace),
            lambda_microvm: Api::namespaced(client.clone(), namespace),
        }
    }
}

/// One backend kind's resolved state during the deletion cascade
/// (ADR-0090).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InfraState {
    /// Confirmed gone (404) — nothing to do for this kind.
    Absent,
    /// Exists, no `deletionTimestamp` yet — needs a delete issued.
    Present,
    /// Exists and already terminating — its own finalizer is doing the
    /// work; issuing another delete would be a redundant no-op.
    Terminating,
    /// The lookup failed for a reason other than "not found" (e.g. an RBAC
    /// gap on a backend this VM never used). Neither present nor absent:
    /// never blocks another kind's cascade, and never lets the finalizer
    /// come off either, since "unknown" might be hiding a real backend VM.
    Unknown,
}

/// What [`finalize_vm`] should do this pass, decided from each backend
/// kind's [`InfraState`]. Pure — see [`plan_finalize`].
#[derive(Debug, Default, PartialEq, Eq)]
struct FinalizePlan {
    /// Kinds to issue a delete against, in the order checked.
    delete: Vec<InfraKind>,
    /// Only `true` when every kind resolved to [`InfraState::Absent`].
    remove_finalizer: bool,
}

/// Pure decision step of the deletion cascade (ADR-0090): which kinds need
/// a delete issued, and whether every kind is confirmed gone.
///
/// `remove_finalizer` is `true` only when every kind's state is
/// [`InfraState::Absent`] — [`InfraState::Unknown`] is deliberately not
/// treated as absent, since removing the finalizer on an unresolved lookup
/// is exactly the dangling-VM risk the finalizer exists to prevent.
#[must_use]
fn plan_finalize(states: &[(InfraKind, InfraState); INFRA_KIND_COUNT]) -> FinalizePlan {
    FinalizePlan {
        delete: states
            .iter()
            .filter(|(_, s)| *s == InfraState::Present)
            .map(|(k, _)| *k)
            .collect(),
        remove_finalizer: states.iter().all(|(_, s)| *s == InfraState::Absent),
    }
}

/// Resolve one backend kind's [`InfraState`] without propagating a lookup
/// failure to the caller (ADR-0090) — a `kind_name` lookup error (e.g. an
/// RBAC gap on a backend this VM never used) must never block cleanup of a
/// kind that resolves cleanly.
async fn infra_state<K>(api: &Api<K>, name: &str, kind_name: &'static str) -> InfraState
where
    K: kube::Resource + Clone + std::fmt::Debug + serde::de::DeserializeOwned,
{
    match api.get_opt(name).await {
        Ok(None) => InfraState::Absent,
        Ok(Some(obj)) if obj.meta().deletion_timestamp.is_some() => InfraState::Terminating,
        Ok(Some(_)) => InfraState::Present,
        Err(e) => {
            warn!(
                infra_kind = kind_name,
                error = %e,
                "infra CR lookup failed; treating as unknown rather than blocking other backends"
            );
            InfraState::Unknown
        }
    }
}

/// Deletion path with cascade-wait on the owned infra CR.
///
/// The contract is:
///
/// 1. If an owned infra CR still exists, request its deletion (idempotent —
///    404s are ok) and requeue. Ownership cascade GC will eventually remove
///    it once the provider clears its own finalizer.
/// 2. Only when no infra CR remains do we drop the `banlieue.io/virtualmachine`
///    finalizer, allowing the API server to GC the parent VM.
///
/// This guarantees we never leave the backend with a dangling VM: deletion
/// of the parent VirtualMachine blocks at the K8s API until the provider has
/// confirmed the backend resource is gone.
///
/// # Why every kind is checked rather than the scheduled one
///
/// This runs before scheduling, and deliberately does not consult
/// `status.infrastructureRef` or the `Provider`. At deletion time the
/// Provider CR may already be gone, the status may never have been written
/// (a VM deleted mid-first-reconcile), or the VM may have been migrated
/// between backends. Every one of those makes a "which kind was it?" answer
/// wrong, and being wrong here means dropping the finalizer while a real VM
/// is still running on a hypervisor. One `get_opt` per kind is the cheap price
/// of never leaking one.
///
/// # Why each kind is isolated (ADR-0090)
///
/// Checking every kind is the ADR-0026 contract above; checking them
/// sequentially behind `?` is not — a lookup failure on one kind (found
/// live: an RBAC gap on `proxmoxmachines`) used to abort before the "issue
/// delete" branch ran for any kind, including ones already confirmed
/// `Present`. Each kind's state is now resolved independently via
/// [`infra_state`], and [`plan_finalize`] decides the plan from every kind's
/// results at once, so one backend's permission or connectivity fault only
/// ever stalls that backend's own VMs.
async fn finalize_vm(
    api: &Api<VirtualMachine>,
    apis: &InfraApis,
    vm: &VirtualMachine,
) -> Result<Action> {
    info!("finalizing VirtualMachine");
    let owned_name = machine_name(vm);

    let mut states = INFRA_KINDS.map(|kind| (kind, InfraState::Unknown));
    for (kind, state) in &mut states {
        *state = with_infra_api!(apis, *kind, |api| {
            infra_state(api, &owned_name, kind.kind_name()).await
        });
    }
    let plan = plan_finalize(&states);

    // Issue a delete for anything present. Each kind's failure is caught
    // and logged rather than propagated, so one backend's delete error
    // cannot stop another kind's delete from being attempted in this same
    // pass (ADR-0090) — this is never silently swallowed: `delete_failed`
    // withholds the finalizer below exactly like an unresolved lookup does.
    let mut delete_failed = false;
    for kind in &plan.delete {
        match kind {
            InfraKind::VSphere => {
                info!(vsphere_machine = %owned_name, "requesting VSphereMachine deletion; waiting for cascade");
            }
            InfraKind::Libvirt => {
                info!(libvirt_machine = %owned_name, "requesting LibvirtMachine deletion; waiting for cascade");
            }
            InfraKind::CloudHypervisor => {
                info!(cloud_hypervisor_machine = %owned_name, "requesting CloudHypervisorMachine deletion; waiting for cascade");
            }
            InfraKind::Proxmox => {
                info!(proxmox_machine = %owned_name, "requesting ProxmoxMachine deletion; waiting for cascade");
            }
            InfraKind::Azure => {
                info!(azure_virtual_machine = %owned_name, "requesting AzureVirtualMachine deletion; waiting for cascade");
            }
            InfraKind::Ec2 => {
                info!(ec2_machine = %owned_name, "requesting EC2Machine deletion; waiting for cascade");
            }
            InfraKind::LambdaMicrovm => {
                info!(lambda_microvm_machine = %owned_name, "requesting LambdaMicrovmMachine deletion; waiting for cascade");
            }
        }
        let result = delete_existing_infra(apis, *kind, &owned_name).await;
        if let Err(e) = result {
            warn!(infra_kind = ?kind, error = %e, "infra CR delete failed; other backends still proceed");
            delete_failed = true;
        }
    }

    if plan.remove_finalizer && !delete_failed {
        info!("infra CRs cleared; removing VirtualMachine finalizer");
        remove_finalizer(api, vm, VM_FINALIZER).await?;
        return Ok(requeue_default());
    }

    debug!("infra CR still terminating or unresolved; will recheck");
    Ok(requeue_on_error())
}

/// Patch the VirtualMachine status with `Scheduled=False reason=<reason>`
/// for a failed scheduling attempt. Starts from `vm.status` (not
/// `Vec::new()`) and patches the whole status object — a conditions-only
/// narrower apply from the same field manager as the full-status success
/// path would otherwise make the apiserver retract, and SSA then wipe,
/// every field this failure patch doesn't mention (`initialization`,
/// `scheduled`, `observedPowerState`, ...) — the same bug class ADR-0034
/// found live in the vsphere provider's own status patching.
async fn patch_scheduling_failure(
    api: &Api<VirtualMachine>,
    vm: &VirtualMachine,
    name: &str,
    generation: i64,
    err: &ScheduleError,
) -> Result<()> {
    let conditions = [
        (condition_types::SCHEDULED, err.reason(), &*err.to_string()),
        (
            condition_types::READY,
            "Scheduling",
            "scheduling not yet successful",
        ),
    ];
    patch_false_conditions(api, vm, name, generation, &conditions).await
}

/// Resolve `vm.spec.userData`'s Secret or ConfigMap and render the fixed
/// ADR-0024 placeholder set into it (ADR-0025 — done here, not by the
/// provider, which has no RBAC for arbitrary Secrets / ConfigMaps).
/// `None` when `spec.userData` is unset. The substitution context's static
/// network values come from the first entry in `spec.networkOverrides`, if
/// any — the same "first static interface wins" rule `build_guestinfo`
/// (vsphere provider) uses, since `guestinfo.network.*` is a flat,
/// non-indexed convention.
async fn resolve_rendered_user_data(
    ctx: &Context,
    namespace: &str,
    vm_name: &str,
    vm: &VirtualMachine,
) -> Result<Option<String>> {
    let Some(user_data) = &vm.spec.user_data else {
        return Ok(None);
    };
    if let Err(msg) = user_data.validate() {
        return Err(Error::Missing(msg));
    }

    let raw = if let Some(ref sel) = user_data.secret_ref {
        resolve_secret_data(ctx, namespace, sel).await?
    } else if let Some(ref sel) = user_data.config_map_ref {
        resolve_configmap_data(ctx, namespace, sel).await?
    } else {
        // Unreachable after validate(), but explicit for safety.
        return Err(Error::Missing(
            "userData: exactly one of secretRef, configMapRef must be set",
        ));
    };

    let static_cfg = vm.spec.network_overrides.first().map(|o| &o.static_);
    let gd_ctx = GuestDataContext::from_static(vm_name, static_cfg);
    Ok(Some(render_placeholders(&raw, &gd_ctx)))
}

/// A failed GET as this crate's error: a 404 is `what` missing, anything
/// else is the API error itself.
fn missing_on_404(error: kube::Error, what: &'static str) -> Error {
    if is_not_found(&error) {
        return Error::Missing(what);
    }
    Error::Kube(error)
}

/// Read a single key from a Secret.
async fn resolve_secret_data(
    ctx: &Context,
    namespace: &str,
    sel: &banlieue_api::common::KeySelector,
) -> Result<String> {
    let api: Api<Secret> = Api::namespaced(ctx.client.clone(), namespace);
    let secret = api
        .get(&sel.name)
        .await
        .map_err(|e| missing_on_404(e, "VirtualMachine.spec.userData.secretRef"))?;
    let key = sel.key_or(DEFAULT_USER_DATA_KEY);
    let data = secret.data.unwrap_or_default();
    let raw = data
        .get(key)
        .ok_or(Error::Missing("userData secret.data[key]"))?;
    String::from_utf8(raw.0.clone())
        .map_err(|_| Error::Missing("userData secret.data[key] (not utf-8)"))
}

/// Read a single key from a ConfigMap.
async fn resolve_configmap_data(
    ctx: &Context,
    namespace: &str,
    sel: &banlieue_api::common::KeySelector,
) -> Result<String> {
    let api: Api<ConfigMap> = Api::namespaced(ctx.client.clone(), namespace);
    let cm = api
        .get(&sel.name)
        .await
        .map_err(|e| missing_on_404(e, "VirtualMachine.spec.userData.configMapRef"))?;
    let key = sel.key_or(DEFAULT_USER_DATA_KEY);
    let data = cm.data.unwrap_or_default();
    data.get(key)
        .cloned()
        .ok_or(Error::Missing("userData configMap.data[key]"))
}

/// Starts from `vm.status`, not `Vec::new()` — see `patch_scheduling_failure`'s
/// doc comment for why a conditions-only narrower patch from the same field
/// manager as the full-status success path is unsafe under SSA.
/// Patch `Ready=False` for a class/image pairing that cannot work (ADR-0048).
///
/// Deliberately does **not** touch `Scheduled`: this VM never reached the
/// scheduler, so claiming anything about its placement would be a second
/// falsehood on top of the one being reported.
async fn patch_image_class_mismatch(
    api: &Api<VirtualMachine>,
    vm: &VirtualMachine,
    name: &str,
    generation: i64,
    refusal: PairingRefusal,
) -> Result<()> {
    let conditions = [(condition_types::READY, refusal.reason, refusal.message)];
    patch_false_conditions(api, vm, name, generation, &conditions).await
}

/// `Some` when `vm`'s static addresses are claimed by a VM that outranks it
/// (ADR-0083).
///
/// Reads the controller's `VirtualMachine` store when running under it (no
/// API LIST), and GETs only the `VMClass`es of the VMs that share an address
/// with `vm`. Outside the controller (tests driving `reconcile` directly) it
/// lists the VMs in scope instead.
///
/// # Errors
/// Propagates API errors from the fallback LIST or a `VMClass` GET, and
/// fails if the store's writer has gone away.
async fn duplicate_address(
    ctx: &Context,
    class_api: &Api<VMClass>,
    vm: &VirtualMachine,
    class: &VMClass,
) -> Result<Option<DuplicateAddress>> {
    let contenders = match &ctx.vm_store {
        Some(store) => {
            // Before the initial list completes the store is partial, and a
            // VM missing from it would look like a free address.
            store
                .wait_until_ready()
                .await
                .map_err(|_| Error::Missing("VirtualMachine store (writer dropped)"))?;
            let state = store.state();
            contending_vms(vm, state.iter().map(AsRef::as_ref))
        }
        None => {
            let scope_api: Api<VirtualMachine> = match ctx.namespace.as_deref() {
                Some(ns) => Api::namespaced(ctx.client.clone(), ns),
                None => Api::all(ctx.client.clone()),
            };
            let all = scope_api.list(&ListParams::default()).await?.items;
            contending_vms(vm, all.iter())
        }
    };
    if contenders.is_empty() {
        return Ok(None);
    }

    // One GET per distinct class among the contenders. A class that no
    // longer exists is left out, and its VMs then claim on every network.
    let mut classes = vec![class.clone()];
    let mut wanted: Vec<&str> = contenders
        .iter()
        .map(|c| c.spec.class_ref.name.as_str())
        .filter(|n| *n != class.name_any())
        .collect();
    wanted.sort_unstable();
    wanted.dedup();
    for name in wanted {
        if let Some(c) = class_api.get_opt(name).await? {
            classes.push(c);
        }
    }
    Ok(find_duplicate_address(vm, &contenders, &classes))
}

/// Report a VM blocked on a duplicate address (ADR-0083).
///
/// A VM with no infra CR yet gets `Ready=False reason=DuplicateAddress` and
/// nothing else: it never reaches a provider. A VM that is **already
/// provisioned** is not frozen. Its infra CR is not re-applied (that would
/// push the contested address), but `spec.desiredPowerState` is still
/// patched onto it and its status is still mirrored, so an operator can
/// power it off. Like `patch_image_class_mismatch`, `Scheduled` is not
/// touched.
async fn block_on_duplicate_address(
    api: &Api<VirtualMachine>,
    apis: &InfraApis,
    vm: &VirtualMachine,
    name: &str,
    generation: i64,
    dup: &DuplicateAddress,
) -> Result<()> {
    let machine = machine_name(vm);
    let existing = existing_infra(apis, &machine).await?;
    let (status, message) = match &existing {
        None => (vm.status.clone().unwrap_or_default(), dup.message()),
        Some((kind, infra)) => {
            if infra.desired_power_state() != &vm.spec.desired_power_state {
                info!(
                    power = ?vm.spec.desired_power_state,
                    "applying desiredPowerState to the infra CR of a blocked VM"
                );
                patch_infra_power(apis, *kind, &machine, &vm.spec.desired_power_state).await?;
            }
            (
                mirror_onto_vm(vm, infra.as_ref()),
                format!(
                    "{} This VM is already provisioned: its guest is unchanged, and spec \
                     changes other than desiredPowerState are withheld until the conflict \
                     is resolved.",
                    dup.message()
                ),
            )
        }
    };
    let conditions = [(condition_types::READY, REASON_DUPLICATE_ADDRESS, &*message)];
    patch_conditions_false(api, name, generation, status, &conditions).await
}

/// The infra CR named `name`, of whichever kind exists. Every kind is
/// checked for the same reason as in [`finalize_vm`]: `status` may not say.
async fn existing_infra(
    apis: &InfraApis,
    name: &str,
) -> Result<Option<(InfraKind, Box<dyn InfraMachineRead + Send + Sync>)>> {
    for kind in INFRA_KINDS {
        if let Some(m) = get_infra(apis, kind, name).await? {
            return Ok(Some((kind, m)));
        }
    }
    Ok(None)
}

/// Merge-patch only `spec.desiredPowerState` onto an infra CR. A merge patch,
/// not SSA: an apply from the controller's field manager carrying one field
/// would release its ownership of every other field it has applied.
async fn patch_infra_power(
    apis: &InfraApis,
    kind: InfraKind,
    name: &str,
    power: &banlieue_api::common::PowerState,
) -> Result<()> {
    let patch = Patch::Merge(json!({ "spec": { "desiredPowerState": power } }));
    let params = PatchParams::default();
    with_infra_api!(apis, kind, |api| {
        api.patch(name, &params, &patch).await?;
    });
    Ok(())
}

async fn patch_infra_build_failure(
    api: &Api<VirtualMachine>,
    vm: &VirtualMachine,
    name: &str,
    generation: i64,
    detail: &str,
) -> Result<()> {
    let conditions = [
        (condition_types::SCHEDULED, "InfraBuildFailed", detail),
        (
            condition_types::READY,
            "InfraBuildFailed",
            "could not construct provider infrastructure CR",
        ),
    ];
    patch_false_conditions(api, vm, name, generation, &conditions).await
}

/// Patch `PlacementValid=False` with the drift reason. Also marks `Ready=False`
/// with reason `PlacementInvalid`. Leaves `status.scheduled` untouched — the
/// previously-recorded placement stays visible until the next pass either
/// recreates (Automatic) or the user resolves drift manually (Manual).
/// Starts from `vm.status`, not `Vec::new()` — see `patch_scheduling_failure`'s
/// doc comment for why a conditions-only narrower patch from the same field
/// manager as the full-status success path is unsafe under SSA.
async fn patch_placement_invalid(
    api: &Api<VirtualMachine>,
    vm: &VirtualMachine,
    name: &str,
    generation: i64,
    reason: &PlacementDriftReason,
) -> Result<()> {
    let conditions = [
        (
            condition_types::PLACEMENT_VALID,
            reason.reason(),
            &*reason.message(),
        ),
        (
            condition_types::READY,
            REASON_PLACEMENT_INVALID,
            MESSAGE_PLACEMENT_INVALID,
        ),
    ];
    patch_false_conditions(api, vm, name, generation, &conditions).await
}

/// [`patch_conditions_false`] starting from `vm.status`, not an empty status:
/// see `patch_scheduling_failure`'s doc comment for why a conditions-only
/// narrower patch from the same field manager as the full-status success path
/// is unsafe under SSA.
async fn patch_false_conditions(
    api: &Api<VirtualMachine>,
    vm: &VirtualMachine,
    name: &str,
    generation: i64,
    conditions: &[(&str, &str, &str)],
) -> Result<()> {
    let status = vm.status.clone().unwrap_or_default();
    patch_conditions_false(api, name, generation, status, conditions).await
}

/// Set each `(type, reason, message)` condition to `False` on `status`, in
/// order, stamp `observedGeneration`, and patch the whole status.
async fn patch_conditions_false(
    api: &Api<VirtualMachine>,
    name: &str,
    generation: i64,
    mut status: VirtualMachineStatus,
    conditions: &[(&str, &str, &str)],
) -> Result<()> {
    for (type_, reason, message) in conditions {
        set_condition(
            &mut status.conditions,
            type_,
            condition_status::FALSE,
            reason,
            *message,
            generation,
        );
    }
    status.observed_generation = Some(generation);
    patch_status(api, name, &status).await
}

/// Apply the *entire* status object, serialized as-is — never a
/// hand-picked subset of fields. Found live: an earlier version of this
/// function sent only `{scheduled, infrastructureRef, conditions,
/// observedGeneration}`, silently dropping `initialization`/`addresses`
/// (`VirtualMachine.status.initialization` stayed `{}` forever, even fully
/// provisioned) and, once ADR-0034 added it, `observedPowerState` too.
/// Beyond just dropping fields on write, the SAME field manager
/// (`FIELD_MANAGER_CONTROLLER`) re-applying a *narrower* field set on a
/// later pass makes the apiserver retract this manager's ownership of every
/// field the narrower payload omits — the identical class of bug found in
/// the vsphere provider's own `refresh_power_state` (ADR-0034). Every
/// caller must build its full intended `VirtualMachineStatus` (including
/// `scheduled`/`infrastructureRef`, which `mirror_status_from_infra`
/// otherwise leaves untouched from `current`) and pass it here whole.
async fn patch_status(
    api: &Api<VirtualMachine>,
    name: &str,
    status: &VirtualMachineStatus,
) -> Result<()> {
    // Every caller of this funnel runs only while NOT paused (the paused
    // guard returns before any of them), so dropping the `Paused` condition
    // here is what makes resume work with no dedicated path: the next
    // ordinary status write after `spec.paused` flips back simply stops
    // asserting the condition and SSA removes it.
    let mut status = status.clone();
    clear_paused(&mut status.conditions);
    patch_status_raw(api, name, &status).await
}

/// The raw SSA apply behind [`patch_status`]. Only [`patch_status`] and the
/// paused guard call this directly — the guard is the one writer that must
/// keep the `Paused` condition.
async fn patch_status_raw(
    api: &Api<VirtualMachine>,
    name: &str,
    status: &VirtualMachineStatus,
) -> Result<()> {
    apply_status(api, name, FIELD_MANAGER_CONTROLLER, status, true).await?;
    Ok(())
}

/// Error policy: short backoff for transient errors.
pub fn error_policy(_vm: Arc<VirtualMachine>, err: &Error, _ctx: Arc<Context>) -> Action {
    warn!(error = %err, "reconcile failed; requeuing on short interval");
    requeue_on_error()
}

#[cfg(test)]
#[path = "virtualmachine_tests.rs"]
mod virtualmachine_tests;
