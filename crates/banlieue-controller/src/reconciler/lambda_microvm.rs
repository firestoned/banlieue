// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! The `lambda-microvms` provider class on the controller side (ADR-0169):
//! what the class refuses, and the [`LambdaMicrovmMachine`] a scheduled
//! `VirtualMachine` becomes.
//!
//! Kept apart from [`super::infra`] because this backend's rules are mostly
//! refusals (Decision 4), and the scheduler runs the same ones
//! ([`lambda_microvm_fit`]) before it places a VM on a `lambda-microvms`
//! `Provider`, so a VM another backend could run is not sent here to fail.
//!
//! # Where each spec field comes from (Decision 2)
//!
//! - **`providerRef`**: the chosen `Provider`, namespaced when it is shared.
//! - **`failureDomain`**: the `Provider`'s region, its only failure domain.
//! - **`size`**: the class's `instanceSizes` entry, in MiB.
//! - **`imageArn` / `imageVersion`**: the `VMImage` row's entry for that
//!   size on that `Provider`; no ready entry and the VM waits
//!   ([`InfraBuildError::MissingMicrovmImage`]).
//! - **`runHookPayload`**: the resolved and rendered `spec.userData`, as
//!   every other backend's user data.
//! - **`maximumDurationSeconds`**: [`DEFAULT_MAXIMUM_DURATION_SECONDS`]; the
//!   `VMClass` has no lifetime field yet (Decision 2, as amended).
//! - **`egressNetworkConnectors`**: each interface's network class
//!   `target.networkConnectorArn`, one per distinct ARN, the first interface's
//!   the default route.
//! - **`desiredPowerState`**: the VM's, `PoweredOn` or `Suspended`.

use banlieue_api::banlieue::{
    ImageSourceKind, LAMBDA_MICROVM_NETWORK_CONNECTOR_ARN_KEY, LambdaMicrovmImage, Provider,
    VMClass, VMImage, VirtualMachine,
};
use banlieue_api::common::PowerState;
use banlieue_api::infrastructure::lambda_microvm_machine::{
    MAX_MAXIMUM_DURATION_SECONDS, MAX_RUN_HOOK_PAYLOAD_CHARS, size_fits, size_peak,
};
use banlieue_api::infrastructure::{
    LambdaMicrovmEgressConnector, LambdaMicrovmMachine, LambdaMicrovmMachineSpec,
};
use kube::ResourceExt;

use super::infra::{
    InfraBuildError, PROVIDER_CLASS_LAMBDA_MICROVMS, effective_cpus, effective_memory_mi_b,
    infra_meta, provider_reference,
};
use super::scheduler::Decision;

/// The `maximumDurationSeconds` every machine is written with: the service's
/// ceiling of eight hours. `VMClass` has no lifetime field yet, so the
/// controller writes this until one is decided (ADR-0169 Decision 2).
pub const DEFAULT_MAXIMUM_DURATION_SECONDS: u32 = MAX_MAXIMUM_DURATION_SECONDS;

/// The connection block a `lambda-microvms` `Provider` must carry.
const CONNECTION_FIELD: &str = "lambdaMicrovms";

/// Where a VM would run on a `lambda-microvms` `Provider`, once
/// [`lambda_microvm_fit`] has found nothing it refuses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LambdaMicrovmFit {
    /// The `Provider`'s region: its one failure domain.
    pub region: String,
    /// The size the class maps to, baseline memory in MiB.
    pub size: u32,
}

/// A refusal by the `lambda-microvms` class, naming `field` and saying why.
fn refused(field: String, why: &str) -> InfraBuildError {
    InfraBuildError::Refused {
        provider_class: PROVIDER_CLASS_LAMBDA_MICROVMS,
        field,
        why: why.to_string(),
    }
}

