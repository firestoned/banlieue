// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! The `CloudHypervisorMachine` reconciler: Kubernetes glue around
//! [`machine::converge`](crate::machine::converge).
//!
//! Per pass:
//!
//! 1. skip machines that belong to another host (ADR-0060: one Provider, one
//!    host);
//! 2. on deletion, tear down on the host, verified, then drop the finalizer;
//! 3. make sure the machine has a guest uid **recorded in status before**
//!    anything is created for it, so a crash cannot leave host objects owned
//!    by a uid nobody remembers;
//! 4. plan, converge one step, publish status and `spec.providerID`.
//!
//! The decisions are pure functions below, unit-tested; the loop is covered
//! by the end-to-end run.

use crate::devices::{
    Assignment, Holder, OrphanAction, Policy, Request, assign, orphan_action, orphans,
};
use crate::error::{Error, Result};
use crate::host::HostOps;
use crate::host_config::{GuestsSection, HostConfig};
use crate::machine::{
    Observed, Phase, REASON_TPM_STATE_LOST, build_status, check_tpm_state, converge,
    failure_status, teardown, tpm_state_lost_status,
};
use crate::plan::{PlanError, UidLedger, VFIO_TEMPLATE, instance_unit, plan_machine};
use crate::provider::{HostCaHold, current_host_ca_hold};
use crate::systemd::UnitState;
use banlieue_api::banlieue::Provider;
use banlieue_api::capi::{
    BOOTSTRAP_DATA_READY, bootstrap_reasons, holds_guest, retain_provider_conditions,
};
use banlieue_api::common::FirstBootSealing;
use banlieue_api::common::PowerState;
use banlieue_api::infrastructure::{
    ChDeviceStatus, CloudHypervisorMachine, CloudHypervisorMachineStatus,
};
use banlieue_provider_sdk::finalizer::{ensure_finalizer, remove_finalizer};
use banlieue_provider_sdk::reconciler::{requeue_default, requeue_long, requeue_on_error};
use banlieue_provider_sdk::scope::{ProviderScope, SharedServing};
use banlieue_provider_sdk::sealing::{SealingGate, sealing_gate};
use banlieue_provider_sdk::ssa::{apply_provider_id, apply_status};
use banlieue_provider_sdk::status::{condition_status, set_condition};
use k8s_openapi::jiff::Timestamp;
use kube::api::{Api, ListParams, Patch, PatchParams};
use kube::runtime::controller::Action;
use kube::{Client, Resource, ResourceExt};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;
use tracing::{info, warn};

/// Finalizer held while the machine has anything on the host.
pub const MACHINE_FINALIZER: &str = "banlieue.io/cloudhypervisormachine";
/// HTTP status of a failed precondition.
const HTTP_CONFLICT: u16 = 409;
/// How soon a machine waiting for a device looks again on its own (ADR-0136
/// Decision 8): a release also wakes it, but a Cluster API machine, which no
/// scheduler re-places, must not depend on an event it might miss.
const REQUEUE_DEVICE_WAIT: Duration = Duration::from_secs(30);
/// The suffix of the field manager that writes `status.devices`: its own,
/// so the provider's server-side applied status never owns, and so never
/// drops, a reservation (ADR-0136 Decision 8).
const DEVICES_MANAGER_SUFFIX: &str = "-devices";
/// The VMM template's units, for the orphan check.
const VMM_UNIT_GLOB: &str = "banlieue-ch@*";
/// Root's grant units, for the guest-uid ledger.
const VFIO_UNIT_GLOB: &str = "banlieue-vfio@*";

/// How soon to look again while the VMM or the guest is changing state.
/// A VMM start is four or five quick steps, one per pass (manufacture,
/// swtpm, VMM unit, API socket), each well under a second; at 3 s a pass
/// they cost a sealed clone about 8 s of waiting (roadmap 18 phase C).
const REQUEUE_TRANSITION: Duration = Duration::from_secs(1);

