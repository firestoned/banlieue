// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! `Provider.status` for this host: one failure domain, the classes it can
//! really serve, and whether it can run guests at all.
//!
//! A class the `Provider` declares is published as available only when its
//! mapping's `target.hostClass` names a class in the host config **and** the
//! directory or bridge behind it exists now. The scheduler places VMs from
//! this list, so advertising a class that cannot work means a VM that is
//! scheduled and then fails on the host (the same rule the libvirt provider
//! applies to pools and networks).
//!
//! Features are passed through from the `Provider`, except that `vtpm` is
//! withheld unless this host can really serve one (ADR-0065 Decision 2): a
//! `[tpm]` section whose `swtpm`, `swtpm_setup`, setup configuration and
//! EK CA certificate all exist. Advertising it otherwise would let the
//! scheduler place a `tpmEnabled` VM here only for planning to refuse it.
//! With a vTPM, the host's EK CA certificate is published on the status
//! (Decision 6).

use crate::error::Result;
use crate::host_config::{AttestationSection, HostConfig};
pub use crate::plan::VMM_MEMORY_OVERHEAD_MIB;
use crate::reconciler::Context;
use crate::sys;
use crate::vfio;
use banlieue_api::banlieue::provider::ProviderAttestation;
use banlieue_api::banlieue::{
    DeviceCapacity, FEATURE_MOVE, FailureDomain, FailureDomainAttributes, FailureDomainCapacity,
    Provider, ProviderStatus, RAW_CPU_MODEL, RAW_MOVE_ENDPOINT, RAW_STORAGE_WITHOUT_REFLINK,
    RAW_VMM, StorageCapacity,
};
use banlieue_provider_sdk::capacity::{BYTES_PER_GIB, available_memory_mib, min_known};
use banlieue_provider_sdk::reconciler::requeue_long;
use banlieue_provider_sdk::ssa::apply_status;
pub use banlieue_provider_sdk::status::provider_condition_types as condition_types;
use banlieue_provider_sdk::status::{condition_status, set_condition};
use kube::ResourceExt;
use kube::api::Api;
use kube::runtime::controller::Action;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use std::time::SystemTime;
use tracing::{info, warn};

/// The key in a class mapping's `target` naming the host class.
pub const TARGET_KEY_HOST_CLASS: &str = "hostClass";
/// The feature string the scheduler matches for vTPM.
const FEATURE_VTPM: &str = "vtpm";
/// Published only when a device class is usable here (ADR-0136 Decision 3).
const FEATURE_GPU_PASSTHROUGH: &str = "gpuPassthrough";
/// The KVM device.
const DEV_KVM: &str = "/dev/kvm";
/// Where the host's CPUs and memory are read from.
const PROC_CPUINFO: &str = "/proc/cpuinfo";
const PROC_MEMINFO: &str = "/proc/meminfo";
const KIB_PER_MIB: u64 = 1024;

/// Stable reasons. Operators match on these.
pub mod reasons {
    /// Running, and every declared class is served.
    pub const RECONCILED: &str = "Reconciled";
    /// Some declared classes are not served on this host.
    pub const CAPABILITIES_INCOMPLETE: &str = "CapabilitiesIncomplete";
    /// The host lacks KVM, the VMM or its firmware.
    pub const HOST_NOT_READY: &str = "HostNotReady";
    /// The Provider names a credentials Secret, which this provider must
    /// never read (ADR-0060 Decision 4).
    pub const CREDENTIALS_NOT_ALLOWED: &str = "CredentialsNotAllowed";
    /// The host opted in to attestation but the Provider asserts no
    /// `spec.attestation.hostCa` (ADR-0146 Decision 4).
    pub const HOST_CA_MISSING: &str = "HostCaMissing";
    /// `spec.attestation.hostCa` names a source this provider cannot read.
    pub const HOST_CA_UNREADABLE: &str = "HostCaUnreadable";
    /// The host's attestation CA certificate is past its `notAfter`
    /// (ADR-0146 Decision 7).
    pub const HOST_CA_EXPIRED: &str = "HostCaExpired";
}

