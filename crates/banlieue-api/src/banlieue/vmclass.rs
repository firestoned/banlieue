// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! `banlieue.io/v1alpha1` VMClass CRD.
//!
//! Cluster-scoped, analogous to Kubernetes `StorageClass`. Defines a tier of
//! VM hardware and the abstract capability requirements (storage class,
//! network class, features) that a Provider must satisfy for a VirtualMachine
//! using this class to be scheduled.

use crate::common::*;
use kube::CustomResource;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(CustomResource, Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[kube(
    group = "banlieue.io",
    version = "v1alpha1",
    kind = "VMClass",
    plural = "vmclasses",
    shortname = "vmc",
    derive = "PartialEq",
    printcolumn = r#"{"name":"CPUs","type":"integer","jsonPath":".spec.hardware.cpus"}"#,
    printcolumn = r#"{"name":"MemoryMiB","type":"integer","jsonPath":".spec.hardware.memoryMiB"}"#,
    printcolumn = r#"{"name":"Firmware","type":"string","jsonPath":".spec.firmware"}"#,
    printcolumn = r#"{"name":"Age","type":"date","jsonPath":".metadata.creationTimestamp"}"#
)]
#[serde(rename_all = "camelCase")]
/// VMClass — a reusable, cluster-scoped catalog of VM "shapes".
///
/// A VMClass is to a VirtualMachine what a Kubernetes `StorageClass` is to a
/// PersistentVolumeClaim: a named, admin-curated template that captures *how
/// much* machine you get and *what the backend must support*, without naming
/// any particular backend. A VirtualMachine references a VMClass by name
/// (`spec.classRef`) instead of restating CPU / memory / disk / network on
/// every VM.
///
/// # Why create one
///
/// - **Standardize sizing.** Define a small set of tiers (`small`, `db-prod`,
///   `gpu-trainer`) once; users pick a tier instead of hand-tuning hardware.
/// - **Decouple intent from backend.** A VMClass requests *abstract* storage
///   and network classes plus feature flags (e.g. `efiSecureBoot`). The
///   scheduler only places a VM on a Provider + failure domain that actually
///   advertises those capabilities, so a class stays portable across vSphere,
///   Proxmox, and libvirt.
/// - **Govern capabilities.** Because requirements live on the class, cluster
///   admins control which hardware shapes and features tenants may request.
///
/// # How it is used
///
/// At schedule time the controller intersects this class's requirements with
/// each candidate Provider's `spec.capabilities` and each failure domain's
/// resolved attributes. A Provider that lacks the requested storage class,
/// network class, firmware, or a required feature is filtered out.
///
/// Cluster-scoped: a VMClass is shared by VirtualMachines in any namespace.
pub struct VMClassSpec {
    /// Virtual hardware shape — CPU, memory, and disks — every VM of this
    /// class is given.
    pub hardware: HardwareSpec,

    /// Network shape — the ordered interfaces (and their abstract network
    /// classes) every VM of this class is given.
    pub network: NetworkSpec,

    /// Firmware. Providers / failure domains that lack support for the
    /// requested firmware are filtered out by the scheduler.
    #[serde(default)]
    pub firmware: Firmware,

    /// Required feature flags. The scheduler will only select a Provider
    /// + failure domain whose `features` is a superset of this list.
    ///
    /// Well-known values match those in `Provider.spec.capabilities.features`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub features: Vec<String>,

    /// Attach a virtual TPM (vTPM) device to every VM of this class
    /// (ADR-0039). A class-level capability, like `firmware` — not a
    /// per-VM override (`VirtualMachineSpec.hardwareOverride` has no
    /// `tpmEnabled` counterpart, for the same reason it has none for
    /// `firmware`). The scheduler only selects a Provider/failure domain
    /// advertising the `vtpm` feature when this is `true`. Used by Kairos's
    /// `kcrypt` to seal LUKS keys to the VM's own TPM at install time; the
    /// device must exist before first boot, which the vSphere provider
    /// guarantees by attaching it between clone and power-on.
    #[serde(default, skip_serializing_if = "is_false")]
    pub tpm_enabled: bool,

    /// An AWS Nitro Enclave of this size on every VM of this class
    /// (ADR-0187 Decision 1): the VM is a parent instance with one isolated
    /// enclave carved from its own vCPUs and memory. A class-level
    /// capability, like `tpmEnabled`, and declared, never inferred. Only the
    /// `ec2` class realises it: every other class refuses a class that sets
    /// it, so a VM that asked for an enclave never gets a plain VM. Combines
    /// with `tpmEnabled` when the mapped instance type supports both.
    /// `hardware.cpus` and `hardware.memoryMiB` stay the instance type's;
    /// the enclave is carved out of them. A class edit applies to new VMs
    /// and pool members, never to a machine that exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nitro_enclave: Option<NitroEnclaveSpec>,
}

/// The smallest enclave memory the Nitro Enclaves driver accepts, in MiB
/// (`NE_ERR_ENCLAVE_MEM_MIN_SIZE`).
pub const MIN_NITRO_ENCLAVE_MEMORY_MIB: u32 = 64;

/// Enclave memory is carved in hugepages of 2 MiB or 1 GiB, so a size is a
/// whole number of 2 MiB pages.
pub const NITRO_ENCLAVE_MEMORY_MULTIPLE_MIB: u32 = 2;

/// The size of the one Nitro Enclave every VM of a class carries
/// (ADR-0187 Decision 1). Its rules are Nitro's: the vCPUs are whole cores
/// that exclude CPU 0's, the memory is hugepage-backed, and the parent keeps
/// at least one full core and 1 GiB of the memory its kernel sees. Whether a
/// size fits an instance type (its threads per core, vCPUs and memory) is
/// checked at scheduling against the type the `Provider` maps the class to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct NitroEnclaveSpec {
    /// vCPUs carved from the parent for the enclave. On an instance type with
    /// two threads per core this is an even number (whole cores).
    #[schemars(range(min = 1))]
    pub cpus: u32,

    /// Memory carved from the parent for the enclave, in MiB: at least
    /// 64 and a multiple of 2, backed by hugepages.
    #[schemars(
        range(min = MIN_NITRO_ENCLAVE_MEMORY_MIB),
        extend("multipleOf" = NITRO_ENCLAVE_MEMORY_MULTIPLE_MIB)
    )]
    pub memory_mi_b: u32,
}

