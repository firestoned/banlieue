// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Converging one `CloudHypervisorMachine`, and tearing it down.
//!
//! [`converge`] advances a machine by at most one step per call and returns
//! what it observed; the reconciler calls it again. Steps, in order:
//!
//! 1. host files: directories, OS disk (cloned and grown, or empty for
//!    `Deferred`), the machine's own copy of its installer while it is
//!    attached (deleted once ejected), NoCloud seed;
//! 2. taps, owned by the guest's uid and joined to their bridges;
//!    with a vTPM (ADR-0065): manufacture it once in its own unit, hand the
//!    state to the guest, and start its swtpm before the VMM;
//!    with a PCI device (ADR-0136): root's grant of its IOMMU group to the
//!    guest's uid, re-run before every VMM start;
//! 3. the VMM's unit (an instance of `banlieue-ch@.service`); a failed one
//!    is cleared and restarted;
//! 4. wait for the API socket;
//! 5. version gate (ADR-0061 Decision 5);
//! 6. the listener for the guest's vsock report (ADR-0065 Decision 5) and
//!    its attestation signer, beside the vsock socket the VM has (an older
//!    VM's is in the run directory itself), then `vm.create` and `vm.boot`,
//!    each only when the VM needs it;
//! 7. addresses from the neighbour table;
//! 8. once the installed system reports, hot-unplug the installer
//!    (ADR-0065 Decision 4).
//!
//! Every step is idempotent and re-checks the host rather than trusting the
//! previous pass (ADR-0063 Decision 2). Power-off is graceful: power button,
//! then stop the unit once the guest has shut down.

use crate::error::{Error, Result};
use crate::host::HostOps;
use crate::plan::{
    DISK_ID_INSTALL, MachinePlan, grant_unit, swtpm_setup_unit, swtpm_unit, vmm_unit,
};
use crate::systemd::UnitState;
use banlieue_api::common::{
    InitializationStatus, MachineAddress, MachineAddressType, PowerState, condition_types,
};
use banlieue_api::infrastructure::{ChAddressSource, CloudHypervisorMachineStatus};
use banlieue_cloud_hypervisor::{VmState, check_version};
use banlieue_provider_sdk::cloudinit::build_seed_iso;
use banlieue_provider_sdk::sealing::{
    REASON_FIRST_BOOT_SEALING_TIMEOUT, REASON_FIRST_BOOT_SEALING_UNVERIFIED, SealingGate,
    sealing_gate, sticky_sealed_partitions,
};
use banlieue_provider_sdk::status::{condition_status, set_condition};
use std::net::Ipv4Addr;
use tracing::{info, warn};

/// `Ready=False` reason for a machine whose vTPM state is gone
/// ([`Error::TpmStateLost`]; ADR-0065 amendment 2026-11-25).
pub const REASON_TPM_STATE_LOST: &str = "TpmStateLost";

/// Where a machine is after one converge pass.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub enum Phase {
    /// The vTPM is being manufactured, or its swtpm is starting.
    StartingTpm,
    /// Root's grant of the machine's PCI device is running (ADR-0136).
    GrantingDevice,
    /// The VMM unit was just (re)started; its API is not up yet.
    StartingVmm,
    /// The VM is created and booted.
    Running,
    /// The power button was pressed; waiting for the guest to shut down.
    Stopping,
    /// The VMM is not running, as desired.
    #[default]
    Stopped,
}

/// What one converge pass observed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Observed {
    /// Where the machine is.
    pub phase: Phase,
    /// Guest IPv4 addresses seen so far.
    pub addresses: Vec<Ipv4Addr>,
    /// Root's grant of the machine's devices is held (ADR-0136).
    pub devices_granted: bool,
    /// The vTPM's EK certificates, as the host minted them (PEM).
    pub ek_certificates: Vec<String>,
    /// The guest reported `phase=installed` over vsock.
    pub guest_installed: bool,
    /// For a plan with an installer: whether it is now detached. `None`
    /// when the plan has none (never had one, or already detached).
    pub install_media_detached: Option<bool>,
    /// Partitions the guest reported sealed (ADR-0112). Read only for a
    /// first-boot sealing machine; empty otherwise.
    pub sealed: Vec<String>,
    /// When the pass observed this, for the sealing deadline (ADR-0088
    /// Decision 5). The epoch when unset, which never times anything out.
    pub now: k8s_openapi::jiff::Timestamp,
    /// The version the guest's VMM reported this pass (ADR-0127 Decision 3).
    pub vmm_version: Option<String>,
}

