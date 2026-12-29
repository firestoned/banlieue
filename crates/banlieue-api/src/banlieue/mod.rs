// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! `banlieue.io/v1alpha1` API group.

pub mod provider;
pub mod providerclass;
pub mod virtualmachine;
pub mod virtualmachineclaim;
pub mod virtualmachinemove;
pub mod virtualmachinepool;
pub mod vmclass;
pub mod vmimage;
pub mod zone_skip;

pub use provider::{
    AzureConnection, AzureImageGallery, AzureOpenBao, AzurePublisherIdentity,
    DEFAULT_CPU_OVERCOMMIT_RATIO, DEFAULT_STORAGE_RESERVE_PERCENT, DeviceCapacity,
    DeviceClassMapping, DeviceClassTarget, EC2_HOSTS_FINALIZER, Ec2Connection, Ec2Publisher,
    EnclaveTypeSizing, FEATURE_MOVE, FailureDomain, FailureDomainAttributes, FailureDomainCapacity,
    FailureDomainNameOverride, Heartbeat, InstanceSizeMapping, LABEL_UNSCHEDULABLE, LABEL_ZONE,
    LAMBDA_MICROVM_NETWORK_CONNECTOR_ARN_KEY, LambdaMicrovmsConnection, LambdaMicrovmsIdlePolicy,
    LambdaMicrovmsPublisher, MAX_CPU_OVERCOMMIT_RATIO, MAX_STORAGE_RESERVE_PERCENT,
    MIN_CPU_OVERCOMMIT_RATIO, MIN_LAMBDA_MICROVM_MAX_IDLE_SECONDS, MacHostCapacity,
    NetworkClassMapping, Provider, ProviderCapabilities, ProviderConnection, ProviderScheduling,
    ProviderSpec, ProviderStatus, ProviderWorkloadStatus, RAW_CPU_MODEL,
    RAW_EC2_ENCLAVE_VM_CLASS_SIZES, RAW_EC2_ENCLAVE_VM_CLASSES, RAW_KEY_MAC_VM_CLASSES,
    RAW_MOVE_ENDPOINT, RAW_STORAGE_WITHOUT_REFLINK, RAW_VMM, ScopedSubnet, ScopedTarget,
    StorageCapacity, StorageClassMapping, SubnetShape, WorkloadMode, ZonedInstanceSize,
    format_enclave_class_sizes, parse_enclave_class_sizes,
};
pub use providerclass::{
    DEFAULT_PROVIDER_REPLICAS, ImagePullPolicy, LoggingSpec, ProviderClass, ProviderClassSpec,
    ProviderClassStatus, ProviderDeployment, ProviderImage,
};
pub use virtualmachine::{
    ANNOTATION_CREATED_BY, AffinityMode, AntiAffinityRule, DEFAULT_USER_DATA_KEY, DiskOverride,
    HardwareOverride, HeldAddress, MAX_PLACEMENT_FAILURES, MigrationPolicy,
    NetworkInterfaceOverride, PlacementFailure, PlacementSpec, ResolvedResource,
    ScheduledPlacement, UserDataSpec, VirtualMachine, VirtualMachineSpec, VirtualMachineStatus,
};
pub use zone_skip::{MAX_ZONE_SKIPS, ZoneRefusal, ZoneSkip, record_zone_skip, skips_size_in};
// The nonce constants are deprecated but still re-exported (ADR-0049, amended).
#[allow(deprecated)]
pub use virtualmachineclaim::{
    ANNOTATION_SUBJECT_ID, ANNOTATION_SUBJECT_ISSUER, CLAIM_FINALIZER, CLAIM_NONCE_BITS,
    CLAIM_NONCE_BYTES, ClaimPhase, ClaimSelection, ClaimSubject, SelectionStrategy,
    VirtualMachineClaim, VirtualMachineClaimSpec, VirtualMachineClaimStatus,
};
pub use virtualmachinemove::{
    MovePhase, MoveTarget, VirtualMachineMove, VirtualMachineMoveSpec, VirtualMachineMoveStatus,
    move_condition_types, move_reasons,
};
pub use virtualmachinepool::{
    DEFAULT_POOL_MAX_SURGE, DEFAULT_POOL_MIN_REMAINING_LIFETIME_SECS,
    DEFAULT_POOL_PROVISIONING_TIMEOUT_SECS, LABEL_CLAIM, LABEL_POOL, LABEL_POOL_IMAGE_REVISION,
    MAX_POOL_FAILURE_DOMAINS, PoolAddressing, PoolFailureDomain, PoolReadiness, VirtualMachinePool,
    VirtualMachinePoolSpec, VirtualMachinePoolStatus, VirtualMachineTemplate,
    pool_condition_reasons, pool_condition_types,
};
pub use vmclass::{
    DeviceSpec, DiskSpec, HardwareSpec, NetworkInterfaceSpec, NetworkSpec, NitroEnclaveSpec,
    VMClass, VMClassSpec,
};
pub use vmimage::{
    Architecture, BuildArtifactKind, BuildArtifactPhase, BuildArtifactStatus, DiskController,
    EC2_BOOT_MODE_UEFI, EC2_TPM_SUPPORT_V2, Ec2ImageArchitecture, Ec2ImageAttributes,
    EnclaveMeasurements, FirstBootSealingProvenance, GuestAgent, ImagePerProviderStatus,
    ImageSource, ImageSourceKind, InstallMode, IsoOverlayFile, IsoOverlaySource,
    LAMBDA_MICROVMS_VM_IMAGE_FINALIZER, LambdaMicrovmImage, LambdaMicrovmImages,
    MAX_PRELAY_DISK_SIZE_GIB, MIN_PRELAY_DISK_SIZE_GIB, MicrovmBuildSpec, MicrovmHooks, NicAdapter,
    OciArtifactPhase, OciArtifactStatus, OsFamily, PrelaySpec, ServedArtifactPhase,
    ServedArtifactStatus, TrustedBootSource, VMImage, VMImageSpec, VMImageStatus, VMImageTemplate,
    VMImageTemplateDisk, VMImageTemplateNic, ZoneImageStatus, vmimage_condition_types,
};