/// Checks everything the `lambda-microvms` class refuses that the VM, its
/// class, its image and the `Provider` decide on their own (ADR-0169
/// Decision 4), and returns where the VM would run.
///
/// Shared by the scheduler, which skips a `lambda-microvms` `Provider` the VM
/// cannot use, and by [`build_lambda_microvm_machine`], which refuses again
/// for a VM already placed. The resolved `userData` is checked only by the
/// builder: it is read after scheduling.
///
/// # Errors
/// - [`InfraBuildError::Refused`] for: a `VMClass` with `tpmEnabled`, a
///   `nitroEnclave` (ADR-0187 Decision 1), PCI devices, more than one disk or an interface with static or pool
///   addressing; a `VMImage` with `trustedBoot` or `firstBootSealing`, a
///   `lambda-microvms` source that is not a `BuildContext` or a `Template`,
///   or an architecture other than the `Provider`'s; a `VirtualMachine` with
///   `networkOverrides`, a vCPU or memory `hardwareOverride`, or
///   `desiredPowerState: PoweredOff`; and a class whose `cpus` or
///   `memoryMiB` exceed the mapped size's peak.
/// - [`InfraBuildError::MissingImageSource`] for an image with no
///   `lambda-microvms` source.
/// - [`InfraBuildError::MissingConnection`] for a `Provider` with no
///   `spec.connection.lambdaMicrovms`.
/// - [`InfraBuildError::UnmappedInstanceSize`] for a class the `Provider`
///   maps to no MicroVM size.
pub fn lambda_microvm_fit(
    vm: &VirtualMachine,
    class: &VMClass,
    image: &VMImage,
    provider: &Provider,
) -> Result<LambdaMicrovmFit, InfraBuildError> {
    refuse_class(class)?;
    refuse_image(image)?;
    refuse_vm(vm)?;

    let connection = provider
        .spec
        .connection
        .lambda_microvms
        .as_ref()
        .ok_or_else(|| InfraBuildError::MissingConnection {
            provider: provider.name_any(),
            connection: CONNECTION_FIELD,
        })?;
    if image.spec.architecture != connection.architecture {
        return Err(refused(
            format!(
                "VMImage {} has architecture {:?} but Provider {} runs {:?}",
                image.name_any(),
                image.spec.architecture,
                provider.name_any(),
                connection.architecture
            ),
            "every MicroVM image a Provider publishes and every MicroVM it runs is of the \
             Provider's one architecture",
        ));
    }

    let size = provider
        .spec
        .capabilities
        .lambda_microvm_size_for(&class.name_any())
        .ok_or_else(|| InfraBuildError::UnmappedInstanceSize {
            vm_class: class.name_any(),
            provider: provider.name_any(),
            zone: connection.region.clone(),
        })?;
    let cpus = effective_cpus(class, vm.spec.hardware_override.as_ref());
    let memory = effective_memory_mi_b(class, vm.spec.hardware_override.as_ref());
    if !size_fits(size, cpus, memory) {
        let (peak_cpus, peak_memory) = size_peak(size).unwrap_or_default();
        return Err(refused(
            format!(
                "VMClass {} asks for cpus {cpus} and memoryMiB {memory}",
                class.name_any()
            ),
            &format!(
                "size {size} MiB, the class's instanceSizes entry, bursts to at most \
                 {peak_cpus} vCPUs and {peak_memory} MiB; map a larger size"
            ),
        ));
    }
    Ok(LambdaMicrovmFit {
        region: connection.region.clone(),
        size,
    })
}

/// The `VMClass` half of [`lambda_microvm_fit`].
fn refuse_class(class: &VMClass) -> Result<(), InfraBuildError> {
    let name = class.name_any();
    if class.spec.tpm_enabled {
        return Err(refused(
            format!("VMClass {name} sets tpmEnabled"),
            "a Lambda MicroVM has no vTPM",
        ));
    }
    if class.spec.nitro_enclave.is_some() {
        return Err(refused(
            format!("VMClass {name} sets nitroEnclave"),
            "only the ec2 provider class realises a Nitro Enclave (ADR-0187 Decision 1)",
        ));
    }
    let devices = class.spec.hardware.devices.len();
    if devices > 0 {
        return Err(refused(
            format!("VMClass {name} declares {devices} hardware.devices"),
            "a Lambda MicroVM takes no PCI device",
        ));
    }
    let disks = class.spec.hardware.disks.len();
    if disks > 1 {
        return Err(refused(
            format!("VMClass {name} declares {disks} hardware.disks"),
            "a Lambda MicroVM has no disk beyond its size's own; declare at most the OS disk",
        ));
    }
    if let Some(nic) = class
        .spec
        .network
        .interfaces
        .iter()
        .find(|n| n.ipam.static_.is_some() || n.ipam.pool.is_some())
    {
        return Err(refused(
            format!(
                "VMClass {name} gives interface {} static or pool ipam",
                nic.name
            ),
            "the service assigns a MicroVM's address; banlieue chooses none",
        ));
    }
    Ok(())
}

