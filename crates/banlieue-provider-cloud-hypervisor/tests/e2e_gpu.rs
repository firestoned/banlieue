// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! End to end on a real Cloud Hypervisor host with a GPU (ADR-0136,
//! roadmap 21): a machine whose spec names a device class gets the GPU
//! through VFIO, with its VMM still sandboxed as its own uid under Landlock,
//! and the vendor driver works in the guest. A second machine of the class
//! waits; a power cycle and a provider restart keep the assignment;
//! deleting the first hands the GPU to the second; deleting the second
//! returns it to root.
//!
//! The machines are created **directly**, as in `e2e_vtpm.rs`: this proves
//! the host side (assignment, root's grant, the VMM, release). The
//! `VirtualMachine` and Cluster API paths reach the same provider through
//! the controller.
//!
//! Runs **on the host, as root**: it reads the guests' serial logs, the
//! group node's owner and the VMM's API. `#[ignore]`d; a missing setting
//! fails loudly. Nothing about the host is in this file.
//!
//! ```sh
//! export KUBECONFIG=~/.kube/<cluster>.yaml
//! BANLIEUE_E2E_PROVIDER=<provider>          # this host's Provider
//! BANLIEUE_E2E_BOOT_IMAGE=<file>            # an Ubuntu cloud image in the class's cache
//! BANLIEUE_E2E_STORAGE_CLASS=<class>        # a host storage class name
//! BANLIEUE_E2E_NETWORK_CLASS=<class>        # a host network class with a route to the archive
//! BANLIEUE_E2E_STORAGE_DIR=<dir>            # that storage class's directory
//! BANLIEUE_E2E_DEVICE_CLASS=<class>         # a host device class holding exactly one GPU
//! BANLIEUE_E2E_GPU_DRIVER=<version>         # optional: the NVIDIA driver series (default below)
//!   cargo test -p banlieue-provider-cloud-hypervisor --test e2e_gpu -- --ignored --nocapture
//! ```
//!
//! The `VirtualMachine` test also needs banlieue-controller serving the
//! Provider's namespace, the Provider mapping an abstract device class to
//! the host's, and a VMImage ready on it:
//!
//! ```sh
//! BANLIEUE_E2E_VMIMAGE=<vmimage>             # ready on this Provider
//! BANLIEUE_E2E_VM_STORAGE_CLASS=<class>      # abstract classes the Provider maps
//! BANLIEUE_E2E_VM_NETWORK_CLASS=<class>
//! BANLIEUE_E2E_VM_DEVICE_CLASS=<class>       # mapped to BANLIEUE_E2E_DEVICE_CLASS
//! ```
//!
//! Or `make ch-gpu-e2e`.

mod common;

use common::{condition_true, required, wait_for_logged};
use std::path::{Path, PathBuf};
use std::time::Duration;

use banlieue_api::banlieue::{VMClass, VirtualMachine};
use banlieue_api::infrastructure::{CloudHypervisorMachine, CloudHypervisorMachineStatus};
use banlieue_provider_cloud_hypervisor::devices::{DEVICES_ASSIGNED, REASON_NO_FREE_DEVICE};
use banlieue_provider_cloud_hypervisor::host_config::HostConfig;
use k8s_openapi::api::core::v1::ConfigMap;
use kube::api::{Api, DeleteParams, Patch, PatchParams, PostParams};
use kube::{Client, ResourceExt};
use serde_json::json;

