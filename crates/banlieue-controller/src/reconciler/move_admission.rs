// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Admission of a `VirtualMachineMove` (ADR-0127 Decisions 2 and 3), as a pure function.
//!
//! A move is admitted only between Providers that can do it, and rejected with a named reason
//! otherwise. The checks, in order:
//!
//! 1. the move-fields admission policy is bound in `Deny` (Decision 4), else
//!    `MoveFieldsUnguarded`: the policies are opt-in, and the mover fails closed without it;
//! 2. no earlier move of the same VM is unfinished (Decision 2), else `MoveInProgress`;
//! 3. the VM: `migrationPolicy` is not `Never`; it is placed on a `cloud-hypervisor` Provider
//!    (one on `lambda-microvms` is refused by name, ADR-0169 Decision 4);
//!    it has no vTPM (until Stage 2) and no PCI device (ADR-0136 Decision 10); it is running,
//!    and a `Deferred` install has its guest ready;
//! 4. the source: it is in a zone (`banlieue.io/zone`, non-empty), its failure domain advertises
//!    `move`, and none of the VM's storage classes is one it cannot reflink (Decision 7);
//! 5. the destination: another Provider in the same zone, inside the request's `target` if it
//!    has one, `Ready` with an `Alive` heartbeat, that the scheduler itself would place the VM
//!    on (cordon, storage, network, `vtpm`, capacity and the VM's own `placement`, with `move`
//!    added to the class's features), and whose VMM version and CPU model equal the source's.
//!
//! Among the destinations that pass, a move goes where the most memory is left after it, then
//! where the most vCPUs are free, then by name (Decision 2): a drain empties a host without
//! crowding another.
//!
//! The scheduler's image check is lifted for a destination: the VM's disk is copied there with
//! the move, so the image need not be ready on it.

use std::collections::HashMap;
use std::fmt::Write as _;

use banlieue_api::banlieue::{
    FEATURE_MOVE, FailureDomain, Heartbeat, ImagePerProviderStatus, InstallMode, LABEL_ZONE,
    MigrationPolicy, MoveTarget, Provider, RAW_CPU_MODEL, RAW_MOVE_ENDPOINT,
    RAW_STORAGE_WITHOUT_REFLINK, RAW_VMM, VMClass, VMImage, VirtualMachine, VirtualMachineMove,
    move_reasons,
};
use banlieue_api::common::{PowerState, condition_types};
use banlieue_provider_sdk::status::is_condition_true;
use kube::ResourceExt;

use super::infra::{
    PROVIDER_CLASS_CLOUD_HYPERVISOR, PROVIDER_CLASS_LAMBDA_MICROVMS, effective_cpus,
    effective_memory_mi_b, install_mode,
};
use super::scheduler::{Decision, label_selector_matches, schedule, usage_on};

/// Everything admission reads.
#[derive(Clone, Copy)]
pub struct MoveInputs<'a> {
    /// The move being admitted.
    pub mv: &'a VirtualMachineMove,
    /// The VM it names.
    pub vm: &'a VirtualMachine,
    /// The VM's class.
    pub class: &'a VMClass,
    /// The VM's image.
    pub image: &'a VMImage,
    /// Every Provider the VM could be on, its own included.
    pub providers: &'a [Provider],
    /// Every VM, for capacity.
    pub existing_vms: &'a [VirtualMachine],
    /// Every class, for capacity.
    pub classes: &'a [VMClass],
    /// Every move in the VM's namespace, this one included.
    pub moves: &'a [VirtualMachineMove],
    /// Whether the move-fields admission policy is bound in `Deny`.
    pub move_fields_guarded: bool,
    /// The version the guest's running VMM reports, from its machine's `status.vmmVersion`.
    pub source_vmm_version: Option<&'a str>,
}

/// An admitted move: where from, and where to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Admitted {
    /// The source Provider.
    pub source: String,
    /// The source failure domain.
    pub source_failure_domain: String,
    /// The destination, as the scheduler resolved it.
    pub destination: Decision,
}

/// A rejected move: a reason from `move_reasons`, and a message for people.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rejection {
    /// Stable reason.
    pub reason: &'static str,
    /// What was wrong, naming the objects.
    pub message: String,
}

