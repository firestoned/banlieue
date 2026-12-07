// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Request and response types for the endpoints banlieue uses.
//!
//! Hand-written, not generated, and limited to what is actually sent or read
//! (ADR-0061 Decision 1). `spec_tests.rs` checks every field sent against the
//! pinned upstream document.
//!
//! # Requests are built from a plan, not by hand
//!
//! A `vm.create` body is only obtainable through [`VmConfigRequest::for_guest`],
//! which fills in three things the caller cannot turn off
//! (ADR-0061 Decision 4):
//!
//! - `image_type: Raw` on every disk. Left to auto-detection, v53 disables
//!   sector-0 writes on a raw disk, which breaks partitioning.
//! - `nested: false`. v53 turns nested virtualization on by default, and this
//!   provider targets bare-metal hosts that must not offer it.
//! - a virtio-rng device fed from `/dev/urandom`.
//!
//! # Responses are tolerant
//!
//! Decoded types ignore fields they do not know, and unknown VM states map to
//! [`VmState::Unknown`], so a newer VMM does not break decoding.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Bytes in one MiB, for converting the plan's memory size to the API's.
const BYTES_PER_MIB: u64 = 1024 * 1024;
/// The guest's vsock CID. Hybrid vsock connects the guest to a Unix socket
/// on the host, so the CID is local to one VM and needs no allocation; 3
/// is the lowest the VMM accepts (0–2 are reserved).
pub const VSOCK_GUEST_CID: u64 = 3;
/// Entropy source for the guest's virtio-rng device.
const RNG_SOURCE: &str = "/dev/urandom";

/// Everything the provider decides about one guest, before it is encoded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GuestPlan {
    /// Firmware image to boot (`CLOUDHV.fd`).
    pub firmware: PathBuf,
    /// vCPUs at boot.
    pub boot_vcpus: u32,
    /// Hotplug ceiling. Raised to `boot_vcpus` if lower.
    pub max_vcpus: u32,
    /// Guest memory in MiB.
    pub memory_mib: u64,
    /// Back guest memory with hugepages.
    pub hugepages: bool,
    /// Disks in boot order: OS disk first (roadmap 09 Gotchas).
    pub disks: Vec<PlannedDisk>,
    /// Network interfaces.
    pub nics: Vec<PlannedNic>,
    /// Host PCI functions passed through with VFIO (ADR-0136): each by its
    /// sysfs path. The VMM's own Landlock rule covers the device and its
    /// IOMMU group on a release with cloud-hypervisor#9405 (v55.0 and later).
    pub devices: Vec<PlannedDevice>,
    /// swtpm control socket, when the guest has a vTPM.
    pub tpm_socket: Option<PathBuf>,
    /// Host end of the guest's vsock device (ADR-0065 Decision 5): a guest
    /// connecting to host port `P` reaches `<socket>_P`. Under Landlock the
    /// VMM may write to the socket's directory, so it holds nothing else.
    pub vsock_socket: Option<PathBuf>,
    /// SMBIOS system UUID (type 1). Without one the VMM writes zeros, which
    /// Linux drops, so the guest has no `/sys/class/dmi/id/product_uuid`.
    pub system_uuid: Option<String>,
    /// File the serial console is written to.
    pub serial_file: PathBuf,
    /// Enable the VMM's Landlock sandbox (ADR-0063 Decision 3).
    pub landlock: bool,
}

/// One disk in a [`GuestPlan`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlannedDisk {
    /// Device id. `vm.remove-device` takes it, so it must be stable.
    pub id: String,
    /// Path of the raw image on the host.
    pub path: PathBuf,
    /// Attach read-only.
    pub readonly: bool,
}

/// One network interface in a [`GuestPlan`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlannedNic {
    /// Device id.
    pub id: String,
    /// Existing tap device, created by the provider (ADR-0063 Decision 4).
    pub tap: String,
    /// Guest MAC address.
    pub mac: String,
}

/// One passed-through PCI function in a [`GuestPlan`] (ADR-0136).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlannedDevice {
    /// Device id, the machine's `spec.devices[].name`.
    pub id: String,
    /// `/sys/bus/pci/devices/<address>`.
    pub path: PathBuf,
}

/// Where a tap's sysfs directory really lives. `/sys/class/net/<tap>` is a
/// symlink here, and Landlock checks the resolved path, so a rule on the
/// symlink does not match.
const SYSFS_VIRTUAL_NET: &str = "/sys/devices/virtual/net";
/// Landlock access string for read-only.
const LANDLOCK_READ: &str = "r";
/// Landlock access string for write, which includes removing a file.
const LANDLOCK_WRITE: &str = "w";