/// What every reconcile needs.
pub struct Context {
    /// Kubernetes client.
    pub client: Client,
    /// This host's config.
    pub config: Arc<HostConfig>,
    /// The host.
    pub host: Arc<dyn HostOps>,
    /// The provider's gid, shared with guests (ADR-0063 Decision 5).
    pub group: u32,
    /// Guest uids handed out by this process, so concurrent reconciles
    /// never share one.
    pub uids: UidLedger,
    /// What this host serves: its home namespace and, with a selector, the
    /// namespaces whose labels match (ADR-0134).
    pub scope: ProviderScope,
    /// The scope plus the gate over the selector; answers "is this namespace
    /// served" for a reconcile.
    pub serving: SharedServing,
    /// Held while a machine's devices are assigned: one assignment at a time
    /// on this host, so two reconciles never pick one device (ADR-0136
    /// Decision 8).
    pub device_lock: tokio::sync::Mutex<()>,
    /// Wakes every machine after a device is released, so one waiting for
    /// it does not wait for its next timed retry. `None` in tests.
    pub device_wake: Option<tokio::sync::mpsc::UnboundedSender<()>>,
    /// Wakes the Provider's status pass when a device is reserved or
    /// released, so the published `free` follows at once rather than at the
    /// next periodic pass: the scheduler places new VMs by it. `None` in
    /// tests.
    pub capacity_wake: Option<tokio::sync::mpsc::UnboundedSender<()>>,
    /// The host's moves in progress and its move listener (ADR-0127).
    pub moves: crate::moving::Moves,
}

impl Context {
    /// An [`Api`] over this host's machines: the home namespace without a
    /// selector, every namespace with one (the caller gates the result).
    #[must_use]
    pub fn machines(&self) -> Api<CloudHypervisorMachine> {
        self.scope.api(&self.client)
    }
}

/// Whether `machine` is for this host: its `providerRef` resolves to this
/// host's `Provider` in its home namespace, by name AND namespace. A bare
/// `providerRef` resolves in the machine's own namespace, so a tenant machine
/// that merely names this host by name is not ours (ADR-0133 Decision 5,
/// ADR-0134). A machine with no namespace is nobody's.
#[must_use]
pub fn is_ours(machine: &CloudHypervisorMachine, config: &HostConfig) -> bool {
    let Some(namespace) = machine.namespace() else {
        return false;
    };
    banlieue_provider_sdk::reconciler::serves_machine(
        Some(&config.provider.name),
        &config.provider.namespace,
        &namespace,
        &machine.spec.provider_ref,
    )
}

/// Guest uids already recorded by this host's machines, other than `except`.
#[must_use]
pub fn used_host_uids(
    machines: &[CloudHypervisorMachine],
    config: &HostConfig,
    except: &str,
) -> BTreeSet<u32> {
    machines
        .iter()
        .filter(|m| is_ours(m, config))
        .filter(|m| m.uid().as_deref() != Some(except))
        .filter_map(|m| m.status.as_ref().and_then(|s| s.host_uid))
        .collect()
}

/// The guest uids a host holds, from its run root's entry names: every name
/// that is a number inside the guest range. A guest's run directory exists
/// from its first start until its teardown removes it, so this counts guests
/// no machine of this host records any more (a machine whose `providerRef`
/// moved, or whose finalizer ran on another host). Handing such a uid out
/// again re-manufactured a running guest's vTPM.
pub fn uids_on_host<I, S>(names: I, guests: GuestsSection) -> BTreeSet<u32>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    names
        .into_iter()
        .filter_map(|n| n.as_ref().parse::<u32>().ok())
        .filter(|uid| guests.contains(*uid))
        .collect()
}

/// How soon to reconcile again after a pass that observed `o`.
///
/// `sealing_due` is [`sealing_report_due`] for the status just built: while a
/// first-boot sealing report is still due, a running guest is looked at on
/// the default cadence rather than the long one. The report itself wakes the
/// reconciler (ADR-0112 Decision 1), but nothing wakes it at the deadline,
/// and a clone that cannot seal never reports.
#[must_use]
pub fn requeue_for(o: &Observed, sealing_due: bool) -> Action {
    match o.phase {
        Phase::StartingTpm | Phase::GrantingDevice | Phase::StartingVmm | Phase::Stopping => {
            Action::requeue(REQUEUE_TRANSITION)
        }
        // Still waiting for DHCP: the address is what users look for next.
        Phase::Running if o.addresses.is_empty() => requeue_default(),
        // Still waiting for a sealing report, or for its deadline.
        Phase::Running if sealing_due => requeue_default(),
        Phase::Running | Phase::Stopped => requeue_long(),
    }
}

/// Whether a first-boot sealing report is still due for a machine whose
/// spec declares `required` and whose status is `st`, at `now`: declared,
/// not yet complete, and not yet past its deadline (ADR-0088 Decision 5).
#[must_use]
pub fn sealing_report_due(
    required: Option<&FirstBootSealing>,
    st: &CloudHypervisorMachineStatus,
    now: Timestamp,
) -> bool {
    required.is_some_and(|req| {
        matches!(
            sealing_gate(req, &st.sealed_partitions, &st.conditions, now),
            SealingGate::Pending { .. }
        )
    })
}

