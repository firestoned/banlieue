// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! `infrastructure.banlieue.io/v1alpha1` API group.
//!
//! CRDs in this group satisfy the CAPI v1beta2 contracts (InfraMachine and
//! InfraCluster), so they can be referenced from CAPI `Machine` /
//! `Cluster` objects as well as from banlieue's own VirtualMachine.

pub mod azure_virtual_machine;
pub mod cloud_hypervisor_machine;
pub mod ec2_machine;
pub mod firecracker_machine;
pub mod lambda_microvm_machine;
pub mod libvirt_machine;
pub mod proxmox_machine;
pub mod vsphere_cluster;
pub mod vsphere_machine;

pub use azure_virtual_machine::{
    AzureOperation, AzureOperationAction, AzureVirtualMachine, AzureVirtualMachineSpec,
    AzureVirtualMachineStatus, AzureVirtualMachineTemplate, AzureVirtualMachineTemplateResource,
    AzureVirtualMachineTemplateSpec, azure_provider_id,
};
pub use cloud_hypervisor_machine::{
    ChAddressSource, ChBootSource, ChBootSourceKind, ChCpuSpec, ChDeviceSpec, ChDeviceStatus,
    ChMachineIdentity, ChMemorySpec, ChMoveIn, ChMoveInPhase, ChMoveInStatus, ChMoveOut,
    ChMoveOutPhase, ChMoveOutStatus, ChMovePeer, ChNicSpec, CloudHypervisorMachine,
    CloudHypervisorMachineSpec, CloudHypervisorMachineStatus, CloudHypervisorMachineTemplate,
    CloudHypervisorMachineTemplateResource, CloudHypervisorMachineTemplateSpec,
    cloud_hypervisor_provider_id,
};
pub use ec2_machine::{
    DEFAULT_ROOT_DEVICE_NAME, EC2Machine, EC2MachineSpec, EC2MachineStatus, EC2MachineTemplate,
    EC2MachineTemplateResource, EC2MachineTemplateSpec, Ec2NitroEnclave, Ec2VolumeType,
    MAX_ENCLAVE_USER_DATA_BYTES as EC2_MAX_ENCLAVE_USER_DATA_BYTES,
    MAX_ROOT_VOLUME_GIB as EC2_MAX_ROOT_VOLUME_GIB, MAX_USER_DATA_BYTES as EC2_MAX_USER_DATA_BYTES,
    PROVIDER_CLASS as EC2_PROVIDER_CLASS, PROVIDER_ID_SCHEME as EC2_PROVIDER_ID_SCHEME,
    ec2_provider_id, host_conditions as ec2_host_conditions, parse_ec2_provider_id,
};
pub use firecracker_machine::{
    FIRECRACKER_PROVIDER_ID_SCHEME, FcNicSpec, FirecrackerMachine, FirecrackerMachineSpec,
    FirecrackerMachineStatus, FirecrackerMachineTemplate, FirecrackerMachineTemplateResource,
    FirecrackerMachineTemplateSpec, firecracker_provider_id,
};
pub use lambda_microvm_machine::{
    LambdaMicrovmEgressConnector, LambdaMicrovmMachine, LambdaMicrovmMachineSpec,
    LambdaMicrovmMachineStatus, LambdaMicrovmMachineTemplate, LambdaMicrovmMachineTemplateResource,
    LambdaMicrovmMachineTemplateSpec, LambdaMicrovmTerminationReason,
    MAX_RUN_HOOK_PAYLOAD_CHARS as LAMBDA_MICROVM_MAX_RUN_HOOK_PAYLOAD_CHARS,
    PROVIDER_CLASS as LAMBDA_MICROVMS_PROVIDER_CLASS,
    PROVIDER_ID_SCHEME as LAMBDA_MICROVMS_PROVIDER_ID_SCHEME,
    SIZES_MIB as LAMBDA_MICROVM_SIZES_MIB, lambda_microvm_provider_id,
    parse_lambda_microvm_provider_id,
};
pub use libvirt_machine::{
    LibvirtAddressSource, LibvirtBootSource, LibvirtBootSourceKind, LibvirtDiskBus,
    LibvirtDiskSpec, LibvirtMachine, LibvirtMachineSpec, LibvirtMachineStatus,
    LibvirtMachineTemplate, LibvirtMachineTemplateResource, LibvirtMachineTemplateSpec,
    LibvirtNicSource, LibvirtNicSourceKind, LibvirtNicSpec,
};
pub use proxmox_machine::{
    MAX_DATA_DISKS, ProxmoxAddressSource, ProxmoxDataDisk, ProxmoxMachine, ProxmoxMachineSpec,
    ProxmoxMachineStatus, ProxmoxMachineTemplate, ProxmoxMachineTemplateResource,
    ProxmoxMachineTemplateSpec, ProxmoxNicModel, ProxmoxNicSpec, proxmox_provider_id,
};
pub use vsphere_cluster::{VSphereCluster, VSphereClusterSpec, VSphereClusterStatus};
pub use vsphere_machine::{
    VSphereDiskSpec, VSphereMachine, VSphereMachineSpec, VSphereMachineStatus,
    VSphereMachineTemplate, VSphereMachineTemplateResource, VSphereMachineTemplateSpec,
    VSphereNicSpec,
};
