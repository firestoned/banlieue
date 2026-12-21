// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! An in-memory [`HostOps`] for unit tests.
//!
//! Strict on purpose: it refuses what the real host refuses, with the same
//! error kinds, because a permissive fake is how a reconciler passes every
//! unit test and fails its second real reconcile (the ADR-0050 redefine
//! lesson). The rules below were each observed on a real host or VMM:
//!
//! - a second start of a loaded unit fails (live systemd test);
//! - `stop_unit` returns once the unit is unloaded, as `Systemd::stop`
//!   does by waiting for its stop job (live systemd test; before that wait,
//!   a real host still had the unit `deactivating` when teardown checked);
//! - the VMM API is unreachable until the unit is running and its socket
//!   exists (connect fails with an I/O error);
//! - `vm.create` twice, and `vm.power-button` on a VM that is not running,
//!   are HTTP 500 (captured from v53.0, unchanged in v55.0);
//! - `vm.boot` on a VM that is not created fails;
//! - a tap cannot join a bridge the host does not have;
//! - a tap that is not on a bridge cannot be isolated (`EINVAL`), and a
//!   kernel without port isolation answers `EOPNOTSUPP`;
//! - the OS disk needs the image in the cache.

use crate::error::{Error, Result};
use crate::host::HostOps;
use crate::hostfs::DiskOutcome;
use crate::plan::MachinePlan;
use crate::sys::CloneKind;
use crate::systemd::{UnitStart, UnitState};
use async_trait::async_trait;
use banlieue_cloud_hypervisor::{VmInfo, VmState, VmmPing};
use std::collections::{BTreeMap, BTreeSet};
use std::net::Ipv4Addr;
use std::sync::Mutex;

/// HTTP status the VMM uses for a refused operation.
const HTTP_INTERNAL: u16 = 500;

/// Everything the fake host remembers.
#[derive(Debug, Default)]
pub struct State {
    /// The guests' slice budget the host reports (ADR-0107).
    pub slice_budget: crate::provider::SliceBudget,
    /// Bridges that exist.
    pub bridges: BTreeSet<String>,
    /// Images in the cache, by path.
    pub images: BTreeSet<std::path::PathBuf>,
    /// Machine directories that exist.
    pub dirs: BTreeSet<std::path::PathBuf>,
    /// OS disks that exist.
    pub disks: BTreeSet<std::path::PathBuf>,
    /// Per-machine installer copies that exist, by path.
    pub installers: BTreeSet<std::path::PathBuf>,
    /// Seeds written, by path.
    pub seeds: BTreeMap<std::path::PathBuf, Vec<u8>>,
    /// Taps and the bridge each joined.
    pub taps: BTreeMap<String, String>,
    /// Taps in kernel port isolation.
    pub isolated: BTreeSet<String>,
    /// Make every isolation request fail, as a kernel without the feature.
    pub isolate_fails: bool,
    /// Units and their state.
    pub units: BTreeMap<String, UnitState>,
    /// Why each failed unit failed.
    pub unit_failures: BTreeMap<String, String>,
    /// VMs by unit name, with their state.
    pub vms: BTreeMap<String, VmState>,
    /// Host ends of guest vsocks that exist as files. A booted or received
    /// VM binds one; a clean shutdown unlinks it, but a stopped or killed
    /// VMM leaves it, and the next bind then fails as Cloud Hypervisor's
    /// does (`Address in use`).
    pub vsock_sockets: BTreeSet<std::path::PathBuf>,
    /// Each VM's vsock as its VMM was configured, by unit: the socket, and
    /// whether the VMM may unlink it (under Landlock, only with a write rule
    /// on its directory). Cloud Hypervisor unlinks it when its devices shut
    /// down and binds it again on a reboot; a refused unlink is ignored, and
    /// the bind then fails.
    pub vm_vsocks: BTreeMap<String, (std::path::PathBuf, bool)>,
    /// Neighbour entries: (mac, bridge) → ip.
    pub neighbours: Vec<(String, String, Ipv4Addr)>,
    /// Environment files written, by path.
    pub env_files: BTreeMap<std::path::PathBuf, String>,
    /// Machines (by UID) with a report listener, and where it listens.
    pub listening: BTreeMap<String, std::path::PathBuf>,
    /// Taps whose guest ARP is being read (ADR-0179).
    pub watching: BTreeSet<String>,
    /// What each tap's guest has named in its ARP, most recent first: tests
    /// seed it as the guest's frames. Reported only while the tap is watched.
    pub heard: BTreeMap<String, Vec<Ipv4Addr>>,
    /// Machines (by UID) with a running attestation signer, and the subject
    /// each signs for (ADR-0146).
    pub signing: BTreeMap<String, String>,
    /// Where each machine's signer listens, by UID.
    pub signer_sockets: BTreeMap<String, std::path::PathBuf>,
    /// How many times a signer was started per machine UID.
    pub signer_starts: BTreeMap<String, u32>,
    /// Machines (by UID) whose guest reported `phase=installed`.
    pub reported_installed: BTreeSet<String>,
    /// Partitions each machine's guest reported sealed (ADR-0112).
    pub reported_sealed: BTreeMap<String, Vec<String>>,
    /// Devices removed with `vm.remove-device`, as `(unit, id)`.
    pub removed_devices: Vec<(String, String)>,
    /// Machines (by UID) whose TPM was manufactured.
    pub manufactured: BTreeSet<String>,
    /// TPM state handed to the guest's vTPM uid, by machine UID.
    pub adopted: BTreeSet<String>,
    /// swtpm units started before ADR-0195, still running as the guest's
    /// uid on the old socket in the run directory.
    pub legacy_tpms: BTreeSet<String>,
    /// TPM state directories that exist, by path.
    pub tpm_states: BTreeSet<std::path::PathBuf>,
    /// VMM version `vmm.ping` reports.
    pub vmm_version: String,
    /// The host's checked device classes (ADR-0136). Who holds each node is
    /// not taken from here but from `group_owners`, as on the host.
    pub device_reports: BTreeMap<String, crate::vfio::ClassReport>,
    /// The owner of every VFIO group node that a guest uid owns, by group,
    /// declared or not; a group not in it is root's. Root's grant and release
    /// change it, and `device_reports` reads each device's node from it.
    pub group_owners: BTreeMap<u32, u32>,
    /// Make `device_reports` fail, as when the checks cannot run.
    pub device_reports_fail: bool,
    /// Grant requests written, by path.
    pub grant_requests: BTreeMap<std::path::PathBuf, String>,
    /// Make every release leave the node held, as a failed `ExecStop`.
    pub release_fails: bool,
    /// Devices each VM was created with, by unit: `(id, sysfs path)`.
    pub vm_devices: BTreeMap<String, Vec<(String, std::path::PathBuf)>>,
    /// Taps' host-side MACs: what `vm.info` reports for a VM, and what a move set.
    pub tap_macs: BTreeMap<String, [u8; 6]>,
    /// Every call, in order, for assertions.
    pub calls: Vec<String>,
}