fn reject<T>(reason: &'static str, message: impl Into<String>) -> Result<T, Rejection> {
    Err(Rejection {
        reason,
        message: message.into(),
    })
}

/// Admits a move or rejects it.
///
/// # Errors
/// The [`Rejection`], with its reason.
pub fn admit(i: &MoveInputs<'_>) -> Result<Admitted, Rejection> {
    let vm_name = i.vm.name_any();
    if !i.move_fields_guarded {
        return reject(
            move_reasons::MOVE_FIELDS_UNGUARDED,
            "the admission policy that keeps a CloudHypervisorMachine's move fields to the \
             controller is not bound in Deny; nothing moves without it",
        );
    }
    if let Some(earlier) = earlier_unfinished_move(i) {
        return reject(
            move_reasons::MOVE_IN_PROGRESS,
            format!("move {earlier} of VM {vm_name} is not finished"),
        );
    }
    if i.vm.spec.migration_policy == MigrationPolicy::Never {
        return reject(
            move_reasons::MIGRATION_POLICY_NEVER,
            format!("VM {vm_name} has migrationPolicy Never"),
        );
    }
    // ADR-0169 Decision 4: said by name, so the rejection names the class
    // rather than only what the VM is not placed on.
    if i.vm
        .status
        .as_ref()
        .and_then(|s| s.scheduled.as_ref())
        .is_some_and(|s| s.provider_class == PROVIDER_CLASS_LAMBDA_MICROVMS)
    {
        return reject(
            move_reasons::MOVE_UNSUPPORTED,
            format!(
                "VM {vm_name} runs on provider class {PROVIDER_CLASS_LAMBDA_MICROVMS}, which \
                 refuses a VirtualMachineMove: a MicroVM is never moved, its owner replaces it"
            ),
        );
    }
    let Some(placed) =
        i.vm.status
            .as_ref()
            .and_then(|s| s.scheduled.as_ref())
            .filter(|s| s.provider_class == PROVIDER_CLASS_CLOUD_HYPERVISOR)
    else {
        return reject(
            move_reasons::MOVE_UNSUPPORTED,
            format!("VM {vm_name} is not placed on a cloud-hypervisor Provider"),
        );
    };
    if i.class.spec.tpm_enabled {
        return reject(
            move_reasons::VTPM_NOT_MOVABLE,
            format!("VM {vm_name} has a vTPM, which does not move yet"),
        );
    }
    if !i.class.spec.hardware.devices.is_empty() {
        return reject(
            move_reasons::DEVICES_NOT_MOVABLE,
            format!(
                "VM {vm_name} has a PCI device, which does not move: its group is granted on \
                 one host only"
            ),
        );
    }
    if !running(i.vm, i.image) {
        return reject(
            move_reasons::NOT_RUNNING,
            format!("VM {vm_name} is not running, or its guest is still installing"),
        );
    }
    let Some(source) = i
        .providers
        .iter()
        .find(|p| p.name_any() == placed.provider_name)
    else {
        return reject(
            move_reasons::MOVE_UNSUPPORTED,
            format!("the VM's Provider {} is not found", placed.provider_name),
        );
    };
    let Some(zone) = zone_of(source) else {
        return reject(
            move_reasons::NOT_IN_A_ZONE,
            format!("the VM's Provider {} is in no zone", placed.provider_name),
        );
    };
    let Some(source_fd) = failure_domain(source, &placed.failure_domain) else {
        return reject(
            move_reasons::MOVE_UNSUPPORTED,
            format!(
                "the VM's failure domain {} is not on Provider {}",
                placed.failure_domain, placed.provider_name
            ),
        );
    };
    if !source_fd
        .attributes
        .features
        .iter()
        .any(|f| f == FEATURE_MOVE)
    {
        return reject(
            move_reasons::MOVE_UNSUPPORTED,
            format!("Provider {} does not advertise move", placed.provider_name),
        );
    }
    if let Some(class) = storage_without_reflink(i.class, source_fd) {
        return reject(
            move_reasons::STORAGE_WITHOUT_REFLINK,
            format!(
                "storage class {class} on Provider {} cannot reflink",
                placed.provider_name
            ),
        );
    }
    if let Some(why) = guest_vmm_differs(i.source_vmm_version, source_fd) {
        return reject(move_reasons::GUEST_VMM_DIFFERS, why);
    }
    let destination = destination(i, source, zone, source_fd)?;
    Ok(Admitted {
        source: placed.provider_name.clone(),
        source_failure_domain: placed.failure_domain.clone(),
        destination,
    })
}