// ----------------------------------------------------------------------
// vm.create
// ----------------------------------------------------------------------

/// A `vm.create` body. Constructed only by [`VmConfigRequest::for_guest`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct VmConfigRequest {
    cpus: CpusRequest,
    memory: MemoryRequest,
    payload: PayloadRequest,
    disks: Vec<DiskRequest>,
    net: Vec<NetRequest>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    devices: Vec<DeviceRequest>,
    rng: RngRequest,
    serial: ConsoleRequest,
    console: ConsoleRequest,
    #[serde(skip_serializing_if = "Option::is_none")]
    tpm: Option<TpmRequest>,
    #[serde(skip_serializing_if = "Option::is_none")]
    vsock: Option<VsockRequest>,
    #[serde(skip_serializing_if = "Option::is_none")]
    platform: Option<PlatformRequest>,
    landlock_enable: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    landlock_rules: Vec<LandlockRule>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
struct LandlockRule {
    path: PathBuf,
    access: &'static str,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
struct CpusRequest {
    boot_vcpus: u32,
    max_vcpus: u32,
    nested: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
struct MemoryRequest {
    size: u64,
    hugepages: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
struct PayloadRequest {
    firmware: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
struct DiskRequest {
    id: String,
    path: PathBuf,
    readonly: bool,
    image_type: ImageType,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
struct NetRequest {
    id: String,
    tap: String,
    mac: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
struct DeviceRequest {
    id: String,
    path: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
struct RngRequest {
    src: &'static str,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
struct ConsoleRequest {
    mode: ConsoleMode,
    #[serde(skip_serializing_if = "Option::is_none")]
    file: Option<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
struct TpmRequest {
    socket: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
struct VsockRequest {
    cid: u64,
    socket: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
struct PlatformRequest {
    system_uuid: String,
}

/// Where a console or serial port goes. Only the modes banlieue uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
enum ConsoleMode {
    Off,
    File,
}

impl VmConfigRequest {
    /// The `vm.create` body for `plan`, with the invariants in the module
    /// docs applied.
    #[must_use]
    pub fn for_guest(plan: &GuestPlan) -> Self {
        Self {
            cpus: CpusRequest {
                boot_vcpus: plan.boot_vcpus,
                max_vcpus: plan.max_vcpus.max(plan.boot_vcpus),
                nested: false,
            },
            memory: MemoryRequest {
                size: plan.memory_mib.saturating_mul(BYTES_PER_MIB),
                hugepages: plan.hugepages,
            },
            payload: PayloadRequest {
                firmware: plan.firmware.clone(),
            },
            disks: plan
                .disks
                .iter()
                .map(|d| DiskRequest {
                    id: d.id.clone(),
                    path: d.path.clone(),
                    readonly: d.readonly,
                    image_type: ImageType::Raw,
                })
                .collect(),
            net: plan
                .nics
                .iter()
                .map(|n| NetRequest {
                    id: n.id.clone(),
                    tap: n.tap.clone(),
                    mac: n.mac.clone(),
                })
                .collect(),
            devices: plan
                .devices
                .iter()
                .map(|d| DeviceRequest {
                    id: d.id.clone(),
                    path: d.path.clone(),
                })
                .collect(),
            rng: RngRequest { src: RNG_SOURCE },
            serial: ConsoleRequest {
                mode: ConsoleMode::File,
                file: Some(plan.serial_file.clone()),
            },
            console: ConsoleRequest {
                mode: ConsoleMode::Off,
                file: None,
            },
            tpm: plan
                .tpm_socket
                .as_ref()
                .map(|s| TpmRequest { socket: s.clone() }),
            vsock: plan.vsock_socket.as_ref().map(|s| VsockRequest {
                cid: VSOCK_GUEST_CID,
                socket: s.clone(),
            }),
            platform: plan.system_uuid.as_ref().map(|u| PlatformRequest {
                system_uuid: u.clone(),
            }),
            landlock_enable: plan.landlock,
            landlock_rules: plan.landlock_rules(),
        }
    }
}

impl GuestPlan {
    /// The extra Landlock rules the VMM needs; none without Landlock.
    ///
    /// Each tap's sysfs directory, read-only: v53 reads a tap's flags there
    /// when it opens it. And write on the vsock socket's directory: a reboot
    /// recreates the vsock device, which unlinks the socket before binding it
    /// again, and the VMM's own rule allows creating a socket there but not
    /// removing one. The socket must therefore be in a directory of its own.
    fn landlock_rules(&self) -> Vec<LandlockRule> {
        if !self.landlock {
            return Vec::new();
        }
        let taps = self.nics.iter().map(|n| LandlockRule {
            path: PathBuf::from(SYSFS_VIRTUAL_NET).join(&n.tap),
            access: LANDLOCK_READ,
        });
        let vsock = self.vsock_dir().map(|dir| LandlockRule {
            path: dir.to_path_buf(),
            access: LANDLOCK_WRITE,
        });
        taps.chain(vsock).collect()
    }