/// Advance the machine one step toward `desired`.
///
/// `hostname` is the guest's `local-hostname` in its seed; `user_data` the
/// already-resolved payload (ADR-0025, ADR-0038). The seed is written when
/// the plan has one: user-data, a static NIC's `network-config` (ADR-0114),
/// or both.
///
/// # Errors
/// An [`Error`] from the first step that failed. Nothing is retried here;
/// the reconciler's backoff does that.
pub async fn converge(
    host: &dyn HostOps,
    plan: &MachinePlan,
    hostname: &str,
    user_data: Option<&str>,
    desired: &PowerState,
) -> Result<Observed> {
    if *desired == PowerState::PoweredOff {
        return power_off(host, plan).await;
    }

    host.prepare_dirs(plan).await?;
    host.ensure_os_disk(plan).await?;
    host.ensure_install_media(plan).await?;
    if plan.needs_seed() {
        let iso = build_seed_iso(
            hostname,
            &plan.uid,
            user_data,
            plan.network_config.as_deref(),
        )
        .map_err(|e| Error::Io(std::io::Error::other(e.to_string())))?;
        host.write_seed(plan, iso).await?;
    }
    host.ensure_taps(plan).await?;
    // Before the VMM, like the report listener: the ARP a guest sends while
    // it takes its DHCP lease names its address (ADR-0179).
    host.ensure_address_watch(plan).await;
    if plan.tpm.is_some() && !ensure_tpm(host, plan).await? {
        return Ok(observed(Phase::StartingTpm, vec![]));
    }
    if plan.grant.is_some() && !ensure_grant(host, plan).await? {
        return Ok(observed(Phase::GrantingDevice, vec![]));
    }
    // From here the grant holds: every later phase says so (review nit 8).
    let granted = |phase: Phase| Observed {
        devices_granted: plan.grant.is_some(),
        ..observed(phase, vec![])
    };
    match host.unit_state(&plan.unit).await? {
        Some(state) if state.is_running() => {}
        // Report before restarting: a VMM that cannot even start (bad user,
        // bad sandbox) must show up in status, not loop silently. The
        // reconciler's error backoff paces the retry.
        Some(UnitState::Failed) => {
            let why = host
                .unit_failure(&plan.unit)
                .await?
                .unwrap_or_else(|| "failed, reason unknown".to_string());
            warn!(unit = %plan.unit, %why, "VMM unit failed");
            host.stop_unit(&plan.unit).await?;
            return Err(Error::VmmExited(why));
        }
        other => {
            if other.is_some() {
                info!(unit = %plan.unit, state = ?other, "VMM unit is not running; restarting it");
                host.stop_unit(&plan.unit).await?;
            }
            info!(unit = %plan.unit, "starting VMM unit");
            host.start_unit(&vmm_unit(plan)).await?;
            return Ok(granted(Phase::StartingVmm));
        }
    }
    if !host.api_socket_ready(plan).await? {
        return Ok(granted(Phase::StartingVmm));
    }

    let ping = host.vmm_ping(plan).await?;
    check_version(&ping)?;
    let info = host.vm_info(plan).await?;
    // The listeners go beside the vsock socket the VM has: a VM an earlier
    // provider created keeps its socket in the run directory until it is
    // next created. Before the VM: a report sent on the guest's first boot
    // is not lost, and its helper may ask the signer (ADR-0146, a no-op
    // unless the host opted in) as soon as it boots.
    let live = plan.following_live_vsock(
        info.as_ref()
            .and_then(|i| i.config.vsock.as_ref())
            .map(|v| v.socket.as_path()),
    );
    host.ensure_report_listener(&live).await?;
    host.ensure_attestation_signer(&live).await?;
    match info.map(|i| i.state) {
        None => {
            info!(unit = %plan.unit, "creating VM");
            host.remove_stale_vsock_socket(plan).await?;
            host.vm_create(plan).await?;
            host.vm_boot(plan).await?;
        }
        Some(VmState::Created | VmState::Shutdown) => {
            info!(unit = %plan.unit, "booting VM");
            host.remove_stale_vsock_socket(&live).await?;
            host.vm_boot(&live).await?;
        }
        Some(_) => {}
    }

    let mut o = observed(Phase::Running, host.guest_addresses(plan).await?);
    o.devices_granted = plan.grant.is_some();
    o.ek_certificates = host.ek_certificates(plan).await?;
    o.guest_installed = host.guest_reported_installed(plan).await;
    if plan.first_boot_sealing.is_some() {
        o.sealed = host.guest_reported_sealed(plan).await;
    }
    o.now = k8s_openapi::jiff::Timestamp::now();
    o.vmm_version = Some(ping.version);
    if plan.has_install_media() {
        // The live half of the eject (ADR-0065 Decision 4): gone from the
        // running VMM, so a guest-initiated reboot cannot bring it back.
        // The reconciler then plans every later start without it.
        if o.guest_installed {
            info!(unit = %plan.unit, "installed system reported; ejecting the installer");
            host.vm_remove_device(plan, DISK_ID_INSTALL).await?;
        }
        o.install_media_detached = Some(o.guest_installed);
    }
    Ok(o)
}