/// [`admit`], with the destination pinned to `destination`: the check a move repeats when it
/// builds the destination machine, against the destination it was admitted to.
///
/// # Errors
/// The [`Rejection`], as from [`admit`].
pub fn admit_to(i: &MoveInputs<'_>, destination: &str) -> Result<Admitted, Rejection> {
    let mut mv = i.mv.clone();
    mv.spec.target = Some(MoveTarget {
        provider_name: Some(destination.to_string()),
        provider_selector: None,
    });
    admit(&MoveInputs { mv: &mv, ..*i })
}

/// The name of an unfinished move of the same VM created before this one (ties broken by
/// name), if any. The one that came first runs; the later ones are rejected.
fn earlier_unfinished_move(i: &MoveInputs<'_>) -> Option<String> {
    let key = |m: &VirtualMachineMove| {
        (
            m.metadata.creation_timestamp.as_ref().map(|t| t.0),
            m.name_any(),
        )
    };
    let mine = key(i.mv);
    i.moves
        .iter()
        .filter(|m| m.name_any() != i.mv.name_any())
        .filter(|m| m.spec.vm_ref.name == i.mv.spec.vm_ref.name)
        .filter(|m| !m.status.as_ref().is_some_and(|s| s.phase.is_terminal()))
        .filter(|m| key(m) < mine)
        .map(ResourceExt::name_any)
        .min()
}

/// Running, and past a `Deferred` install: its guest has announced itself.
fn running(vm: &VirtualMachine, image: &VMImage) -> bool {
    let Some(status) = vm.status.as_ref() else {
        return false;
    };
    if status.observed_power_state != Some(PowerState::PoweredOn) {
        return false;
    }
    install_mode(image) != InstallMode::Deferred
        || is_condition_true(&status.conditions, condition_types::GUEST_READY)
}

fn zone_of(p: &Provider) -> Option<&str> {
    p.labels()
        .get(LABEL_ZONE)
        .map(String::as_str)
        .filter(|z| !z.is_empty())
}

fn failure_domain<'p>(p: &'p Provider, name: &str) -> Option<&'p FailureDomain> {
    p.status
        .as_ref()?
        .failure_domains
        .iter()
        .find(|fd| fd.name == name)
}

/// The first of the VM's storage classes the source failure domain cannot reflink.
fn storage_without_reflink<'c>(class: &'c VMClass, fd: &FailureDomain) -> Option<&'c str> {
    let listed = fd.attributes.raw.get(RAW_STORAGE_WITHOUT_REFLINK)?;
    class
        .spec
        .hardware
        .disks
        .iter()
        .map(|d| d.storage_class.as_str())
        .find(|sc| listed.split(',').map(str::trim).any(|l| l == *sc))
}

/// `Ready=True` with an `Alive` heartbeat, as a move needs of both hosts.
pub(crate) fn ready_and_alive(p: &Provider) -> bool {
    let Some(status) = p.status.as_ref() else {
        return false;
    };
    is_condition_true(&status.conditions, condition_types::READY)
        && status.workload.as_ref().and_then(|w| w.heartbeat) == Some(Heartbeat::Alive)
}

/// Why one candidate is not a destination.
enum Skip {
    /// Its VMM version or CPU model differs from the source's.
    Differs(String),
    /// Anything else.
    Other(String),
}

/// A destination that passed, with what ranks it.
struct Candidate {
    memory_left_mi_b: u64,
    cpus_free: u64,
    name: String,
    decision: Decision,
}