/// Root's grant, the VMM, then UEFI and cloud-init to `Ready`.
const READY_TIMEOUT: Duration = Duration::from_secs(6 * 60);
/// An apt update and an NVIDIA driver install inside the guest.
const DRIVER_TIMEOUT: Duration = Duration::from_secs(25 * 60);
/// Long enough to tell waiting from not yet looked at.
const WAIT_TIMEOUT: Duration = Duration::from_secs(2 * 60);
const STOP_TIMEOUT: Duration = Duration::from_secs(3 * 60);
const DELETE_TIMEOUT: Duration = Duration::from_secs(4 * 60);
/// How long the provider may be down and back before the check.
const RESTART_SETTLE: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_secs(5);
const OS_DISK_GIB: u32 = 30;
const MEMORY_MIB: u32 = 4096;
const HOST_CONFIG: &str = "/etc/banlieue/cloud-hypervisor.toml";
const PROVIDER_UNIT: &str = "banlieue-provider-cloud-hypervisor.service";
/// The NVIDIA driver series the guest installs, unless overridden: Ubuntu's
/// current server series. Older series (550, 570) are now transitional
/// packages pointing here, which a mirror can catch mid-change.
const DEFAULT_DRIVER: &str = "580-server";
/// The vendor id the guest's lspci must show.
const NVIDIA_VENDOR: &str = "10de";
/// Lines the guest writes to its serial console.
const MARK_LSPCI: &str = "BANLIEUE-GPU lspci";
const MARK_SMI: &str = "BANLIEUE-GPU nvidia-smi";
const MARK_KERNEL: &str = "BANLIEUE-GPU kernel";
/// `BANLIEUE-GPU install rc=<n>`: the driver install's exit code.
const MARK_INSTALL: &str = "BANLIEUE-GPU install rc=";
/// How much of a guest's serial console a failure prints.
const SERIAL_TAIL_LINES: usize = 60;
/// What `nvidia-smi -L` prints for a working GPU.
const SMI_GPU: &str = "GPU 0:";
/// A group node's mode while a guest holds it.
const HELD_MODE: u32 = 0o600;
const PERMISSION_BITS: u32 = 0o7777;

