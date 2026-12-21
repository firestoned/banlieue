// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! The seam the machine reconciler is tested through.
//!
//! [`HostOps`] is everything the reconciler does to the host: files, taps,
//! systemd units, and the VMM API. [`RealHost`] implements it over
//! [`hostfs`](crate::hostfs), [`sys`](crate::sys),
//! [`systemd`](crate::systemd) and `banlieue-cloud-hypervisor`.
//! [`FakeHost`](crate::fake::FakeHost) implements it in memory and refuses
//! what the real host refuses, so a unit test cannot pass on behaviour the
//! real system would reject (testing rules, "a fake that is more permissive
//! than the real thing hides bugs").

use crate::error::Result;
use crate::hostfs::{self, DiskOutcome};
use crate::neigh;
use crate::plan::MachinePlan;
use crate::sys;
use crate::systemd::{Bus, Systemd, UnitStart, UnitState};
use async_trait::async_trait;
use banlieue_cloud_hypervisor::{Client, ExpectedSocket, VmInfo, VmmPing};
use std::net::Ipv4Addr;
use std::time::Duration;
use tracing::warn;

/// Timeout for one VMM API call.
const VMM_CALL_TIMEOUT: Duration = Duration::from_secs(10);

/// Everything the machine reconciler does to the host.
#[async_trait]
pub trait HostOps: Send + Sync {
    /// Create the machine and run directories (idempotent).
    async fn prepare_dirs(&self, plan: &MachinePlan) -> Result<()>;
    /// Create and grow the OS disk unless it exists.
    async fn ensure_os_disk(&self, plan: &MachinePlan) -> Result<DiskOutcome>;
    /// Stage the machine's installer copy while it is attached; delete it
    /// once ejected (ADR-0065 Decisions 3 and 4).
    async fn ensure_install_media(&self, plan: &MachinePlan) -> Result<()>;
    /// Write the NoCloud seed unless an identical one exists.
    async fn write_seed(&self, plan: &MachinePlan, iso: Vec<u8>) -> Result<()>;
    /// Remove the machine's files and verify they are gone.
    async fn remove_files(&self, plan: &MachinePlan) -> Result<()>;
    /// Whether any of the machine's files remain.
    async fn files_exist(&self, plan: &MachinePlan) -> bool;
    /// The guest uids this host holds a run directory for under `run_root`,
    /// whether or not a machine still records them.
    async fn uids_in_use(
        &self,
        run_root: &std::path::Path,
        guests: crate::host_config::GuestsSection,
    ) -> Result<std::collections::BTreeSet<u32>>;

    /// The host's declared device classes, checked now (ADR-0136 Decision
    /// 2), with who holds each usable device's group node.
    ///
    /// # Errors
    /// The checks could not run. Callers fail closed: nothing is assigned,
    /// released or handed out on a report that does not exist.
    async fn device_reports(
        &self,
        classes: &std::collections::BTreeMap<String, Vec<String>>,
        guests: crate::host_config::GuestsSection,
    ) -> Result<std::collections::BTreeMap<String, crate::vfio::ClassReport>>;
    /// The owner of every VFIO group node on the host, by group, declared or
    /// not (`vfio::group_nodes`): who holds a group, whatever the config says.
    ///
    /// # Errors
    /// `/dev/vfio` could not be read.
    async fn group_owners(&self) -> Result<std::collections::BTreeMap<u32, u32>>;
    /// Write root's grant request (ADR-0136 Decision 5): `0600` in the
    /// provider's own directory, through a temporary name and a rename.
    async fn write_grant_request(&self, path: &std::path::Path, text: &str) -> Result<()>;
    /// Remove a grant request; absent is success.
    async fn remove_grant_request(&self, path: &std::path::Path) -> Result<()>;