/// Lay out a move's destination (ADR-0127 Decisions 6 and 7): everything a start lays out,
/// but an empty disk for the move to fill instead of a clone of the image, and an empty VMM
/// (its unit, no VM) for `receive-migration`. One step per call; `true` once the VMM answers
/// with no VM. A guest with a vTPM moves from Stage 2, so a plan with one is refused.
///
/// # Errors
/// A host failure; a VMM that already holds a VM; a plan with a vTPM.
pub async fn prepare_move_in(
    host: &dyn HostOps,
    plan: &MachinePlan,
    hostname: &str,
    user_data: Option<&str>,
) -> Result<bool> {
    if plan.tpm.is_some() {
        return Err(Error::Io(std::io::Error::other(
            "a guest with a vTPM cannot move yet (ADR-0127 Stage 2)",
        )));
    }
    host.prepare_dirs(plan).await?;
    match host.unit_state(&plan.unit).await? {
        Some(state) if state.is_running() => {}
        Some(UnitState::Failed) => {
            let why = host
                .unit_failure(&plan.unit)
                .await?
                .unwrap_or_else(|| "failed, reason unknown".to_string());
            host.stop_unit(&plan.unit).await?;
            return Err(Error::VmmExited(why));
        }
        other => {
            if other.is_some() {
                host.stop_unit(&plan.unit).await?;
            }
            // The disk and the rest once, before the VMM: it opens nothing until it receives.
            host.empty_disk_for_move(plan).await?;
            host.ensure_install_media(plan).await?;
            if plan.needs_seed() {
                let iso = build_seed_iso(
                    hostname,
                    &plan.uid,
                    user_data,
                    plan.network_config.as_deref(),
                )
                .map_err(|e| Error::Io(std::io::Error::other(e.to_string())))?;
                host.write_seed(plan, iso).await?;
            }
            host.ensure_taps(plan).await?;
            host.ensure_address_watch(plan).await;
            host.ensure_report_listener(plan).await?;
            host.ensure_attestation_signer(plan).await?;
            info!(unit = %plan.unit, "starting an empty VMM to receive a moved guest");
            host.start_unit(&vmm_unit(plan)).await?;
            return Ok(false);
        }
    }
    if !host.api_socket_ready(plan).await? {
        return Ok(false);
    }
    check_version(&host.vmm_ping(plan).await?)?;
    if host.vm_info(plan).await?.is_some() {
        return Err(Error::Io(std::io::Error::other(
            "the VMM already holds a VM; a move's destination receives into an empty one",
        )));
    }
    Ok(true)
}