/// The Provider field the administrator asserts the host's CA in.
const HOST_CA_FIELD: &str = "spec.attestation.hostCa";

/// Why an opted-in host holds back every guest (ADR-0146 Decision 4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostCaHold {
    /// No `spec.attestation.hostCa` on the Provider.
    Missing,
    /// `hostCa` is an inline source that is not exactly one certificate (or
    /// carries a private key); the text is the API's own rule.
    Unreadable(String),
    /// The CA certificate on the host is past its `notAfter`: a CA signed
    /// by an upstream PKI lives as long as its signer chose, and certificates
    /// it issues after that are accepted by no verifier (ADR-0146 Decision 7).
    Expired,
}

impl HostCaHold {
    /// The `Ready=False` reason.
    #[must_use]
    pub fn reason(&self) -> &'static str {
        match self {
            Self::Missing => reasons::HOST_CA_MISSING,
            Self::Unreadable(_) => reasons::HOST_CA_UNREADABLE,
            Self::Expired => reasons::HOST_CA_EXPIRED,
        }
    }

    /// The condition message: names the field.
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            Self::Missing => format!(
                "this host has [attestation] but the Provider sets no {HOST_CA_FIELD}: assert \
                 the host's ca.crt there; no guest is created until it is set (ADR-0146)"
            ),
            Self::Unreadable(why) => format!(
                "{HOST_CA_FIELD} is not usable: {why}; no guest is created until it is \
                 fixed (ADR-0146)"
            ),
            Self::Expired => "this host's attestation CA certificate has expired: no guest is \
                 created, because the certificates it would sign verify nowhere; rotate the CA \
                 (install --rotate-attestation-ca with a new name) and assert the new ca.crt \
                 (ADR-0146 Decision 7)"
                .to_string(),
        }
    }
}

/// The hold an expired CA puts on the host, `None` while it is valid or when
/// its expiry is not known. Pure: `now` is the caller's.
#[must_use]
pub fn host_ca_expiry_hold(not_after: Option<SystemTime>, now: SystemTime) -> Option<HostCaHold> {
    not_after
        .filter(|at| now >= *at)
        .map(|_| HostCaHold::Expired)
}

/// When the CA certificate in `ca_dir` expires, read from `ca.crt` alone (the
/// reconciler never needs the private key to know). `None` when there is no
/// readable certificate: an absent or corrupt CA is not this check's to report,
/// and the provider already refuses to start on one.
#[must_use]
pub fn ca_not_after(ca_dir: &Path) -> Option<SystemTime> {
    banlieue_attestation_ca::certificate_not_after(ca_dir)
}

/// Whether `provider` holds this host's guests back: only a host whose config
/// has `[attestation]` with the local CA ever does, so every other host is
/// untouched. A host on the OpenBao signer (ADR-0193) has no host CA to
/// assert, and is never held for one.
///
/// Decided from the Provider object alone, with no lookup. Absent `hostCa` is
/// [`HostCaHold::Missing`]. An inline source is judged by the API's own rule
/// (exactly one certificate, no private key). A `configMapRef` or `secretRef`
/// source counts as set and is **not** read or checked: banlieue never
/// verifies the anchor (ADR-0143 Decision 2), and the shared provider's role
/// grants no ConfigMap or Secret read.
#[must_use]
pub fn host_ca_hold(config: &HostConfig, provider: &Provider) -> Option<HostCaHold> {
    config.attestation.as_ref()?.local_ca_dir()?;
    let Some(host_ca) = provider
        .spec
        .attestation
        .as_ref()
        .and_then(|a| a.host_ca.as_ref())
    else {
        return Some(HostCaHold::Missing);
    };
    // Judge `hostCa` alone: an invalid `ekTrustBundle` is not this host's concern.
    let probe = ProviderAttestation {
        ek_trust_bundle: None,
        host_ca: Some(host_ca.clone()),
    };
    probe
        .validate()
        .err()
        .map(|why| HostCaHold::Unreadable(why.to_string()))
}