    /// The directory holding the vsock socket, when the guest has one.
    fn vsock_dir(&self) -> Option<&Path> {
        self.vsock_socket.as_deref().and_then(Path::parent)
    }

    /// Whether a VMM created from this plan can unlink its vsock socket,
    /// which a guest-initiated reboot needs to bind it again.
    #[must_use]
    pub fn vmm_can_unlink_vsock(&self) -> bool {
        let Some(dir) = self.vsock_dir() else {
            return true;
        };
        !self.landlock
            || self
                .landlock_rules()
                .iter()
                .any(|r| r.path == dir && r.access == LANDLOCK_WRITE)
    }
}

// ----------------------------------------------------------------------
// Responses
// ----------------------------------------------------------------------

/// Disk image format, as the VMM names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ImageType {
    /// Raw image. The only type banlieue sends.
    Raw,
    /// Fixed VHD.
    FixedVhd,
    /// QCOW2.
    Qcow2,
    /// VHDX.
    Vhdx,
    /// The VMM could not tell.
    Unknown,
}

/// The run state of a VM.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
pub enum VmState {
    /// Created, not booted.
    Created,
    /// Running.
    Running,
    /// Shut down; the VMM process is still up.
    Shutdown,
    /// Paused.
    Paused,
    /// A state this client does not know. A newer VMM may add some.
    #[serde(other)]
    Unknown,
}

/// `vmm.ping` response.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct VmmPing {
    /// Semantic version, for example `55.0.0`.
    pub version: String,
    /// Build tag, for example `v55.0`.
    #[serde(default)]
    pub build_version: Option<String>,
}

/// `vm.info` response.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct VmInfo {
    /// The configuration the VM is running with.
    pub config: VmConfig,
    /// Its run state.
    pub state: VmState,
}

/// The parts of a VM's configuration banlieue reads back.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
pub struct VmConfig {
    /// vCPU configuration.
    #[serde(default)]
    pub cpus: Option<CpusConfig>,
    /// Disks, in their current order.
    #[serde(default)]
    pub disks: Vec<DiskConfig>,
    /// Network interfaces.
    #[serde(default)]
    pub net: Vec<NetConfig>,
    /// The vsock device, when the VM has one.
    #[serde(default)]
    pub vsock: Option<VsockConfig>,
}

/// A vsock device as the VMM reports it.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct VsockConfig {
    /// Host end of the device's Unix socket.
    pub socket: PathBuf,
}

/// A network interface as the VMM reports it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct NetConfig {
    /// The host tap it is attached to.
    #[serde(default)]
    pub tap: Option<String>,
    /// The tap's host-side MAC, as the VMM recorded it (`aa:bb:cc:dd:ee:ff`).
    #[serde(default, rename = "host_mac")]
    pub host_mac_text: Option<String>,
}

impl NetConfig {
    /// [`Self::host_mac_text`] as six bytes; `None` when absent or malformed.
    #[must_use]
    pub fn host_mac(&self) -> Option<[u8; 6]> {
        let text = self.host_mac_text.as_deref()?;
        let mut mac = [0u8; 6];
        let mut parts = text.split(':');
        for byte in &mut mac {
            let part = parts.next()?;
            if part.len() != 2 {
                return None;
            }
            *byte = u8::from_str_radix(part, 16).ok()?;
        }
        parts.next().is_none().then_some(mac)
    }
}

/// vCPU configuration as the VMM reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
pub struct CpusConfig {
    /// vCPUs at boot.
    pub boot_vcpus: u32,
    /// Hotplug ceiling.
    pub max_vcpus: u32,
    /// Nested virtualization.
    #[serde(default)]
    pub nested: bool,
}

/// A disk as the VMM reports it.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct DiskConfig {
    /// Device id.
    #[serde(default)]
    pub id: Option<String>,
    /// Image path.
    #[serde(default)]
    pub path: Option<PathBuf>,
    /// Attached read-only.
    #[serde(default)]
    pub readonly: bool,
    /// Image type.
    #[serde(default)]
    pub image_type: Option<ImageType>,
}

#[cfg(test)]
#[path = "types_tests.rs"]
mod types_tests;