/// The `Ready=False` reason for an error.
#[must_use]
pub fn failure_reason(e: &Error) -> &'static str {
    match e {
        Error::Plan(PlanError::Unsupported(_)) => "Unsupported",
        Error::Plan(_) => "InvalidSpec",
        Error::Vmm(banlieue_cloud_hypervisor::Error::VersionUnsupported { .. }) => {
            "VmmVersionUnsupported"
        }
        Error::Vmm(_) => "VmmError",
        Error::VmmExited(_) => "VmmExited",
        Error::Systemd(_) => "SystemdError",
        Error::UidRangeFull => "GuestUidRangeFull",
        Error::TpmStateLost(_) => REASON_TPM_STATE_LOST,
        Error::GrantFailed(_) => crate::devices::REASON_GRANT_FAILED,
        _ => "HostError",
    }
}

/// Whether an error will not go away by retrying soon.
#[must_use]
pub fn is_permanent(e: &Error) -> bool {
    matches!(
        e,
        Error::Plan(_) | Error::UidRangeFull | Error::TpmStateLost(_)
    )
}

/// Whether status records that this machine's vTPM was manufactured: an EK
/// certificate was published. `tpmAttached` does not say so; it follows the
/// spec from the first pass, before manufacture.
#[must_use]
pub fn tpm_identity_recorded(previous: Option<&CloudHypervisorMachineStatus>) -> bool {
    previous.is_some_and(|s| !s.tpm_endorsement_certificates.is_empty())
}