/// The fake host.
#[derive(Debug, Default)]
pub struct FakeHost {
    /// Its state, for tests to seed and inspect.
    pub state: Mutex<State>,
}

/// The guest uid of a `banlieue-vfio@<uid>.service` instance.
fn vfio_instance(unit: &str) -> Option<u32> {
    unit.strip_prefix(&format!("{}@", crate::plan::VFIO_TEMPLATE))?
        .strip_suffix(".service")?
        .parse()
        .ok()
}

impl FakeHost {
    /// `vfio-grant` for `uid`, over the fake's state.
    fn fake_grant(s: &mut State, uid: u32) -> std::result::Result<(), String> {
        let name = crate::vfio::request_file_name(uid);
        let text = s
            .grant_requests
            .iter()
            .find(|(p, _)| p.file_name().is_some_and(|n| n == name.as_str()))
            .map(|(_, t)| t.clone())
            .ok_or("no request")?;
        let address = crate::vfio::parse_request(&text)?;
        let group = s
            .device_reports
            .values()
            .flat_map(|r| r.usable.iter())
            .find(|d| d.address == address)
            .map(|d| d.group)
            .ok_or_else(|| format!("{address} cannot be passed through now"))?;
        if let Some(holder) = s.group_owners.get(&group).filter(|h| **h != uid) {
            return Err(format!(
                "{address}: IOMMU group {group} is held by guest uid {holder}"
            ));
        }
        if let Some((other, _)) = s
            .group_owners
            .iter()
            .find(|(g, o)| **g != group && **o == uid)
        {
            return Err(format!(
                "guest uid {uid} already holds IOMMU group {other}; one group per guest"
            ));
        }
        s.group_owners.insert(group, uid);
        Ok(())
    }

    /// `group` is now owned by `uid` (`None`: root's), as a grant, a reboot
    /// or another tool would leave it.
    pub fn set_group_owner(&self, group: u32, uid: Option<u32>) {
        let mut s = self.lock();
        match uid {
            Some(uid) => s.group_owners.insert(group, uid),
            None => s.group_owners.remove(&group),
        };
    }

    /// Who holds `group`'s node, as the host would report it.
    pub fn group_node(&self, group: u32) -> crate::vfio::GroupNode {
        self.lock()
            .group_owners
            .get(&group)
            .map_or(crate::vfio::GroupNode::Free, |u| {
                crate::vfio::GroupNode::Held(*u)
            })
    }

    /// A host with `bridges`, `images` in the cache, and a v55.0 VMM.
    #[must_use]
    pub fn new(bridges: &[&str], images: &[&std::path::Path]) -> Self {
        let state = State {
            bridges: bridges.iter().map(|b| (*b).to_string()).collect(),
            images: images.iter().map(|p| p.to_path_buf()).collect(),
            vmm_version: "55.0.0".into(),
            ..State::default()
        };
        Self {
            state: Mutex::new(state),
        }
    }

    /// Make `unit` fail the way systemd reports it: loaded, `failed`, with
    /// `detail` as its result. As on a real host, its VM is gone with it.
    pub fn fail_unit(&self, unit: &str, detail: &str) {
        let mut s = self.lock();
        s.units.insert(unit.to_string(), UnitState::Failed);
        s.unit_failures.insert(unit.to_string(), detail.to_string());
        s.vms.remove(unit);
    }

    /// `swtpm_setup` wrote the EK certificates but is still running: it
    /// writes them before it saves the final TPM state and exits. As on a
    /// real host, the EK files exist while the setup unit is still active.
    pub fn write_ek_files_during_setup(&self, plan: &MachinePlan) {
        let mut s = self.lock();
        s.manufactured.insert(plan.uid.clone());
        if let Some(t) = &plan.tpm {
            s.tpm_states.insert(t.state_dir.clone());
        }
    }