/// The hold currently in force for this host. Reads only the host's own
/// `Provider` (home namespace, which the provider already reads); nothing at
/// all unless the host opted in.
///
/// # Errors
/// The Kubernetes error reading the Provider.
pub async fn current_host_ca_hold(ctx: &Context) -> Result<Option<HostCaHold>> {
    if ctx
        .config
        .attestation
        .as_ref()
        .and_then(AttestationSection::local_ca_dir)
        .is_none()
    {
        return Ok(None);
    }
    let namespace = &ctx.config.provider.namespace;
    let api: Api<Provider> = Api::namespaced(ctx.client.clone(), namespace);
    let provider = api.get(&ctx.config.provider.name).await?;
    let expired = ctx
        .config
        .attestation
        .as_ref()
        .and_then(AttestationSection::local_ca_dir)
        .and_then(|dir| host_ca_expiry_hold(ca_not_after(dir), SystemTime::now()));
    Ok(host_ca_hold(&ctx.config, &provider).or(expired))
}

/// What the host has right now. Gathered by [`gather_facts`]; separate so the
/// status logic is testable without a host.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HostFacts {
    /// `/dev/kvm` exists.
    pub kvm: bool,
    /// The VMM binary exists.
    pub vmm_binary: bool,
    /// The firmware exists.
    pub firmware: bool,
    /// Host storage classes whose directory exists.
    pub storage_present: BTreeSet<String>,
    /// Host network classes whose bridge exists.
    pub bridges_present: BTreeSet<String>,
    /// A vTPM can be manufactured and run here.
    pub vtpm: bool,
    /// The host's EK CA certificate (PEM), when it parses as one.
    pub ek_ca_pem: Option<String>,
    /// When the attestation CA certificate expires, for a host that opted in
    /// and has a readable one (ADR-0146 Decision 7).
    pub ca_not_after: Option<SystemTime>,
    /// What the host has to give guests.
    pub capacity: HostCapacity,
    /// Host storage classes whose filesystem cannot reflink, so each clone
    /// there is a full copy (`sys::supports_reflink`). Not a gap: guests run,
    /// their first boot is slower.
    pub storage_without_reflink: BTreeSet<String>,
    /// The budget the host declares for guests: its guests' slice and their
    /// parent (ADR-0105, ADR-0106). Read from systemd by the reconciler.
    pub guest_budget: SliceBudget,
    /// Each host device class, checked (ADR-0136 Decision 2).
    pub devices: BTreeMap<String, vfio::ClassReport>,
    /// The PCI addresses this host's machines have reserved in
    /// `status.devices` (ADR-0136 Decision 8): not free, whatever their node
    /// shows (a node is root's again after a reboot, or before a powered-off
    /// machine starts). Filled by the status pass from the machine list.
    pub reserved_devices: BTreeSet<String>,
}

/// The limits systemd enforces on guests together, from
/// `banlieue-guests.slice` and `banlieue.slice` (the tighter of the two).
/// `None`: that dimension is unbounded.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SliceBudget {
    /// CPUs the guests may use: the tighter of `AllowedCPUs` and `CPUQuota=`
    /// (the quota is the only CPU budget on a cgroup v1 host, ADR-0139).
    pub allowed_cpus: Option<u32>,
    /// `MemoryMax`, MiB.
    pub memory_max_mib: Option<u64>,
    /// What the guests may still take under those limits now, MiB: the
    /// smallest `MemoryMax` less `MemoryCurrent` of the two slices
    /// (ADR-0128).
    pub memory_headroom_mib: Option<u64>,
}