/// Bring the vTPM up, one step per call; `true` once swtpm is serving.
///
/// Manufacture runs once, in its own unit as the provider's user
/// ([`swtpm_setup_unit`]); whether it ran is the host-minted EK files, not
/// the guest-owned state, so a guest cannot get a second TPM manufactured
/// by deleting its own. A failed unit is reported, as the VMM's is.
///
/// swtpm runs as the guest's vTPM uid (ADR-0195), so a host config without
/// a vTPM range refuses the vTPM outright. A swtpm started before ADR-0195
/// (the old socket, in the run directory) is kept while its VMM runs, and
/// otherwise stopped, re-adopted and restarted as the vTPM uid.
async fn ensure_tpm(host: &dyn HostOps, plan: &MachinePlan) -> Result<bool> {
    let Some(t) = &plan.tpm else {
        return Ok(true);
    };
    if t.uid.is_none() {
        return Err(Error::Plan(crate::plan::PlanError::Unsupported(
            crate::hostfs::NO_TPM_UID.into(),
        )));
    }
    host.prepare_tpm(plan).await?;
    // Before anything is adopted, re-manufactured or started: a TPM whose
    // state is gone is lost, not retried (ADR-0065 amendment 2026-11-25).
    check_tpm_state(host, plan, false).await?;
    if !host.tpm_manufactured(plan).await {
        match host.unit_state(&t.setup_unit).await? {
            // Kept failed, not cleared: manufacture fails for host reasons
            // (permissions, the CA), and clearing it would retry every few
            // seconds, each retry overwriting the reported failure.
            Some(UnitState::Failed) => {
                let why = host
                    .unit_failure(&t.setup_unit)
                    .await?
                    .unwrap_or_else(|| "failed, reason unknown".to_string());
                return Err(Error::VmmExited(format!(
                    "{}: {why}; fix the host, then `systemctl reset-failed {}` to retry",
                    t.setup_unit, t.setup_unit
                )));
            }
            Some(_) => {}
            None => {
                let unit = swtpm_setup_unit(plan).ok_or_else(|| {
                    Error::Plan(crate::plan::PlanError::Unsupported(
                        "vTPM: no [tpm] on this host".into(),
                    ))
                })?;
                info!(unit = %t.setup_unit, vmid = %t.vmid, "manufacturing the vTPM");
                host.reset_tpm_state(plan).await?;
                host.start_unit(&unit).await?;
            }
        }
        return Ok(false);
    }
    // The EK files are written before `swtpm_setup` saves the final state
    // and exits. Adopting in that window hands the guest a state file that
    // setup then replaces as the provider's user, unreadable by the guest's
    // swtpm (found live, roadmap 17 phase G).
    if host
        .unit_state(&t.setup_unit)
        .await?
        .is_some_and(|s| s.is_running())
    {
        return Ok(false);
    }
    let swtpm = host.unit_state(&t.unit).await?;
    let running = swtpm.as_ref().is_some_and(UnitState::is_running);
    let ready = running && host.tpm_socket_ready(plan).await;
    if running && !ready {
        if !host.tpm_legacy_socket_present(plan).await {
            return Ok(false);
        }
        if host
            .unit_state(&plan.unit)
            .await?
            .is_some_and(|s| s.is_running())
        {
            return Ok(true);
        }
        info!(unit = %t.unit, "a vTPM from before ADR-0195 with its VMM down: restarting it as its own uid");
    }
    match swtpm {
        Some(_) if ready => Ok(true),
        Some(UnitState::Failed) => Err(report_failed(host, &t.unit).await?),
        other => {
            if other.is_some() {
                host.stop_unit(&t.unit).await?;
            }
            host.adopt_tpm_state(plan).await?;
            let unit = swtpm_unit(plan).ok_or_else(|| {
                Error::Plan(crate::plan::PlanError::Unsupported(
                    "vTPM: no [tpm] on this host".into(),
                ))
            })?;
            info!(unit = %t.unit, "starting swtpm");
            host.start_unit(&unit).await?;
            Ok(false)
        }
    }
}