    /// A vTPM started by a provider from before ADR-0195 is running: its
    /// TPM manufactured, its state present, its unit active, listening on
    /// the old socket in the guest's run directory, not the new one.
    pub fn run_legacy_tpm(&self, plan: &MachinePlan) {
        let mut s = self.lock();
        s.manufactured.insert(plan.uid.clone());
        if let Some(t) = &plan.tpm {
            s.tpm_states.insert(t.state_dir.clone());
            s.units.insert(t.unit.clone(), UnitState::Active);
            s.legacy_tpms.insert(t.unit.clone());
        }
    }

    /// `swtpm_setup` finished: the TPM is manufactured and, as systemd
    /// may do with a finished oneshot instance, its setup unit is unloaded.
    pub fn finish_tpm_setup(&self, plan: &MachinePlan) {
        let mut s = self.lock();
        s.manufactured.insert(plan.uid.clone());
        if let Some(t) = &plan.tpm {
            s.units.remove(&t.setup_unit);
            s.tpm_states.insert(t.state_dir.clone());
        }
    }

    /// The machine's TPM state directory is deleted and its units stopped
    /// under it, as another machine's teardown did while guest uids could
    /// be reused (fixed in v0.6.0). The host-minted EK files, keyed by the
    /// machine UID, stay.
    pub fn lose_tpm_state(&self, plan: &MachinePlan) {
        let mut s = self.lock();
        if let Some(t) = &plan.tpm {
            s.tpm_states.remove(&t.state_dir);
            s.units.remove(&t.unit);
        }
        s.units.remove(&plan.unit);
        s.vms.remove(&plan.unit);
        s.vm_vsocks.remove(&plan.unit);
    }

    /// The guest sends `phase=installed`. As on the real host, it is heard
    /// only while the provider is listening.
    /// The provider process restarted (killed, or upgraded): what lived in
    /// its memory is gone — its report listeners — and what is on the host
    /// (units, VMs, taps, files) is not. The call log restarts too.
    pub fn restart_provider(&self) {
        let mut s = self.lock();
        s.listening.clear();
        s.signing.clear();
        s.signer_sockets.clear();
        // In memory, as on a host: what was heard goes with the process.
        s.watching.clear();
        s.heard.clear();
        s.calls.clear();
    }

    /// A machine's signer died without being stopped, as a crashed serve
    /// task would.
    pub fn kill_signer(&self, plan: &MachinePlan) {
        let mut s = self.lock();
        s.signing.remove(&plan.uid);
        s.signer_sockets.remove(&plan.uid);
    }

    /// Heard only by a listener beside the VM's vsock socket, where the
    /// guest's connection to the report port lands.
    pub fn guest_reports_installed(&self, plan: &MachinePlan) {
        let mut s = self.lock();
        let lands = s
            .vm_vsocks
            .get(&plan.unit)
            .map(|(path, _)| crate::plan::port_socket(path, crate::report::REPORT_PORT));
        if lands.is_some() && s.listening.get(&plan.uid) == lands.as_ref() {
            s.reported_installed.insert(plan.uid.clone());
        }
    }

    /// The guest reboots itself (the Kairos installer does, at the end of an
    /// install). Cloud Hypervisor recreates the VM in the same VMM: its vsock
    /// device unlinks the socket, if it may, and binds it again. When the
    /// bind fails, the VMM exits and its unit fails.
    ///
    /// # Errors
    /// The VM is not running, or the VMM exited.
    pub fn guest_reboot(&self, plan: &MachinePlan) -> Result<()> {
        let mut s = self.lock();
        if s.vms.get(&plan.unit) != Some(&VmState::Running) {
            return Err(Self::api_error(&["Error from API", "VM is not running"]));
        }
        let Some((path, may_unlink)) = s.vm_vsocks.get(&plan.unit).cloned() else {
            return Ok(());
        };
        if may_unlink {
            s.vsock_sockets.remove(&path);
        }
        if s.vsock_sockets.insert(path) {
            return Ok(());
        }
        let why = "Error rebooting VM: Error binding to the host-side Unix socket: Address in use (os error 98)";
        s.vms.remove(&plan.unit);
        s.vm_vsocks.remove(&plan.unit);
        s.units.insert(plan.unit.clone(), UnitState::Failed);
        s.unit_failures.insert(plan.unit.clone(), why.into());
        Err(Self::api_error(&[why]))
    }