    /// Get the vTPM's directories ready (ADR-0065); a no-op without one.
    async fn prepare_tpm(&self, plan: &MachinePlan) -> Result<()>;
    /// A fresh state directory for manufacture (only just before it).
    async fn reset_tpm_state(&self, plan: &MachinePlan) -> Result<()>;
    /// Whether the machine's TPM was manufactured.
    async fn tpm_manufactured(&self, plan: &MachinePlan) -> bool;
    /// Hand the manufactured TPM state to the guest's vTPM uid (ADR-0195).
    async fn adopt_tpm_state(&self, plan: &MachinePlan) -> Result<()>;
    /// Whether the TPM state directory is definitely gone (`false` without
    /// a vTPM, and on any doubt).
    async fn tpm_state_missing(&self, plan: &MachinePlan) -> bool;
    /// The EK certificates the host minted, as PEM.
    async fn ek_certificates(&self, plan: &MachinePlan) -> Result<Vec<String>>;
    /// Whether swtpm's control socket is up.
    async fn tpm_socket_ready(&self, plan: &MachinePlan) -> bool;
    /// Whether a vTPM from before ADR-0195 listens on the old socket in the
    /// guest's run directory.
    async fn tpm_legacy_socket_present(&self, plan: &MachinePlan) -> bool;

    /// Create every NIC's tap, owned by the guest, joined to its bridge, up.
    async fn ensure_taps(&self, plan: &MachinePlan) -> Result<()>;
    /// Delete every NIC's tap and verify they are gone.
    async fn remove_taps(&self, plan: &MachinePlan) -> Result<()>;

    /// The unit's state, or `None` when it is not loaded.
    async fn unit_state(&self, name: &str) -> Result<Option<UnitState>>;
    /// Why a unit failed (systemd's result and exit status), when it is
    /// loaded and failed; `None` otherwise.
    async fn unit_failure(&self, name: &str) -> Result<Option<String>>;
    /// The budget systemd enforces on all guests together (ADR-0107): the
    /// tighter of `banlieue-guests.slice` and `banlieue.slice`. Unreadable
    /// counts as unbounded.
    async fn guest_slice_budget(&self) -> crate::provider::SliceBudget;
    /// Start an instance of a template unit.
    /// Write the unit's environment file, if any, then start it.
    async fn start_unit(&self, spec: &UnitStart) -> Result<()>;
    /// Stop a unit and clear its failed state, returning once the stop has
    /// finished, so the unit is no longer loaded. Not loaded is success.
    async fn stop_unit(&self, name: &str) -> Result<()>;
    /// Loaded units matching a glob, with state.
    async fn list_units(&self, pattern: &str) -> Result<Vec<(String, UnitState)>>;

    /// Whether the VMM's API socket exists yet, opening it to the
    /// provider's group once it does ([`hostfs::grant_api_socket`]). An
    /// error means something other than the guest's socket is there.
    async fn api_socket_ready(&self, plan: &MachinePlan) -> Result<bool>;
    /// `vmm.ping`.
    async fn vmm_ping(&self, plan: &MachinePlan) -> Result<VmmPing>;
    /// `vm.info`; `None` when no VM is created.
    async fn vm_info(&self, plan: &MachinePlan) -> Result<Option<VmInfo>>;
    /// Remove the vsock socket a stopped or killed VMM left in the run
    /// directory ([`hostfs::remove_stale_vsock_socket`]), so the next VM
    /// can bind it. Call only while no VM on this run directory is booted.
    async fn remove_stale_vsock_socket(&self, plan: &MachinePlan) -> Result<()>;
    /// `vm.create` from the plan.
    async fn vm_create(&self, plan: &MachinePlan) -> Result<()>;
    /// `vm.boot`.
    async fn vm_boot(&self, plan: &MachinePlan) -> Result<()>;
    /// `vm.power-button`.
    async fn vm_power_button(&self, plan: &MachinePlan) -> Result<()>;
    /// `vm.remove-device` (ADR-0065 Decision 4).
    async fn vm_remove_device(&self, plan: &MachinePlan, id: &str) -> Result<()>;
    /// `vm.pause`.
    async fn vm_pause(&self, plan: &MachinePlan) -> Result<()>;
    /// `vm.resume`.
    async fn vm_resume(&self, plan: &MachinePlan) -> Result<()>;
    /// `vm.send-migration` to `url` (ADR-0127): returns once the state is sent.
    async fn vm_send_migration(&self, plan: &MachinePlan, url: &str) -> Result<()>;
    /// `vm.receive-migration` from `url` (ADR-0127): returns once the state is restored.
    async fn vm_receive_migration(&self, plan: &MachinePlan, url: &str) -> Result<()>;
    /// Whether the VMM's migration socket at `path` exists, opening it to the provider's group
    /// once it does, with the checks of [`hostfs::grant_api_socket`].
    async fn migration_socket_ready(
        &self,
        plan: &MachinePlan,
        path: &std::path::Path,
    ) -> Result<bool>;
    /// Replace the OS disk with an empty one for a move to fill ([`hostfs::empty_disk_for_move`]).
    async fn empty_disk_for_move(&self, plan: &MachinePlan) -> Result<()>;
    /// Each tap of the running VM and its host-side MAC, from `vm.info` (ADR-0127).
    async fn vm_tap_macs(&self, plan: &MachinePlan) -> Result<Vec<(String, [u8; 6])>>;
    /// Give the tap `tap` the host-side MAC `mac` ([`sys::set_hw_addr`]).
    async fn set_tap_mac(&self, tap: &str, mac: [u8; 6]) -> Result<()>;