/// Root's grant of the machine's device group, one step per call; `true`
/// once it is held (ADR-0136 Decision 5).
///
/// The request is written, as data root reads, before every start of the
/// grant, so a restart re-grants the reserved address. A failed grant is
/// cleared and reported: the next pass writes the request and starts it
/// again.
async fn ensure_grant(host: &dyn HostOps, plan: &MachinePlan) -> Result<bool> {
    let Some(g) = &plan.grant else {
        return Ok(true);
    };
    let Some(address) = &g.address else {
        return Err(Error::Plan(crate::plan::PlanError::Unsupported(
            "a device is not reserved for this machine yet".into(),
        )));
    };
    match host.unit_state(&g.unit).await? {
        Some(UnitState::Active) => {
            // An active unit is not proof the node is held: a rebind, a PCI
            // rescan or a udev event recreates it root's while the unit stays
            // up (review #4). The node's owner is.
            let holds = match g.group {
                Some(group) => host.group_owners().await?.get(&group) == Some(&plan.host_uid),
                None => false,
            };
            if holds {
                return Ok(true);
            }
            warn!(unit = %g.unit, %address, "the grant is up but the group node is not this guest's; granting again");
            host.stop_unit(&g.unit).await?;
            start_grant(host, plan, address).await
        }
        Some(UnitState::Failed) => {
            let why = host
                .unit_failure(&g.unit)
                .await?
                .unwrap_or_else(|| "failed, reason unknown".to_string());
            warn!(unit = %g.unit, %why, "VFIO grant failed");
            host.stop_unit(&g.unit).await?;
            Err(Error::GrantFailed(why))
        }
        Some(UnitState::Activating) => Ok(false),
        other => {
            if other.is_some() {
                host.stop_unit(&g.unit).await?;
            }
            start_grant(host, plan, address).await
        }
    }
}

/// Write the request for `address` and start root's grant; `false`: the
/// next pass sees how it went.
async fn start_grant(host: &dyn HostOps, plan: &MachinePlan, address: &str) -> Result<bool> {
    let unit = grant_unit(plan).ok_or_else(|| {
        Error::Plan(crate::plan::PlanError::Unsupported(
            "no grant planned".into(),
        ))
    })?;
    if let Some(g) = &plan.grant {
        host.write_grant_request(&g.request, &crate::vfio::request_body(address))
            .await?;
    }
    info!(unit = %unit.name, %address, "granting the device's IOMMU group");
    host.start_unit(&unit).await?;
    Ok(false)
}

/// Release the machine's device group (ADR-0136 Decision 8): stop root's
/// grant, whose stop returns every declared node the uid holds to root, and
/// verify none is left. A release that did not take is set up to run again
/// (the grant is started, a no-op on a node it holds, so the next stop runs
/// the release once more) and reported, keeping the finalizer.
async fn release_grant(host: &dyn HostOps, plan: &MachinePlan) -> Result<()> {
    let Some(g) = &plan.grant else {
        return Ok(());
    };
    host.stop_unit(&g.unit).await?;
    // Every group node, declared or not: a device removed from the config
    // while the guest held it is still this uid's to give back (review #2).
    let still = host
        .group_owners()
        .await?
        .values()
        .any(|owner| *owner == plan.host_uid);
    if !still {
        host.remove_grant_request(&g.request).await?;
        return Ok(());
    }
    if let Some(unit) = grant_unit(plan) {
        host.start_unit(&unit).await?;
    }
    Err(Error::GrantFailed(format!(
        "guest uid {} still holds a device group after {} stopped; retrying the release",
        plan.host_uid, g.unit
    )))
}

/// Whether the machine's vTPM still has its state (ADR-0065 amendment
/// 2026-11-25).
///
/// A TPM is manufactured when `ek_recorded` (status holds its EK
/// certificate) or the host holds its EK files. Its state directory gone
/// after that means its identity is lost for good: the endorsement key
/// lived only there. Nothing here, and nothing in [`converge`], ever
/// manufactures a fresh TPM in its place, which would change the attested
/// identity under the same machine. A machine without a vTPM, or one not
/// manufactured yet, passes.
///
/// # Errors
/// [`Error::TpmStateLost`], naming the missing directory.
pub async fn check_tpm_state(
    host: &dyn HostOps,
    plan: &MachinePlan,
    ek_recorded: bool,
) -> Result<()> {
    let Some(t) = &plan.tpm else {
        return Ok(());
    };
    if !host.tpm_state_missing(plan).await {
        return Ok(());
    }
    if ek_recorded || host.tpm_manufactured(plan).await {
        return Err(Error::TpmStateLost(t.state_dir.clone()));
    }
    Ok(())
}

/// Read why `unit` failed, clear it so the next pass can retry, and return
/// the error to report.
async fn report_failed(host: &dyn HostOps, unit: &str) -> Result<Error> {
    let why = host
        .unit_failure(unit)
        .await?
        .unwrap_or_else(|| "failed, reason unknown".to_string());
    warn!(%unit, %why, "unit failed");
    host.stop_unit(unit).await?;
    Ok(Error::VmmExited(format!("{unit}: {why}")))
}