    /// The guest sends `sealed=<partitions>` (ADR-0112). Recorded even before
    /// the listener exists, as a report already sent while the provider was
    /// starting; the converge pass that starts listening reads it.
    pub fn guest_reports_sealed(&self, plan: &MachinePlan, partitions: &[&str]) {
        self.lock().reported_sealed.insert(
            plan.uid.clone(),
            partitions.iter().map(|p| (*p).to_string()).collect(),
        );
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn api_error(messages: &[&str]) -> Error {
        Error::Vmm(banlieue_cloud_hypervisor::Error::Api {
            status: HTTP_INTERNAL,
            messages: messages.iter().map(|m| (*m).to_string()).collect(),
        })
    }

    /// Bind the guest's vsock host end, failing as Cloud Hypervisor does
    /// when a file is already at its path.
    fn bind_vsock(s: &mut State, plan: &MachinePlan, what: &str) -> Result<()> {
        let Some((path, _)) = s.vm_vsocks.get(&plan.unit).cloned() else {
            return Ok(());
        };
        if !s.vsock_sockets.insert(path) {
            return Err(Self::api_error(&[
                "Error from API",
                what,
                "Error from device manager",
                "Cannot create virtio-vsock backend: Error binding to the host-side Unix socket: Address in use (os error 98)",
            ]));
        }
        Ok(())
    }

    /// Record the vsock a VM is configured with, as `vm.create` or a
    /// receive does.
    fn configure_vsock(s: &mut State, plan: &MachinePlan) {
        if let Some(path) = &plan.guest.vsock_socket {
            s.vm_vsocks.insert(
                plan.unit.clone(),
                (path.clone(), plan.guest.vmm_can_unlink_vsock()),
            );
        }
    }

    /// The VM's devices shut down: the vsock socket is unlinked if the VMM
    /// may.
    fn shut_down_vsock(s: &mut State, plan: &MachinePlan) {
        if let Some((path, true)) = s.vm_vsocks.get(&plan.unit).cloned() {
            s.vsock_sockets.remove(&path);
        }
    }

    /// The VMM API is only reachable with the unit running.
    fn require_vmm(s: &State, plan: &MachinePlan) -> Result<()> {
        if s.units.get(&plan.unit).is_some_and(UnitState::is_running) {
            return Ok(());
        }
        Err(Error::Vmm(banlieue_cloud_hypervisor::Error::Io(
            std::io::Error::new(std::io::ErrorKind::NotFound, "api.sock: no such file"),
        )))
    }
}

/// What the kernel says to isolating an interface that is not on a bridge.
fn not_a_bridge_port(tap: &str) -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        format!("{tap:?} is not a bridge port"),
    )
}

impl FakeHost {
    /// Isolate `tap` the way a request for an interface that is not on a
    /// bridge goes: the real kernel refuses it, so this does too.
    ///
    /// # Errors
    /// `InvalidInput` unless `tap` has joined a bridge.
    pub fn isolate_unenslaved(&self, tap: &str) -> std::io::Result<()> {
        let mut s = self.lock();
        if !s.taps.contains_key(tap) {
            return Err(not_a_bridge_port(tap));
        }
        s.isolated.insert(tap.to_string());
        Ok(())
    }
}

fn io_err(kind: std::io::ErrorKind, msg: String) -> Error {
    Error::Io(std::io::Error::new(kind, msg))
}

#[async_trait]
impl HostOps for FakeHost {
    async fn prepare_dirs(&self, plan: &MachinePlan) -> Result<()> {
        let mut s = self.lock();
        s.calls.push("prepare_dirs".into());
        s.dirs.insert(plan.machine_dir.clone());
        s.dirs.insert(plan.run_dir.clone());
        s.dirs.insert(plan.vsock_dir.clone());
        Ok(())
    }

    async fn ensure_os_disk(&self, plan: &MachinePlan) -> Result<DiskOutcome> {
        let mut s = self.lock();
        s.calls.push("ensure_os_disk".into());
        if !s.dirs.contains(&plan.machine_dir) {
            return Err(io_err(
                std::io::ErrorKind::NotFound,
                "machine dir missing".into(),
            ));
        }
        if s.disks.contains(&plan.os_disk) {
            return Ok(DiskOutcome::Existing);
        }
        if plan.empty_os_disk {
            s.disks.insert(plan.os_disk.clone());
            return Ok(DiskOutcome::CreatedEmpty);
        }
        if !s.images.contains(&plan.image) {
            return Err(io_err(
                std::io::ErrorKind::NotFound,
                format!("{}: image not in cache", plan.image.display()),
            ));
        }
        s.disks.insert(plan.os_disk.clone());
        Ok(DiskOutcome::Created(CloneKind::Reflink))
    }

    async fn ensure_install_media(&self, plan: &MachinePlan) -> Result<()> {
        let mut s = self.lock();
        s.calls.push("ensure_install_media".into());
        if !plan.has_install_media() {
            s.installers.remove(&plan.install_media);
            return Ok(());
        }
        if !s.images.contains(&plan.image) {
            return Err(io_err(
                std::io::ErrorKind::NotFound,
                format!("{}: image not in cache", plan.image.display()),
            ));
        }
        s.installers.insert(plan.install_media.clone());
        Ok(())
    }

    async fn write_seed(&self, plan: &MachinePlan, iso: Vec<u8>) -> Result<()> {
        let mut s = self.lock();
        s.calls.push("write_seed".into());
        if !s.dirs.contains(&plan.machine_dir) {
            return Err(io_err(
                std::io::ErrorKind::NotFound,
                "machine dir missing".into(),
            ));
        }
        s.seeds.insert(plan.seed.clone(), iso);
        Ok(())
    }

    async fn remove_files(&self, plan: &MachinePlan) -> Result<()> {
        let mut s = self.lock();
        s.calls.push("remove_files".into());
        s.vsock_sockets.retain(|p| !p.starts_with(&plan.run_dir));
        s.dirs.remove(&plan.machine_dir);
        s.dirs.remove(&plan.run_dir);
        s.dirs.remove(&plan.vsock_dir);
        s.disks.remove(&plan.os_disk);
        s.seeds.remove(&plan.seed);
        if let Some(t) = &plan.tpm {
            s.tpm_states.remove(&t.state_dir);
        }
        Ok(())
    }