/// The `VMImage` half of [`lambda_microvm_fit`].
fn refuse_image(image: &VMImage) -> Result<(), InfraBuildError> {
    let name = image.name_any();
    if image.spec.trusted_boot.is_some() {
        return Err(refused(
            format!("VMImage {name} sets trustedBoot"),
            "a MicroVM is restored from a snapshot the service holds, with no UEFI Secure Boot \
             to configure",
        ));
    }
    if image.spec.first_boot_sealing.is_some() {
        return Err(refused(
            format!("VMImage {name} sets firstBootSealing"),
            "sealing needs a vTPM, and a Lambda MicroVM has none",
        ));
    }
    let source = image
        .spec
        .sources
        .iter()
        .find(|s| s.provider_class == PROVIDER_CLASS_LAMBDA_MICROVMS)
        .ok_or_else(|| InfraBuildError::MissingImageSource {
            image: name.clone(),
            provider_class: PROVIDER_CLASS_LAMBDA_MICROVMS,
            kind: "BuildContext or Template",
        })?;
    if !matches!(
        source.kind,
        ImageSourceKind::BuildContext | ImageSourceKind::Template
    ) {
        return Err(refused(
            format!(
                "VMImage {name}'s lambda-microvms source is kind {:?}",
                source.kind
            ),
            "a MicroVM runs an image built from a BuildContext or an existing one named by a \
             Template",
        ));
    }
    Ok(())
}

/// The `VirtualMachine` half of [`lambda_microvm_fit`].
fn refuse_vm(vm: &VirtualMachine) -> Result<(), InfraBuildError> {
    let name = vm.name_any();
    if !vm.spec.network_overrides.is_empty() {
        return Err(refused(
            format!("VirtualMachine {name} sets networkOverrides (static addresses)"),
            "the service assigns a MicroVM's address; banlieue chooses none",
        ));
    }
    if vm
        .spec
        .hardware_override
        .as_ref()
        .is_some_and(|h| h.cpus.is_some() || h.memory_mi_b.is_some())
    {
        return Err(refused(
            format!("VirtualMachine {name} sets hardwareOverride cpus or memoryMiB"),
            "the size mapped from the VMClass fixes a MicroVM's vCPUs and memory",
        ));
    }
    if vm.spec.desired_power_state == PowerState::PoweredOff {
        return Err(refused(
            format!("VirtualMachine {name} sets desiredPowerState PoweredOff"),
            "a MicroVM cannot be stopped, only Suspended, or terminated by deleting the \
             VirtualMachine",
        ));
    }
    Ok(())
}

/// The ready `VMImage` row entry for `size` on the decision's `Provider`.
///
/// # Errors
/// [`InfraBuildError::MissingMicrovmImage`] when the image has no row for
/// the `Provider`, the row is not ready, or it records no entry for `size`.
fn microvm_image<'a>(
    image: &'a VMImage,
    decision: &Decision,
    size: u32,
) -> Result<&'a LambdaMicrovmImage, InfraBuildError> {
    image
        .status
        .as_ref()
        .and_then(|s| {
            s.per_provider.iter().find(|r| {
                r.provider_name == decision.provider_name
                    && r.provider_namespace == decision.provider_namespace
            })
        })
        .filter(|r| r.ready)
        .and_then(|r| r.lambda_microvms.as_ref())
        .and_then(|images| images.image_for(size))
        .ok_or_else(|| InfraBuildError::MissingMicrovmImage {
            image: image.name_any(),
            provider: decision.provider_name.clone(),
            size,
        })
}