    /// Listen for the guest's report on its vsock (ADR-0065 Decision 5).
    async fn ensure_report_listener(&self, plan: &MachinePlan) -> Result<()>;
    /// Whether the guest reported `phase=installed`.
    async fn guest_reported_installed(&self, plan: &MachinePlan) -> bool;
    /// The partitions the guest reported sealed with `sealed=` (ADR-0112).
    async fn guest_reported_sealed(&self, plan: &MachinePlan) -> Vec<String>;
    /// Stop listening for the guest.
    async fn stop_report_listener(&self, plan: &MachinePlan);

    /// Serve the guest's attestation certificate requests on its vsock
    /// (ADR-0146); a no-op when the plan has no signer socket. Idempotent:
    /// a running signer is left alone and a dead one is started again.
    async fn ensure_attestation_signer(&self, plan: &MachinePlan) -> Result<()>;
    /// Stop the guest's signer and remove its socket.
    async fn stop_attestation_signer(&self, plan: &MachinePlan);

    /// Start hearing each NIC's guest name its address in the ARP it sends
    /// on its tap (ADR-0179). Idempotent. Never fails the pass: discovery is
    /// not a gate, so a failure is logged and the neighbour table remains.
    async fn ensure_address_watch(&self, plan: &MachinePlan);
    /// Stop it, and forget what was heard.
    async fn stop_address_watch(&self, plan: &MachinePlan);

    /// Guest IPv4 addresses: per NIC, what the guest named on its tap (most
    /// recent first), then the neighbour table's, each once (ADR-0179).
    async fn guest_addresses(&self, plan: &MachinePlan) -> Result<Vec<Ipv4Addr>>;
}

/// The real host.
pub struct RealHost {
    systemd: Systemd,
    group: u32,
    arp_table: std::path::PathBuf,
    reports: crate::report::Listeners,
    addresses: crate::arpwatch::Watchers,
    signers: Option<crate::attestation::Signers>,
}

impl RealHost {
    /// Connect to systemd on `bus`. `group` is the provider's gid, shared
    /// with every guest's files and sockets (ADR-0063 Decision 5).
    ///
    /// # Errors
    /// The D-Bus error from connecting.
    pub async fn connect(bus: Bus, group: u32) -> Result<Self> {
        Ok(Self {
            systemd: Systemd::connect(bus).await?,
            group,
            arp_table: neigh::PROC_NET_ARP.into(),
            reports: crate::report::Listeners::default(),
            addresses: crate::arpwatch::Watchers::default(),
            signers: None,
        })
    }

    /// Wake the machine reconciler through `wake` when a guest first
    /// reports, or names a new address in its ARP (ADR-0179), instead of
    /// leaving either for its next periodic pass.
    #[must_use]
    pub fn with_report_wake(mut self, wake: crate::report::Wake) -> Self {
        self.addresses = crate::arpwatch::Watchers::waking(wake.clone());
        self.reports = crate::report::Listeners::waking(wake);
        self
    }

    /// Offer guests certificate signing with `signers` (ADR-0146). Without
    /// it a plan that has a signer socket is an error, not a silent skip.
    #[must_use]
    pub fn with_attestation(mut self, signers: crate::attestation::Signers) -> Self {
        self.signers = Some(signers);
        self
    }

    /// A client for the calls that last as long as a migration: bounded by the cutover limit,
    /// not the per-call timeout.
    fn migration_client(&self, plan: &MachinePlan) -> Client {
        Client::new(&plan.api_socket, crate::moving::CUTOVER_LIMIT).with_expected_owner(
            ExpectedSocket {
                uid: plan.host_uid,
                gid: self.group,
            },
        )
    }