    async fn files_exist(&self, plan: &MachinePlan) -> bool {
        let s = self.lock();
        s.dirs.contains(&plan.machine_dir) || s.dirs.contains(&plan.run_dir)
    }

    async fn uids_in_use(
        &self,
        run_root: &std::path::Path,
        guests: crate::host_config::GuestsSection,
    ) -> Result<BTreeSet<u32>> {
        let s = self.lock();
        let names = s
            .dirs
            .iter()
            .filter(|d| d.parent() == Some(run_root))
            .filter_map(|d| d.file_name().map(|n| n.to_string_lossy().into_owned()));
        Ok(crate::reconciler::uids_on_host(names, guests))
    }

    async fn device_reports(
        &self,
        _classes: &BTreeMap<String, Vec<String>>,
        _guests: crate::host_config::GuestsSection,
    ) -> Result<BTreeMap<String, crate::vfio::ClassReport>> {
        let s = self.lock();
        if s.device_reports_fail {
            return Err(io_err(
                std::io::ErrorKind::Other,
                "the device checks did not run".into(),
            ));
        }
        let mut reports = s.device_reports.clone();
        for d in reports.values_mut().flat_map(|r| r.usable.iter_mut()) {
            d.node = s
                .group_owners
                .get(&d.group)
                .map_or(crate::vfio::GroupNode::Free, |u| {
                    crate::vfio::GroupNode::Held(*u)
                });
        }
        Ok(reports)
    }

    async fn group_owners(&self) -> Result<BTreeMap<u32, u32>> {
        Ok(self.lock().group_owners.clone())
    }

    async fn write_grant_request(&self, path: &std::path::Path, text: &str) -> Result<()> {
        let mut s = self.lock();
        s.calls
            .push(format!("write_grant_request {}", path.display()));
        s.grant_requests
            .insert(path.to_path_buf(), text.to_string());
        Ok(())
    }

    async fn remove_grant_request(&self, path: &std::path::Path) -> Result<()> {
        self.lock().grant_requests.remove(path);
        Ok(())
    }

    async fn prepare_tpm(&self, plan: &MachinePlan) -> Result<()> {
        let mut s = self.lock();
        s.calls.push("prepare_tpm".into());
        if plan.tpm.is_some() && !s.dirs.contains(&plan.machine_dir) {
            return Err(io_err(
                std::io::ErrorKind::NotFound,
                "machine dir missing".into(),
            ));
        }
        Ok(())
    }

    async fn reset_tpm_state(&self, plan: &MachinePlan) -> Result<()> {
        let mut s = self.lock();
        s.calls.push("reset_tpm_state".into());
        if let Some(t) = &plan.tpm {
            s.tpm_states.insert(t.state_dir.clone());
        }
        Ok(())
    }

    async fn tpm_manufactured(&self, plan: &MachinePlan) -> bool {
        self.lock().manufactured.contains(&plan.uid)
    }

    async fn adopt_tpm_state(&self, plan: &MachinePlan) -> Result<()> {
        let mut s = self.lock();
        s.calls.push("adopt_tpm_state".into());
        // As on the real host: opening a state directory that is not
        // there fails with ENOENT.
        let present = plan
            .tpm
            .as_ref()
            .is_some_and(|t| s.tpm_states.contains(&t.state_dir));
        if !s.manufactured.contains(&plan.uid) || !present {
            return Err(io_err(
                std::io::ErrorKind::NotFound,
                "no TPM state to adopt".into(),
            ));
        }
        s.adopted.insert(plan.uid.clone());
        Ok(())
    }

    async fn tpm_state_missing(&self, plan: &MachinePlan) -> bool {
        let s = self.lock();
        plan.tpm
            .as_ref()
            .is_some_and(|t| !s.tpm_states.contains(&t.state_dir))
    }

    async fn ek_certificates(&self, plan: &MachinePlan) -> Result<Vec<String>> {
        let s = self.lock();
        Ok(if s.manufactured.contains(&plan.uid) {
            vec![format!("ek-of-{}", plan.uid)]
        } else {
            Vec::new()
        })
    }

    async fn tpm_socket_ready(&self, plan: &MachinePlan) -> bool {
        let s = self.lock();
        plan.tpm.as_ref().is_some_and(|t| {
            s.units.get(&t.unit).is_some_and(UnitState::is_running)
                && !s.legacy_tpms.contains(&t.unit)
        })
    }

    async fn tpm_legacy_socket_present(&self, plan: &MachinePlan) -> bool {
        let s = self.lock();
        plan.tpm.as_ref().is_some_and(|t| {
            s.units.get(&t.unit).is_some_and(UnitState::is_running)
                && s.legacy_tpms.contains(&t.unit)
        })
    }

    async fn vm_remove_device(&self, plan: &MachinePlan, id: &str) -> Result<()> {
        let mut s = self.lock();
        s.calls.push(format!("vm_remove_device {id}"));
        Self::require_vmm(&s, plan)?;
        if !s.vms.contains_key(&plan.unit) {
            return Err(Self::api_error(&["Error from API", "VM is not created"]));
        }
        s.removed_devices.push((plan.unit.clone(), id.to_string()));
        Ok(())
    }