/// What guests may use on this host (ADR-0107): each figure is the host's
/// (memory less reserved hugepages), or the slice budget's when that is
/// smaller or the host's is unknown; plus the per-VM VMM overhead.
///
/// The measured free memory (ADR-0128) is the host's `MemAvailable`, or the
/// slices' headroom when smaller, capped at the memory guests may use and
/// rounded down to a whole GiB. Storage is added by [`compute_status`],
/// which knows the Provider's class names.
#[must_use]
pub fn guest_capacity(host: &HostCapacity, budget: &SliceBudget) -> FailureDomainCapacity {
    let host_memory = host
        .memory_mib
        .map(|m| m.saturating_sub(host.hugepages_mib.unwrap_or(0)));
    let memory_mi_b = min_known(host_memory, budget.memory_max_mib);
    let available = available_memory_mib(
        min_known(host.memory_available_mib, budget.memory_headroom_mib),
        memory_mi_b,
    );
    FailureDomainCapacity {
        cpus: min_known(host.cpus, budget.allowed_cpus),
        memory_mi_b,
        memory_overhead_mi_b_per_vm: Some(VMM_MEMORY_OVERHEAD_MIB),
        memory_available_mi_b: available,
        storage: Vec::new(),
        devices: Vec::new(),
        mac_hosts: None,
    }
}

/// The host's capacity, as published on its failure domain. Each figure is
/// `None` (left out of status) when the host would not give it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HostCapacity {
    /// Logical CPUs.
    pub cpus: Option<u32>,
    /// The CPU model, as `/proc/cpuinfo` names it.
    pub cpu_model: Option<String>,
    /// Physical memory, MiB.
    pub memory_mib: Option<u64>,
    /// Memory reserved as hugepages, MiB. Reserved, not allocated on demand,
    /// so it is its own figure: a scheduler that counts it as free memory
    /// overcommits a host that looks half empty.
    pub hugepages_mib: Option<u64>,
    /// `MemAvailable`, MiB: what a new guest could take now (ADR-0128).
    pub memory_available_mib: Option<u64>,
    /// The filesystem behind each host storage class, by host class name.
    pub storage: BTreeMap<String, StoreSpace>,
}

/// One filesystem's size and free space, whole GiB rounded down.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StoreSpace {
    /// Its size (`f_blocks`).
    pub total_gib: u64,
    /// Space an unprivileged writer may use (`f_bavail`).
    pub free_gib: u64,
}

/// Logical CPU count and the first CPU's model from `/proc/cpuinfo` text.
#[must_use]
pub fn parse_cpuinfo(text: &str) -> (Option<u32>, Option<String>) {
    let field = |l: &str, key: &str| {
        let (k, v) = l.split_once(':')?;
        (k.trim() == key).then(|| v.trim().to_string())
    };
    let count = text
        .lines()
        .filter(|l| field(l, "processor").is_some())
        .count();
    let model = text.lines().find_map(|l| field(l, "model name"));
    (u32::try_from(count).ok().filter(|n| *n > 0), model)
}

/// Total memory and reserved hugepages, both MiB, from `/proc/meminfo` text.
#[must_use]
pub fn parse_meminfo(text: &str) -> (Option<u64>, Option<u64>) {
    let value = |key: &str| {
        text.lines().find_map(|l| {
            let (k, v) = l.split_once(':')?;
            if k.trim() != key {
                return None;
            }
            v.split_whitespace().next()?.parse::<u64>().ok()
        })
    };
    let memory = value("MemTotal").map(|kib| kib / KIB_PER_MIB);
    let hugepages = value("HugePages_Total")
        .zip(value("Hugepagesize"))
        .map(|(count, page_kib)| count * page_kib / KIB_PER_MIB);
    (memory, hugepages)
}

/// `MemAvailable`, MiB, from `/proc/meminfo` text.
#[must_use]
pub fn parse_mem_available(text: &str) -> Option<u64> {
    text.lines().find_map(|l| {
        let (k, v) = l.split_once(':')?;
        if k.trim() != "MemAvailable" {
            return None;
        }
        let kib = v.split_whitespace().next()?.parse::<u64>().ok()?;
        Some(kib / KIB_PER_MIB)
    })
}