async fn power_off(host: &dyn HostOps, plan: &MachinePlan) -> Result<Observed> {
    let running = host
        .unit_state(&plan.unit)
        .await?
        .is_some_and(|s| s.is_running());
    if !running {
        host.stop_unit(&plan.unit).await?;
        stop_tpm(host, plan).await?;
        host.stop_report_listener(plan).await;
        host.stop_address_watch(plan).await;
        host.stop_attestation_signer(plan).await;
        return Ok(observed(Phase::Stopped, vec![]));
    }
    // A socket that cannot be trusted does not stop a power-off: the unit
    // stop below still ends the guest.
    let vm = if host.api_socket_ready(plan).await.unwrap_or(false) {
        host.vm_info(plan).await?.map(|i| i.state)
    } else {
        None
    };
    if vm == Some(VmState::Running) {
        info!(unit = %plan.unit, "pressing the power button");
        host.vm_power_button(plan).await?;
        return Ok(observed(Phase::Stopping, vec![]));
    }
    info!(unit = %plan.unit, "guest is down; stopping VMM unit");
    host.stop_unit(&plan.unit).await?;
    stop_tpm(host, plan).await?;
    host.stop_report_listener(plan).await;
    host.stop_address_watch(plan).await;
    host.stop_attestation_signer(plan).await;
    Ok(observed(Phase::Stopped, vec![]))
}

/// Stop the vTPM's units, after the VMM that uses them.
async fn stop_tpm(host: &dyn HostOps, plan: &MachinePlan) -> Result<()> {
    if let Some(t) = &plan.tpm {
        host.stop_unit(&t.unit).await?;
        host.stop_unit(&t.setup_unit).await?;
    }
    Ok(())
}

/// Remove everything the machine has on the host: unit first, so no file is
/// pulled out from under a running VMM, then its device group (returned to
/// root, ADR-0136), then taps, then files. Each is verified; absent is
/// success.
///
/// # Errors
/// The first step that failed, including one that reported success but left
/// something behind.
pub async fn teardown(host: &dyn HostOps, plan: &MachinePlan) -> Result<()> {
    host.stop_unit(&plan.unit).await?;
    stop_tpm(host, plan).await?;
    // After the VMM: the group is never taken from a running guest.
    release_grant(host, plan).await?;
    host.stop_report_listener(plan).await;
    host.stop_address_watch(plan).await;
    host.stop_attestation_signer(plan).await;
    if host.unit_state(&plan.unit).await?.is_some() {
        return Err(Error::Systemd(format!(
            "{} is still loaded after stop",
            plan.unit
        )));
    }
    host.remove_taps(plan).await?;
    host.remove_files(plan).await?;
    if host.files_exist(plan).await {
        return Err(Error::Io(std::io::Error::other(format!(
            "{} still has files after removal",
            plan.uid
        ))));
    }
    Ok(())
}

fn observed(phase: Phase, addresses: Vec<Ipv4Addr>) -> Observed {
    Observed {
        phase,
        addresses,
        ..Observed::default()
    }
}