fn destination(
    i: &MoveInputs<'_>,
    source: &Provider,
    zone: &str,
    source_fd: &FailureDomain,
) -> Result<Decision, Rejection> {
    let source_name = source.name_any();
    let target = i.mv.spec.target.as_ref();
    let mut class = i.class.clone();
    if !class.spec.features.iter().any(|f| f == FEATURE_MOVE) {
        class.spec.features.push(FEATURE_MOVE.to_string());
    }
    let classes: HashMap<String, &VMClass> = i.classes.iter().map(|c| (c.name_any(), c)).collect();
    let mut passed = Vec::new();
    let mut skipped = Vec::new();
    for p in i.providers {
        let name = p.name_any();
        if name == source_name {
            continue;
        }
        if let Some(t) = target {
            if t.provider_name.as_ref().is_some_and(|n| *n != name) {
                continue;
            }
            if t.provider_selector
                .as_ref()
                .is_some_and(|s| !label_selector_matches(s, p.labels()))
            {
                continue;
            }
        }
        if zone_of(p) != Some(zone) {
            if target.is_some_and(|t| t.provider_name.as_deref() == Some(name.as_str())) {
                return reject(
                    move_reasons::NOT_IN_A_ZONE,
                    format!("the named target {name} is not in zone {zone}"),
                );
            }
            skipped.push((name, Skip::Other(format!("not in zone {zone}"))));
            continue;
        }
        if !ready_and_alive(p) {
            skipped.push((
                name,
                Skip::Other("not Ready with an Alive heartbeat".into()),
            ));
            continue;
        }
        let image = image_ready_on(i.image, p);
        let decision = match schedule(
            i.vm,
            &class,
            &image,
            std::slice::from_ref(p),
            i.existing_vms,
            i.classes,
        ) {
            Ok(d) => d,
            Err(e) => {
                skipped.push((name, Skip::Other(e.to_string())));
                continue;
            }
        };
        if let Some(why) = differs(source_fd, &decision) {
            skipped.push((name, Skip::Differs(why)));
            continue;
        }
        // ADR-0180: the source connects only where this host publishes; one that publishes
        // nowhere is no destination, as if it did not advertise `move`.
        if decision
            .failure_domain_raw
            .get(RAW_MOVE_ENDPOINT)
            .is_none_or(String::is_empty)
        {
            skipped.push((
                name,
                Skip::Other("publishes no move endpoint (raw.moveEndpoint)".into()),
            ));
            continue;
        }
        let (memory_left_mi_b, cpus_free) = room_after(i, &classes, p, &decision);
        passed.push(Candidate {
            memory_left_mi_b,
            cpus_free,
            name,
            decision,
        });
    }
    passed.sort_by(|a, b| {
        b.memory_left_mi_b
            .cmp(&a.memory_left_mi_b)
            .then(b.cpus_free.cmp(&a.cpus_free))
            .then(a.name.cmp(&b.name))
    });
    if let Some(best) = passed.into_iter().next() {
        return Ok(best.decision);
    }
    let all_differ =
        !skipped.is_empty() && skipped.iter().all(|(_, s)| matches!(s, Skip::Differs(_)));
    let mut message = format!("no Provider in zone {zone} can take VM {}", i.vm.name_any());
    for (name, skip) in &skipped {
        let (Skip::Differs(why) | Skip::Other(why)) = skip;
        let _ = write!(message, "; {name}: {why}");
    }
    reject(
        if all_differ {
            move_reasons::HOSTS_DIFFER
        } else {
            move_reasons::NO_DESTINATION
        },
        message,
    )
}

/// The image, marked ready on `p`: the VM's disk is copied with the move.
fn image_ready_on(image: &VMImage, p: &Provider) -> VMImage {
    image_for_destination(image, p, None)
}