/// Size and free space of the filesystem holding `dir`.
fn store_space(dir: &Path) -> Option<StoreSpace> {
    let st = rustix::fs::statvfs(dir).ok()?;
    Some(StoreSpace {
        total_gib: st.f_blocks.saturating_mul(st.f_frsize) / BYTES_PER_GIB,
        free_gib: st.f_bavail.saturating_mul(st.f_frsize) / BYTES_PER_GIB,
    })
}

fn gather_capacity(config: &HostConfig) -> HostCapacity {
    let (cpus, cpu_model) = std::fs::read_to_string(PROC_CPUINFO)
        .map(|t| parse_cpuinfo(&t))
        .unwrap_or_default();
    let meminfo = std::fs::read_to_string(PROC_MEMINFO).unwrap_or_default();
    let (memory_mib, hugepages_mib) = parse_meminfo(&meminfo);
    HostCapacity {
        cpus,
        cpu_model,
        memory_mib,
        hugepages_mib,
        memory_available_mib: parse_mem_available(&meminfo),
        storage: config
            .storage_classes
            .iter()
            .filter_map(|(n, p)| Some((n.clone(), store_space(p)?)))
            .collect(),
    }
}

/// Whether this host can take part in a move (ADR-0127 Decisions 7 and 10): it has a `[move]`
/// listener, and no storage class whose clones are full copies.
#[must_use]
pub fn can_move(config: &HostConfig, facts: &HostFacts) -> bool {
    config.r#move.is_some() && facts.storage_without_reflink.is_empty()
}

/// Look at the host. Nothing visible is created: apart from existence checks,
/// the only probe is the reflink one, which clones between unnamed files.
#[must_use]
pub fn gather_facts(config: &HostConfig) -> HostFacts {
    HostFacts {
        reserved_devices: BTreeSet::new(),
        kvm: Path::new(DEV_KVM).exists(),
        vmm_binary: config.vmm.binary.exists(),
        firmware: config.vmm.firmware.exists(),
        storage_present: config
            .storage_classes
            .iter()
            .filter(|(_, p)| p.is_dir())
            .map(|(n, _)| n.clone())
            .collect(),
        bridges_present: config
            .network_classes
            .iter()
            .filter(|(_, class)| sys::interface_exists(class.bridge()))
            .map(|(n, _)| n.clone())
            .collect(),
        vtpm: config.tpm.as_ref().is_some_and(|t| {
            [
                &t.swtpm,
                &t.swtpm_setup,
                &t.setup_config,
                &t.ek_ca_certificate,
            ]
            .iter()
            .all(|p| p.is_file())
        }),
        ca_not_after: config
            .attestation
            .as_ref()
            .and_then(AttestationSection::local_ca_dir)
            .and_then(ca_not_after),
        ek_ca_pem: config
            .tpm
            .as_ref()
            .and_then(|t| std::fs::read_to_string(&t.ek_ca_certificate).ok())
            .and_then(|text| banlieue_provider_sdk::ek::parse_ek_pem_str(&text)),
        capacity: gather_capacity(config),
        // A probe that cannot answer (an unwritable or missing directory) is
        // not reported: the directory's absence is already a capability gap.
        storage_without_reflink: config
            .storage_classes
            .iter()
            .filter(|(_, p)| matches!(sys::supports_reflink(p), Ok(false)))
            .map(|(n, _)| n.clone())
            .collect(),
        guest_budget: SliceBudget::default(),
        devices: vfio::check_classes(&vfio::RealView, &config.device_classes, &config.guests),
    }
}

/// Why no device of any class is served here, whatever the devices look
/// like: memory a device guest pins can never be reclaimed, so it is served
/// only under a root-set ceiling on all guests together (ADR-0136 Decision 6).
fn devices_blocked(facts: &HostFacts) -> Option<&'static str> {
    facts
        .guest_budget
        .memory_max_mib
        .is_none()
        .then_some("the guests slice has no MemoryMax (install --guest-memory-max)")
}