/// The status for a pass that observed `o`.
#[must_use]
pub fn build_status(
    previous: Option<&CloudHypervisorMachineStatus>,
    o: &Observed,
    plan: &MachinePlan,
    failure_domain: &str,
    generation: i64,
) -> CloudHypervisorMachineStatus {
    let mut st = previous.cloned().unwrap_or_default();
    let running = o.phase == Phase::Running;
    st.initialization = InitializationStatus {
        provisioned: Some(running),
    };
    st.host_uid = Some(plan.host_uid);
    st.failure_domain = Some(failure_domain.to_string());
    st.observed_power_state = Some(match o.phase {
        Phase::Running | Phase::Stopping => PowerState::PoweredOn,
        Phase::StartingTpm | Phase::GrantingDevice | Phase::StartingVmm | Phase::Stopped => {
            PowerState::PoweredOff
        }
    });
    st.tpm_attached = Some(plan.tpm.is_some());
    // ADR-0146: published only for a host that opted in, withdrawn when it
    // no longer does. The subject is the machine's UID, the CN of every
    // certificate this host signs for it.
    st.attestation_subject = plan
        .attestation_socket
        .is_some()
        .then(|| crate::attestation::signer_subject(plan).to_string());
    if !o.ek_certificates.is_empty() {
        st.tpm_endorsement_certificates = o.ek_certificates.clone();
    }
    if !o.addresses.is_empty() {
        st.addresses = o
            .addresses
            .iter()
            .map(|ip| MachineAddress {
                address_type: MachineAddressType::InternalIP,
                address: ip.to_string(),
            })
            .collect();
        st.address_source = Some(ChAddressSource::Neighbour);
    } else if !running {
        // A guest that is not running has no address. One that is running
        // keeps what a previous pass saw: neighbour entries expire.
        st.addresses.clear();
        st.address_source = None;
    } else if st.address_source != Some(ChAddressSource::Neighbour)
        && !plan.declared_addresses.is_empty()
    {
        // Running, and never observed: report what the static NICs declare,
        // labelled as such (ADR-0114, amendment 2026-11-06). A later
        // neighbour observation replaces it.
        st.addresses = plan.declared_addresses.clone();
        st.address_source = Some(ChAddressSource::Static);
    }
    // The guest's own VMM, not the host's (ADR-0127 Decision 3): set when this pass reached
    // it, dropped once no VMM runs, kept otherwise.
    if o.vmm_version.is_some() {
        st.vmm_version.clone_from(&o.vmm_version);
    } else if o.phase == Phase::Stopped {
        st.vmm_version = None;
    }
    st.observed_generation = Some(generation);

    let (status, reason, message) = match o.phase {
        Phase::Running => (
            condition_status::TRUE,
            "GuestRunning",
            "VM is created and booted",
        ),
        Phase::StartingTpm => (
            condition_status::FALSE,
            "StartingTpm",
            "manufacturing the vTPM or starting its swtpm",
        ),
        Phase::GrantingDevice => (
            condition_status::FALSE,
            "GrantingDevice",
            "root is granting the guest its PCI device's IOMMU group",
        ),
        Phase::StartingVmm => (
            condition_status::FALSE,
            "StartingVmm",
            "VMM unit started; waiting for its API",
        ),
        Phase::Stopping => (
            condition_status::FALSE,
            "Stopping",
            "power button pressed; waiting for the guest to shut down",
        ),
        Phase::Stopped => (
            condition_status::FALSE,
            "Stopped",
            "VMM is not running, as desired",
        ),
    };
    set_condition(
        &mut st.conditions,
        condition_types::READY,
        status,
        reason,
        message.to_string(),
        generation,
    );
    // ADR-0136 Decision 4: True only once root's grant holds. A machine that
    // is powered off keeps its reservation and its condition.
    if plan.grant.is_some() && o.phase != Phase::Stopped {
        let (status, reason, message) = if o.devices_granted {
            (
                condition_status::TRUE,
                crate::devices::REASON_DEVICE_GRANTED,
                "the guest holds its PCI device's IOMMU group",
            )
        } else {
            (
                condition_status::FALSE,
                crate::devices::REASON_GRANT_PENDING,
                "the device is reserved; root's grant has not completed yet",
            )
        };
        set_condition(
            &mut st.conditions,
            crate::devices::DEVICES_ASSIGNED,
            status,
            reason,
            message.to_string(),
            generation,
        );
    }

    // ADR-0043/0044/0045 on this backend (ADR-0065 Decisions 4–5). Sticky:
    // the report is re-sent every boot, but a stopped guest has not become
    // uninstalled, and an ejected installer does not come back.
    if o.guest_installed || st.guest_installed == Some(true) {
        st.guest_installed = Some(true);
    } else if running {
        st.guest_installed = Some(false);
    }
    // ADR-0112: sticky like the rest, and only for a machine that seals.
    if plan.first_boot_sealing.is_some() {
        st.sealed_partitions = sticky_sealed_partitions(&st.sealed_partitions, &o.sealed);
    }
    st.install_media_detached = if plan.empty_os_disk {
        match (st.install_media_detached, o.install_media_detached) {
            (Some(true), _) => Some(true),
            (_, Some(d)) => Some(d),
            (previous, None) => previous,
        }
    } else {
        None
    };
    // Published only where it can be evaluated: a Deferred install, which
    // is expected to report, or any guest that has. An Immediate image with
    // no sender leaves it absent, so a pool reports the signal absent
    // rather than waiting forever (ADR-0046 Decision 3). A first-boot
    // sealing machine also publishes it past the deadline: a clone that
    // cannot seal halts in its initramfs and never reports (ADR-0112).
    let installed = st.guest_installed == Some(true);
    let gate = plan
        .first_boot_sealing
        .as_ref()
        .map(|required| sealing_gate(required, &st.sealed_partitions, &st.conditions, o.now));
    let timed_out = matches!(gate, Some(SealingGate::TimedOut { .. }));
    if plan.empty_os_disk || installed || timed_out {
        let (status, reason, message) = if let Some(SealingGate::TimedOut { missing }) = &gate {
            (
                condition_status::FALSE,
                REASON_FIRST_BOOT_SEALING_TIMEOUT,
                format!(
                    "no complete first-boot sealing report within the deadline; missing: {} \
                     (a clone that cannot seal halts in its initramfs: check the serial log)",
                    missing.join(", ")
                ),
            )
        } else if let (true, Some(SealingGate::Pending { missing })) = (installed, &gate) {
            (
                condition_status::FALSE,
                REASON_FIRST_BOOT_SEALING_UNVERIFIED,
                format!(
                    "the installed guest reported, but not {} sealed on vsock port {} \
                     (ADR-0112)",
                    missing.join(", "),
                    crate::report::REPORT_PORT
                ),
            )
        } else if !installed {
            (
                condition_status::FALSE,
                "GuestNotAnnounced",
                format!(
                    "waiting for the installed system's phase=installed on vsock port {}",
                    crate::report::REPORT_PORT
                ),
            )
        } else if st.install_media_detached == Some(false) {
            (
                condition_status::FALSE,
                "InstallMediaAttached",
                "the installed guest reported, but its installer is still attached (ADR-0044)"
                    .to_string(),
            )
        } else if plan.tpm.is_some() && st.tpm_endorsement_certificates.is_empty() {
            (
                condition_status::FALSE,
                "TpmEndorsementPending",
                "the installed guest reported, but its EK certificate is not published yet \
                 (ADR-0045)"
                    .to_string(),
            )
        } else {
            (
                condition_status::TRUE,
                "GuestAnnounced",
                "the installed guest reported".to_string(),
            )
        };
        set_condition(
            &mut st.conditions,
            condition_types::GUEST_READY,
            status,
            reason,
            message,
            generation,
        );
    }
    st
}