/// The guest reports what it sees on its serial console at every boot: its
/// kernel, the NVIDIA functions, and `nvidia-smi -L`. With `install_driver`,
/// the first boot installs the series' precompiled NVIDIA module package and
/// its userspace. The module package depends on the exact kernel it was built
/// for, so the guest gets a matching kernel, module and userspace however the
/// archive moves; nothing else pulls a newer kernel. The guest reports the
/// install's exit code and reboots into that kernel only if it succeeded, so
/// the report after the reboot is the driver working, across a guest reboot
/// with the device held, and a failed install fails the test at once.
fn user_data(install_driver: Option<&str>) -> String {
    let report = [
        "#!/bin/sh".to_string(),
        "exec > /dev/ttyS0 2>&1".to_string(),
        format!("echo \"{MARK_KERNEL} $(uname -r)\""),
        format!("echo \"{MARK_LSPCI} $(lspci -nn -d {NVIDIA_VENDOR}: | tr '\\n' ';')\""),
        "modprobe nvidia 2>/dev/null".to_string(),
        format!("echo \"{MARK_SMI} $(nvidia-smi -L 2>&1 | tr '\\n' ';')\""),
    ];
    let indent = |lines: &[String]| {
        lines
            .iter()
            .map(|l| format!("      {l}"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let mut out = format!(
        "#cloud-config\nwrite_files:\n  - path: /var/lib/cloud/scripts/per-boot/banlieue-gpu-report\n    \
         permissions: '0755'\n    content: |\n{}\n",
        indent(&report)
    );
    let Some(series) = install_driver else {
        return out;
    };
    let install = [
        "#!/bin/sh".to_string(),
        "exec > /dev/ttyS0 2>&1".to_string(),
        "export DEBIAN_FRONTEND=noninteractive".to_string(),
        "apt-get -q -o Acquire::Retries=5 update".to_string(),
        format!(
            "apt-get -y -q -o Acquire::Retries=5 install linux-modules-nvidia-{series}-generic \
             nvidia-utils-{series}"
        ),
        "rc=$?".to_string(),
        format!("echo \"{MARK_INSTALL}$rc\""),
        "[ \"$rc\" -eq 0 ] && touch /run/banlieue-gpu-reboot".to_string(),
    ];
    out.push_str(&format!(
        "  - path: /usr/local/sbin/banlieue-gpu-install\n    permissions: '0755'\n    \
         content: |\n{}\nruncmd:\n  - /usr/local/sbin/banlieue-gpu-install\npower_state:\n  \
         mode: reboot\n  condition: [test, -f, /run/banlieue-gpu-reboot]\n",
        indent(&install)
    ));
    out
}

/// What a guest's serial console says about its driver: `Some(Ok(line))`
/// once `nvidia-smi` lists the GPU, `Some(Err(why))` once the install has
/// failed, `None` while neither.
fn driver_outcome(serial: &str) -> Option<Result<String, String>> {
    if let Some(line) = serial
        .lines()
        .find(|l| l.contains(MARK_SMI) && l.contains(SMI_GPU))
    {
        return Some(Ok(line.to_string()));
    }
    let rc = serial
        .lines()
        .find_map(|l| l.split(MARK_INSTALL).nth(1))
        .map(str::trim)?;
    (rc != "0").then(|| Err(format!("the guest's driver install exited {rc}")))
}

/// The last lines of a guest's serial console, for a failure's report.
fn serial_tail(serial: &str) -> String {
    let lines: Vec<&str> = serial.lines().collect();
    lines[lines.len().saturating_sub(SERIAL_TAIL_LINES)..].join("\n")
}

/// Wait for the driver in the guest whose serial console is `serial`; on a
/// failed install, fail at once with the console's tail.
async fn wait_for_driver(what: &str, serial: &Path) -> String {
    let outcome = wait_for_logged(POLL, what, DRIVER_TIMEOUT, || async {
        driver_outcome(&std::fs::read_to_string(serial).unwrap_or_default())
    })
    .await;
    match outcome {
        Ok(line) => line,
        Err(why) => panic!(
            "{why}; the guest's serial console:\n{}",
            serial_tail(&std::fs::read_to_string(serial).unwrap_or_default())
        ),
    }
}

/// Print each guest's console tail before a failed test deletes it, so the
/// failure says why.
fn report_consoles(storage_dir: &Path, uids: &[String]) {
    for uid in uids {
        let serial =
            std::fs::read_to_string(storage_dir.join(uid).join("serial.log")).unwrap_or_default();
        println!("--- serial console of machine {uid} (last {SERIAL_TAIL_LINES} lines) ---");
        println!("{}", serial_tail(&serial));
    }
}

#[test]
fn the_driver_outcome_is_read_from_the_console() {
    assert_eq!(driver_outcome(""), None);
    assert_eq!(driver_outcome("BANLIEUE-GPU install rc=0\n"), None);
    assert!(matches!(
        driver_outcome("BANLIEUE-GPU install rc=100\n"),
        Some(Err(ref why)) if why.contains("100")
    ));
    let ok = "BANLIEUE-GPU install rc=0\nBANLIEUE-GPU nvidia-smi GPU 0: NVIDIA X (UUID: u);";
    assert!(matches!(driver_outcome(ok), Some(Ok(ref l)) if l.contains("GPU 0:")));
}

/// The recipe the live run proved: a report at every boot, and with a
/// driver, the install and one reboot into the kernel it brings.
#[test]
fn the_guest_recipe_reports_every_boot_and_installs_then_reboots() {
    let plain = user_data(None);
    assert!(plain.starts_with("#cloud-config\n"));
    assert!(plain.contains("/var/lib/cloud/scripts/per-boot/banlieue-gpu-report"));
    assert!(
        !plain.contains("power_state"),
        "no reboot without an install"
    );
    let driver = user_data(Some(DEFAULT_DRIVER));
    assert!(
        driver.contains("install linux-modules-nvidia-580-server-generic nvidia-utils-580-server")
    );
    assert!(
        !driver.contains("linux-generic"),
        "the module package picks the kernel"
    );
    assert!(driver.contains(
        "power_state:\n  mode: reboot\n  condition: [test, -f, /run/banlieue-gpu-reboot]"
    ));
    if std::env::var_os("BANLIEUE_E2E_PRINT_USER_DATA").is_some() {
        println!("{driver}");
    }
}

struct Setup {
    machines: Api<CloudHypervisorMachine>,
    provider: String,
    image: String,
    storage_class: String,
    network_class: String,
    storage_dir: PathBuf,
    device_class: String,
    config: HostConfig,
}

impl Setup {
    fn machine(&self, name: &str, user_data: &str) -> CloudHypervisorMachine {
        serde_json::from_value(json!({
            "apiVersion": "infrastructure.banlieue.io/v1alpha1",
            "kind": "CloudHypervisorMachine",
            "metadata": { "name": name, "namespace": self.config.provider.namespace },
            "spec": {
                "providerRef": { "name": self.provider },
                "cpus": { "boot": 2 },
                "memory": { "sizeMiB": MEMORY_MIB },
                "storageClass": self.storage_class,
                "bootSource": { "kind": "image", "image": self.image },
                "osDiskSizeGiB": OS_DISK_GIB,
                "nics": [{
                    "name": "eth0",
                    "networkClass": self.network_class,
                    "ipam": banlieue_api::common::IpamSpec::default(),
                }],
                "userData": user_data,
                "devices": [{ "name": "gpu0", "deviceClass": self.device_class }],
            }
        }))
        .expect("a valid CloudHypervisorMachine")
    }

    async fn status(&self, name: &str) -> Option<CloudHypervisorMachineStatus> {
        self.machines.get(name).await.ok()?.status
    }

    fn serial_log(&self, uid: &str) -> String {
        std::fs::read_to_string(self.storage_dir.join(uid).join("serial.log")).unwrap_or_default()
    }

    async fn delete(&self, name: &str) {
        let _ = self.machines.delete(name, &DeleteParams::default()).await;
        wait_for_logged(
            POLL,
            &format!("{name} to be gone"),
            DELETE_TIMEOUT,
            || async {
                self.machines
                    .get_opt(name)
                    .await
                    .ok()?
                    .is_none()
                    .then_some(())
            },
        )
        .await;
    }
}

fn reason(st: &CloudHypervisorMachineStatus, kind: &str) -> Option<String> {
    st.conditions
        .iter()
        .find(|c| c.type_ == kind)
        .map(|c| c.reason.clone())
}

/// `(uid, gid, mode)` of a device node, not following a link.
fn owner(node: &Path) -> (u32, u32, u32) {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::symlink_metadata(node).expect("the group node");
    (m.uid(), m.gid(), m.mode() & PERMISSION_BITS)
}

/// A unit's `MainPID`, or 0.
fn main_pid(unit: &str) -> u32 {
    let out = std::process::Command::new("systemctl")
        .args(["show", "--property=MainPID", "--value", unit])
        .output()
        .expect("systemctl");
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse()
        .unwrap_or(0)
}

/// The real uid a process runs as.
fn process_uid(pid: u32) -> u32 {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).expect("the VMM's status");
    status
        .lines()
        .find_map(|l| l.strip_prefix("Uid:"))
        .and_then(|l| l.split_whitespace().next())
        .and_then(|u| u.parse().ok())
        .expect("a Uid line")
}

/// `vm.info` from the VMM's own API, as root.
fn vm_info(run_root: &Path, host_uid: u32) -> serde_json::Value {
    let sock = run_root.join(host_uid.to_string()).join("api.sock");
    let out = std::process::Command::new("curl")
        .args(["-sf", "--unix-socket"])
        .arg(&sock)
        .arg("http://localhost/api/v1/vm.info")
        .output()
        .expect("curl");
    serde_json::from_slice(&out.stdout).expect("vm.info JSON")
}

async fn set_power(machines: &Api<CloudHypervisorMachine>, name: &str, state: &str) {
    machines
        .patch(
            name,
            &PatchParams::default(),
            &Patch::Merge(json!({ "spec": { "desiredPowerState": state } })),
        )
        .await
        .expect("setting the power state");
}

fn unit_active(unit: &str) -> bool {
    std::process::Command::new("systemctl")
        .args(["is-active", "--quiet", unit])
        .status()
        .is_ok_and(|s| s.success())
}

#[tokio::test]
#[ignore = "needs a Cloud Hypervisor GPU host running banlieue, as root: see the module docs"]
async fn a_gpu_is_granted_used_shared_in_turn_and_released() {
    let device_class = required("BANLIEUE_E2E_DEVICE_CLASS");
    let config = HostConfig::load(Path::new(HOST_CONFIG)).expect("the host config");
    assert!(
        config
            .device_classes
            .get(&device_class)
            .is_some_and(|a| a.len() == 1),
        "{device_class} must be a host device class with exactly one device"
    );
    let client = Client::try_default().await.expect("a reachable cluster");
    let s = Setup {
        machines: Api::namespaced(client, &config.provider.namespace),
        provider: required("BANLIEUE_E2E_PROVIDER"),
        image: required("BANLIEUE_E2E_BOOT_IMAGE"),
        storage_class: required("BANLIEUE_E2E_STORAGE_CLASS"),
        network_class: required("BANLIEUE_E2E_NETWORK_CLASS"),
        storage_dir: PathBuf::from(required("BANLIEUE_E2E_STORAGE_DIR")),
        device_class,
        config,
    };
    let driver = std::env::var("BANLIEUE_E2E_GPU_DRIVER").unwrap_or_else(|_| DEFAULT_DRIVER.into());
    let run = std::process::id();
    let a = format!("e2e-gpu-a-{run}");
    let b = format!("e2e-gpu-b-{run}");

    let outcome = async {
        // --- A: granted, sandboxed, and the driver works -------------------
        s.machines
            .create(
                &PostParams::default(),
                &s.machine(&a, &user_data(Some(&driver))),
            )
            .await
            .expect("creating A");
        let st = wait_for_logged(POLL, "A Ready with its device", READY_TIMEOUT, || async {
            let st = s.status(&a).await?;
            (condition_true(&st.conditions, "Ready")
                && condition_true(&st.conditions, DEVICES_ASSIGNED))
            .then_some(st)
        })
        .await;
        let a_uid = st.host_uid.expect("A's guest uid");
        let reserved = st.devices.first().expect("A's reservation").clone();
        let node = PathBuf::from(format!("/dev/vfio/{}", reserved.iommu_group));
        println!(
            "A: guest uid {a_uid}, {} in IOMMU group {}",
            reserved.address, reserved.iommu_group
        );
        assert_eq!(
            owner(&node),
            (a_uid, a_uid, HELD_MODE),
            "root granted A's uid the group"
        );

        let vmm = format!("banlieue-ch@{a_uid}.service");
        let pid = main_pid(&vmm);
        assert_eq!(
            process_uid(pid),
            a_uid,
            "the VMM runs as the guest's own uid"
        );
        let info = vm_info(&s.config.paths.run_root, a_uid);
        assert_eq!(info["config"]["landlock_enable"], true, "Landlock is on");
        let devices = info["config"]["devices"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        assert!(
            devices.iter().any(|d| d["path"]
                .as_str()
                .is_some_and(|p| p.ends_with(&reserved.address))),
            "the VMM has the device: {devices:?}"
        );

        let machine_uid = s.machines.get(&a).await.expect("A").uid().expect("A's UID");
        let smi = wait_for_driver(
            "nvidia-smi in A's guest",
            &s.storage_dir.join(&machine_uid).join("serial.log"),
        )
        .await;
        println!("A: {smi}");
        let lspci = s.serial_log(&machine_uid);
        assert!(
            lspci
                .lines()
                .any(|l| l.contains(MARK_LSPCI) && l.contains(NVIDIA_VENDOR)),
            "A's guest lists the NVIDIA function"
        );

        // --- B waits ---------------------------------------------------------
        s.machines
            .create(&PostParams::default(), &s.machine(&b, &user_data(None)))
            .await
            .expect("creating B");
        let st_b = wait_for_logged(POLL, "B waiting for the device", WAIT_TIMEOUT, || async {
            let st = s.status(&b).await?;
            (reason(&st, DEVICES_ASSIGNED).as_deref() == Some(REASON_NO_FREE_DEVICE)).then_some(st)
        })
        .await;
        assert!(st_b.devices.is_empty(), "B reserved nothing");
        if let Some(b_uid) = st_b.host_uid {
            assert!(
                !unit_active(&format!("banlieue-ch@{b_uid}.service")),
                "B's VMM never started"
            );
        }

        // --- A's power cycle keeps the assignment ----------------------------
        set_power(&s.machines, &a, "PoweredOff").await;
        wait_for_logged(POLL, "A powered off", STOP_TIMEOUT, || async {
            let st = s.status(&a).await?;
            (st.observed_power_state == Some(banlieue_api::common::PowerState::PoweredOff))
                .then_some(())
        })
        .await;
        assert_eq!(owner(&node).0, a_uid, "a powered-off A keeps the group");
        assert_eq!(
            s.status(&a).await.expect("A").devices,
            vec![reserved.clone()]
        );
        assert!(
            s.status(&b).await.expect("B").devices.is_empty(),
            "B still waits while A is off"
        );
        set_power(&s.machines, &a, "PoweredOn").await;
        wait_for_logged(POLL, "A Ready again", READY_TIMEOUT, || async {
            let st = s.status(&a).await?;
            (condition_true(&st.conditions, "Ready")
                && condition_true(&st.conditions, DEVICES_ASSIGNED))
            .then_some(())
        })
        .await;

        // --- a provider restart changes nothing --------------------------------
        let pid = main_pid(&vmm);
        let restarted = std::process::Command::new("systemctl")
            .args(["restart", PROVIDER_UNIT])
            .status()
            .expect("systemctl");
        assert!(restarted.success(), "restarting the provider");
        tokio::time::sleep(RESTART_SETTLE).await;
        let st = s.status(&a).await.expect("A");
        assert!(condition_true(&st.conditions, "Ready"), "A stays Ready");
        assert_eq!(
            st.devices,
            vec![reserved.clone()],
            "A keeps its reservation"
        );
        assert_eq!(main_pid(&vmm), pid, "A's VMM was not restarted");
        assert_eq!(owner(&node).0, a_uid, "A keeps the group");

        // --- deleting A hands the GPU to B --------------------------------------
        s.delete(&a).await;
        let st_b = wait_for_logged(POLL, "B Ready with the device", READY_TIMEOUT, || async {
            let st = s.status(&b).await?;
            (condition_true(&st.conditions, "Ready")
                && condition_true(&st.conditions, DEVICES_ASSIGNED))
            .then_some(st)
        })
        .await;
        let b_uid = st_b.host_uid.expect("B's guest uid");
        assert_eq!(
            st_b.devices.first().map(|d| &d.address),
            Some(&reserved.address)
        );
        assert_eq!(
            owner(&node),
            (b_uid, b_uid, HELD_MODE),
            "the group is B's now"
        );
        assert!(
            !unit_active(&format!("banlieue-vfio@{a_uid}.service")),
            "A's grant is gone"
        );
        let b_machine = s.machines.get(&b).await.expect("B").uid().expect("B's UID");
        wait_for_logged(POLL, "B's guest to list the GPU", READY_TIMEOUT, || async {
            s.serial_log(&b_machine)
                .lines()
                .any(|l| l.contains(MARK_LSPCI) && l.contains(NVIDIA_VENDOR))
                .then_some(())
        })
        .await;

        // --- deleting B returns it to root -------------------------------------
        s.delete(&b).await;
        let (uid, gid, mode) = owner(&node);
        assert_eq!((uid, gid), (0, 0), "the group is root's again");
        assert_eq!(mode & 0o077, 0, "no group or other bits");
        assert!(
            !unit_active(&format!("banlieue-vfio@{b_uid}.service")),
            "B's grant is gone"
        );
        println!("released; {} is root's again", node.display());
    };
    // Delete whatever happened, then report: a failed check must not leave a
    // machine holding the GPU.
    let checked = futures::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(outcome)).await;
    if checked.is_err() {
        let mut uids = Vec::new();
        for name in [&a, &b] {
            if let Ok(Some(m)) = s.machines.get_opt(name).await {
                uids.extend(m.uid());
            }
        }
        report_consoles(&s.storage_dir, &uids);
    }
    for name in [&a, &b] {
        s.delete(name).await;
    }
    if let Err(panic) = checked {
        std::panic::resume_unwind(panic);
    }
}

/// The VirtualMachine path (ADR-0136 Decisions 3, 4 and 9): the class names
/// an abstract device class, the controller resolves it through the
/// Provider and the scheduler places the VM only where a device is free; a
/// second VM of the class is refused placement while the GPU is taken.
#[tokio::test]
#[ignore = "needs a Cloud Hypervisor GPU host, banlieue-controller and a mapped device class: see the module docs"]
async fn a_virtual_machine_gets_a_gpu_through_its_class() {
    let host_class = required("BANLIEUE_E2E_DEVICE_CLASS");
    let config = HostConfig::load(Path::new(HOST_CONFIG)).expect("the host config");
    let storage_dir = PathBuf::from(required("BANLIEUE_E2E_STORAGE_DIR"));
    let image = required("BANLIEUE_E2E_VMIMAGE");
    let storage_class = required("BANLIEUE_E2E_VM_STORAGE_CLASS");
    let network_class = required("BANLIEUE_E2E_VM_NETWORK_CLASS");
    let device_class = required("BANLIEUE_E2E_VM_DEVICE_CLASS");
    let driver = std::env::var("BANLIEUE_E2E_GPU_DRIVER").unwrap_or_else(|_| DEFAULT_DRIVER.into());
    let ns = config.provider.namespace.clone();
    let client = Client::try_default().await.expect("a reachable cluster");
    let classes: Api<VMClass> = Api::all(client.clone());
    let vms: Api<VirtualMachine> = Api::namespaced(client.clone(), &ns);
    let maps: Api<ConfigMap> = Api::namespaced(client.clone(), &ns);
    let machines: Api<CloudHypervisorMachine> = Api::namespaced(client, &ns);
    let run = std::process::id();
    let class = format!("e2e-gpu-{run}");
    let (a, b) = (format!("e2e-gpu-vm-a-{run}"), format!("e2e-gpu-vm-b-{run}"));

    let class_obj: VMClass = serde_json::from_value(json!({
        "apiVersion": "banlieue.io/v1alpha1",
        "kind": "VMClass",
        "metadata": { "name": class },
        "spec": {
            "hardware": {
                "cpus": 2,
                "memoryMiB": MEMORY_MIB,
                "disks": [{ "name": "os", "sizeGiB": OS_DISK_GIB, "storageClass": storage_class }],
                "devices": [{ "name": "gpu0", "deviceClass": device_class }],
            },
            "network": { "interfaces": [{ "name": "eth0", "networkClass": network_class, "ipam": {} }] },
            "firmware": "efi",
        }
    }))
    .expect("a valid VMClass");
    classes
        .create(&PostParams::default(), &class_obj)
        .await
        .expect("creating the VMClass");
    let map: ConfigMap = serde_json::from_value(json!({
        "apiVersion": "v1",
        "kind": "ConfigMap",
        "metadata": { "name": class, "namespace": ns },
        "data": { "user-data": user_data(Some(&driver)) },
    }))
    .expect("a valid ConfigMap");
    maps.create(&PostParams::default(), &map)
        .await
        .expect("creating the user data");
    let vm = |name: &str| -> VirtualMachine {
        serde_json::from_value(json!({
            "apiVersion": "banlieue.io/v1alpha1",
            "kind": "VirtualMachine",
            "metadata": { "name": name, "namespace": ns },
            "spec": {
                "classRef": { "name": class },
                "imageRef": { "name": image },
                "desiredPowerState": "PoweredOn",
                "userData": { "configMapRef": { "name": class } },
            }
        }))
        .expect("a valid VirtualMachine")
    };

    let outcome = async {
        vms.create(&PostParams::default(), &vm(&a))
            .await
            .expect("creating VM A");
        wait_for_logged(POLL, "VM A Ready", READY_TIMEOUT, || async {
            let v = vms.get(&a).await.ok()?;
            condition_true(&v.status?.conditions, "Ready").then_some(())
        })
        .await;
        let machine_name = vms
            .get(&a)
            .await
            .expect("VM A")
            .status
            .and_then(|s| s.infrastructure_ref)
            .map(|r| r.name)
            .expect("VM A's machine");
        let machine = machines.get(&machine_name).await.expect("VM A's machine");
        assert_eq!(
            machine
                .spec
                .devices
                .first()
                .map(|d| d.device_class.as_str()),
            Some(host_class.as_str()),
            "the abstract class resolved to the host's"
        );
        let st = machine.status.clone().expect("machine status");
        assert!(
            condition_true(&st.conditions, DEVICES_ASSIGNED),
            "DevicesAssigned"
        );
        let reserved = st.devices.first().expect("a reservation").clone();
        println!(
            "VM A: machine {machine_name}, {} in IOMMU group {}",
            reserved.address, reserved.iommu_group
        );
        let uid = machine.uid().expect("the machine's UID");
        let serial = storage_dir.join(&uid).join("serial.log");
        let smi = wait_for_driver("nvidia-smi in VM A", &serial).await;
        println!("VM A: {smi}");

        // The scheduler never assumes a device: with the GPU taken, a second
        // VM of the class is not placed.
        vms.create(&PostParams::default(), &vm(&b))
            .await
            .expect("creating VM B");
        let why = wait_for_logged(POLL, "VM B refused placement", WAIT_TIMEOUT, || async {
            let st = vms.get(&b).await.ok()?.status?;
            st.conditions
                .iter()
                .find(|c| c.type_ == "Scheduled" && c.status == "False")
                .filter(|c| c.message.contains("no free device"))
                .map(|c| c.message.clone())
        })
        .await;
        println!("VM B: {why}");
        assert!(
            vms.get(&b)
                .await
                .expect("VM B")
                .status
                .and_then(|s| s.infrastructure_ref)
                .is_none(),
            "no machine for VM B"
        );
    };
    let checked = futures::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(outcome)).await;
    if checked.is_err() {
        let mut uids = Vec::new();
        for name in [&a, &b] {
            let machine = vms
                .get_opt(name)
                .await
                .ok()
                .flatten()
                .and_then(|v| v.status?.infrastructure_ref)
                .map(|r| r.name);
            if let Some(m) = machine
                && let Ok(Some(m)) = machines.get_opt(&m).await
            {
                uids.extend(m.uid());
            }
        }
        report_consoles(&storage_dir, &uids);
    }
    for name in [&a, &b] {
        let _ = vms.delete(name, &DeleteParams::default()).await;
    }
    for name in [&a, &b] {
        wait_for_logged(
            POLL,
            &format!("{name} to be gone"),
            DELETE_TIMEOUT,
            || async { vms.get_opt(name).await.ok()?.is_none().then_some(()) },
        )
        .await;
    }
    let _ = maps.delete(&class, &DeleteParams::default()).await;
    let _ = classes.delete(&class, &DeleteParams::default()).await;
    if let Err(panic) = checked {
        std::panic::resume_unwind(panic);
    }
}