    async fn ensure_report_listener(&self, plan: &MachinePlan) -> Result<()> {
        let mut s = self.lock();
        s.calls.push("ensure_report_listener".into());
        s.listening
            .insert(plan.uid.clone(), plan.report_socket.clone());
        Ok(())
    }

    async fn guest_reported_installed(&self, plan: &MachinePlan) -> bool {
        self.lock().reported_installed.contains(&plan.uid)
    }

    async fn guest_reported_sealed(&self, plan: &MachinePlan) -> Vec<String> {
        self.lock()
            .reported_sealed
            .get(&plan.uid)
            .cloned()
            .unwrap_or_default()
    }

    async fn stop_report_listener(&self, plan: &MachinePlan) {
        let mut s = self.lock();
        s.listening.remove(&plan.uid);
        s.reported_installed.remove(&plan.uid);
        s.reported_sealed.remove(&plan.uid);
    }

    async fn ensure_attestation_signer(&self, plan: &MachinePlan) -> Result<()> {
        // A host that did not opt in plans no socket, so nothing starts.
        if plan.attestation_socket.is_none() {
            return Ok(());
        }
        let mut s = self.lock();
        s.calls.push("ensure_attestation_signer".into());
        // The socket is bound beside the vsock: without its directory,
        // `bind` fails with ENOENT.
        let Some(socket) = plan.attestation_socket.clone() else {
            return Ok(());
        };
        if !socket.parent().is_some_and(|d| s.dirs.contains(d)) {
            return Err(io_err(
                std::io::ErrorKind::NotFound,
                "vsock dir missing".into(),
            ));
        }
        // As the real one: a signer listening elsewhere is started again.
        if s.signing.contains_key(&plan.uid) && s.signer_sockets.get(&plan.uid) == Some(&socket) {
            return Ok(());
        }
        let subject = crate::attestation::signer_subject(plan).to_string();
        s.signing.insert(plan.uid.clone(), subject);
        s.signer_sockets.insert(plan.uid.clone(), socket);
        *s.signer_starts.entry(plan.uid.clone()).or_default() += 1;
        Ok(())
    }

    async fn stop_attestation_signer(&self, plan: &MachinePlan) {
        let mut s = self.lock();
        s.signing.remove(&plan.uid);
        s.signer_sockets.remove(&plan.uid);
    }

    async fn ensure_taps(&self, plan: &MachinePlan) -> Result<()> {
        let mut s = self.lock();
        s.calls.push("ensure_taps".into());
        for nic in &plan.nics {
            if !s.bridges.contains(&nic.bridge) {
                return Err(io_err(
                    std::io::ErrorKind::NotFound,
                    format!("bridge {} not found", nic.bridge),
                ));
            }
            s.taps.insert(nic.tap.clone(), nic.bridge.clone());
            if !nic.isolate {
                continue;
            }
            // As the real order: enslaved first, then isolated.
            if s.isolate_fails {
                let e = std::io::Error::from_raw_os_error(libc::EOPNOTSUPP);
                return Err(Error::Io(crate::host::tap_error(nic, &e)));
            }
            s.isolated.insert(nic.tap.clone());
        }
        Ok(())
    }

    async fn remove_taps(&self, plan: &MachinePlan) -> Result<()> {
        let mut s = self.lock();
        s.calls.push("remove_taps".into());
        for nic in &plan.nics {
            s.taps.remove(&nic.tap);
            s.isolated.remove(&nic.tap);
        }
        Ok(())
    }

    async fn unit_state(&self, name: &str) -> Result<Option<UnitState>> {
        Ok(self.lock().units.get(name).cloned())
    }

    async fn guest_slice_budget(&self) -> crate::provider::SliceBudget {
        self.lock().slice_budget.clone()
    }

    async fn unit_failure(&self, name: &str) -> Result<Option<String>> {
        let s = self.lock();
        if s.units.get(name) != Some(&UnitState::Failed) {
            return Ok(None);
        }
        Ok(s.unit_failures.get(name).cloned())
    }

    async fn start_unit(&self, spec: &UnitStart) -> Result<()> {
        let mut s = self.lock();
        s.calls.push(format!("start_unit {}", spec.name));
        if s.units.contains_key(&spec.name) {
            return Err(Error::Systemd(format!(
                "Unit {} was already loaded or has a fragment file.",
                spec.name
            )));
        }
        if let Some(env) = &spec.environment {
            // As on the host: an unsafe value is refused before any start.
            let text = env
                .render()
                .map_err(|e| io_err(std::io::ErrorKind::InvalidInput, e))?;
            s.env_files.insert(env.path.clone(), text);
        }
        if let Some(uid) = vfio_instance(&spec.name) {
            // Root's grant, as `vfio-grant` decides it: the request names a
            // device whose node is free or already this uid's, else the
            // unit fails and nothing changes.
            match Self::fake_grant(&mut s, uid) {
                Ok(()) => s.units.insert(spec.name.clone(), UnitState::Active),
                Err(why) => {
                    s.unit_failures.insert(spec.name.clone(), why);
                    s.units.insert(spec.name.clone(), UnitState::Failed)
                }
            };
            return Ok(());
        }
        s.units.insert(spec.name.clone(), UnitState::Active);
        Ok(())
    }