/// Reconcile one machine.
///
/// # Errors
/// Kubernetes API errors; host failures are reported on status instead.
pub async fn reconcile(machine: Arc<CloudHypervisorMachine>, ctx: Arc<Context>) -> Result<Action> {
    if !is_ours(&machine, &ctx.config) {
        return Ok(Action::await_change());
    }
    let ns = machine
        .namespace()
        .ok_or(Error::Missing("metadata.namespace"))?;
    // A namespace the selector does not serve is left alone, unless the
    // machine is being deleted: its finalizer must still run (ADR-0130
    // Decision 6).
    if let Some(action) = ctx
        .serving
        .skip_unserved(&ns, machine.metadata.deletion_timestamp.is_some())
    {
        return Ok(action);
    }
    let name = machine.name_any();
    let uid = machine.uid().ok_or(Error::Missing("metadata.uid"))?;
    let generation = machine.metadata.generation.unwrap_or(0);
    let api: Api<CloudHypervisorMachine> = Api::namespaced(ctx.client.clone(), &ns);
    // This host's own manager (ADR-0087): computed once so every apply below
    // writes under the same identity.
    let field_manager = ctx.config.field_manager();
    let previous = machine.status.as_ref();

    if machine.metadata.deletion_timestamp.is_some() {
        return finalize(&api, &machine, &ctx, &uid).await;
    }
    ensure_finalizer(&api, machine.as_ref(), MACHINE_FINALIZER)
        .await
        .map_err(|e| Error::Io(std::io::Error::other(e.to_string())))?;

    // A Cluster API machine's guest waits for its bootstrap data (ADR-0129):
    // nothing is created on the host, not even a guest uid, until the
    // machine is owned by a Machine and the controller reports the data
    // delivered. Checked before the uid, so a machine that already has one,
    // or a providerID (a guest created before an upgrade, or a machine moved
    // or restored without its status), is never held.
    if holds_guest(machine.as_ref()) {
        let st = held_status(previous, generation);
        patch_status(&api, &name, &st, &field_manager).await?;
        return Ok(Action::await_change());
    }

    // ADR-0146 Decision 4: an opted-in host with no readable hostCa creates
    // no guest. Checked before the uid is allocated; a host that did not opt
    // in costs no extra API call.
    if holds_new_guest(previous)
        && let Some(hold) = current_host_ca_hold(&ctx).await?
    {
        warn!(machine = %name, reason = hold.reason(), "host CA not asserted; holding the guest");
        let st = host_ca_held_status(previous, &hold, generation);
        patch_status(&api, &name, &st, &field_manager).await?;
        // Nothing wakes this machine when the Provider gains its hostCa, so
        // look again on the default cadence.
        return Ok(requeue_default());
    }

    // Record the guest uid before anything is created on the host for it.
    let Some(host_uid) = previous.and_then(|s| s.host_uid) else {
        // Every namespace this host serves: guest uids are one pool per host.
        let all = ctx.machines().list(&ListParams::default()).await?.items;
        let mut used = used_host_uids(&all, &ctx.config, &uid);
        // And what is on the host: a guest no machine of ours records still
        // holds its uid, its vTPM state and its run directory.
        used.extend(
            ctx.host
                .uids_in_use(&ctx.config.paths.run_root, ctx.config.guests)
                .await?,
        );
        // And a uid that holds a device group, or whose grant is still up or
        // failed: a new machine never inherits a device (ADR-0136 Decision 8).
        used.extend(device_uids_in_use(&ctx).await?);
        // A move's destination runs the guest as the source did (ADR-0127 Decision 6,
        // amended): exactly that uid, or the move fails here before anything is laid out.
        if let Some(mi) = &machine.spec.move_in {
            let exact = mi.host_uid.and_then(|want| {
                ctx.uids
                    .assign_exactly(&uid, want, &used, ctx.config.guests)
            });
            let Some(host_uid) = exact else {
                let why = match mi.host_uid {
                    Some(want) => format!("guest uid {want} is taken or out of range on this host"),
                    None => "the move names no guest uid".to_string(),
                };
                warn!(machine = %name, %why, "cannot receive the move");
                let mut st = previous.cloned().unwrap_or_default();
                st.move_in = Some(banlieue_api::infrastructure::ChMoveInStatus {
                    phase: banlieue_api::infrastructure::ChMoveInPhase::Failed,
                    message: Some(why),
                    ..crate::moving::initial_in(&mi.move_id)
                });
                patch_status(&api, &name, &st, &field_manager).await?;
                return Ok(Action::await_change());
            };
            let st = CloudHypervisorMachineStatus {
                host_uid: Some(host_uid),
                ..previous.cloned().unwrap_or_default()
            };
            patch_status(&api, &name, &st, &field_manager).await?;
            info!(machine = %name, host_uid, "guest uid taken from the move's source");
            return Ok(Action::requeue(Duration::ZERO));
        }
        let Some(host_uid) = ctx.uids.assign(&uid, &used, ctx.config.guests) else {
            let st = failure_status(
                previous,
                &Error::UidRangeFull.to_string(),
                "GuestUidRangeFull",
                generation,
            );
            patch_status(&api, &name, &st, &field_manager).await?;
            return Ok(requeue_long());
        };
        let st = CloudHypervisorMachineStatus {
            host_uid: Some(host_uid),
            ..previous.cloned().unwrap_or_default()
        };
        patch_status(&api, &name, &st, &field_manager).await?;
        info!(machine = %name, host_uid, "guest uid allocated");
        return Ok(Action::requeue(Duration::ZERO));
    };

    let plan = match plan_machine(
        &uid,
        &name,
        &ctx.config.provider.name,
        &machine.spec,
        &ctx.config,
        host_uid,
    ) {
        Ok(p) => p,
        Err(e) => {
            let e = Error::Plan(e);
            warn!(machine = %name, error = %e, "cannot plan machine");
            let st = failure_status(previous, &e.to_string(), failure_reason(&e), generation);
            patch_status(&api, &name, &st, &field_manager).await?;
            return Ok(requeue_long());
        }
    };

    // Once ejected, the installer stays out of every later start
    // (ADR-0065 Decision 4).
    let plan = if previous.and_then(|p| p.install_media_detached) == Some(true) {
        plan.without_install_media()
    } else {
        plan
    };

    if machine.spec.provider_id.as_deref() != Some(plan.provider_id.as_str()) {
        patch_provider_id(&api, &name, &plan.provider_id, &field_manager).await?;
    }

    // ADR-0136 Decision 8: a machine with devices has them reserved in
    // status before anything is granted or started.
    let (reserved, device_note) =
        match reserve_devices(&ctx, &machine, &api, &ns, host_uid, &field_manager).await? {
            DeviceStep::Proceed { reserved, note } => (reserved, note),
            DeviceStep::Stop(action) => return Ok(action),
        };
    let plan = plan.with_devices(&reserved);
    // The guest's own name, carried across moves (ADR-0127 Decision 6): its seed's hostname.
    let (hostname, _) = machine.spec.derived_identity(&name, &uid);

    // A move (ADR-0127): the source's or the destination's step, before any converge.
    let pass = if let Some(mo) = &machine.spec.move_out {
        Some(crate::machine_move::source_pass(&ctx, &uid, mo, &plan, previous).await?)
    } else if let Some(mi) = &machine.spec.move_in {
        Some(
            crate::machine_move::destination_pass(
                &ctx,
                &uid,
                mi,
                &plan,
                hostname,
                machine.spec.user_data.as_deref(),
                previous,
            )
            .await?,
        )
    } else {
        None
    };
    let mut reported = None;
    if let Some(pass) = pass {
        if let Some(st) = &pass.status {
            patch_status(&api, &name, st, &field_manager).await?;
        }
        if let Some(action) = pass.action {
            return Ok(action);
        }
        reported = pass.status;
    }
    // Converge from what was just published, so the move report is carried, not undone.
    let previous = reported.as_ref().or(previous);

    // A vTPM whose state is gone is lost, whatever the desired power state:
    // checked before converging, so nothing is restarted or re-manufactured
    // for it (ADR-0065 amendment 2026-11-25).
    let ek_recorded = tpm_identity_recorded(previous);
    let converged = match check_tpm_state(ctx.host.as_ref(), &plan, ek_recorded).await {
        Ok(()) => {
            converge(
                ctx.host.as_ref(),
                &plan,
                hostname,
                machine.spec.user_data.as_deref(),
                &machine.spec.desired_power_state,
            )
            .await
        }
        Err(e) => Err(e),
    };
    match converged {
        Ok(o) => {
            let mut st = build_status(previous, &o, &plan, &ctx.config.provider.name, generation);
            if let Some(note) = device_note.filter(|_| o.devices_granted) {
                set_condition(
                    &mut st.conditions,
                    crate::devices::DEVICES_ASSIGNED,
                    condition_status::TRUE,
                    crate::devices::REASON_DEVICE_GRANTED,
                    note,
                    generation,
                );
            }
            patch_status(&api, &name, &st, &field_manager).await?;
            let sealing_due = sealing_report_due(plan.first_boot_sealing.as_ref(), &st, o.now);
            Ok(requeue_for(&o, sealing_due))
        }
        Err(e @ Error::TpmStateLost(_)) => {
            warn!(
                machine = %name,
                error = %e,
                "vTPM state lost; the machine must be recreated"
            );
            let vmm_running = ctx
                .host
                .unit_state(&plan.unit)
                .await?
                .is_some_and(|s| s.is_running());
            let st = tpm_state_lost_status(previous, &e.to_string(), vmm_running, generation);
            patch_status(&api, &name, &st, &field_manager).await?;
            Ok(requeue_long())
        }
        Err(e) => {
            warn!(machine = %name, error = %e, "converge failed");
            let mut st = failure_status(previous, &e.to_string(), failure_reason(&e), generation);
            if let Error::GrantFailed(why) = &e {
                set_condition(
                    &mut st.conditions,
                    crate::devices::DEVICES_ASSIGNED,
                    condition_status::FALSE,
                    crate::devices::REASON_GRANT_FAILED,
                    why.clone(),
                    generation,
                );
            }
            patch_status(&api, &name, &st, &field_manager).await?;
            Ok(if is_permanent(&e) {
                requeue_long()
            } else {
                requeue_on_error()
            })
        }
    }
}