/// The image as a move's destination sees it: ready on `p`, since the VM's disk is copied there
/// with the move. An entry for `p` that has no resolved reference gets `resolved_ref` (the
/// source machine's boot reference), so the destination machine builds like any other; one
/// that has its own keeps it.
#[must_use]
pub(crate) fn image_for_destination(
    image: &VMImage,
    p: &Provider,
    resolved_ref: Option<&str>,
) -> VMImage {
    let mut image = image.clone();
    let status = image.status.get_or_insert_with(Default::default);
    let name = p.name_any();
    if let Some(e) = status
        .per_provider
        .iter_mut()
        .find(|e| e.provider_name == name)
    {
        e.ready = true;
        if e.resolved_ref.is_none() {
            e.resolved_ref = resolved_ref.map(str::to_string);
        }
    } else {
        status.per_provider.push(ImagePerProviderStatus {
            provider_name: name,
            provider_namespace: p.namespace().unwrap_or_default(),
            ready: true,
            resolved_ref: resolved_ref.map(str::to_string),
            reason: None,
            message: None,
            zones: Vec::new(),
            source_digest: None,
            min_os_disk_size_gib: None,
            superseded_refs: Vec::new(),
            ec2: None,
            lambda_microvms: None,
        });
    }
    image
}

/// `major.minor` of a VMM version as the VMM (`55.0.0`, `v55.0`) or a host (`cloud-hypervisor
/// v55.0-build`) writes it.
fn major_minor(text: &str) -> Option<(u32, u32)> {
    let start = text.find(|c: char| c.is_ascii_digit())?;
    let mut parts = text[start..].split(|c: char| !c.is_ascii_digit());
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    Some((major, minor))
}

/// Why the guest's running VMM is not its host's, if it is not (Decision 3): a host upgraded
/// to a new VMM keeps its guests on the old one until each restarts, and the destination runs
/// the new one. An unknown version is refused.
fn guest_vmm_differs(guest: Option<&str>, source_fd: &FailureDomain) -> Option<String> {
    let host = source_fd.attributes.raw.get(RAW_VMM).map(String::as_str);
    let Some(guest_version) = guest.and_then(major_minor) else {
        return Some(
            "the guest's VMM version is not reported on its machine (status.vmmVersion)".into(),
        );
    };
    match host.and_then(major_minor) {
        Some(host_version) if host_version == guest_version => None,
        _ => Some(format!(
            "the guest runs VMM {}.{} and its host is configured for {}: restart the guest on \
             its host's VMM before moving it",
            guest_version.0,
            guest_version.1,
            host.unwrap_or("(none)")
        )),
    }
}

/// Why the destination's VMM or CPU model is not the source's, if it is not.
fn differs(source_fd: &FailureDomain, d: &Decision) -> Option<String> {
    for key in [RAW_VMM, RAW_CPU_MODEL] {
        let here = source_fd.attributes.raw.get(key).filter(|v| !v.is_empty());
        let there = d.failure_domain_raw.get(key).filter(|v| !v.is_empty());
        if here.is_none() || here != there {
            return Some(format!(
                "{key} {} is not the source's {}",
                there.map_or("(none)", String::as_str),
                here.map_or("(none)", String::as_str)
            ));
        }
    }
    None
}

/// Memory left on the destination after the move, MiB, and its free vCPUs. Memory is the
/// provider's measured figure when it publishes one (ADR-0128), else its guest budget less
/// what is placed there (ADR-0107).
fn room_after(
    i: &MoveInputs<'_>,
    classes: &HashMap<String, &VMClass>,
    p: &Provider,
    d: &Decision,
) -> (u64, u64) {
    let Some(capacity) =
        failure_domain(p, &d.failure_domain_name).and_then(|fd| fd.attributes.capacity.as_ref())
    else {
        return (0, 0);
    };
    let overhead = capacity.memory_overhead_mi_b_per_vm.unwrap_or(0);
    let used = usage_on(
        i.vm,
        i.existing_vms,
        classes,
        &p.name_any(),
        &d.failure_domain_name,
        overhead,
    );
    let free = capacity.memory_available_mi_b.unwrap_or_else(|| {
        capacity
            .memory_mi_b
            .unwrap_or(0)
            .saturating_sub(used.memory_mi_b)
    });
    let override_ = i.vm.spec.hardware_override.as_ref();
    let needs = u64::from(effective_memory_mi_b(i.class, override_)) + overhead;
    let cpus_free = u64::from(capacity.cpus.unwrap_or(0))
        .saturating_sub(used.cpus + u64::from(effective_cpus(i.class, override_)));
    (free.saturating_sub(needs), cpus_free)
}

#[cfg(test)]
#[path = "move_admission_tests.rs"]
mod move_admission_tests;