/// The virtual hardware shape requested by a VMClass: CPU, memory, and disks.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct HardwareSpec {
    /// Number of virtual CPUs.
    #[schemars(range(min = 1, max = 256))]
    pub cpus: u32,

    /// Memory in MiB.
    #[schemars(range(min = 128, max = 4_194_304))]
    pub memory_mi_b: u32,

    /// Disks in attachment order. The first disk is the OS disk and is
    /// backed by the VMImage resolved for the VirtualMachine; subsequent
    /// disks are blank and created with the requested size and storage class.
    #[schemars(length(min = 1, max = 32))]
    pub disks: Vec<DiskSpec>,

    /// Whole host PCI devices, typically a GPU, passed through to every VM of
    /// this class (ADR-0136). Each names an abstract device class that the
    /// chosen Provider maps in `spec.capabilities.deviceClasses`; a VM never
    /// names a device or address. At most one for now. A VM with a device
    /// has all of its memory pinned on the host, and cannot be moved.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(max = 1))]
    pub devices: Vec<DeviceSpec>,
}

/// One passed-through device a VMClass asks for (ADR-0136 Decision 4).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DeviceSpec {
    /// Stable name within the VM; used in status.
    #[schemars(length(min = 1, max = 63))]
    pub name: String,
    /// Abstract device class name. MUST be advertised in the chosen
    /// Provider's `spec.capabilities.deviceClasses`.
    #[schemars(length(min = 1, max = 63))]
    pub device_class: String,
}

/// A single virtual disk in a VMClass. Disks are attached in list order; the
/// first is the OS disk backed by the VM's VMImage.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DiskSpec {
    /// Stable name within the VM; used in status to report resolved
    /// backend identifiers.
    pub name: String,
    /// Size in GiB. For the OS disk this is the minimum size; if the image
    /// is larger, the provider grows accordingly.
    #[schemars(range(min = 1, max = 65_536))]
    pub size_gi_b: u32,
    /// Abstract storage class name. MUST be advertised in the chosen
    /// Provider's `spec.capabilities.storageClasses`.
    pub storage_class: String,
    #[serde(default)]
    pub provisioning: DiskProvisioning,
}

/// The network shape requested by a VMClass: its ordered set of interfaces.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct NetworkSpec {
    /// Network interfaces in attachment order.
    #[schemars(length(min = 1, max = 16))]
    pub interfaces: Vec<NetworkInterfaceSpec>,
}

/// A single virtual network interface in a VMClass, bound to an abstract
/// network class that a Provider must advertise.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct NetworkInterfaceSpec {
    /// Stable name within the VM.
    pub name: String,
    /// Abstract network class name. MUST be advertised in the chosen
    /// Provider's `spec.capabilities.networkClasses`.
    pub network_class: String,
    /// IPAM configuration. Uses [`IpamShape`] (not [`IpamSpec`]) because a
    /// `VMClass` is shared by many VMs — there is no per-VM address at this
    /// level. Per-VM static addresses are provided via
    /// `VirtualMachine.spec.networkOverrides`.
    pub ipam: IpamShape,
    /// Optional MTU override. Provider may ignore if unsupported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 68, max = 65_535))]
    pub mtu: Option<u32>,
}

#[cfg(test)]
#[path = "vmclass_tests.rs"]
mod vmclass_tests;