/// What the device step decided for this pass.
enum DeviceStep {
    /// Go on with these devices reserved (none for a machine without), and,
    /// for a running guest that keeps a device a policy change would now
    /// refuse, the change to report on `DevicesAssigned`.
    Proceed {
        reserved: Vec<ChDeviceStatus>,
        note: Option<String>,
    },
    /// Stop this pass; status is written.
    Stop(Action),
}

/// The machines this host serves, as device holders.
fn holders(machines: &[CloudHypervisorMachine], config: &HostConfig) -> Vec<Holder> {
    machines
        .iter()
        .filter(|m| is_ours(m, config))
        .map(|m| Holder {
            namespace: m.namespace().unwrap_or_default(),
            machine_uid: m.uid().unwrap_or_default(),
            host_uid: m.status.as_ref().and_then(|s| s.host_uid),
            devices: m
                .status
                .as_ref()
                .map(|s| s.devices.clone())
                .unwrap_or_default(),
        })
        .collect()
}

/// The guest uid of a `<template>@<uid>.service` unit name.
fn unit_uid(name: &str) -> Option<u32> {
    name.split_once('@')?
        .1
        .strip_suffix(".service")?
        .parse()
        .ok()
}

/// Guest uids a new machine must not get because of devices: holding a
/// group node, or with a grant unit loaded (up, or failed to release).
async fn device_uids_in_use(ctx: &Context) -> Result<BTreeSet<u32>> {
    // Every VFIO group node a guest uid owns, declared or not (review #2).
    let mut used: BTreeSet<u32> = ctx
        .host
        .group_owners()
        .await?
        .into_values()
        .filter(|uid| ctx.config.guests.contains(*uid))
        .collect();
    used.extend(
        ctx.host
            .list_units(VFIO_UNIT_GLOB)
            .await?
            .iter()
            .filter_map(|(name, _)| unit_uid(name)),
    );
    Ok(used)
}

fn wake_device_waiters(ctx: &Context) {
    if let Some(wake) = &ctx.device_wake {
        let _ = wake.send(());
    }
    republish_capacity(ctx);
}