/// One capacity entry per host device class: usable devices, and those no
/// guest uid holds (ADR-0136 Decision 3).
fn device_capacity(facts: &HostFacts) -> Vec<DeviceCapacity> {
    let blocked = devices_blocked(facts).is_some();
    facts
        .devices
        .iter()
        .map(|(class, report)| {
            let usable: &[vfio::Device] = if blocked { &[] } else { &report.usable };
            let free = usable
                .iter()
                .filter(|d| d.node == vfio::GroupNode::Free)
                .filter(|d| !facts.reserved_devices.contains(&d.address))
                .count();
            let mut ids = usable.iter().map(|d| d.vendor_device.as_deref());
            let first = ids.next().flatten();
            let vendor_device = first
                .filter(|f| ids.all(|id| id == Some(*f)))
                .map(str::to_string);
            DeviceCapacity {
                device_class: class.clone(),
                total: u32::try_from(usable.len()).unwrap_or(u32::MAX),
                free: u32::try_from(free).unwrap_or(u32::MAX),
                vendor_device,
            }
        })
        .collect()
}

/// Why a mapped host device class serves nothing here, or `None` when it
/// serves at least one device.
fn device_class_gap(facts: &HostFacts, host_class: &str) -> Option<String> {
    let Some(report) = facts.devices.get(host_class) else {
        return Some(format!("host declares no device class {host_class}"));
    };
    if let Some(why) = devices_blocked(facts) {
        return Some(why.to_string());
    }
    if !report.usable.is_empty() {
        return None;
    }
    Some(
        report
            .problems
            .first()
            .cloned()
            .unwrap_or_else(|| format!("no usable device in {host_class}")),
    )
}

fn host_class(target: Option<&BTreeMap<String, String>>) -> Option<&str> {
    target
        .and_then(|t| t.get(TARGET_KEY_HOST_CLASS))
        .map(String::as_str)
}

/// Publish the host's capacity; a figure it would not give is left out.
fn insert_capacity(raw: &mut BTreeMap<String, String>, c: &HostCapacity) {
    let figures = [
        ("cpus", c.cpus.map(|v| v.to_string())),
        (RAW_CPU_MODEL, c.cpu_model.clone()),
        ("memoryMiB", c.memory_mib.map(|v| v.to_string())),
        ("hugepagesMiB", c.hugepages_mib.map(|v| v.to_string())),
    ];
    for (key, value) in figures {
        if let Some(v) = value {
            raw.insert(key.to_string(), v);
        }
    }
    // This class never offers nested virtualization, whatever the CPU can
    // do: the VMM is always started with `nested=off` (ADR-0061).
    raw.insert("nestedVirtualization".to_string(), "false".to_string());
}