    async fn stop_unit(&self, name: &str) -> Result<()> {
        let mut s = self.lock();
        s.calls.push(format!("stop_unit {name}"));
        // Root's release: every group node this uid owns, declared or not,
        // goes back to root, unless the test made release fail. Only for an
        // active unit: systemd runs `ExecStop` for nothing else (review #15).
        if let Some(uid) = vfio_instance(name)
            && s.units.get(name) == Some(&UnitState::Active)
            && !s.release_fails
        {
            s.group_owners.retain(|_, owner| *owner != uid);
        }
        s.units.remove(name);
        s.unit_failures.remove(name);
        s.vms.remove(name);
        s.vm_vsocks.remove(name);
        s.legacy_tpms.remove(name);
        Ok(())
    }

    async fn list_units(&self, pattern: &str) -> Result<Vec<(String, UnitState)>> {
        let prefix = pattern.trim_end_matches('*');
        Ok(self
            .lock()
            .units
            .iter()
            .filter(|(n, _)| n.starts_with(prefix))
            .map(|(n, st)| (n.clone(), st.clone()))
            .collect())
    }

    async fn api_socket_ready(&self, plan: &MachinePlan) -> Result<bool> {
        Ok(self
            .lock()
            .units
            .get(&plan.unit)
            .is_some_and(UnitState::is_running))
    }

    async fn vmm_ping(&self, plan: &MachinePlan) -> Result<VmmPing> {
        let s = self.lock();
        Self::require_vmm(&s, plan)?;
        Ok(VmmPing {
            version: s.vmm_version.clone(),
            build_version: None,
        })
    }

    async fn vm_pause(&self, plan: &MachinePlan) -> Result<()> {
        let mut s = self.lock();
        s.calls.push("vm_pause".into());
        Self::require_vmm(&s, plan)?;
        match s.vms.get(&plan.unit) {
            Some(VmState::Running) => {
                s.vms.insert(plan.unit.clone(), VmState::Paused);
                Ok(())
            }
            _ => Err(Self::api_error(&["Error from API", "VM is not running"])),
        }
    }

    async fn vm_resume(&self, plan: &MachinePlan) -> Result<()> {
        let mut s = self.lock();
        s.calls.push("vm_resume".into());
        Self::require_vmm(&s, plan)?;
        match s.vms.get(&plan.unit) {
            Some(VmState::Paused) => {
                s.vms.insert(plan.unit.clone(), VmState::Running);
                Ok(())
            }
            _ => Err(Self::api_error(&["Error from API", "VM is not paused"])),
        }
    }

    async fn vm_send_migration(&self, plan: &MachinePlan, _url: &str) -> Result<()> {
        let mut s = self.lock();
        s.calls.push("vm_send_migration".into());
        Self::require_vmm(&s, plan)?;
        // The VM leaves; the VMM stays up with none (as Cloud Hypervisor v53 does).
        // Its devices shut down, unlinking the vsock's host end.
        Self::shut_down_vsock(&mut s, plan);
        s.vms.remove(&plan.unit);
        s.vm_vsocks.remove(&plan.unit);
        Ok(())
    }

    async fn vm_receive_migration(&self, plan: &MachinePlan, _url: &str) -> Result<()> {
        let mut s = self.lock();
        s.calls.push("vm_receive_migration".into());
        Self::require_vmm(&s, plan)?;
        if s.vms.contains_key(&plan.unit) {
            return Err(Self::api_error(&[
                "Error from API",
                "VM is already created",
            ]));
        }
        Self::configure_vsock(&mut s, plan);
        Self::bind_vsock(&mut s, plan, "The VM could not be restored")?;
        // Restored paused (ADR-0127 Decision 5).
        s.vms.insert(plan.unit.clone(), VmState::Paused);
        Ok(())
    }

    async fn migration_socket_ready(
        &self,
        _plan: &MachinePlan,
        path: &std::path::Path,
    ) -> Result<bool> {
        Ok(path.exists())
    }

    async fn vm_tap_macs(&self, plan: &MachinePlan) -> Result<Vec<(String, [u8; 6])>> {
        let s = self.lock();
        Self::require_vmm(&s, plan)?;
        Ok(plan
            .nics
            .iter()
            .filter_map(|n| s.tap_macs.get(&n.tap).map(|m| (n.tap.clone(), *m)))
            .collect())
    }

    async fn set_tap_mac(&self, tap: &str, mac: [u8; 6]) -> Result<()> {
        let mut s = self.lock();
        s.calls.push(format!("set_tap_mac {tap}"));
        if !s.taps.contains_key(tap) {
            return Err(io_err(
                std::io::ErrorKind::NotFound,
                format!("no tap {tap}"),
            ));
        }
        s.tap_macs.insert(tap.to_string(), mac);
        Ok(())
    }

    async fn empty_disk_for_move(&self, plan: &MachinePlan) -> Result<()> {
        let mut s = self.lock();
        s.calls.push("empty_disk_for_move".into());
        if !s.dirs.contains(&plan.machine_dir) {
            return Err(io_err(
                std::io::ErrorKind::NotFound,
                "machine directory missing".into(),
            ));
        }
        s.disks.insert(plan.os_disk.clone());
        Ok(())
    }