/// Publish this host's device capacity again now: a reservation or a
/// release changed `free`.
fn republish_capacity(ctx: &Context) {
    if let Some(wake) = &ctx.capacity_wake {
        let _ = wake.send(());
    }
}

/// Reserve the machine's devices, or say why it cannot have them now
/// (ADR-0136 Decision 8). Under the host's device lock, from a fresh list
/// of every machine this host serves (never a cache), the host's devices
/// as they are now, and the `Provider`'s class mappings. Orphan grants are
/// released first. A new reservation is written with the machine's
/// `resourceVersion` as a precondition; a conflict starts over.
async fn reserve_devices(
    ctx: &Context,
    machine: &CloudHypervisorMachine,
    api: &Api<CloudHypervisorMachine>,
    ns: &str,
    host_uid: u32,
    field_manager: &str,
) -> Result<DeviceStep> {
    if machine.spec.devices.is_empty() {
        return Ok(DeviceStep::Proceed {
            reserved: Vec::new(),
            note: None,
        });
    }
    let previous = machine.status.as_ref();
    let generation = machine.metadata.generation.unwrap_or(0);
    let name = machine.name_any();
    let uid = machine.uid().unwrap_or_default();
    // A machine that is off keeps what it has and takes nothing new.
    if machine.spec.desired_power_state == PowerState::PoweredOff {
        return Ok(DeviceStep::Proceed {
            reserved: previous.map(|s| s.devices.clone()).unwrap_or_default(),
            note: None,
        });
    }
    let _assigning = ctx.device_lock.lock().await;
    let all = ctx.machines().list(&ListParams::default()).await?.items;
    let fresh = all
        .iter()
        .find(|m| m.uid().as_deref() == Some(uid.as_str()));
    let Some(fresh) = fresh else {
        // Gone since this pass started.
        return Ok(DeviceStep::Stop(Action::await_change()));
    };
    let current: Vec<ChDeviceStatus> = fresh
        .status
        .as_ref()
        .map(|s| s.devices.clone())
        .unwrap_or_default();
    let holders = holders(&all, &ctx.config);
    let mut reports = ctx
        .host
        .device_reports(&ctx.config.device_classes, ctx.config.guests)
        .await?;

    // Orphans: a node a guest uid holds that no machine records, with that
    // uid's VMM down. Never from a cache, never from a running guest.
    let running: BTreeSet<u32> = ctx
        .host
        .list_units(VMM_UNIT_GLOB)
        .await?
        .iter()
        .filter(|(_, state)| state.may_still_be_running())
        .filter_map(|(name, _)| unit_uid(name))
        .collect();
    let owners: BTreeMap<u32, u32> = ctx
        .host
        .group_owners()
        .await?
        .into_iter()
        .filter(|(_, uid)| ctx.config.guests.contains(*uid))
        .collect();
    let grants: BTreeMap<u32, UnitState> = ctx
        .host
        .list_units(VFIO_UNIT_GLOB)
        .await?
        .into_iter()
        .filter_map(|(name, state)| Some((unit_uid(&name)?, state)))
        .collect();
    let mut released = false;
    for orphan in orphans(&owners, &holders, &running) {
        let unit = instance_unit(VFIO_TEMPLATE, &orphan.to_string());
        let active = grants.get(&orphan) == Some(&UnitState::Active);
        match orphan_action(orphan, active, &owners, &reports) {
            OrphanAction::Stop => {
                warn!(%unit, "releasing an orphaned device grant");
                ctx.host.stop_unit(&unit).await?;
                released = true;
            }
            OrphanAction::Regrant { address } => {
                // A stop releases only an active grant: grant again (a no-op
                // on the node it holds) so the next pass's stop releases it.
                warn!(%unit, %address, "an orphaned grant is not active; granting again to release it");
                ctx.host.stop_unit(&unit).await?;
                let request = ctx
                    .config
                    .paths
                    .state_root
                    .join(crate::plan::UNITS_ENV_DIR)
                    .join(crate::vfio::request_file_name(orphan));
                ctx.host
                    .write_grant_request(&request, &crate::vfio::request_body(&address))
                    .await?;
                ctx.host
                    .start_unit(&crate::systemd::UnitStart {
                        name: unit.clone(),
                        memory_max: None,
                        environment: None,
                    })
                    .await?;
            }
            OrphanAction::Stuck { why } => {
                warn!(%unit, %why, "an orphaned grant cannot be released")
            }
        }
    }
    if released {
        wake_device_waiters(ctx);
        reports = ctx
            .host
            .device_reports(&ctx.config.device_classes, ctx.config.guests)
            .await?;
    }

    let providers: Api<Provider> =
        Api::namespaced(ctx.client.clone(), &ctx.config.provider.namespace);
    let mappings = providers
        .get_opt(&ctx.config.provider.name)
        .await?
        .map(|p| p.spec.capabilities.device_classes)
        .unwrap_or_default();
    let labels = ctx.serving.namespace_labels(ns);
    let request = Request {
        namespace: ns,
        machine_uid: &uid,
        host_uid,
        devices: &machine.spec.devices,
        reserved: &current,
    };
    let policy = Policy {
        home: &ctx.config.provider.namespace,
        mappings: &mappings,
        namespace_labels: labels.as_ref(),
    };
    let (reason, message, action) = match assign(&request, &policy, &reports, &holders) {
        Assignment::Reserved(devices) => {
            if devices != current {
                let rv = fresh.metadata.resource_version.clone();
                if !write_reservation(api, &name, rv, &devices, field_manager).await? {
                    return Ok(DeviceStep::Stop(Action::requeue(Duration::ZERO)));
                }
                info!(machine = %name, ?devices, "device reserved");
                republish_capacity(ctx);
            }
            return Ok(DeviceStep::Proceed {
                reserved: devices,
                note: None,
            });
        }
        Assignment::Wait { reason, message } => {
            (reason, message, Action::requeue(REQUEUE_DEVICE_WAIT))
        }
        Assignment::Refused { reason, message } => (reason, message, requeue_long()),
    };
    // A running guest already holds its device: a policy change (the
    // namespace selector, the limit) is reported, not enforced by freezing
    // the machine at Ready=False with the device still in use (review nit 7).
    let vmm = instance_unit(crate::plan::VMM_TEMPLATE, &host_uid.to_string());
    let running = ctx
        .host
        .unit_state(&vmm)
        .await?
        .is_some_and(|s| s.may_still_be_running());
    if running && !current.is_empty() {
        warn!(machine = %name, reason, %message, "the running guest keeps its device");
        return Ok(DeviceStep::Proceed {
            reserved: current,
            note: Some(format!(
                "the guest holds its device; it would not be given one now ({reason}: {message})"
            )),
        });
    }
    info!(machine = %name, reason, %message, "no device for this machine now");
    let mut st = failure_status(previous, &message, reason, generation);
    set_condition(
        &mut st.conditions,
        crate::devices::DEVICES_ASSIGNED,
        condition_status::FALSE,
        reason,
        message,
        generation,
    );
    patch_status(api, &name, &st, field_manager).await?;
    Ok(DeviceStep::Stop(action))
}