/// The `Provider` status for this host.
#[must_use]
pub fn compute_status(
    provider: &Provider,
    config: &HostConfig,
    facts: &HostFacts,
    generation: i64,
) -> ProviderStatus {
    let caps = &provider.spec.capabilities;
    let mut missing: Vec<String> = Vec::new();

    let mut storage = Vec::new();
    let mut store_capacity = Vec::new();
    for c in &caps.storage_classes {
        match host_class(c.target.as_ref()) {
            Some(h) if facts.storage_present.contains(h) => {
                storage.push(c.name.clone());
                if let Some(space) = facts.capacity.storage.get(h) {
                    store_capacity.push(StorageCapacity {
                        storage_class: c.name.clone(),
                        total_gi_b: Some(space.total_gib),
                        free_gi_b: Some(space.free_gib),
                        shared: false,
                    });
                }
            }
            _ => missing.push(format!("storageClass {}", c.name)),
        }
    }
    for c in &caps.device_classes {
        if let Some(why) = device_class_gap(facts, &c.target.host_class) {
            missing.push(format!("deviceClass {} ({why})", c.name));
        }
    }
    let device_served =
        devices_blocked(facts).is_none() && facts.devices.values().any(|r| !r.usable.is_empty());
    let mut network = Vec::new();
    for c in &caps.network_classes {
        match host_class(c.target.as_ref()) {
            Some(h) if facts.bridges_present.contains(h) => network.push(c.name.clone()),
            _ => missing.push(format!("networkClass {}", c.name)),
        }
    }

    let name = provider.name_any();
    let mut labels = provider.metadata.labels.clone().unwrap_or_default();
    labels.insert("name".to_string(), name.clone());

    let mut raw = BTreeMap::new();
    raw.insert(
        RAW_VMM.to_string(),
        format!("cloud-hypervisor {}", config.vmm.version),
    );
    raw.insert(
        "hostStorageClasses".to_string(),
        config.storage_class_names().join(","),
    );
    raw.insert(
        "hostNetworkClasses".to_string(),
        config.network_class_names().join(","),
    );
    insert_capacity(&mut raw, &facts.capacity);
    if !facts.storage_without_reflink.is_empty() {
        let classes: Vec<&str> = facts
            .storage_without_reflink
            .iter()
            .map(String::as_str)
            .collect();
        raw.insert(RAW_STORAGE_WITHOUT_REFLINK.to_string(), classes.join(","));
    }

    // ADR-0180: where this host listens for a move, on its own Provider (which only it writes),
    // published exactly when it advertises `move`; a move's source connects there and nowhere else.
    if let Some(section) = config.r#move.as_ref()
        && can_move(config, facts)
        && caps.features.iter().any(|f| f == FEATURE_MOVE)
    {
        raw.insert(RAW_MOVE_ENDPOINT.to_string(), section.listen.to_string());
    }

    let fd = FailureDomain {
        name,
        labels,
        attributes: FailureDomainAttributes {
            available_storage_classes: storage,
            available_network_classes: network,
            features: caps
                .features
                .iter()
                .filter(|f| f.as_str() != FEATURE_VTPM || facts.vtpm)
                .filter(|f| f.as_str() != FEATURE_GPU_PASSTHROUGH || device_served)
                // `move` is advertised only by a host that can send and receive a guest
                // (ADR-0127 Decisions 3, 7 and 10): one with a `[move]` listener, whose every
                // storage class can reflink (the precopy clone is taken with the guest paused).
                .filter(|f| f.as_str() != FEATURE_MOVE || can_move(config, facts))
                .cloned()
                .collect(),
            raw,
            capacity: Some(FailureDomainCapacity {
                storage: store_capacity,
                devices: device_capacity(facts),
                ..guest_capacity(&facts.capacity, &facts.guest_budget)
            }),
        },
    };

    // Start from what is published, so an unchanged condition keeps its
    // lastTransitionTime instead of moving it every pass.
    let mut conditions = provider
        .status
        .as_ref()
        .map(|s| s.conditions.clone())
        .unwrap_or_default();
    set_condition(
        &mut conditions,
        condition_types::PROVIDER_REACHABLE,
        condition_status::TRUE,
        reasons::RECONCILED,
        "host-resident provider running".to_string(),
        generation,
    );

    let mut host_gaps = Vec::new();
    if !facts.kvm {
        host_gaps.push("/dev/kvm");
    }
    if !facts.vmm_binary {
        host_gaps.push("cloud-hypervisor binary");
    }
    if !facts.firmware {
        host_gaps.push("CLOUDHV.fd firmware");
    }
    // Checked first: a misconfigured Provider is refused whatever the host
    // looks like, and the Secret it names is never read.
    let credentials_named = provider.spec.connection.credentials_ref.is_some();
    let hold = host_ca_hold(config, provider).or_else(|| {
        config
            .attestation
            .as_ref()
            .and_then(AttestationSection::local_ca_dir)
            .and_then(|_| host_ca_expiry_hold(facts.ca_not_after, SystemTime::now()))
    });
    let (status, reason, message) = if credentials_named {
        (
            condition_status::FALSE,
            reasons::CREDENTIALS_NOT_ALLOWED,
            "spec.connection.credentialsRef must be unset: this provider runs on the host and \
             reads no Secret (ADR-0060 Decision 4)"
                .to_string(),
        )
    } else if let Some(hold) = &hold {
        (condition_status::FALSE, hold.reason(), hold.message())
    } else if !host_gaps.is_empty() {
        (
            condition_status::FALSE,
            reasons::HOST_NOT_READY,
            format!("host is missing: {}", host_gaps.join(", ")),
        )
    } else if !missing.is_empty() {
        (
            condition_status::FALSE,
            reasons::CAPABILITIES_INCOMPLETE,
            format!(
                "declared but not served on this host: {}",
                missing.join(", ")
            ),
        )
    } else {
        (
            condition_status::TRUE,
            reasons::RECONCILED,
            "every declared class is served".to_string(),
        )
    };
    set_condition(
        &mut conditions,
        condition_types::READY,
        status,
        reason,
        message,
        generation,
    );

    ProviderStatus {
        // A host that cannot run guests advertises no failure domain, so the
        // scheduler places nothing here.
        failure_domains: if host_gaps.is_empty() && !credentials_named && hold.is_none() {
            vec![fd]
        } else {
            vec![]
        },
        conditions,
        // Owned by banlieue-operator's field manager (ADR-0012).
        workload: None,
        observed_generation: Some(generation),
        // Decision 6: the anchor for this host's guests' EK certificates.
        ek_ca_certificates: if facts.vtpm {
            facts.ek_ca_pem.clone().into_iter().collect()
        } else {
            Vec::new()
        },
        // Written only by a cloud provider's machine reconciler (ADR-0178).
        zone_skips: Vec::new(),
    }
}