/// The status for a pass that failed with `detail`.
#[must_use]
pub fn failure_status(
    previous: Option<&CloudHypervisorMachineStatus>,
    detail: &str,
    reason: &str,
    generation: i64,
) -> CloudHypervisorMachineStatus {
    let mut st = previous.cloned().unwrap_or_default();
    st.initialization = InitializationStatus {
        provisioned: Some(false),
    };
    st.observed_generation = Some(generation);
    set_condition(
        &mut st.conditions,
        condition_types::READY,
        condition_status::FALSE,
        reason,
        detail.to_string(),
        generation,
    );
    st
}

/// The status for a machine whose vTPM state is lost (`detail` is the
/// [`Error::TpmStateLost`] message): `Ready=False` with
/// [`REASON_TPM_STATE_LOST`], not provisioned, and no TPM attached.
///
/// `vmm_running` is whether its VMM unit is still up: the provider never
/// starts it again but does not stop one that runs, so the power state and
/// addresses say what is there rather than what an earlier pass saw. The
/// recorded EK certificates stay, as the record of the identity lost.
#[must_use]
pub fn tpm_state_lost_status(
    previous: Option<&CloudHypervisorMachineStatus>,
    detail: &str,
    vmm_running: bool,
    generation: i64,
) -> CloudHypervisorMachineStatus {
    let mut st = failure_status(previous, detail, REASON_TPM_STATE_LOST, generation);
    st.tpm_attached = Some(false);
    if vmm_running {
        st.observed_power_state = Some(PowerState::PoweredOn);
        return st;
    }
    st.observed_power_state = Some(PowerState::PoweredOff);
    st.addresses.clear();
    st.address_source = None;
    st
}

#[cfg(test)]
#[path = "machine_tests.rs"]
mod machine_tests;