/// Write `status.devices` with `resource_version` as a precondition, under
/// the devices field manager. `false` on a conflict: the machine changed
/// since it was listed, and the pass starts over.
async fn write_reservation(
    api: &Api<CloudHypervisorMachine>,
    name: &str,
    resource_version: Option<String>,
    devices: &[ChDeviceStatus],
    field_manager: &str,
) -> Result<bool> {
    let patch = json!({
        "metadata": { "resourceVersion": resource_version },
        "status": { "devices": devices },
    });
    let params = PatchParams {
        field_manager: Some(format!("{field_manager}{DEVICES_MANAGER_SUFFIX}")),
        ..PatchParams::default()
    };
    match api.patch_status(name, &params, &Patch::Merge(&patch)).await {
        Ok(_) => Ok(true),
        Err(kube::Error::Api(e)) if e.code == HTTP_CONFLICT => Ok(false),
        Err(e) => Err(e.into()),
    }
}

async fn finalize(
    api: &Api<CloudHypervisorMachine>,
    machine: &CloudHypervisorMachine,
    ctx: &Context,
    uid: &str,
) -> Result<Action> {
    // A move streaming into or out of this machine's files stops before they are removed.
    ctx.moves.forget(uid);
    // No guest uid recorded means nothing was ever created on the host.
    if let Some(host_uid) = machine.status.as_ref().and_then(|s| s.host_uid) {
        match plan_machine(
            uid,
            &machine.name_any(),
            &ctx.config.provider.name,
            &machine.spec,
            &ctx.config,
            host_uid,
        ) {
            Ok(plan) => {
                info!(machine = %machine.name_any(), "tearing down on the host");
                teardown(ctx.host.as_ref(), &plan).await?;
            }
            // An unplannable spec never got past planning, so the only
            // thing that can exist is a unit started before the spec went
            // bad; its name depends only on the recorded guest uid.
            Err(e) => {
                warn!(error = %e, "spec no longer plans; stopping the unit by name only");
                ctx.host
                    .stop_unit(&crate::plan::instance_unit(
                        crate::plan::VMM_TEMPLATE,
                        &host_uid.to_string(),
                    ))
                    .await?;
            }
        }
    }
    remove_finalizer(api, machine, MACHINE_FINALIZER)
        .await
        .map_err(|e| Error::Io(std::io::Error::other(e.to_string())))?;
    // Nothing is left on the host for it, so its uid is free again.
    ctx.uids.release(uid);
    // Its device is back with root: wake anything waiting for one.
    if !machine.spec.devices.is_empty() {
        wake_device_waiters(ctx);
    }
    Ok(Action::await_change())
}