/// Whether `provider` is the one this host serves.
#[must_use]
pub fn is_this_host(provider: &Provider, config: &HostConfig) -> bool {
    provider.name_any() == config.provider.name
        && provider.namespace().as_deref() == Some(config.provider.namespace.as_str())
}

/// Reconcile this host's `Provider`: look at the host, publish what it can
/// serve. Requeued on a long period because host facts (a bridge coming
/// up, the firmware being installed) change without any Kubernetes event.
///
/// # Errors
/// Kubernetes API errors from the status patch.
pub async fn reconcile(provider: Arc<Provider>, ctx: Arc<Context>) -> Result<Action> {
    if !is_this_host(&provider, &ctx.config) {
        return Ok(Action::await_change());
    }
    let name = provider.name_any();
    let generation = provider.metadata.generation.unwrap_or(0);
    let mut facts = gather_facts(&ctx.config);
    facts.guest_budget = ctx.host.guest_slice_budget().await;
    if !ctx.config.device_classes.is_empty() {
        // Every machine this host serves, in every namespace, as the device
        // assignment counts them.
        let machines = ctx.machines().list(&Default::default()).await?.items;
        facts.reserved_devices = machines
            .iter()
            .filter(|m| crate::reconciler::is_ours(m, &ctx.config))
            .flat_map(|m| m.status.iter().flat_map(|s| s.devices.iter()))
            .map(|d| d.address.clone())
            .collect();
    }
    let status = compute_status(&provider, &ctx.config, &facts, generation);
    if status.failure_domains.is_empty() {
        warn!(provider = %name, ?facts, "host cannot run guests");
    }
    patch_status(&ctx, &name, &status).await?;
    info!(provider = %name, "Provider status published");
    Ok(requeue_long())
}

async fn patch_status(ctx: &Context, name: &str, status: &ProviderStatus) -> Result<()> {
    let api: Api<Provider> = Api::namespaced(ctx.client.clone(), &ctx.config.provider.namespace);
    // Scoped per ADR-0087. Force is still right here: this host is the
    // sole writer of its OWN Provider's status, so there is no other
    // manager to take fields from.
    apply_status(&api, name, &ctx.config.field_manager(), status, true).await?;
    Ok(())
}

#[cfg(test)]
#[path = "provider_tests.rs"]
mod provider_tests;