    async fn vm_info(&self, plan: &MachinePlan) -> Result<Option<VmInfo>> {
        let s = self.lock();
        Self::require_vmm(&s, plan)?;
        Ok(s.vms.get(&plan.unit).map(|state| VmInfo {
            config: banlieue_cloud_hypervisor::types::VmConfig {
                vsock: s.vm_vsocks.get(&plan.unit).map(|(socket, _)| {
                    banlieue_cloud_hypervisor::types::VsockConfig {
                        socket: socket.clone(),
                    }
                }),
                ..Default::default()
            },
            state: *state,
        }))
    }

    async fn remove_stale_vsock_socket(&self, plan: &MachinePlan) -> Result<()> {
        let mut s = self.lock();
        s.calls.push("remove_stale_vsock_socket".into());
        if let Some(path) = &plan.guest.vsock_socket {
            s.vsock_sockets.remove(path);
        }
        Ok(())
    }

    async fn vm_create(&self, plan: &MachinePlan) -> Result<()> {
        let mut s = self.lock();
        s.calls.push("vm_create".into());
        Self::require_vmm(&s, plan)?;
        // The VMM connects to swtpm at create; with no socket it refuses.
        // A legacy swtpm listens on the old path, not the one the VM config
        // names, so it counts as none.
        if let Some(t) = &plan.tpm
            && (!s.units.get(&t.unit).is_some_and(UnitState::is_running)
                || s.legacy_tpms.contains(&t.unit))
        {
            return Err(Self::api_error(&[
                "Error from API",
                "The VM could not be created",
                "Error creating TPM device",
            ]));
        }
        if s.vms.contains_key(&plan.unit) {
            return Err(Self::api_error(&[
                "Error from API",
                "The VM could not be created",
                "VM is already created",
            ]));
        }
        // The VMM opens each device's group node as the guest's uid: one it
        // does not own is refused, as by the kernel.
        for d in &plan.guest.devices {
            let address = d.path.file_name().map(|n| n.to_string_lossy().into_owned());
            let held = s
                .device_reports
                .values()
                .flat_map(|r| r.usable.iter())
                .any(|dev| {
                    Some(&dev.address) == address.as_ref()
                        && s.group_owners.get(&dev.group) == Some(&plan.host_uid)
                });
            if !held {
                return Err(Self::api_error(&[
                    "Error from API",
                    "The VM could not be created",
                    "Error opening VFIO group: Permission denied",
                ]));
            }
        }
        s.vm_devices.insert(
            plan.unit.clone(),
            plan.guest
                .devices
                .iter()
                .map(|d| (d.id.clone(), d.path.clone()))
                .collect(),
        );
        Self::configure_vsock(&mut s, plan);
        s.vms.insert(plan.unit.clone(), VmState::Created);
        Ok(())
    }

    async fn vm_boot(&self, plan: &MachinePlan) -> Result<()> {
        let mut s = self.lock();
        s.calls.push("vm_boot".into());
        Self::require_vmm(&s, plan)?;
        match s.vms.get(&plan.unit) {
            None => Err(Self::api_error(&["Error from API", "VM is not created"])),
            Some(VmState::Running) => {
                Err(Self::api_error(&["Error from API", "VM is already booted"]))
            }
            Some(_) => {
                Self::bind_vsock(&mut s, plan, "The VM could not boot")?;
                s.vms.insert(plan.unit.clone(), VmState::Running);
                Ok(())
            }
        }
    }

    async fn vm_power_button(&self, plan: &MachinePlan) -> Result<()> {
        let mut s = self.lock();
        s.calls.push("vm_power_button".into());
        Self::require_vmm(&s, plan)?;
        if s.vms.get(&plan.unit) != Some(&VmState::Running) {
            return Err(Self::api_error(&[
                "Error from API",
                "Error triggering power button",
                "VM is not running",
            ]));
        }
        // A cooperative guest shuts down; its devices shut down with it,
        // and the vsock's host end is unlinked.
        s.vms.insert(plan.unit.clone(), VmState::Shutdown);
        Self::shut_down_vsock(&mut s, plan);
        Ok(())
    }

    async fn ensure_address_watch(&self, plan: &MachinePlan) {
        let mut s = self.lock();
        s.calls.push("ensure_address_watch".into());
        for nic in &plan.nics {
            // As the real socket: binding needs the tap to exist, and a
            // failure is logged, not returned.
            if s.taps.contains_key(&nic.tap) {
                s.watching.insert(nic.tap.clone());
            }
        }
    }

    async fn stop_address_watch(&self, plan: &MachinePlan) {
        let mut s = self.lock();
        for nic in &plan.nics {
            s.watching.remove(&nic.tap);
            s.heard.remove(&nic.tap);
        }
    }

    async fn guest_addresses(&self, plan: &MachinePlan) -> Result<Vec<Ipv4Addr>> {
        let s = self.lock();
        let mut out = Vec::new();
        for nic in &plan.nics {
            let heard = if s.watching.contains(&nic.tap) {
                s.heard.get(&nic.tap).cloned().unwrap_or_default()
            } else {
                Vec::new()
            };
            for ip in heard {
                if !out.contains(&ip) {
                    out.push(ip);
                }
            }
            for (mac, bridge, ip) in &s.neighbours {
                if *mac == nic.mac && *bridge == nic.bridge && !out.contains(ip) {
                    out.push(*ip);
                }
            }
        }
        Ok(out)
    }
}