    fn client(&self, plan: &MachinePlan) -> Client {
        Client::new(&plan.api_socket, VMM_CALL_TIMEOUT).with_expected_owner(ExpectedSocket {
            uid: plan.host_uid,
            gid: self.group,
        })
    }
}

/// Run blocking file or syscall work off the async executor.
/// An error from setting up `nic`'s tap. For an isolating class it names the
/// tap and the class: the machine is not started on a port that could not be
/// isolated (ADR-0144 Decision 3).
pub(crate) fn tap_error(nic: &crate::plan::NicPlan, source: &std::io::Error) -> std::io::Error {
    if !nic.isolate {
        return std::io::Error::new(source.kind(), source.to_string());
    }
    std::io::Error::new(
        source.kind(),
        format!(
            "tap {} on network class {:?} could not be set up with port isolation: {source}",
            nic.tap, nic.network_class
        ),
    )
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> std::io::Result<T> + Send + 'static,
) -> Result<T> {
    Ok(tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| std::io::Error::other(e.to_string()))??)
}

#[async_trait]
impl HostOps for RealHost {
    async fn prepare_dirs(&self, plan: &MachinePlan) -> Result<()> {
        let (plan, group) = (plan.clone(), self.group);
        blocking(move || hostfs::prepare_dirs(&plan, group)).await
    }

    async fn ensure_os_disk(&self, plan: &MachinePlan) -> Result<DiskOutcome> {
        let (plan, group) = (plan.clone(), self.group);
        blocking(move || hostfs::ensure_os_disk(&plan, group)).await
    }

    async fn ensure_install_media(&self, plan: &MachinePlan) -> Result<()> {
        let (plan, group) = (plan.clone(), self.group);
        blocking(move || hostfs::ensure_install_media(&plan, group)).await
    }

    async fn write_seed(&self, plan: &MachinePlan, iso: Vec<u8>) -> Result<()> {
        let (plan, group) = (plan.clone(), self.group);
        blocking(move || hostfs::write_seed(&plan, &iso, group)).await
    }

    async fn remove_files(&self, plan: &MachinePlan) -> Result<()> {
        let plan = plan.clone();
        blocking(move || hostfs::remove_machine(&plan)).await
    }

    async fn files_exist(&self, plan: &MachinePlan) -> bool {
        hostfs::machine_files_exist(plan)
    }

    async fn uids_in_use(
        &self,
        run_root: &std::path::Path,
        guests: crate::host_config::GuestsSection,
    ) -> Result<std::collections::BTreeSet<u32>> {
        let run_root = run_root.to_path_buf();
        blocking(move || hostfs::run_root_uids(&run_root, guests)).await
    }

    async fn device_reports(
        &self,
        classes: &std::collections::BTreeMap<String, Vec<String>>,
        guests: crate::host_config::GuestsSection,
    ) -> Result<std::collections::BTreeMap<String, crate::vfio::ClassReport>> {
        let classes = classes.clone();
        blocking(move || {
            Ok(crate::vfio::check_classes(
                &crate::vfio::RealView,
                &classes,
                &guests,
            ))
        })
        .await
    }

    async fn group_owners(&self) -> Result<std::collections::BTreeMap<u32, u32>> {
        blocking(|| {
            Ok(crate::vfio::group_nodes(&crate::vfio::RealView)
                .into_iter()
                .map(|(group, node)| (group, node.uid))
                .collect())
        })
        .await
    }

    async fn write_grant_request(&self, path: &std::path::Path, text: &str) -> Result<()> {
        let path = path.to_path_buf();
        let text = text.to_string();
        blocking(move || hostfs::write_env_file(&path, &text)).await
    }