/// Whether a machine without a running guest must wait on the host CA hold
/// (ADR-0146 Decision 4): everything that is not already `Ready=True`. A
/// guest that is up is left alone; the hold stops guests being *created*.
#[must_use]
pub fn holds_new_guest(previous: Option<&CloudHypervisorMachineStatus>) -> bool {
    !previous.is_some_and(|s| {
        s.conditions
            .iter()
            .any(|c| c.type_ == "Ready" && c.status == "True")
    })
}

/// The status a machine reports while the host CA hold is in force:
/// `Ready=False` with the hold's reason, nothing provisioned and no
/// attestation subject published.
#[must_use]
pub fn host_ca_held_status(
    previous: Option<&CloudHypervisorMachineStatus>,
    hold: &HostCaHold,
    generation: i64,
) -> CloudHypervisorMachineStatus {
    let mut st = failure_status(previous, &hold.message(), hold.reason(), generation);
    st.attestation_subject = None;
    st
}

/// Held, and banlieue-controller has reported on the machine.
const HELD_MESSAGE: &str =
    "waiting for the Cluster API Machine's bootstrap data; see the BootstrapDataReady condition";

/// Held, and banlieue-controller has never reported on the machine.
const HELD_UNSERVED_MESSAGE: &str = "waiting for the Cluster API Machine's bootstrap data; \
     banlieue-controller has not reported BootstrapDataReady on this machine: check that it \
     is running, that its namespace selector serves this namespace, and that Cluster API \
     serves v1beta2 Machines";

/// The status a held machine reports: not provisioned, `Ready=False` with
/// `WaitingForBootstrapData`. With no `BootstrapDataReady` at all, the
/// controller has never looked at the machine, and the message names what
/// to check.
#[must_use]
pub fn held_status(
    previous: Option<&CloudHypervisorMachineStatus>,
    generation: i64,
) -> CloudHypervisorMachineStatus {
    let reported =
        previous.is_some_and(|s| s.conditions.iter().any(|c| c.type_ == BOOTSTRAP_DATA_READY));
    let message = if reported {
        HELD_MESSAGE
    } else {
        HELD_UNSERVED_MESSAGE
    };
    failure_status(
        previous,
        message,
        bootstrap_reasons::WAITING_FOR_BOOTSTRAP_DATA,
        generation,
    )
}

/// The server-side apply body for this provider's status. The controller's
/// `BootstrapDataReady` condition is dropped: the provider applies its whole
/// status from a snapshot, and must neither own that entry nor overwrite it
/// with a stale copy (ADR-0129 Decision 6).
#[must_use]
pub fn status_patch(status: &CloudHypervisorMachineStatus) -> Value {
    let mut status = status.clone();
    retain_provider_conditions(&mut status.conditions);
    // Written only by `write_reservation`, under its own manager: a status
    // built from a stale snapshot must never drop a reservation.
    status.devices.clear();
    json!({
        "apiVersion": CloudHypervisorMachine::api_version(&()),
        "kind": CloudHypervisorMachine::kind(&()),
        "status": status,
    })
}

async fn patch_status(
    api: &Api<CloudHypervisorMachine>,
    name: &str,
    status: &CloudHypervisorMachineStatus,
    field_manager: &str,
) -> Result<()> {
    // Scoped per ADR-0087. A CloudHypervisorMachine is reconciled by the
    // one host that owns it, so force remains correct. The status applied is
    // the one `status_patch` builds, without the controller's condition.
    let owned = &status_patch(status)["status"];
    apply_status(api, name, field_manager, owned, true).await?;
    Ok(())
}

/// CAPI puts `providerID` on spec and the provider sets it. Applied as its
/// own field under the provider's field manager, so it never contends with
/// the controller's ownership of the rest of spec.
async fn patch_provider_id(
    api: &Api<CloudHypervisorMachine>,
    name: &str,
    id: &str,
    field_manager: &str,
) -> Result<()> {
    apply_provider_id(api, name, field_manager, id).await?;
    Ok(())
}

#[cfg(test)]
#[path = "reconciler_tests.rs"]
mod reconciler_tests;