/// The egress connectors of `class`'s interfaces: each network class's
/// `target.networkConnectorArn`, once per distinct ARN, the first the
/// default route.
///
/// # Errors
/// [`InfraBuildError::MissingTarget`] for a network class the `Provider`
/// does not map, or maps without a connector ARN.
fn egress_connectors(
    class: &VMClass,
    provider: &Provider,
    region: &str,
) -> Result<Vec<LambdaMicrovmEgressConnector>, InfraBuildError> {
    let mut connectors: Vec<LambdaMicrovmEgressConnector> = Vec::new();
    for nic in &class.spec.network.interfaces {
        let arn = provider
            .spec
            .capabilities
            .network_classes
            .iter()
            .find(|c| c.name == nic.network_class)
            .and_then(|c| c.target.as_ref())
            .and_then(|t| t.get(LAMBDA_MICROVM_NETWORK_CONNECTOR_ARN_KEY))
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .ok_or_else(|| InfraBuildError::MissingTarget {
                what: "network",
                class: nic.network_class.clone(),
                key: LAMBDA_MICROVM_NETWORK_CONNECTOR_ARN_KEY,
                zone: region.to_string(),
            })?;
        if connectors.iter().any(|c| c.arn == arn) {
            continue;
        }
        connectors.push(LambdaMicrovmEgressConnector {
            arn,
            default_route: connectors.is_empty(),
        });
    }
    Ok(connectors)
}

/// Build a [`LambdaMicrovmMachine`] from the scheduler [`Decision`], the VM,
/// its class and image, and the chosen [`Provider`] (ADR-0169 Decision 2).
/// The module documentation says where each field comes from.
///
/// Owner-referenced to `vm`, as every infra CR is.
///
/// # Errors
/// Everything [`lambda_microvm_fit`] returns; [`InfraBuildError::Refused`]
/// for a resolved `userData` over 4096 characters;
/// [`InfraBuildError::MissingMicrovmImage`] while the image has no ready
/// entry for the size; [`InfraBuildError::MissingTarget`] for a network
/// class without a connector ARN; and [`InfraBuildError::InvalidSpec`] when
/// the result fails [`LambdaMicrovmMachineSpec::validate`].
pub fn build_lambda_microvm_machine(
    vm: &VirtualMachine,
    class: &VMClass,
    image: &VMImage,
    decision: &Decision,
    provider: &Provider,
    rendered_user_data: Option<&str>,
) -> Result<LambdaMicrovmMachine, InfraBuildError> {
    let fit = lambda_microvm_fit(vm, class, image, provider)?;
    if let Some(payload) = rendered_user_data {
        let chars = payload.chars().count();
        if chars > MAX_RUN_HOOK_PAYLOAD_CHARS {
            return Err(refused(
                format!(
                    "VirtualMachine {}'s userData resolves to {chars} characters",
                    vm.name_any()
                ),
                &format!(
                    "it is the run hook payload, at most {MAX_RUN_HOOK_PAYLOAD_CHARS} characters"
                ),
            ));
        }
    }
    let entry = microvm_image(image, decision, fit.size)?;
    let egress_network_connectors = egress_connectors(class, provider, &fit.region)?;

    let spec = LambdaMicrovmMachineSpec {
        provider_id: None,
        failure_domain: Some(fit.region),
        provider_ref: provider_reference(vm, provider, &decision.provider_name),
        image_arn: entry.image_arn.clone(),
        image_version: entry.version.clone(),
        size: fit.size,
        run_hook_payload: rendered_user_data.map(str::to_string),
        maximum_duration_seconds: DEFAULT_MAXIMUM_DURATION_SECONDS,
        egress_network_connectors,
        desired_power_state: vm.spec.desired_power_state.clone(),
    };
    spec.validate().map_err(InfraBuildError::InvalidSpec)?;

    Ok(LambdaMicrovmMachine {
        metadata: infra_meta(vm),
        spec,
        status: None,
    })
}

#[cfg(test)]
#[path = "lambda_microvm_tests.rs"]
mod lambda_microvm_tests;