    async fn remove_grant_request(&self, path: &std::path::Path) -> Result<()> {
        let path = path.to_path_buf();
        blocking(move || match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        })
        .await
    }

    async fn prepare_tpm(&self, plan: &MachinePlan) -> Result<()> {
        let (plan, group) = (plan.clone(), self.group);
        blocking(move || hostfs::prepare_tpm(&plan, crate::sys::effective_uid(), group)).await
    }

    async fn reset_tpm_state(&self, plan: &MachinePlan) -> Result<()> {
        let (plan, group) = (plan.clone(), self.group);
        blocking(move || hostfs::reset_tpm_state(&plan, crate::sys::effective_uid(), group)).await
    }

    async fn tpm_manufactured(&self, plan: &MachinePlan) -> bool {
        hostfs::tpm_manufactured(plan)
    }

    async fn adopt_tpm_state(&self, plan: &MachinePlan) -> Result<()> {
        let (plan, group) = (plan.clone(), self.group);
        blocking(move || hostfs::adopt_tpm_state(&plan, group)).await
    }

    async fn tpm_state_missing(&self, plan: &MachinePlan) -> bool {
        hostfs::tpm_state_missing(plan)
    }

    async fn ek_certificates(&self, plan: &MachinePlan) -> Result<Vec<String>> {
        let plan = plan.clone();
        blocking(move || hostfs::ek_certificates(&plan)).await
    }

    async fn tpm_socket_ready(&self, plan: &MachinePlan) -> bool {
        hostfs::tpm_socket_ready(plan)
    }

    async fn tpm_legacy_socket_present(&self, plan: &MachinePlan) -> bool {
        hostfs::tpm_legacy_socket_present(plan)
    }

    async fn ensure_taps(&self, plan: &MachinePlan) -> Result<()> {
        let plan = plan.clone();
        blocking(move || {
            for nic in &plan.nics {
                sys::ensure_tap_isolated(&nic.tap, Some(plan.host_uid), &nic.bridge, nic.isolate)
                    .map_err(|e| tap_error(nic, &e))?;
            }
            Ok(())
        })
        .await
    }

    async fn remove_taps(&self, plan: &MachinePlan) -> Result<()> {
        let plan = plan.clone();
        blocking(move || {
            for nic in &plan.nics {
                sys::delete_persistent_tap(&nic.tap)?;
                if sys::interface_exists(&nic.tap) {
                    return Err(std::io::Error::other(format!(
                        "tap {} still exists after delete",
                        nic.tap
                    )));
                }
            }
            Ok(())
        })
        .await
    }

    async fn unit_state(&self, name: &str) -> Result<Option<UnitState>> {
        Ok(self.systemd.state(name).await?)
    }

    async fn unit_failure(&self, name: &str) -> Result<Option<String>> {
        Ok(self.systemd.failure(name).await?)
    }

    async fn guest_slice_budget(&self) -> crate::provider::SliceBudget {
        self.systemd.guest_slice_budget().await
    }

    async fn start_unit(&self, spec: &UnitStart) -> Result<()> {
        if let Some(env) = &spec.environment {
            let text = env.render().map_err(crate::error::Error::Systemd)?;
            let path = env.path.clone();
            blocking(move || hostfs::write_env_file(&path, &text)).await?;
        }
        Ok(self.systemd.start(spec).await?)
    }

    async fn stop_unit(&self, name: &str) -> Result<()> {
        Ok(self.systemd.stop(name).await?)
    }

    async fn list_units(&self, pattern: &str) -> Result<Vec<(String, UnitState)>> {
        Ok(self.systemd.list(pattern).await?)
    }

    async fn api_socket_ready(&self, plan: &MachinePlan) -> Result<bool> {
        let (path, uid, group) = (plan.api_socket.clone(), plan.host_uid, self.group);
        blocking(move || hostfs::grant_api_socket(&path, uid, group)).await
    }

    async fn vmm_ping(&self, plan: &MachinePlan) -> Result<VmmPing> {
        Ok(self.client(plan).ping().await?)
    }

    async fn vm_info(&self, plan: &MachinePlan) -> Result<Option<VmInfo>> {
        Ok(self.client(plan).info().await?)
    }

    async fn remove_stale_vsock_socket(&self, plan: &MachinePlan) -> Result<()> {
        let plan = plan.clone();
        blocking(move || hostfs::remove_stale_vsock_socket(&plan)).await
    }

    async fn vm_create(&self, plan: &MachinePlan) -> Result<()> {
        Ok(self.client(plan).create(&plan.guest).await?)
    }

    async fn vm_boot(&self, plan: &MachinePlan) -> Result<()> {
        Ok(self.client(plan).boot().await?)
    }

    async fn vm_power_button(&self, plan: &MachinePlan) -> Result<()> {
        Ok(self.client(plan).power_button().await?)
    }

    async fn vm_remove_device(&self, plan: &MachinePlan, id: &str) -> Result<()> {
        Ok(self.client(plan).remove_device(id).await?)
    }

    async fn vm_pause(&self, plan: &MachinePlan) -> Result<()> {
        Ok(self.client(plan).pause().await?)
    }

    async fn vm_resume(&self, plan: &MachinePlan) -> Result<()> {
        Ok(self.client(plan).resume().await?)
    }

    async fn vm_send_migration(&self, plan: &MachinePlan, url: &str) -> Result<()> {
        Ok(self.migration_client(plan).send_migration(url).await?)
    }

    async fn vm_receive_migration(&self, plan: &MachinePlan, url: &str) -> Result<()> {
        Ok(self.migration_client(plan).receive_migration(url).await?)
    }

    async fn migration_socket_ready(
        &self,
        plan: &MachinePlan,
        path: &std::path::Path,
    ) -> Result<bool> {
        let (path, uid, group) = (path.to_path_buf(), plan.host_uid, self.group);
        blocking(move || hostfs::grant_api_socket(&path, uid, group)).await
    }

    async fn empty_disk_for_move(&self, plan: &MachinePlan) -> Result<()> {
        let (plan, group) = (plan.clone(), self.group);
        blocking(move || hostfs::empty_disk_for_move(&plan, group)).await
    }

    async fn vm_tap_macs(&self, plan: &MachinePlan) -> Result<Vec<(String, [u8; 6])>> {
        Ok(tap_macs(self.client(plan).info().await?))
    }

    async fn set_tap_mac(&self, tap: &str, mac: [u8; 6]) -> Result<()> {
        let tap = tap.to_string();
        blocking(move || sys::set_hw_addr(&tap, mac)).await
    }

    async fn ensure_report_listener(&self, plan: &MachinePlan) -> Result<()> {
        Ok(self
            .reports
            .ensure(&plan.uid, &plan.report_socket, plan.host_uid, self.group)
            .await?)
    }

    async fn guest_reported_installed(&self, plan: &MachinePlan) -> bool {
        self.reports.installed(&plan.uid)
    }

    async fn guest_reported_sealed(&self, plan: &MachinePlan) -> Vec<String> {
        self.reports.sealed(&plan.uid)
    }

    async fn stop_report_listener(&self, plan: &MachinePlan) {
        self.reports.stop(&plan.uid, &plan.report_socket);
    }

    async fn ensure_attestation_signer(&self, plan: &MachinePlan) -> Result<()> {
        Ok(crate::attestation::ensure_for_plan(self.signers.as_ref(), plan, self.group).await?)
    }

    async fn stop_attestation_signer(&self, plan: &MachinePlan) {
        crate::attestation::stop_for_plan(self.signers.as_ref(), plan);
    }

    async fn ensure_address_watch(&self, plan: &MachinePlan) {
        for nic in &plan.nics {
            if let Err(e) = self.addresses.ensure(&nic.tap, &nic.mac) {
                warn!(tap = %nic.tap, error = %e, "cannot watch the guest's ARP on its tap");
            }
        }
    }

    async fn stop_address_watch(&self, plan: &MachinePlan) {
        for nic in &plan.nics {
            self.addresses.stop(&nic.tap);
        }
    }

    async fn guest_addresses(&self, plan: &MachinePlan) -> Result<Vec<Ipv4Addr>> {
        let table = neigh::read_arp(&self.arp_table)?;
        let mut out = Vec::new();
        for nic in &plan.nics {
            let heard = self.addresses.addresses(&nic.tap);
            for ip in heard
                .into_iter()
                .chain(neigh::addresses_for(&table, &nic.mac, &nic.bridge))
            {
                if !out.contains(&ip) {
                    out.push(ip);
                }
            }
        }
        Ok(out)
    }
}

/// Each tap of `info`'s VM that has a host-side MAC, with that MAC.
#[must_use]
pub fn tap_macs(info: Option<VmInfo>) -> Vec<(String, [u8; 6])> {
    info.map(|i| i.config.net)
        .unwrap_or_default()
        .iter()
        .filter_map(|n| Some((n.tap.clone()?, n.host_mac()?)))
        .collect()
}
