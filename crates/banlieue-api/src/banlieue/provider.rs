// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! `banlieue.io/v1alpha1` Provider CRD.
//!
//! A Provider represents one backend instance: one vCenter, one Proxmox
//! cluster, one libvirt host (or libvirtd endpoint). It carries the
//! connection details and the admin-curated list of storage and network
//! classes that this backend exposes.
//!
//! Capability discovery is explicit by design: the admin lists every
//! storage class and network class along with the concrete backend target,
//! and the provider's controller verifies them and reports per-failure-domain
//! availability in status.

use crate::aws;
use crate::banlieue::vmimage::Architecture;
use crate::banlieue::zone_skip::{MAX_ZONE_SKIPS, ZoneSkip};
use crate::common::*;
use crate::infrastructure::lambda_microvm_machine;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{Condition, Time};
use kube::CustomResource;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// On a `Provider`, `"true"` means: place no new VM here (ADR-0124). The scheduler drops it right
/// after the selector; VMs already on it stay. Any other value, or none, is schedulable. Set it to
/// cordon a host, by `kubectl label` or from a controller such as faubourg.
pub const LABEL_UNSCHEDULABLE: &str = "banlieue.io/unschedulable";

/// On a `Provider`, the zone its host belongs to (ADR-0127 Decision 3). Two Cloud Hypervisor
/// Providers with the same non-empty value are hosts a VM may move between: the label is the
/// operator's statement that they share the L2 segments behind the VM's network classes, which
/// banlieue cannot verify. Set by faubourg from the host's `AvailabilityZone`, or by hand.
pub const LABEL_ZONE: &str = "banlieue.io/zone";

/// The `spec.capabilities.features` and published feature name for a Provider that can send and
/// receive VM moves (ADR-0127). A Cloud Hypervisor host advertises it only when its host config
/// sets `[move] listen`.
pub const FEATURE_MOVE: &str = "move";

/// `raw` attribute key on a failure domain: the VMM version string. A move is admitted only
/// between hosts publishing the identical value (ADR-0127 Decision 3).
pub const RAW_VMM: &str = "vmm";

/// `raw` attribute key on a failure domain: the host CPU model. A move is admitted only between
/// hosts publishing the identical value, since the guest sees the host CPU (ADR-0127 Decision 3).
pub const RAW_CPU_MODEL: &str = "cpuModel";

/// `raw` attribute key on a failure domain: the storage classes, comma-separated, whose
/// filesystem cannot reflink, so each clone there is a full copy. A move is not admitted for a
/// VM with a disk on one of them (ADR-0127 Decision 7).
pub const RAW_STORAGE_WITHOUT_REFLINK: &str = "storageWithoutReflink";
/// `attributes.raw` key: the `address:port` a Cloud Hypervisor host listens on for a move, its
/// `[move] listen` (ADR-0180). Published only by a failure domain that advertises `move`; a
/// move's source connects there and nowhere else.
pub const RAW_MOVE_ENDPOINT: &str = "moveEndpoint";

/// `attributes.raw` key on an `ec2` failure domain: the `VMClass`es offered
/// there, comma-separated, whose mapped instance type reports
/// `NitroEnclavesSupport=supported` (ADR-0187 Decision 2). Published beside
/// `tpmVmClasses`, and read the same way: a class missing from it, or a
/// list that is not published, refuses a class with `nitroEnclave`, since
/// an enclave is never assumed.
pub const RAW_EC2_ENCLAVE_VM_CLASSES: &str = "enclaveVmClasses";

/// `attributes.raw` key on an `ec2` failure domain: the sizing facts of the
/// instance type each class in [`RAW_EC2_ENCLAVE_VM_CLASSES`] maps to there,
/// so the scheduler can check a class's enclave fits its type without the
/// provider reading `VMClass` (ADR-0187 Decision 2). One entry per class,
/// keyed by class name, comma-separated:
/// `<class>=<DefaultVCpus>/<DefaultThreadsPerCore>/<SizeInMiB>`, as
/// `DescribeInstanceTypes` reports them. Written by
/// [`format_enclave_class_sizes`] and read by
/// [`parse_enclave_class_sizes`]; a class without an entry has no known
/// size and refuses, like an unpublished list.
pub const RAW_EC2_ENCLAVE_VM_CLASS_SIZES: &str = "enclaveVmClassSizes";

/// Between entries of [`RAW_EC2_ENCLAVE_VM_CLASS_SIZES`].
const ENCLAVE_SIZES_ENTRY_SEPARATOR: char = ',';
/// Between a class name and its sizing facts.
const ENCLAVE_SIZES_CLASS_SEPARATOR: char = '=';
/// Between the three sizing facts.
const ENCLAVE_SIZES_FACT_SEPARATOR: char = '/';

/// The sizing facts of an `ec2` instance type that decide whether a class's
/// Nitro Enclave fits it (ADR-0187 Decision 2), as `DescribeInstanceTypes`
/// reports them. Every figure is at least 1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EnclaveTypeSizing {
    /// `VCpuInfo.DefaultVCpus`.
    pub default_vcpus: u32,
    /// `VCpuInfo.DefaultThreadsPerCore`: an enclave's vCPUs are a multiple
    /// of it (whole cores).
    pub default_threads_per_core: u32,
    /// `MemoryInfo.SizeInMiB`.
    pub memory_mi_b: u64,
}

/// The value of [`RAW_EC2_ENCLAVE_VM_CLASS_SIZES`] for `sizes`, one entry
/// per class, sorted by class name so the published status is stable.
#[must_use]
pub fn format_enclave_class_sizes<'a>(
    sizes: impl IntoIterator<Item = (&'a str, EnclaveTypeSizing)>,
) -> String {
    let sorted: BTreeMap<&str, EnclaveTypeSizing> = sizes.into_iter().collect();
    sorted
        .iter()
        .map(|(class, s)| {
            format!(
                "{class}{ENCLAVE_SIZES_CLASS_SEPARATOR}{}{ENCLAVE_SIZES_FACT_SEPARATOR}{}{ENCLAVE_SIZES_FACT_SEPARATOR}{}",
                s.default_vcpus, s.default_threads_per_core, s.memory_mi_b
            )
        })
        .collect::<Vec<_>>()
        .join(&ENCLAVE_SIZES_ENTRY_SEPARATOR.to_string())
}

/// The sizing facts per class in a [`RAW_EC2_ENCLAVE_VM_CLASS_SIZES`] value.
/// An empty value is an empty map.
///
/// # Errors
/// A human-readable reason when any entry is malformed: not
/// `<class>=<u32>/<u32>/<u64>`, an empty class, a zero figure, or a class
/// listed twice. Never a partial map, so a caller treats a malformed value
/// as unpublished.
pub fn parse_enclave_class_sizes(
    value: &str,
) -> Result<BTreeMap<String, EnclaveTypeSizing>, String> {
    let mut sizes = BTreeMap::new();
    if value.is_empty() {
        return Ok(sizes);
    }
    for entry in value.split(ENCLAVE_SIZES_ENTRY_SEPARATOR) {
        let bad = || {
            format!(
                "{RAW_EC2_ENCLAVE_VM_CLASS_SIZES} entry {entry:?} is not <class>=<vCPUs>/<threads per core>/<MiB>"
            )
        };
        let (class, facts) = entry
            .split_once(ENCLAVE_SIZES_CLASS_SEPARATOR)
            .ok_or_else(bad)?;
        let mut figures = facts.split(ENCLAVE_SIZES_FACT_SEPARATOR);
        let (Some(vcpus), Some(threads), Some(memory), None) = (
            figures.next(),
            figures.next(),
            figures.next(),
            figures.next(),
        ) else {
            return Err(bad());
        };
        let sizing = EnclaveTypeSizing {
            default_vcpus: vcpus.parse().map_err(|_| bad())?,
            default_threads_per_core: threads.parse().map_err(|_| bad())?,
            memory_mi_b: memory.parse().map_err(|_| bad())?,
        };
        if class.is_empty()
            || sizing.default_vcpus == 0
            || sizing.default_threads_per_core == 0
            || sizing.memory_mi_b == 0
        {
            return Err(bad());
        }
        if sizes.insert(class.to_string(), sizing).is_some() {
            return Err(format!(
                "{RAW_EC2_ENCLAVE_VM_CLASS_SIZES} lists class {class:?} twice"
            ));
        }
    }
    Ok(sizes)
}

#[derive(CustomResource, Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[kube(
    group = "banlieue.io",
    version = "v1alpha1",
    kind = "Provider",
    plural = "providers",
    shortname = "prov",
    namespaced,
    status = "ProviderStatus",
    derive = "PartialEq",
    printcolumn = r#"{"name":"Class","type":"string","jsonPath":".spec.providerClassRef.name"}"#,
    printcolumn = r#"{"name":"Endpoint","type":"string","jsonPath":".spec.connection.endpoint","priority":1}"#,
    printcolumn = r#"{"name":"Ready","type":"string","jsonPath":".status.conditions[?(@.type=='Ready')].status"}"#,
    printcolumn = r#"{"name":"Heartbeat","type":"string","jsonPath":".status.workload.heartbeat"}"#,
    printcolumn = r#"{"name":"Age","type":"date","jsonPath":".metadata.creationTimestamp"}"#
)]
#[serde(rename_all = "camelCase")]
/// Provider — one backend instance registered with banlieue.
///
/// A Provider represents a single place VMs can run: one vCenter, one Proxmox
/// cluster, or one libvirt host. It carries the connection details and an
/// admin-curated declaration of the storage classes, network classes, and
/// features that backend exposes. Its controller logs in, verifies those
/// capabilities, and publishes the reachable `status.failureDomains[]`.
///
/// # Why create one
///
/// - **Make a backend schedulable.** A VirtualMachine can only be placed on a
///   Provider — no Provider, nowhere to run.
/// - **Declare capabilities explicitly.** `spec.capabilities` maps abstract
///   class names (the ones VMClass / VMImage request) to concrete backend
///   targets (a datastore, a port group). That mapping is the contract the
///   scheduler matches against — capabilities are declared, not guessed.
/// - **Model many backends, including duplicates.** A cluster can hold many
///   Providers of the same class (`prod-vsphere`, `dr-vsphere`) and mix
///   classes freely.
///
/// The provider's controller talks to the backend; banlieue's main controller
/// never does. Communication between them is CRD-only.
pub struct ProviderSpec {
    /// Reference to a ProviderClass that identifies the backend type.
    ///
    /// For v1alpha1 the ProviderClass CRD is deferred; treat this as a name
    /// drawn from a well-known set: `vsphere`, `proxmox`, `libvirt`,
    /// `cloud-hypervisor`, `firecracker`, `azure`, `ec2`, `lambda-microvms`. A future
    /// ProviderClass CRD will provide install metadata (image, RBAC) without
    /// changing this reference.
    pub provider_class_ref: LocalObjectReference,

    /// Connection details for the backend.
    pub connection: ProviderConnection,

    /// Admin-defined capability mappings. Every storage / network class that
    /// VMClass and VMImage may request MUST be listed here for this provider
    /// to be considered by the scheduler.
    #[serde(default, skip_serializing_if = "ProviderCapabilities::is_empty")]
    pub capabilities: ProviderCapabilities,

    /// Suspend reconciliation. Equivalent to setting the
    /// `cluster.x-k8s.io/paused` annotation but in-band.
    #[serde(default, skip_serializing_if = "is_false")]
    pub paused: bool,

    /// vSphere only: import `Url`-kind VMImages through a vCenter Content
    /// Library rather than the default datastore-upload + `MarkAsTemplate`
    /// path. Defaults to `false` (no Content Library required), matching
    /// environments where CL is not enabled. Ignored by non-vSphere classes.
    /// See ADR-0020.
    #[serde(default, skip_serializing_if = "is_false")]
    pub use_content_library: bool,

    /// Explicit overrides for individual discovered failure domains'
    /// generated `name`. The auto-computed, collision-safe name
    /// (`<provider>-<datacenter>-<cluster>` on vSphere, `<provider>-<zone>`
    /// on a cloud, hashed when too long) is always the fallback for a
    /// failure domain with no matching entry here: this is opt-in, never
    /// required. A vSphere entry is keyed by `(datacenter, cluster)`, a
    /// cloud entry (`azure`) by `zone`. See ADR-0023 and ADR-0178.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend(
        "x-kubernetes-list-type" = "map",
        "x-kubernetes-list-map-keys" = ["datacenter", "cluster", "zone"],
    ))]
    pub failure_domain_name_overrides: Vec<FailureDomainNameOverride>,

    /// Attestation trust anchors for this backend's vTPMs (ADR-0049
    /// Decision 10). Admin-supplied, never discovered: an anchor read off
    /// the hypervisor would let whoever controls the hypervisor choose the
    /// anchor that vouches for its own guests. Optional — a Provider that
    /// runs no `tpmEnabled` classes has no reason to set it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attestation: Option<ProviderAttestation>,

    /// How the scheduler places VMs on this backend (ADR-0107). Optional:
    /// without it the defaults apply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scheduling: Option<ProviderScheduling>,

    /// The namespaces this Provider serves, besides its own (ADR-0133).
    ///
    /// A label selector over `Namespace` objects. Absent means the Provider's
    /// own namespace only, so a Provider written before ADR-0133 serves nobody
    /// new. It is the single source for both readers:
    ///
    /// - the operator renders it onto the provider workload as
    ///   `--watch-namespace-selector`, so the provider watches machines in
    ///   those namespaces while it keeps its credentials in its own;
    /// - the controller considers a Provider in the provider namespace for a
    ///   VM only when this selector matches the VM's namespace labels.
    ///
    /// An empty selector (`{}`) serves nothing: banlieue never defaults to every
    /// namespace, so a Provider cannot serve all of them by omission or by
    /// accident. The selector is scope, not isolation: who may create a VM in a
    /// matching namespace is RBAC and admission policy. Set it only on a Provider
    /// in the platform's provider namespace; tenants must not be able to write it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace_selector: Option<LabelSelector>,
}

/// vCPUs the scheduler places per published CPU when a Provider does not
/// set `scheduling.cpuOvercommitRatio` (ADR-0107).
pub const DEFAULT_CPU_OVERCOMMIT_RATIO: u32 = 4;
/// Smallest `cpuOvercommitRatio`: one vCPU per CPU, no overcommit.
pub const MIN_CPU_OVERCOMMIT_RATIO: u32 = 1;
/// Largest `cpuOvercommitRatio` the API server accepts.
pub const MAX_CPU_OVERCOMMIT_RATIO: u32 = 64;
/// Share of each store's `totalGiB` the scheduler leaves free when a
/// Provider does not set `scheduling.storageReservePercent` (ADR-0128).
pub const DEFAULT_STORAGE_RESERVE_PERCENT: u32 = 10;
/// Largest `storageReservePercent` the API server accepts.
pub const MAX_STORAGE_RESERVE_PERCENT: u32 = 50;

/// Placement policy for one backend (ADR-0107).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ProviderScheduling {
    /// vCPUs the scheduler may place per CPU a failure domain publishes in
    /// `attributes.capacity.cpus`. `1` means no overcommit. CPU contention
    /// only slows guests, so the default allows 4; memory is never
    /// overcommitted. Unset: 4.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = MIN_CPU_OVERCOMMIT_RATIO, max = MAX_CPU_OVERCOMMIT_RATIO))]
    pub cpu_overcommit_ratio: Option<u32>,

    /// Percent of each store's `totalGiB` the scheduler keeps free when it
    /// places a new VM's disks (ADR-0128): a full store pauses the guests
    /// already on it. `0` disables the reserve. Unset: 10.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 0, max = MAX_STORAGE_RESERVE_PERCENT))]
    pub storage_reserve_percent: Option<u32>,
}

impl ProviderScheduling {
    /// The ratio to apply: the configured one, or
    /// [`DEFAULT_CPU_OVERCOMMIT_RATIO`].
    #[must_use]
    pub fn cpu_overcommit_ratio(&self) -> u32 {
        self.cpu_overcommit_ratio
            .unwrap_or(DEFAULT_CPU_OVERCOMMIT_RATIO)
    }

    /// The storage reserve to apply, percent: the configured one, or
    /// [`DEFAULT_STORAGE_RESERVE_PERCENT`].
    #[must_use]
    pub fn storage_reserve_percent(&self) -> u32 {
        self.storage_reserve_percent
            .unwrap_or(DEFAULT_STORAGE_RESERVE_PERCENT)
    }
}

/// PEM marker that opens a certificate block.
const PEM_CERTIFICATE_BEGIN: &str = "-----BEGIN CERTIFICATE-----";
/// PEM marker prefix of every private-key block (`PRIVATE KEY`,
/// `RSA PRIVATE KEY`, `EC PRIVATE KEY`, `ENCRYPTED PRIVATE KEY`).
const PEM_PRIVATE_KEY_MARKER: &str = "PRIVATE KEY-----";
/// Why `hostCa` was refused: not exactly one certificate.
const ERR_HOST_CA_NOT_ONE_CERT: &str = "hostCa: an inline source must hold exactly one certificate";
/// Why `hostCa` was refused: key material in a published field.
const ERR_HOST_CA_HAS_PRIVATE_KEY: &str = "hostCa: an inline source must not contain a private key";
/// Why an attestation block was refused: it anchors nothing.
const ERR_ATTESTATION_EMPTY: &str =
    "attestation: at least one of ekTrustBundle, hostCa must be set";

/// Attestation configuration for one backend (ADR-0049 Decision 10,
/// ADR-0143 Decision 2).
///
/// banlieue itself neither resolves nor verifies against anything here:
/// ADR-0049 Decision 2 keeps it out of the verification path. The fields are
/// configuration published *for the broker* (ADR-0055), which needs to know
/// which issuers the administrator trusts. Each backend uses the anchor that
/// fits its attestation path, so both are optional and [`validate`](Self::validate)
/// requires at least one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ProviderAttestation {
    /// PEM bundle of CA certificates trusted to issue this backend's vTPM
    /// endorsement-key certificates. Provenance differs per backend
    /// (ADR-0045): on vSphere the issuing CA is vCenter's; on libvirt it is
    /// each host's `swtpm_localca` issuer certificate, one entry per host.
    ///
    /// Same value-or-source shape as `connection.caBundle`: exactly one of
    /// `inline`, `configMapRef`, `secretRef` must be set (see
    /// [`CABundleSource`]); references resolve in the Provider's namespace.
    /// Removal of an issuer from this bundle is the revocation mechanism on
    /// libvirt: swtpm EK certificates never expire. Not used by the
    /// `firecracker` class, which has no vTPM, and refused at admission on
    /// `ec2`, whose NitroTPM has no EK certificate to chain (ADR-0167
    /// Decision 2).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ek_trust_bundle: Option<CABundleSource>,

    /// For the `firecracker` class: the host's attestation CA (ADR-0143
    /// Decision 2), the one certificate whose key signs the short-lived
    /// certificates the host issues to its guests. Asserted here by the
    /// administrator who installed the host, never discovered from the
    /// host's own status (ADR-0049 Decision 10).
    ///
    /// Same value-or-source shape as `ekTrustBundle`, but it must hold
    /// **exactly one** certificate and no private key: an inline source is
    /// checked by [`validate`](Self::validate). banlieue neither resolves nor
    /// verifies against it. Revocation is removing it here and from the SPIRE
    /// bundle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_ca: Option<CABundleSource>,
}

impl ProviderAttestation {
    /// Validate the attestation block's shape, the same rule an admission
    /// policy enforces.
    ///
    /// At least one anchor must be set; each one set must name exactly one
    /// source ([`CABundleSource::validate`]); and an inline `hostCa` must hold
    /// exactly one PEM certificate and no private-key block. A `configMapRef`
    /// or `secretRef` is not read here, so its content is not checked.
    ///
    /// # Errors
    /// Returns a static message naming the first rule broken.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.ek_trust_bundle.is_none() && self.host_ca.is_none() {
            return Err(ERR_ATTESTATION_EMPTY);
        }
        if let Some(bundle) = &self.ek_trust_bundle {
            bundle.validate()?;
        }
        let Some(host_ca) = &self.host_ca else {
            return Ok(());
        };
        host_ca.validate()?;
        let Some(pem) = host_ca.inline.as_deref() else {
            return Ok(());
        };
        if pem.contains(PEM_PRIVATE_KEY_MARKER) {
            return Err(ERR_HOST_CA_HAS_PRIVATE_KEY);
        }
        if pem.matches(PEM_CERTIFICATE_BEGIN).count() != 1 {
            return Err(ERR_HOST_CA_NOT_ONE_CERT);
        }
        Ok(())
    }
}

/// Explicit override for one discovered failure domain's generated `name`,
/// keyed by the `(datacenter, cluster)` pair `discover_inventory` resolves
/// it from. Named fields, not a `"dc/cluster"` string key, so a call site
/// can't accidentally swap them — same reasoning as `ImportJobIdentity`
/// (ADR-0020-era `import_job_name` fix). See ADR-0023.
///
/// A cloud `Provider` (`azure`) keys an entry by `zone` instead, the
/// availability zone name the cloud uses (`1`, `2`), and leaves
/// `datacenter` and `cluster` empty, as `ScopedTarget` does (ADR-0178
/// Decision 1). All three keys default to `""` so each shape omits the
/// others'.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct FailureDomainNameOverride {
    /// Datacenter name as vCenter reports it (matches `discover_inventory`'s
    /// walk, not an operator-chosen alias). Empty on a cloud `Provider`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    #[schemars(extend("default" = ""))]
    pub datacenter: String,
    /// Cluster name as vCenter reports it. Empty on a cloud `Provider`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    #[schemars(extend("default" = ""))]
    pub cluster: String,
    /// Availability zone name as the cloud reports it (`1`, `2` on Azure),
    /// on a cloud `Provider`. Empty on vSphere.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    #[schemars(extend("default" = ""))]
    pub zone: String,
    /// The name to use instead of the auto-computed one, e.g. `cluster-01`.
    /// Slugified the same way auto-computed names are, so `Cluster 01`
    /// still produces a valid Kubernetes name.
    pub name: String,
}

impl FailureDomainNameOverride {
    /// Whether this is a cloud entry for `zone`: `zone` matches and
    /// `datacenter` and `cluster` are empty. An empty `zone` matches
    /// nothing (ADR-0178 Decision 1).
    #[must_use]
    pub fn matches_zone(&self, zone: &str) -> bool {
        !zone.is_empty()
            && self.zone == zone
            && self.datacenter.is_empty()
            && self.cluster.is_empty()
    }
}

/// How to reach a backend: endpoint, the Secret holding its credentials, and
/// TLS handling.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ProviderConnection {
    /// Endpoint URL or URI. Format depends on provider class:
    ///   vsphere:  https://vcenter.example.com/sdk
    ///   proxmox:  https://pve.example.com:8006
    ///   libvirt:  qemu+ssh://kvm-host.example.com/system
    ///   azure:    https://management.azure.com
    ///   ec2:      https://ec2.<region>.amazonaws.com (or a VPC endpoint of it)
    ///   lambda-microvms: https://lambda.<region>.amazonaws.com (or a VPC endpoint of it)
    pub endpoint: String,

    /// Reference to a Secret in the Provider's namespace containing the
    /// credentials. Required keys depend on provider class:
    ///   vsphere:  username, password
    ///   proxmox:  username (the full API token id, user@realm!tokenid), tokenValue
    ///             (API tokens only; password/ticket auth is not supported, ADR-0074)
    ///   libvirt:  tls.crt, tls.key (mutual TLS, ADR-0011)
    ///
    /// Required by every backend that authenticates to a remote endpoint, and
    /// refused by `cloud-hypervisor`, whose provider runs on the hypervisor
    /// host and must read no Secret at all (ADR-0060 Decision 4). When unset
    /// the operator grants no Secret access whatsoever.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credentials_ref: Option<LocalObjectReference>,

    /// Skip TLS verification. Applies to vsphere and proxmox.
    ///
    /// Serialized as `insecureSkipTLSVerify` (matching CAPI convention with
    /// uppercase `TLS`), not the auto-derived `insecureSkipTlsVerify`.
    #[serde(
        default,
        skip_serializing_if = "is_false",
        rename = "insecureSkipTLSVerify"
    )]
    pub insecure_skip_tls_verify: bool,

    /// Optional CA bundle to validate the endpoint's TLS certificate.
    ///
    /// A value-or-source: inline PEM, or a `configMapRef` / `secretRef` naming a
    /// key (default `ca.crt`) in the Provider's namespace. Exactly one source
    /// must be set; see [`CABundleSource`]. Resolved by the provider controller
    /// and injected into the HTTP client (ADR-0008, BYOC). When unset, the
    /// system trust roots are used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ca_bundle: Option<CABundleSource>,

    /// `azure` only: the subscription, region and resource group this
    /// `Provider` creates into, and the Entra ID identity it federates to
    /// (ADR-0158 Decision 1, ADR-0159 Decision 1). `endpoint` is the ARM
    /// endpoint (`https://management.azure.com`) and `credentialsRef` is
    /// not set: the provider's ServiceAccount token is its only credential.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub azure: Option<AzureConnection>,

    /// `ec2` only: the region this `Provider` launches into and the IAM role
    /// it acts as (ADR-0174 Decision 5, ADR-0159). `endpoint` is the region's
    /// EC2 endpoint (`https://ec2.<region>.amazonaws.com`, or the DNS name of
    /// an interface VPC endpoint for it). Without `credentialsRef`,
    /// `ec2.roleArn` is required and assumed by web identity (the default).
    /// With `credentialsRef` (a static access key, the fallback where
    /// federation is unworkable, ADR-0185), `ec2.roleArn` is optional: unset,
    /// the key signs directly; set, the key calls `sts:AssumeRole` on it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ec2: Option<Ec2Connection>,

    /// `lambda-microvms` only: the region this `Provider` runs MicroVMs in,
    /// the IAM role it assumes by web identity, the architecture of every
    /// image it publishes and MicroVM it runs, and what each launch carries
    /// (ADR-0169 Decision 1). `endpoint` is the region's Lambda endpoint
    /// (`https://lambda.<region>.amazonaws.com`, or the DNS name of an
    /// interface VPC endpoint for it) and `credentialsRef` is not set: the
    /// provider's ServiceAccount token is its only credential.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lambda_microvms: Option<LambdaMicrovmsConnection>,
}

/// Lambda's endpoint name (`lambda.<region>.amazonaws.com`).
const LAMBDA: &str = "lambda";
/// STS's endpoint name (`sts.<region>.amazonaws.com`).
const STS: &str = "sts";

/// The least `idlePolicy.maxIdleSeconds` Lambda MicroVMs accepts: one minute.
pub const MIN_LAMBDA_MICROVM_MAX_IDLE_SECONDS: u32 = 60;

/// The key of a `lambda-microvms` network class's `target`: the ARN of the
/// VPC egress network connector the class maps to (ADR-0169 Decision 1).
pub const LAMBDA_MICROVM_NETWORK_CONNECTOR_ARN_KEY: &str = "networkConnectorArn";

/// Where a `lambda-microvms` `Provider` runs MicroVMs, who it acts as, and
/// what every launch carries (ADR-0169 Decision 1). One `Provider` is one
/// account, one region and one architecture; the region is its only failure
/// domain. Every field is declared by the admin; nothing is discovered
/// (non-negotiable 4).
///
/// [`validate`](Self::validate) is the provider's check; the CRD schema
/// carries the same shapes as patterns, and
/// `deploy/admission/provider-connection.yaml` and
/// `provider-lambda-microvms-governance.yaml` refuse the rest at admission.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct LambdaMicrovmsConnection {
    /// The region, such as `ca-central-1`: the `Provider`'s only failure
    /// domain. Only the `aws`, `aws-cn` and `aws-us-gov` partitions.
    #[schemars(pattern(aws::REGION_PATTERN))]
    pub region: String,

    /// ARN of the IAM role the provider assumes with
    /// `AssumeRoleWithWebIdentity`, whose trust policy names this provider's
    /// ServiceAccount as the subject (ADR-0159). Its partition must be the
    /// region's. It may run, read, suspend, resume and terminate MicroVMs of
    /// this `Provider`'s own images only, and never mint a MicroVM token.
    #[schemars(pattern(aws::IAM_ROLE_ARN_PATTERN))]
    pub role_arn: String,

    /// The architecture of every image this `Provider` publishes and every
    /// MicroVM it runs: `arm64` or `amd64`. A `VMImage` of another
    /// architecture is not made ready here.
    pub architecture: Architecture,

    /// STS endpoint the ServiceAccount token is exchanged at. Unset: the
    /// region's own (`https://sts.<region>.amazonaws.com`). Set only to the
    /// regional name or the DNS name of an interface VPC endpoint for STS in
    /// the same region; admission refuses any other host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sts_endpoint: Option<String>,

    /// Service Quotas endpoint the baseline-memory quota is read from.
    /// Unset: the region's own (`https://servicequotas.<region>.amazonaws.com`).
    /// Pinned as `stsEndpoint` is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_quotas_endpoint: Option<String>,

    /// ARN of the role passed to each MicroVM, in the `Provider`'s account.
    /// Unset (the default): the guest has no AWS credentials at all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(pattern(aws::IAM_ROLE_ARN_PATTERN))]
    pub execution_role_arn: Option<String>,

    /// ARN of a customer-managed KMS key that encrypts this `Provider`'s
    /// images and run payloads. Unset: the service's own key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(pattern(aws::KMS_KEY_ARN_PATTERN))]
    pub kms_key_arn: Option<String>,

    /// When a MicroVM suspends itself. Unset: a MicroVM never suspends on its
    /// own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_policy: Option<LambdaMicrovmsIdlePolicy>,

    /// Extra tags put on every MicroVM image this `Provider`'s publisher
    /// creates, for an account whose service control or tag policies require
    /// them. MicroVMs themselves cannot be tagged.
    ///
    /// banlieue's own tags always win: a key starting with `banlieue-` or
    /// `aws:` (in any case) is refused, as is `Name`. At most 44; keys 1 to
    /// 128 and values up to 256 characters of ASCII letters, digits, space
    /// and `+ - = . _ : / @`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[schemars(extend("maxProperties" = aws::MAX_EXTRA_TAGS))]
    pub extra_tags: BTreeMap<String, String>,

    /// The image publisher's own identity and staging (ADR-0162 Decision 1),
    /// separate from `roleArn`. Unset: no build context is published to this
    /// `Provider` (`PublisherNotConfigured`); `Template` images need none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publisher: Option<LambdaMicrovmsPublisher>,
}

/// When a Lambda MicroVM suspends itself, and whether traffic resumes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct LambdaMicrovmsIdlePolicy {
    /// Seconds without traffic before the MicroVM suspends itself. At least
    /// 60.
    #[schemars(range(min = MIN_LAMBDA_MICROVM_MAX_IDLE_SECONDS))]
    pub max_idle_seconds: u32,

    /// Resume a suspended MicroVM on its first request; the service holds
    /// the request through the resume. With it, a pool's warm members may
    /// sit suspended and still count as available.
    #[serde(default, skip_serializing_if = "is_false")]
    pub auto_resume: bool,

    /// Seconds a MicroVM may stay suspended before the service terminates
    /// it. Unset: until its maximum duration. Suspended time counts toward
    /// the maximum duration either way.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1))]
    pub suspended_seconds: Option<u32>,
}

/// The identity and staging the Lambda MicroVM image publish Job uses
/// (ADR-0162 Decision 1, ADR-0169 Decision 5).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct LambdaMicrovmsPublisher {
    /// ARN of the publisher's IAM role, in the `Provider`'s account and not
    /// the provider's own role. It may create, update and delete this
    /// `Provider`'s images, write its staging prefix and pass `buildRoleArn`.
    #[schemars(pattern(aws::IAM_ROLE_ARN_PATTERN))]
    pub role_arn: String,

    /// The admin-owned S3 bucket a build context is staged in, under its
    /// digest, in the `Provider`'s region. banlieue never creates or deletes
    /// it. Dots are refused: they break virtual-hosted-style HTTPS.
    #[schemars(pattern(aws::S3_BUCKET_NAME_PATTERN))]
    pub staging_bucket: String,

    /// ARN of the role the service builds images as: trusted by
    /// `lambda.amazonaws.com`, it may read the staging prefix and write its
    /// own build logs. In the `Provider`'s account, and neither the
    /// provider's nor the publisher's role.
    #[schemars(pattern(aws::IAM_ROLE_ARN_PATTERN))]
    pub build_role_arn: String,
}

impl LambdaMicrovmsConnection {
    /// `stsEndpoint`, or the region's own STS endpoint when unset.
    #[must_use]
    pub fn sts_endpoint_or_default(&self) -> String {
        self.sts_endpoint
            .clone()
            .unwrap_or_else(|| aws::regional_endpoint(STS, &self.region))
    }

    /// `serviceQuotasEndpoint`, or the region's own Service Quotas endpoint
    /// when unset.
    #[must_use]
    pub fn service_quotas_endpoint_or_default(&self) -> String {
        self.service_quotas_endpoint
            .clone()
            .unwrap_or_else(|| aws::regional_endpoint(SERVICE_QUOTAS, &self.region))
    }

    /// Checks the connection the provider is about to use: the region's
    /// shape, a role ARN in the region's partition, `endpoint` (the
    /// `Provider`'s `connection.endpoint`) and every optional endpoint pinned
    /// to the region's own Lambda, STS and Service Quotas (or VPC endpoints
    /// of them), an execution role in the provider's account, a KMS key ARN,
    /// an idle policy the service accepts, the extra tags
    /// ([`aws::validate_lambda_extra_tags`]), and a publisher in the same account
    /// under separate roles.
    ///
    /// # Errors
    /// A human-readable reason for the first rule broken.
    pub fn validate(&self, endpoint: &str) -> Result<(), String> {
        if !aws::is_region(&self.region) {
            return Err(format!(
                "region {:?} is not an AWS region such as ca-central-1",
                self.region
            ));
        }
        let partition = aws::partition_of_region(&self.region);
        check_role_arn("roleArn", &self.role_arn, partition)?;
        let pinned = [
            ("endpoint", Some(endpoint), LAMBDA),
            ("stsEndpoint", self.sts_endpoint.as_deref(), STS),
            (
                "serviceQuotasEndpoint",
                self.service_quotas_endpoint.as_deref(),
                SERVICE_QUOTAS,
            ),
        ];
        for (field, url, service) in pinned {
            if let Some(url) = url
                && !aws::is_service_endpoint(url, service, &self.region)
            {
                return Err(format!(
                    "{field} {url:?} must be {} or a VPC endpoint of it",
                    aws::regional_endpoint(service, &self.region)
                ));
            }
        }
        if let Some(role) = &self.execution_role_arn {
            check_role_arn("executionRoleArn", role, partition)?;
            check_same_account("executionRoleArn", role, &self.role_arn)?;
        }
        if let Some(key) = &self.kms_key_arn
            && !aws::is_kms_key_arn(key)
        {
            return Err(format!(
                "kmsKeyArn {key:?} is not a KMS key ARN (arn:aws:kms:<region>:<account>:key/<id>)"
            ));
        }
        if let Some(idle) = &self.idle_policy {
            idle.validate()?;
        }
        aws::validate_lambda_extra_tags(&self.extra_tags)?;
        let Some(publisher) = &self.publisher else {
            return Ok(());
        };
        publisher.validate(partition)?;
        check_same_account("publisher.roleArn", &publisher.role_arn, &self.role_arn)?;
        check_same_account(
            "publisher.buildRoleArn",
            &publisher.build_role_arn,
            &self.role_arn,
        )?;
        if publisher.role_arn == self.role_arn {
            return Err(
                "publisher.roleArn must be a separate role from roleArn (ADR-0159 Decision 3)"
                    .to_string(),
            );
        }
        if publisher.build_role_arn == self.role_arn
            || publisher.build_role_arn == publisher.role_arn
        {
            return Err(
                "publisher.buildRoleArn must be a separate role from roleArn and publisher.roleArn"
                    .to_string(),
            );
        }
        Ok(())
    }
}

impl LambdaMicrovmsIdlePolicy {
    /// Checks the idle policy: `maxIdleSeconds` at least
    /// [`MIN_LAMBDA_MICROVM_MAX_IDLE_SECONDS`], `suspendedSeconds` at least 1
    /// when set.
    ///
    /// # Errors
    /// A human-readable reason for the first rule broken.
    pub fn validate(&self) -> Result<(), String> {
        if self.max_idle_seconds < MIN_LAMBDA_MICROVM_MAX_IDLE_SECONDS {
            return Err(format!(
                "idlePolicy.maxIdleSeconds must be at least {MIN_LAMBDA_MICROVM_MAX_IDLE_SECONDS} (got {})",
                self.max_idle_seconds
            ));
        }
        if self.suspended_seconds == Some(0) {
            return Err("idlePolicy.suspendedSeconds must be at least 1".to_string());
        }
        Ok(())
    }
}

impl LambdaMicrovmsPublisher {
    /// Checks the publisher's fields: role ARNs in `partition` and a bucket
    /// S3 accepts.
    ///
    /// # Errors
    /// A human-readable reason for the first rule broken.
    pub fn validate(&self, partition: &str) -> Result<(), String> {
        check_role_arn("publisher.roleArn", &self.role_arn, partition)?;
        if !aws::is_s3_bucket_name(&self.staging_bucket) {
            return Err(format!(
                "publisher.stagingBucket {:?} is not an S3 bucket name banlieue accepts (3 to 63 lowercase letters, digits and hyphens, no dots, none of S3's reserved prefixes or suffixes)",
                self.staging_bucket
            ));
        }
        check_role_arn("publisher.buildRoleArn", &self.build_role_arn, partition)
    }
}

/// `field`'s ARN is in the same account as `reference`'s.
fn check_same_account(field: &str, arn: &str, reference: &str) -> Result<(), String> {
    if aws::account_of_arn(arn) != aws::account_of_arn(reference) {
        return Err(format!("{field} must be in the same account as roleArn"));
    }
    Ok(())
}

/// Where an `ec2` `Provider` launches instances, and who it acts as. One
/// `Provider` is one account and one region (ADR-0158 Decision 1); the role
/// names the account. Every field is declared by the admin; nothing is
/// discovered (non-negotiable 4).
///
/// [`validate`](Self::validate) is the provider's check; the CRD schema
/// carries the same shapes as patterns, and
/// `deploy/admission/provider-connection.yaml` and
/// `provider-ec2-governance.yaml` refuse the rest at admission.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Ec2Connection {
    /// The region, such as `ca-central-1`. Its availability zones are the
    /// failure domains (ADR-0158 Decisions 1 and 3). Only the `aws`,
    /// `aws-cn` and `aws-us-gov` partitions.
    #[schemars(pattern(aws::REGION_PATTERN))]
    pub region: String,

    /// ARN of the IAM role the provider acts as:
    /// `arn:aws:iam::<account>:role/<path/><name>`. Its partition must be the
    /// region's. What it means depends on `connection.credentialsRef`
    /// (ADR-0185 Decision 1):
    ///
    /// - no `credentialsRef`: required. The provider assumes it with
    ///   `AssumeRoleWithWebIdentity`, whose trust policy names this
    ///   provider's ServiceAccount as the subject (ADR-0159).
    /// - `credentialsRef`, no `roleArn`: the access key in the Secret signs
    ///   requests directly and its own identity is the runtime identity;
    ///   `stsEndpoint`, `publisher` and the session options are refused.
    /// - `credentialsRef` and `roleArn`: the key calls `sts:AssumeRole` on
    ///   this role and the session signs requests (`roleSessionName`,
    ///   `externalId`, `sessionDurationSeconds` and `stsEndpoint` apply);
    ///   `publisher` is allowed, and the key then assumes
    ///   `publisher.roleArn` once per publish Job.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(pattern(aws::IAM_ROLE_ARN_PATTERN))]
    pub role_arn: Option<String>,

    /// `AssumeRole` only (`credentialsRef` and `roleArn` both set): the role
    /// session name, which CloudTrail records as who acted. 2 to 64
    /// characters of letters, digits and `_ + = , . @ -`. Unset: the provider
    /// uses `<namespace>.<name>` of the `Provider`; that default is applied
    /// by the provider, not by the CRD. Not available with web identity,
    /// where the provider derives its own session name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(pattern(aws::ROLE_SESSION_NAME_PATTERN))]
    pub role_session_name: Option<String>,

    /// `AssumeRole` only: the external ID sent with the call, for a role
    /// whose trust policy requires one. 2 to 1224 characters of letters,
    /// digits and `_ + = , . @ : / -`. It is not a secret.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(
        pattern(aws::EXTERNAL_ID_PATTERN),
        length(min = aws::MIN_EXTERNAL_ID_LEN, max = aws::MAX_EXTERNAL_ID_LEN)
    )]
    pub external_id: Option<String>,

    /// `AssumeRole` only: the session's lifetime in seconds, 900 to 43200
    /// (STS's range; the role's maximum session duration applies as well).
    /// Unset: the provider's default (900).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = aws::MIN_SESSION_DURATION_SECONDS, max = aws::MAX_SESSION_DURATION_SECONDS))]
    pub session_duration_seconds: Option<u32>,

    /// STS endpoint the call is made at: the ServiceAccount token is
    /// exchanged there (web identity), or the `AssumeRole` call is signed for
    /// it (`credentialsRef` and `roleArn`). Unset: the
    /// region's own (`https://sts.<region>.amazonaws.com`). Set only to the
    /// DNS name of an interface VPC endpoint for STS in the same region
    /// (`https://vpce-<id>-<suffix>.sts.<region>.vpce.amazonaws.com`, or its
    /// zonal form `https://vpce-<id>-<suffix>-<zone>.sts.<region>.vpce.amazonaws.com`,
    /// where `<zone>` is the region and one lowercase letter) or the
    /// regional name itself; admission refuses any other host, since this is
    /// where the token or signed request goes. Refused with `credentialsRef`
    /// and no `roleArn`: there is no STS call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sts_endpoint: Option<String>,

    /// Service Quotas endpoint the provider reads the On-Demand vCPU quota
    /// from (`GetServiceQuota`, ADR-0161), signed with the same session as
    /// EC2. Unset: the region's own
    /// (`https://servicequotas.<region>.amazonaws.com`). Set only to the DNS
    /// name of an interface VPC endpoint for Service Quotas in the same
    /// region (`https://vpce-<id>-<suffix>.servicequotas.<region>.vpce.amazonaws.com`,
    /// or its zonal form with `-<zone>` after the suffix, the region and one
    /// lowercase letter) or the regional name itself; admission refuses any
    /// other host, since
    /// the session token goes there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_quotas_endpoint: Option<String>,

    /// KMS key that encrypts every root volume this `Provider` creates: a
    /// key ID, key ARN, alias name or alias ARN. Unset: the account's default
    /// EBS key. Volumes are encrypted either way (ADR-0174 Decision 3). The
    /// provider's role needs `kms:CreateGrant` on it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(pattern(aws::KMS_KEY_PATTERN))]
    pub kms_key_id: Option<String>,

    /// Extra tags put on every resource this `Provider` and its publisher
    /// create (instances and their volumes, import tasks, snapshots and
    /// AMIs), in the create call itself, for an account whose service
    /// control or tag policies require them (the EC2 counterpart of
    /// ADR-0172 Decision 1).
    ///
    /// banlieue's own tags always win: the five keys banlieue sets
    /// (`banlieue-owner-uid`, `banlieue-owner-kind`, `banlieue-owner-namespace`,
    /// `banlieue-provider`, `banlieue-source-sha256`) and any key starting
    /// `aws:` (in any case) are refused, as is `Name`, which banlieue sets to
    /// the machine's name. Any other `banlieue-` key is allowed, for an
    /// account whose IAM policy conditions on its own tag. At most 44 (EC2
    /// allows 50 per resource); keys 1 to 128 and values up to 256 characters
    /// of ASCII letters, digits, space and `+ - = . _ : / @`. Applies to
    /// resources created afterwards; existing ones are not re-tagged.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[schemars(extend("maxProperties" = aws::MAX_EXTRA_TAGS))]
    pub tags: BTreeMap<String, String>,

    /// Also set the tag `banlieue-source-sha256=<digest>` (the SHA-256 of the
    /// raw disk) on the import task, snapshot and AMI the image publisher
    /// creates. Default false: the digest travels only in the resource
    /// description, which suits an account whose tag policy lists no key
    /// beyond banlieue's ownership tags and `Name`. Set it when the digest
    /// should be searchable as a tag; an account whose policy does not allow
    /// the key then fails publishes with `UnauthorizedOperation` on
    /// `CreateTags`. The description always carries the digest, so changing
    /// this never re-publishes an image.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub tag_source_digest: bool,

    /// The image publisher's own identity and staging (ADR-0162 Decision 9,
    /// ADR-0159 Decision 3), separate from `roleArn`: the publish Job
    /// assumes it, and only it can import, register and delete images.
    /// Unset: no `Url` source is published to this `Provider`
    /// (`PublisherNotConfigured`); `Template` AMIs need none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publisher: Option<Ec2Publisher>,

    /// The most Dedicated Hosts for Mac instances this `Provider` may hold at
    /// once, in any state, one being scrubbed after use included (ADR-0196
    /// Decision 2). A Mac runs only on such a host, one at a time, and AWS
    /// bills each host for at least 24 hours from its allocation, used or
    /// not, so this is a spending limit. Unset or 0: no Macs. Lowering it
    /// stops new allocations and evicts nothing. Not acted on yet: no host
    /// is allocated whatever this says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_hosts: Option<u32>,
}

/// The identity and staging the EC2 image publish Job uses (ADR-0162
/// Decision 9). With web identity the Job assumes `roleArn` as
/// `system:serviceaccount:<imagebuild namespace>:banlieue-ec2-publisher`; with
/// `credentialsRef` and `roleArn` the provider assumes it with the access key,
/// once per Job, and the Job receives only that session.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Ec2Publisher {
    /// ARN of the publisher's IAM role, in the `Provider`'s account and not
    /// the provider's own role. It may write to `stagingBucket`, pass
    /// `vmImportRoleName` to VM Import, and import, register, tag and delete
    /// images; it has no S3 read.
    #[schemars(pattern(aws::IAM_ROLE_ARN_PATTERN))]
    pub role_arn: String,

    /// The admin-owned S3 bucket the disk is staged in, in the `Provider`'s
    /// region, with block public access on and a lifecycle rule expiring
    /// objects after a day. banlieue never creates or deletes it; it deletes
    /// each object once its import completes. Dots are refused: they break
    /// virtual-hosted-style HTTPS.
    #[schemars(pattern(aws::S3_BUCKET_NAME_PATTERN))]
    pub staging_bucket: String,

    /// Name of the admin's VM Import service role (trusted by
    /// `vmie.amazonaws.com`; it reads only `stagingBucket` and may only copy
    /// and describe snapshots, which VM Import needs to write the encrypted
    /// snapshot), passed to
    /// `ImportSnapshot`. A name, not an ARN: it is in the `Provider`'s
    /// account.
    #[schemars(pattern(aws::IAM_ROLE_NAME_PATTERN))]
    pub vm_import_role_name: String,

    /// KMS key that encrypts the imported snapshot (and so the AMI's). Unset:
    /// the account's default EBS key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(pattern(aws::KMS_KEY_PATTERN))]
    pub kms_key_id: Option<String>,

    /// `AssumeRole` mode only (`credentialsRef` and `roleArn` both set): how
    /// long the session minted for one publish or delete Job lasts, 900 to
    /// 43200 seconds, and also bounded by the role's maximum session
    /// duration. The provider mints one session per Job from its access key
    /// and hands the Job only that session; the Job cannot refresh it, so it
    /// must outlast the upload and import. Unset: 3600. Ignored with web
    /// identity, where the Job exchanges its own token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = aws::MIN_SESSION_DURATION_SECONDS, max = aws::MAX_SESSION_DURATION_SECONDS))]
    pub session_duration_seconds: Option<u32>,
}

/// Service Quotas' endpoint name (`servicequotas.<region>.amazonaws.com`).
const SERVICE_QUOTAS: &str = "servicequotas";

impl Ec2Connection {
    /// The most Mac hosts this `Provider` may hold: `maxHosts`, and 0 (no
    /// Macs) when it is unset.
    #[must_use]
    pub fn max_hosts(&self) -> u32 {
        self.max_hosts.unwrap_or_default()
    }

    /// `stsEndpoint`, or the region's own STS endpoint when unset.
    #[must_use]
    pub fn sts_endpoint_or_default(&self) -> String {
        self.sts_endpoint
            .clone()
            .unwrap_or_else(|| aws::regional_endpoint("sts", &self.region))
    }

    /// `serviceQuotasEndpoint`, or the region's own Service Quotas endpoint
    /// when unset.
    #[must_use]
    pub fn service_quotas_endpoint_or_default(&self) -> String {
        self.service_quotas_endpoint
            .clone()
            .unwrap_or_else(|| aws::regional_endpoint(SERVICE_QUOTAS, &self.region))
    }

    /// Checks the connection the provider is about to use: the region's
    /// shape, a role ARN in the region's partition, `endpoint` (the
    /// `Provider`'s `connection.endpoint`), `stsEndpoint` and
    /// `serviceQuotasEndpoint` pinned to the region's own EC2, STS and
    /// Service Quotas (or VPC endpoints of them), KMS keys of the
    /// right shape, the extra tags ([`aws::validate_extra_tags`]), and a
    /// publisher in the same account under a separate role.
    ///
    /// This does not decide between the authentication modes: that needs the
    /// whole connection. Call
    /// [`ProviderConnection::validate_ec2`], which checks the mode and then
    /// this.
    ///
    /// # Errors
    /// A human-readable reason for the first rule broken.
    pub fn validate(&self, endpoint: &str) -> Result<(), String> {
        if !aws::is_region(&self.region) {
            return Err(format!(
                "region {:?} is not an AWS region such as ca-central-1",
                self.region
            ));
        }
        let partition = aws::partition_of_region(&self.region);
        if let Some(role_arn) = &self.role_arn {
            check_role_arn("roleArn", role_arn, partition)?;
        }
        if !aws::is_service_endpoint(endpoint, "ec2", &self.region) {
            return Err(format!(
                "endpoint {endpoint:?} must be {} or a VPC endpoint of it",
                aws::regional_endpoint("ec2", &self.region)
            ));
        }
        if let Some(sts) = &self.sts_endpoint
            && !aws::is_service_endpoint(sts, "sts", &self.region)
        {
            return Err(format!(
                "stsEndpoint {sts:?} must be {} or a VPC endpoint of it",
                aws::regional_endpoint("sts", &self.region)
            ));
        }
        if let Some(quotas) = &self.service_quotas_endpoint
            && !aws::is_service_endpoint(quotas, SERVICE_QUOTAS, &self.region)
        {
            return Err(format!(
                "serviceQuotasEndpoint {quotas:?} must be {} or a VPC endpoint of it",
                aws::regional_endpoint(SERVICE_QUOTAS, &self.region)
            ));
        }
        check_kms_key("kmsKeyId", self.kms_key_id.as_deref())?;
        self.validate_session_options()?;
        aws::validate_extra_tags(&self.tags)?;
        let Some(publisher) = &self.publisher else {
            return Ok(());
        };
        let Some(role_arn) = &self.role_arn else {
            return Err(
                "publisher needs roleArn: with credentialsRef the key assumes the publisher role, it never publishes as itself (ADR-0192)"
                    .to_string(),
            );
        };
        publisher.validate(partition)?;
        if aws::account_of_role_arn(&publisher.role_arn) != aws::account_of_role_arn(role_arn) {
            return Err(
                "publisher.roleArn must be in the same account as roleArn: the AMI is imported where the provider launches"
                    .to_string(),
            );
        }
        if &publisher.role_arn == role_arn {
            return Err(
                "publisher.roleArn must be a separate role from roleArn (ADR-0159 Decision 3)"
                    .to_string(),
            );
        }
        Ok(())
    }
}

impl Ec2Connection {
    /// Whether any of `roleSessionName`, `externalId` and
    /// `sessionDurationSeconds` is set.
    fn has_session_options(&self) -> bool {
        self.role_session_name.is_some()
            || self.external_id.is_some()
            || self.session_duration_seconds.is_some()
    }

    /// Checks the shape of the `AssumeRole` options that are set: the session
    /// name and external ID against STS's rules, the duration against STS's
    /// range ([`aws::MIN_SESSION_DURATION_SECONDS`] to
    /// [`aws::MAX_SESSION_DURATION_SECONDS`]).
    fn validate_session_options(&self) -> Result<(), String> {
        if let Some(name) = &self.role_session_name
            && !aws::is_role_session_name(name)
        {
            return Err(format!(
                "roleSessionName {name:?} must be {} to {} characters of letters, digits and _+=,.@-",
                aws::MIN_ROLE_SESSION_NAME_LEN,
                aws::MAX_ROLE_SESSION_NAME_LEN
            ));
        }
        if let Some(id) = &self.external_id
            && !aws::is_external_id(id)
        {
            return Err(format!(
                "externalId must be {} to {} characters of letters, digits and _+=,.@:/-",
                aws::MIN_EXTERNAL_ID_LEN,
                aws::MAX_EXTERNAL_ID_LEN
            ));
        }
        if let Some(seconds) = self.session_duration_seconds
            && !(aws::MIN_SESSION_DURATION_SECONDS..=aws::MAX_SESSION_DURATION_SECONDS)
                .contains(&seconds)
        {
            return Err(format!(
                "sessionDurationSeconds {seconds} must be {} to {}",
                aws::MIN_SESSION_DURATION_SECONDS,
                aws::MAX_SESSION_DURATION_SECONDS
            ));
        }
        Ok(())
    }
}

impl Ec2Publisher {
    /// Checks the publisher's fields: a role ARN in `partition`, a bucket and
    /// a role name S3 and IAM accept, and a KMS key of the right shape.
    ///
    /// # Errors
    /// A human-readable reason for the first rule broken.
    pub fn validate(&self, partition: &str) -> Result<(), String> {
        check_role_arn("publisher.roleArn", &self.role_arn, partition)?;
        if !aws::is_s3_bucket_name(&self.staging_bucket) {
            return Err(format!(
                "publisher.stagingBucket {:?} is not an S3 bucket name banlieue accepts (3 to 63 lowercase letters, digits and hyphens, no dots, none of S3's reserved prefixes or suffixes)",
                self.staging_bucket
            ));
        }
        if !aws::is_iam_role_name(&self.vm_import_role_name) {
            return Err(format!(
                "publisher.vmImportRoleName {:?} is not an IAM role name (a name, not an ARN)",
                self.vm_import_role_name
            ));
        }
        if let Some(seconds) = self.session_duration_seconds
            && !(aws::MIN_SESSION_DURATION_SECONDS..=aws::MAX_SESSION_DURATION_SECONDS)
                .contains(&seconds)
        {
            return Err(format!(
                "publisher.sessionDurationSeconds {seconds} must be {} to {}",
                aws::MIN_SESSION_DURATION_SECONDS,
                aws::MAX_SESSION_DURATION_SECONDS
            ));
        }
        check_kms_key("publisher.kmsKeyId", self.kms_key_id.as_deref())
    }

    /// The length of the session minted for one Job:
    /// `sessionDurationSeconds`, or [`DEFAULT_PUBLISHER_SESSION_SECONDS`].
    #[must_use]
    pub fn session_duration(&self) -> std::time::Duration {
        std::time::Duration::from_secs(u64::from(
            self.session_duration_seconds
                .unwrap_or(DEFAULT_PUBLISHER_SESSION_SECONDS),
        ))
    }
}

/// The session a publish Job gets when the `Provider` sets no
/// `publisher.sessionDurationSeconds`: an hour, long enough for the upload
/// and the import of an 8 GiB disk.
pub const DEFAULT_PUBLISHER_SESSION_SECONDS: u32 = 3600;

/// `field` holds an IAM role ARN in `partition`.
fn check_role_arn(field: &str, arn: &str, partition: &str) -> Result<(), String> {
    if !aws::is_iam_role_arn(arn) {
        return Err(format!(
            "{field} {arn:?} is not an IAM role ARN (arn:aws:iam::<12-digit account>:role/<name>)"
        ));
    }
    if aws::partition_of_arn(arn) != Some(partition) {
        return Err(format!(
            "{field} {arn:?} is not in the region's partition ({partition})"
        ));
    }
    Ok(())
}

/// `field`, when set, names a KMS key.
fn check_kms_key(field: &str, key: Option<&str>) -> Result<(), String> {
    match key {
        Some(key) if !aws::is_kms_key(key) => Err(format!(
            "{field} {key:?} is not a KMS key ID, key ARN, alias or alias ARN"
        )),
        _ => Ok(()),
    }
}

/// Where an `azure` `Provider` creates VMs, and who it acts as. Every field
/// is declared by the admin; nothing is discovered (non-negotiable 4).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AzureConnection {
    /// Entra ID tenant (directory) ID.
    #[schemars(length(min = 1))]
    pub tenant_id: String,
    /// Client ID of the user-assigned managed identity or app registration
    /// whose federated credential trusts this provider's ServiceAccount.
    #[schemars(length(min = 1))]
    pub client_id: String,
    /// Subscription ID.
    #[schemars(length(min = 1))]
    pub subscription_id: String,
    /// The region (`location`), such as `canadacentral`. One `Provider` is
    /// one region; its availability zones are the failure domains
    /// (ADR-0158 Decisions 1 and 3).
    #[schemars(length(min = 1))]
    pub location: String,
    /// The resource group VMs, NICs and disks are created in. Must exist;
    /// banlieue never creates or deletes it, and never touches anything in
    /// it that does not carry its ownership tags (ADR-0158 Decision 4).
    #[schemars(length(min = 1))]
    pub resource_group: String,
    /// Entra ID authority host. Defaults to the public cloud
    /// (`https://login.microsoftonline.com/`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authority_host: Option<String>,
    /// The admin's existing Compute Gallery this `Provider` publishes a
    /// `VMImage`'s `Url` source into (ADR-0162 Decisions 4 and 8). banlieue
    /// never creates or deletes the gallery; it creates and deletes only the
    /// image definitions and versions it tags. Unset: no `Url` source is
    /// published to this `Provider`, and its rows report
    /// `GalleryNotConfigured`. `Template` sources need no gallery here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_gallery: Option<AzureImageGallery>,
    /// The image publisher's own identity (ADR-0159 Decision 3, ADR-0162
    /// Decision 1), separate from `clientId`: the publish Job federates to it,
    /// and only it holds the rights to create and delete images. Its tenant
    /// is `tenantId`. Unset: no `Url` source is published to this `Provider`
    /// (`PublisherNotConfigured`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publisher: Option<AzurePublisherIdentity>,
    /// Take the federation assertion from OpenBao's identity engine instead
    /// of presenting the provider's projected ServiceAccount token directly
    /// (ADR-0176). For a cluster whose ServiceAccount issuer cannot be
    /// published: Entra ID then verifies a token OpenBao signs, against two
    /// static documents the admin publishes. Unset: the projected token is
    /// the assertion (ADR-0159), and nothing about OpenBao is rendered.
    ///
    /// The login token is the provider pod's, so the OpenBao identity, and the
    /// federated credential's subject, belong to the workload; a shared
    /// provider (ADR-0133) reads this block from the `Provider` that owns it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub openbao: Option<AzureOpenBao>,
    /// Extra tags put on every resource this `Provider` creates by name: the
    /// NIC, the VM, and the publish Job's image definition, upload disk,
    /// snapshot and image version (ADR-0172 Decision 1). For a subscription
    /// whose Azure Policy denies a resource without them. Not the OS disk,
    /// which Azure creates from the VM without copying its tags.
    ///
    /// banlieue's own ownership tags always win: a name starting with
    /// `banlieue-` (in any case, since Azure folds tag-name case) is refused,
    /// as are two names that differ only in case, a name containing
    /// `<>%&\?/`, a name over 512 or a value over 256 characters, and more
    /// than 45 entries. An invalid set sets the `Provider` `Ready=False`
    /// (`ConnectionInvalid`) and nothing is created. Applies to resources
    /// created afterwards; existing ones are not re-tagged.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[schemars(extend("maxProperties" = 45))]
    pub tags: BTreeMap<String, String>,
    /// Resource ID of a disk encryption set (customer-managed key) that
    /// encrypts every OS disk, upload disk, snapshot and image version this
    /// `Provider` creates (ADR-0172 Decision 2):
    /// `/subscriptions/<subscriptionId>/resourceGroups/<rg>/providers/Microsoft.Compute/diskEncryptionSets/<name>`.
    /// It must be in this `Provider`'s subscription and region (an Azure
    /// restriction); its resource group may differ. Both the provider's
    /// and the publisher's identities need
    /// `Microsoft.Compute/diskEncryptionSets/read` on it. Unset:
    /// platform-managed keys.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_encryption_set_id: Option<String>,
    /// Create every VM with `securityProfile.encryptionAtHost` (ADR-0172
    /// Decision 3): temp disks and disk caches encrypted on the host. The
    /// subscription must have the `Microsoft.Compute/EncryptionAtHost`
    /// feature registered, and every mapped instance size must support it.
    #[serde(default, skip_serializing_if = "is_false")]
    pub encryption_at_host: bool,
}

/// An existing Azure Compute Gallery, declared by the admin (ADR-0162
/// Decision 8).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AzureImageGallery {
    /// The resource group the gallery is in. It may differ from the
    /// `Provider`'s `resourceGroup`.
    #[schemars(length(min = 1))]
    pub resource_group: String,
    /// The gallery's name.
    #[schemars(length(min = 1))]
    pub name: String,
}

/// Audience of the ServiceAccount token the provider logs in to OpenBao with
/// when `audience` is not set (ADR-0176). Distinct from the cloud audience:
/// the two tokens never share one.
pub const DEFAULT_OPENBAO_AUDIENCE: &str = "openbao";

/// A request-path segment OpenBao accepts here: letters, digits, `.`, `_`, `-`.
const OPENBAO_SEGMENT_PATTERN: &str = "^[A-Za-z0-9._-]+$";
/// As [`OPENBAO_SEGMENT_PATTERN`], with `/` between segments.
const OPENBAO_NESTED_PATTERN: &str = "^[A-Za-z0-9._-]+(/[A-Za-z0-9._-]+)*$";
/// Scheme and host and an optional port, `https` only: the token that logs in
/// is a bearer credential, and the address takes no path.
const OPENBAO_ADDRESS_PATTERN: &str = "^https://[A-Za-z0-9.-]+(:[0-9]{1,5})?$";
/// Longest OpenBao namespace, mount, role or audience accepted. The cap is
/// what lets the API server accept the CEL rules on these fields: it prices
/// each rule by the longest string it may see, and an uncapped
/// `split('/')` exceeds the per-rule cost budget, refusing the whole CRD.
const OPENBAO_NAME_MAX_LEN: u32 = 256;
/// Longest OpenBao address: a 253-character host, the scheme and a port fit.
const OPENBAO_ADDRESS_MAX_LEN: u32 = 512;

/// Where the OpenBao-signed assertion comes from (ADR-0176 Decision 8). The
/// operator renders it into the provider's pod; the provider logs in with a
/// projected ServiceAccount token of audience `audience`, reads
/// `identity/oidc/token/<tokenRole>`, and presents the result to Entra ID.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AzureOpenBao {
    /// OpenBao's address: `https://host[:port]`, no path.
    #[schemars(
        length(min = 1, max = OPENBAO_ADDRESS_MAX_LEN),
        extend("pattern" = OPENBAO_ADDRESS_PATTERN)
    )]
    pub address: String,
    /// The namespace path the auth mount and identity engine live in. Unset:
    /// the root namespace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(max = OPENBAO_NAME_MAX_LEN), extend(
        "pattern" = OPENBAO_NESTED_PATTERN,
        "x-kubernetes-validations" = [{
            "rule": "!self.split('/').exists(s, s == '.' || s == '..')",
            "message": "a namespace segment may not be '.' or '..'",
        }],
    ))]
    pub namespace: Option<String>,
    /// The JWT auth mount that trusts this cluster's ServiceAccount tokens
    /// (`auth/<authMount>/login`).
    #[schemars(length(max = OPENBAO_NAME_MAX_LEN), extend(
        "pattern" = OPENBAO_NESTED_PATTERN,
        "x-kubernetes-validations" = [{
            "rule": "!self.split('/').exists(s, s == '.' || s == '..')",
            "message": "an auth mount segment may not be '.' or '..'",
        }],
    ))]
    pub auth_mount: String,
    /// The auth role bound to this workload's ServiceAccount.
    #[schemars(length(max = OPENBAO_NAME_MAX_LEN), extend(
        "pattern" = OPENBAO_SEGMENT_PATTERN,
        "x-kubernetes-validations" = [{
            "rule": "self != '.' && self != '..'",
            "message": "a role name may not be '.' or '..'",
        }],
    ))]
    pub login_role: String,
    /// The identity OIDC role whose token is the assertion
    /// (`identity/oidc/token/<tokenRole>`).
    #[schemars(length(max = OPENBAO_NAME_MAX_LEN), extend(
        "pattern" = OPENBAO_SEGMENT_PATTERN,
        "x-kubernetes-validations" = [{
            "rule": "self != '.' && self != '..'",
            "message": "a role name may not be '.' or '..'",
        }],
    ))]
    pub token_role: String,
    /// Audience of the ServiceAccount token that logs in; the auth role's
    /// `bound_audiences` must name it. Defaults to `openbao`.
    ///
    /// Never the cloud audience: the login token must not be one Entra ID
    /// would accept, so the schema refuses `api://AzureADTokenExchange`.
    #[serde(default = "default_openbao_audience")]
    #[schemars(
        length(min = 1, max = OPENBAO_NAME_MAX_LEN),
        default = "default_openbao_audience",
        extend("x-kubernetes-validations" = [{
            "rule": "self != 'api://AzureADTokenExchange'",
            "message": "audience may not be the cloud audience: the OpenBao login token must not be a token Entra ID accepts",
        }]),
    )]
    pub audience: String,
}

fn default_openbao_audience() -> String {
    DEFAULT_OPENBAO_AUDIENCE.to_string()
}

/// The Entra ID identity the image publish Job runs as (ADR-0159 Decision 3).
/// Its federated credential trusts the subject
/// `system:serviceaccount:<imagebuild namespace>:banlieue-azure-publisher`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AzurePublisherIdentity {
    /// Client ID of the publisher's user-assigned managed identity or app
    /// registration.
    #[schemars(length(min = 1))]
    pub client_id: String,
}

/// The capability surface an admin asserts a backend exposes. The scheduler
/// matches VMClass / VMImage requests against these entries; the provider's
/// controller verifies them and reports per-failure-domain availability in
/// status.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ProviderCapabilities {
    /// Storage classes the admin asserts are available on this backend.
    /// Each entry maps an abstract class name to a provider-interpreted
    /// concrete target.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub storage_classes: Vec<StorageClassMapping>,

    /// Network classes the admin asserts are available on this backend.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub network_classes: Vec<NetworkClassMapping>,

    /// Feature flags admin asserts are available. Provider's controller may
    /// downgrade these in status if introspection finds otherwise.
    /// Well-known values: hotAddCPU, hotAddMemory, efiSecureBoot,
    /// nestedVirtualization, gpuPassthrough.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub features: Vec<String>,

    /// Cloud `Provider`s only: which instance size each `VMClass` runs as
    /// (ADR-0160 Decision 1). A `VMClass` with no entry is not schedulable on
    /// this `Provider`; nothing is guessed from vCPU and memory.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend(
        "x-kubernetes-list-type" = "map",
        "x-kubernetes-list-map-keys" = ["vmClass"],
    ))]
    pub instance_sizes: Vec<InstanceSizeMapping>,
    /// Device classes the admin asserts this backend can pass through
    /// (ADR-0136). Each maps an abstract class, which a `VMClass` names, to a
    /// class the host declares. Only Cloud Hypervisor hosts serve devices.
    /// Keyed by `name`, and each host class is mapped at most once, so its
    /// `namespaceSelector` and `maxPerNamespace` are the ones that apply
    /// whichever way a machine reaches it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(max = 32))]
    #[schemars(extend(
        "x-kubernetes-list-type" = "map",
        "x-kubernetes-list-map-keys" = ["name"],
        "x-kubernetes-validations" = [{
            "rule": "self.all(x, self.exists_one(y, y.target.hostClass == x.target.hostClass))",
            "message": "each host class is mapped by at most one device class",
        }],
    ))]
    pub device_classes: Vec<DeviceClassMapping>,
}

impl ProviderCapabilities {
    pub fn is_empty(&self) -> bool {
        self.storage_classes.is_empty()
            && self.network_classes.is_empty()
            && self.features.is_empty()
            && self.instance_sizes.is_empty()
            && self.device_classes.is_empty()
    }

    /// The instance size `vm_class` runs as in `zone`, or `None` when the
    /// class is not mapped on this `Provider` (ADR-0160 Decision 1).
    #[must_use]
    pub fn instance_size_for(&self, vm_class: &str, zone: &str) -> Option<&str> {
        self.instance_sizes
            .iter()
            .find(|m| m.vm_class == vm_class)
            .map(|m| m.size_for_zone(zone))
    }

    /// The MicroVM size, baseline memory in MiB, `vm_class` runs as on a
    /// `lambda-microvms` `Provider`, or `None` when the class is not mapped
    /// or its size is not one of the five (ADR-0169 Decision 1).
    #[must_use]
    pub fn lambda_microvm_size_for(&self, vm_class: &str) -> Option<u32> {
        self.instance_sizes
            .iter()
            .find(|m| m.vm_class == vm_class)
            .and_then(|m| m.size.parse::<u32>().ok())
            .filter(|size| lambda_microvm_machine::is_size(*size))
    }

    /// Checks a `lambda-microvms` `Provider`'s capabilities (ADR-0169
    /// Decision 1): every `instanceSizes` size is a MicroVM size in MiB
    /// (`512`, `1024`, `2048`, `4096` or `8192`) with no `perZone` override
    /// (the region is the only failure domain), and every network class's
    /// `target` names a VPC egress network connector by ARN under
    /// [`LAMBDA_MICROVM_NETWORK_CONNECTOR_ARN_KEY`]. Whether each class's
    /// vCPUs and memory fit its size's peak needs the `VMClass`, and is the
    /// controller's check.
    ///
    /// # Errors
    /// A human-readable reason for the first rule broken.
    pub fn validate_lambda_microvms(&self) -> Result<(), String> {
        for mapping in &self.instance_sizes {
            let size = mapping.size.parse::<u32>().ok();
            if !size.is_some_and(lambda_microvm_machine::is_size) {
                return Err(format!(
                    "instanceSizes: {:?} for {} is not a MicroVM size (one of {:?}, MiB)",
                    mapping.size,
                    mapping.vm_class,
                    lambda_microvm_machine::SIZES_MIB
                ));
            }
            if !mapping.per_zone.is_empty() {
                return Err(format!(
                    "instanceSizes: {} sets perZone; a lambda-microvms Provider has no zones",
                    mapping.vm_class
                ));
            }
        }
        for class in &self.network_classes {
            let arn = class
                .target
                .as_ref()
                .and_then(|t| t.get(LAMBDA_MICROVM_NETWORK_CONNECTOR_ARN_KEY));
            let Some(arn) = arn else {
                return Err(format!(
                    "networkClasses: {} needs target.{LAMBDA_MICROVM_NETWORK_CONNECTOR_ARN_KEY}",
                    class.name
                ));
            };
            if !aws::is_regional_arn(arn) {
                return Err(format!(
                    "networkClasses: {}'s {LAMBDA_MICROVM_NETWORK_CONNECTOR_ARN_KEY} {arn:?} is not an ARN",
                    class.name
                ));
            }
        }
        Ok(())
    }
}

/// One `VMClass` mapped to a cloud instance size (ADR-0160 Decision 1).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct InstanceSizeMapping {
    /// The `VMClass` name.
    pub vm_class: String,
    /// The cloud's size name, such as `Standard_D2s_v5`.
    pub size: String,
    /// Per-zone overrides of `size`, for a zone that does not offer it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend(
        "x-kubernetes-list-type" = "map",
        "x-kubernetes-list-map-keys" = ["zone"],
    ))]
    pub per_zone: Vec<ZonedInstanceSize>,
}

impl InstanceSizeMapping {
    /// The size in `zone`: a `per_zone` entry wins, else `size`.
    #[must_use]
    pub fn size_for_zone(&self, zone: &str) -> &str {
        self.per_zone
            .iter()
            .find(|z| z.zone == zone)
            .map_or(self.size.as_str(), |z| z.size.as_str())
    }
}

/// An instance size for one availability zone (ADR-0160 Decision 1).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ZonedInstanceSize {
    /// Zone name as the cloud reports it (`1`, `2`).
    pub zone: String,
    /// The cloud's size name in that zone.
    pub size: String,
}

/// Maps one abstract device class to a host's device class (ADR-0136
/// Decision 3), with who may use it on a host that serves several
/// namespaces (ADR-0133, ADR-0134).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DeviceClassMapping {
    /// Abstract name referenced by `VMClass.spec.hardware.devices[].deviceClass`.
    #[schemars(length(min = 1, max = 63))]
    pub name: String,
    /// The host's class.
    pub target: DeviceClassTarget,
    /// Which of the namespaces this Provider serves may use the class.
    /// Absent: only the Provider's own namespace, as an absent serving
    /// selector means its own namespace only. An empty selector (`{}`)
    /// allows none. A machine elsewhere is refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace_selector: Option<LabelSelector>,
    /// How many of the class's devices the machines of one namespace may
    /// hold together, powered off or not. Absent: no limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1))]
    pub max_per_namespace: Option<u32>,
}

/// The host side of a [`DeviceClassMapping`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DeviceClassTarget {
    /// A class name in the host's `[device_classes]`.
    #[schemars(length(min = 1, max = 63))]
    pub host_class: String,
}

/// A concrete backend target scoped to one specific failure domain — a
/// `(datacenter, cluster)` pair — within a Provider. Keyed the same way
/// `Provider.spec.failureDomainNameOverrides` is (ADR-0023): the
/// vCenter-reported identity, not a failure domain's own (possibly
/// admin-renamed) display name, which would make the mapping fragile to a
/// rename. Shared by [`StorageClassMapping`] and [`NetworkClassMapping`] —
/// same shape, same identity key (ADR-0030).
///
/// A cloud `Provider` (`azure`, `ec2`) keys the same shape by `zone` instead,
/// the availability zone name the cloud uses (`1`, `2` on Azure,
/// `ca-central-1a` on EC2), and leaves `datacenter` and `cluster` empty
/// (ADR-0158 Decision 3).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ScopedTarget {
    /// Datacenter name as vCenter reports it. Empty on a cloud `Provider`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub datacenter: String,
    /// Cluster name as vCenter reports it. Empty on a cloud `Provider`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub cluster: String,
    /// Availability zone name as the cloud reports it (`1`, `2` on Azure,
    /// `ca-central-1a` on EC2), on a cloud `Provider` (ADR-0158 Decision 3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zone: Option<String>,
    /// Concrete backend target for this zone, same shape as
    /// [`StorageClassMapping::target`] / [`NetworkClassMapping::target`].
    pub target: BTreeMap<String, String>,
}

/// Shared body of [`StorageClassMapping::target_for`] and
/// [`NetworkClassMapping::target_for`]: an exact `per_zone` match wins, else
/// the default target.
fn zone_target<'a>(
    per_zone: &'a [ScopedTarget],
    default: Option<&'a BTreeMap<String, String>>,
    datacenter: &str,
    cluster: &str,
) -> Option<&'a BTreeMap<String, String>> {
    per_zone
        .iter()
        .find(|z| z.datacenter == datacenter && z.cluster == cluster)
        .map(|z| &z.target)
        .or(default)
}

/// Shared body of the `target_for_zone` methods: a `per_zone` entry keyed by
/// this cloud zone wins, else the default target (ADR-0158 Decision 3).
fn cloud_zone_target<'a>(
    per_zone: &'a [ScopedTarget],
    default: Option<&'a BTreeMap<String, String>>,
    zone: &str,
) -> Option<&'a BTreeMap<String, String>> {
    per_zone
        .iter()
        .find(|z| z.zone.as_deref() == Some(zone))
        .map(|z| &z.target)
        .or(default)
}

/// Maps one abstract storage-class name to a concrete backend target.
///
/// A single class name can resolve differently per failure domain of the
/// same Provider — the "same" storage tier commonly has a differently-named
/// datastore (cluster) on each vCenter cluster. `target` is the default,
/// applied to any zone not covered by `per_zone`; `per_zone` overrides it
/// for the zones it lists. At least one of the two must resolve a target
/// for a zone, or this class is simply unavailable there — not an error,
/// the same "not reported available" path an unmatched target already took
/// before this ADR (ADR-0019, ADR-0030).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct StorageClassMapping {
    /// Abstract name referenced by VMClass.hardware.disks[].storageClass.
    pub name: String,
    /// Default concrete target, used in any zone `per_zone` does not cover.
    /// `None` means this class resolves ONLY in the zones `per_zone` lists.
    /// Free-form per provider class; the provider's controller interprets
    /// it. Examples by provider class:
    ///   vsphere:  { datastore: "ds-fast-01" }
    ///             { datastoreCluster: "dsc-gold" }
    ///             { tagCategory: "tier", tag: "gold" }
    ///   proxmox:  { storage: "ceph-pool-1" }
    ///   libvirt:  { pool: "nvme-pool" }
    ///   azure:    { sku: "Premium_LRS" }   (a managed-disk SKU, ADR-0160)
    ///   ec2:      { volumeType: "gp3", iops: "6000", throughput: "250" }
    ///             (an EBS volume type; iops and throughput optional, ADR-0174)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<BTreeMap<String, String>>,
    /// Per-`(datacenter, cluster)` overrides of `target` (ADR-0030).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub per_zone: Vec<ScopedTarget>,
}

impl StorageClassMapping {
    /// Effective concrete target for a given `(datacenter, cluster)`: an
    /// exact `per_zone` match wins, else the default `target`, else `None`
    /// when this class does not resolve in that zone at all (ADR-0030).
    #[must_use]
    pub fn target_for(&self, datacenter: &str, cluster: &str) -> Option<&BTreeMap<String, String>> {
        zone_target(&self.per_zone, self.target.as_ref(), datacenter, cluster)
    }

    /// Effective concrete target in a cloud availability zone: a `per_zone`
    /// entry keyed by `zone` wins, else the default `target` (ADR-0158).
    #[must_use]
    pub fn target_for_zone(&self, zone: &str) -> Option<&BTreeMap<String, String>> {
        cloud_zone_target(&self.per_zone, self.target.as_ref(), zone)
    }
}

/// Maps one abstract network-class name to a concrete backend target.
///
/// Same per-zone override shape as [`StorageClassMapping`] and for the same
/// reason: the "same" logical network commonly has a differently-named
/// port group on each cluster of a Provider (ADR-0030).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct NetworkClassMapping {
    /// Abstract name referenced by VMClass.network.interfaces[].networkClass.
    pub name: String,
    /// Default concrete target, used in any zone `per_zone` does not cover.
    /// `None` means this class resolves ONLY in the zones `per_zone` lists.
    /// Free-form per provider class. Examples:
    ///   vsphere:  { portGroup: "vmnet-prod" }
    ///             { distributedPortGroup: "dvs-prod-vlan100" }
    ///   proxmox:  { bridge: "vmbr0", vlan: "100" }
    ///   libvirt:  { network: "br-prod" }
    ///   ec2:      { subnetId: "subnet-...", securityGroupIds: "sg-...,sg-..." }
    ///             (a subnet is zonal, so usually one `perZone` entry per zone)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<BTreeMap<String, String>>,
    /// Per-`(datacenter, cluster)` overrides of `target` (ADR-0030).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub per_zone: Vec<ScopedTarget>,
    /// Default subnet shape (gateway/nameservers/domain) for this network
    /// class, used in any zone `per_zone_subnet` does not cover. A port
    /// group implies a subnet, so this lives alongside `target`/`per_zone`
    /// rather than on `VMClass` — it lets a static-addressing
    /// `VirtualMachine` omit gateway/nameservers/domain entirely and have
    /// them resolved from whichever zone the scheduler picked (ADR-0032).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subnet: Option<SubnetShape>,
    /// Per-`(datacenter, cluster)` overrides of `subnet` (ADR-0032).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub per_zone_subnet: Vec<ScopedSubnet>,
}

impl NetworkClassMapping {
    /// Effective concrete target for a given `(datacenter, cluster)`: an
    /// exact `per_zone` match wins, else the default `target`, else `None`
    /// when this class does not resolve in that zone at all (ADR-0030).
    #[must_use]
    pub fn target_for(&self, datacenter: &str, cluster: &str) -> Option<&BTreeMap<String, String>> {
        zone_target(&self.per_zone, self.target.as_ref(), datacenter, cluster)
    }

    /// Effective concrete target in a cloud availability zone: a `per_zone`
    /// entry keyed by `zone` wins, else the default `target` (ADR-0158).
    /// On `azure` the target carries `subnetId` (a subnet resource ID) and
    /// may carry `acceleratedNetworking: "true"` (ADR-0160 Decision 4). On
    /// `ec2` it carries `subnetId` (a subnet in that zone) and
    /// `securityGroupIds` (comma-separated `sg-` IDs, at least one).
    #[must_use]
    pub fn target_for_zone(&self, zone: &str) -> Option<&BTreeMap<String, String>> {
        cloud_zone_target(&self.per_zone, self.target.as_ref(), zone)
    }

    /// Effective subnet shape for a given `(datacenter, cluster)`: an exact
    /// `per_zone_subnet` match wins, else the default `subnet`, else `None`
    /// when this class declares no subnet info for that zone (ADR-0032).
    #[must_use]
    pub fn subnet_for(&self, datacenter: &str, cluster: &str) -> Option<&SubnetShape> {
        self.per_zone_subnet
            .iter()
            .find(|z| z.datacenter == datacenter && z.cluster == cluster)
            .map(|z| &z.subnet)
            .or(self.subnet.as_ref())
    }
}

/// A subnet's gateway/DNS/domain, scoped to one specific failure domain — a
/// `(datacenter, cluster)` pair — within a Provider's network class.
/// Deliberately excludes `prefix`, which stays a per-VM field on
/// `StaticIpamConfig` rather than becoming zone-derived (ADR-0032).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ScopedSubnet {
    /// Datacenter name as vCenter reports it.
    pub datacenter: String,
    /// Cluster name as vCenter reports it.
    pub cluster: String,
    /// Subnet shape for this zone.
    pub subnet: SubnetShape,
}

/// Gateway/DNS/domain for a subnet, without a per-VM address. Used both as
/// [`NetworkClassMapping::subnet`]'s default and inside [`ScopedSubnet`]'s
/// per-zone overrides (ADR-0032). Mirrors the same three fields on
/// [`StaticNetworkShape`]/[`StaticIpamConfig`] — deliberately excludes
/// `prefix`, which stays per-VM.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SubnetShape {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gateway: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nameservers: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
}

/// Observed state of a Provider: the failure domains its controller discovered
/// and the health / reachability conditions.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ProviderStatus {
    /// Failure domains ("availability zones" — the terms are synonyms;
    /// `failureDomain` was kept to align with CAPI v1beta2's own vocabulary)
    /// discovered by the provider's controller within this backend. The
    /// scheduler matches against `labels` and filters by
    /// `attributes.availableStorageClasses` / `availableNetworkClasses`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failure_domains: Vec<FailureDomain>,

    /// Standard Kubernetes conditions. The `Ready` condition reflects overall
    /// provider health. The `ProviderReachable` condition reflects connection
    /// state to the backend.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend(
        "x-kubernetes-list-type" = "map",
        "x-kubernetes-list-map-keys" = ["type"],
    ))]
    pub conditions: Vec<Condition>,

    /// The provider workload `banlieue-operator` created for this Provider.
    ///
    /// Written **only** by the operator's field manager
    /// (`banlieue.io/operator`); the provider's own controller never touches
    /// it. This split is deliberate: `conditions` is a plain list with no
    /// `x-kubernetes-list-type: map` marker, so two field managers writing into
    /// it would contend over the whole array rather than merging per entry.
    /// Giving the operator a disjoint field keeps server-side apply
    /// conflict-free (ADR-0012).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workload: Option<ProviderWorkloadStatus>,

    /// PEM certificates of the CAs that issue this backend's vTPM
    /// endorsement key certificates: on a Cloud Hypervisor host, the host's
    /// own `swtpm_localca` (ADR-0065 Decision 6). A verifier trusts a
    /// guest's EK only through the host that created it; this is the input
    /// `ekTrustBundle` needs (ADR-0049). Empty when the backend offers no
    /// vTPM or publishes no anchor.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ek_ca_certificates: Vec<String>,

    /// Zones that refused a size lately, skipped for every new placement of
    /// that size on this `Provider` until each entry's back-off ends
    /// (ADR-0178 Decision 2). A preference: the scheduler still places in a
    /// skipped zone when nothing else fits.
    ///
    /// Written **only** by the provider's machine reconciler, by a merge
    /// patch under its own field manager (`banlieue.io/provider-azure-zone-skips`
    /// on `azure`, `banlieue.io/provider-ec2-zone-skips` on `ec2`) at the
    /// moment a create is refused; the `Provider` reconciler's
    /// server-side apply never names it, so neither writer removes the
    /// other's fields.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(max = MAX_ZONE_SKIPS))]
    pub zone_skips: Vec<ZoneSkip>,

    /// The generation of the spec that the controller has reconciled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_generation: Option<i64>,
}

/// The per-instance provider workload created for a Provider (ADR-0003).
///
/// One Deployment per Provider, so a hung or slow backend cannot stall
/// reconciliation for any other and each pod holds exactly one backend's
/// credentials.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ProviderWorkloadStatus {
    /// Whether the operator runs this provider (`Managed`) or only gave it an
    /// identity (`External`, ADR-0060 Decision 3). Absent on objects written
    /// before the field existed, which were all Managed.
    #[serde(default)]
    pub mode: WorkloadMode,

    /// Name of the Deployment running this Provider's controller.
    /// Conventionally `banlieue-provider-<class>-<provider-name>`. Unset for
    /// `External`: there is no Deployment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deployment_name: Option<String>,

    /// Name of the ServiceAccount the operator created for this Provider, in `namespace`: the
    /// identity its controller runs as, and what a host-resident provider's token is minted for
    /// (ADR-0126). Read it rather than derive it: the naming is the operator's. Unset on a
    /// Provider an older operator wrote.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_account_name: Option<String>,

    /// Namespace the Deployment was created in — the ProviderClass's
    /// `workloadNamespace`, or the operator's own namespace when unset.
    pub namespace: String,

    /// Ready replicas reported by that Deployment. Zero means the backend's
    /// controller is not currently running, whatever the Provider's other
    /// conditions say. Unset for `External`: there is no Deployment, and
    /// whether the provider is running is `heartbeat` (ADR-0102).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ready_replicas: Option<i32>,

    /// The Provider generation the operator had observed when it last applied
    /// this workload.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_generation: Option<i64>,

    /// Whether the provider process is running, judged by the operator from
    /// the leader-election Lease the provider renews (ADR-0102), for Managed
    /// and External providers alike. A provider that is down cannot report
    /// itself, so this, not its own `Ready`, is what says it stopped. Unset
    /// until the operator has evaluated it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heartbeat: Option<Heartbeat>,

    /// The Lease's last `renewTime`, when there is a Lease.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_heartbeat_time: Option<Time>,
}

/// A provider's liveness, from its leader-election Lease (ADR-0102).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum Heartbeat {
    /// The Lease was renewed within the operator's `staleAfter`.
    Alive,
    /// The Lease exists but has not been renewed within `staleAfter`: the
    /// provider was running and has stopped. The scheduler places nothing
    /// new on it.
    Stale,
    /// There is no Lease: the provider has never started, or runs with
    /// `--no-leader-elect`. Not filtered by the scheduler.
    Absent,
}

impl ProviderConnection {
    /// Whether this is an `ec2` connection in static access key mode: an
    /// `ec2` block with no `roleArn` and a `credentialsRef`, so the key signs
    /// requests directly (ADR-0185 Decision 1). `false` for web identity, for
    /// `AssumeRole` mode ([`ec2_assumes_role`](Self::ec2_assumes_role)) and
    /// for a connection with no `ec2` block.
    #[must_use]
    pub fn ec2_uses_static_key(&self) -> bool {
        self.credentials_ref.is_some() && self.ec2.as_ref().is_some_and(|e| e.role_arn.is_none())
    }

    /// Whether this is an `ec2` connection in `AssumeRole` mode: a
    /// `credentialsRef` and an `ec2.roleArn`, so the key calls
    /// `sts:AssumeRole` on the role and the session signs requests
    /// (ADR-0185 Decision 2). `false` for web identity, for a bare static key
    /// and for a connection with no `ec2` block.
    #[must_use]
    pub fn ec2_assumes_role(&self) -> bool {
        self.credentials_ref.is_some() && self.ec2.as_ref().is_some_and(|e| e.role_arn.is_some())
    }

    /// Checks an `ec2` Provider's whole connection (ADR-0185 Decisions 1, 2
    /// and 5): the `ec2` block is present; without `credentialsRef`,
    /// `ec2.roleArn` is required (web identity); with `credentialsRef` and no
    /// `roleArn`, `ec2.stsEndpoint` and the session options are unset; the
    /// session options (`roleSessionName`, `externalId`,
    /// `sessionDurationSeconds`) are set only in `AssumeRole` mode (they are
    /// not wired into web identity); with `credentialsRef`, `ec2.publisher`
    /// is unset; and [`Ec2Connection::validate`] passes with `endpoint` (the
    /// endpoint pins, `stsEndpoint` included, apply in every mode).
    ///
    /// # Errors
    /// A human-readable reason for the first rule broken. Never contains
    /// credential material: only field names are reported.
    pub fn validate_ec2(&self) -> Result<(), String> {
        let Some(ec2) = &self.ec2 else {
            return Err("spec.connection.ec2 is required for an ec2 Provider".to_string());
        };
        let has_secret = self.credentials_ref.is_some();
        if !has_secret && ec2.role_arn.is_none() {
            return Err(
                "connection.ec2.roleArn is required unless connection.credentialsRef is set"
                    .to_string(),
            );
        }
        if has_secret && ec2.role_arn.is_none() && ec2.sts_endpoint.is_some() {
            return Err(
                "connection.ec2.stsEndpoint must be unset with credentialsRef and no roleArn: there is no STS call"
                    .to_string(),
            );
        }
        if has_secret && ec2.role_arn.is_none() && ec2.publisher.is_some() {
            return Err(
                "connection.ec2.publisher needs roleArn with credentialsRef: the key assumes the publisher role, it never publishes as itself (ADR-0192)"
                    .to_string(),
            );
        }
        if ec2.has_session_options() && !self.ec2_assumes_role() {
            let field = if ec2.role_session_name.is_some() {
                "roleSessionName"
            } else if ec2.external_id.is_some() {
                "externalId"
            } else {
                "sessionDurationSeconds"
            };
            return Err(format!(
                "connection.ec2.{field} applies only to AssumeRole: set both credentialsRef and roleArn"
            ));
        }
        ec2.validate(&self.endpoint)
    }

    /// Name of the credentials Secret, when one is referenced.
    ///
    /// Backends that authenticate to a remote endpoint treat `None` as a
    /// configuration error; `cloud-hypervisor` treats `Some` as one
    /// (ADR-0060 Decision 4).
    #[must_use]
    pub fn credentials_secret(&self) -> Option<&str> {
        self.credentials_ref.as_ref().map(|r| r.name.as_str())
    }
}

/// Mirror of [`ProviderDeployment`](crate::banlieue::ProviderDeployment) on
/// status: how the operator is handling this Provider's workload.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum WorkloadMode {
    /// The operator runs a Deployment for this Provider.
    #[default]
    Managed,
    /// The provider runs outside the cluster; the operator applied only its
    /// identity and RBAC.
    External,
}

/// One placement target within a backend — typically a (datacenter, cluster)
/// pair or a zone. The scheduler matches VMs to failure domains by `labels`
/// and filters by the capabilities resolved in `attributes`.
///
/// "Failure domain" and "availability zone" are synonyms here — this type
/// names it `failureDomain` to align with the CAPI v1beta2 vocabulary
/// (`clusterv1.FailureDomain`, `Machine.spec.failureDomain`) that banlieue's
/// infra CRDs are built to satisfy, not because it means something distinct
/// from an AZ. Docs and CLI help text are free to say "availability zone"
/// where that reads more naturally.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct FailureDomain {
    /// Stable name. Conventionally `<provider>-<cluster-or-zone>`.
    pub name: String,

    /// Labels used by the scheduler's `failureDomainSelector` and by
    /// VirtualMachine anti-affinity `topologyKey` matching.
    /// Recommended keys: `datacenter`, `cluster`, `rack`, `env`. Every
    /// provider also sets `name` to this failure domain's own resolved
    /// `name` above (auto-computed, or an ADR-0023 override) — `name` above
    /// is a top-level field a `LabelSelector` cannot match directly, so
    /// without this mirror, targeting a specific zone by its friendly
    /// override name (rather than a raw backend-reported label like
    /// `cluster`) would be impossible.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,

    /// Attributes the provider's controller resolved for this domain,
    /// including the subset of admin-listed classes that are actually
    /// reachable from here.
    #[serde(default)]
    pub attributes: FailureDomainAttributes,
}

/// The capabilities and provider-resolved details actually reachable from a
/// failure domain. Always a subset of what the Provider spec advertises.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct FailureDomainAttributes {
    /// Subset of spec.capabilities.storageClasses[].name reachable here.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub available_storage_classes: Vec<String>,

    /// Subset of spec.capabilities.networkClasses[].name reachable here.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub available_network_classes: Vec<String>,

    /// Feature flags actually present here. Always a subset of
    /// spec.capabilities.features.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub features: Vec<String>,

    /// Provider-specific resolved attributes; for vSphere this typically
    /// includes datacenter, cluster, resourcePool. Used by the provider's
    /// controller when filling in the infrastructure CR.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub raw: BTreeMap<String, String>,

    /// What guests may use in this failure domain, as the provider measured
    /// it (ADR-0107). The scheduler fits each VM against it; a domain that
    /// publishes none is not filtered on capacity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capacity: Option<FailureDomainCapacity>,
}

/// Resources a failure domain offers guests (ADR-0107). Every figure is
/// optional: a provider publishes what it knows, and the scheduler checks
/// only what is present.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct FailureDomainCapacity {
    /// Logical CPUs guests may use. vCPUs are placed up to this times the
    /// Provider's `scheduling.cpuOvercommitRatio`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpus: Option<u32>,

    /// Memory guests may use, MiB: the host's, or a smaller budget the host
    /// declares for guests (a Cloud Hypervisor host's guests' slice,
    /// ADR-0105). Never overcommitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_mi_b: Option<u64>,

    /// Memory each VM costs beyond its class's `memoryMiB` (its VMM), MiB.
    #[serde(
        default,
        rename = "memoryOverheadMiBPerVM",
        skip_serializing_if = "Option::is_none"
    )]
    pub memory_overhead_mi_b_per_vm: Option<u64>,

    /// Memory a new guest could take now, MiB, as the provider measured it
    /// (ADR-0128). Includes what running VMs already use, so the scheduler
    /// checks it for new placements only. Never more than `memoryMiB`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_available_mi_b: Option<u64>,

    /// Size and free space of the store behind each available storage
    /// class, as the provider measured it (ADR-0128).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub storage: Vec<StorageCapacity>,

    /// Passed-through devices per host device class (ADR-0136 Decision 3).
    /// Counts are whole devices and never overcommitted. A domain that
    /// publishes none can host no device request.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub devices: Vec<DeviceCapacity>,

    /// Dedicated Hosts for Mac instances, on an `ec2` `Provider` whose zone
    /// offers a Mac type (ADR-0196 Decision 5). A domain that publishes none
    /// can host no Mac.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mac_hosts: Option<MacHostCapacity>,
}

/// Hosts a failure domain has for Mac instances, which run one to a host and
/// are not limited by `cpus` (ADR-0196 Decision 5).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct MacHostCapacity {
    /// Hosts in this zone a Mac can be placed on now: allocated, `available`,
    /// empty and promised to no machine.
    pub free: u32,

    /// Hosts that may still be allocated: the smaller of the room under
    /// `connection.ec2.maxHosts` and under the account's host quota. Shared
    /// by every zone of the `Provider`, so it is counted once, not per zone.
    pub allocatable: u32,
}

/// `attributes.raw` key of an `ec2` failure domain: the comma-separated
/// `VMClass`es whose mapped type there is a Mac (ADR-0196 Decision 1). A
/// macOS image goes only to a class in this list and any other image never
/// does; an unpublished list refuses a macOS image.
pub const RAW_KEY_MAC_VM_CLASSES: &str = "macVmClasses";

/// The finalizer the EC2 provider puts on its own `Provider` before it
/// allocates the first Dedicated Host, and removes once it holds none
/// (ADR-0196 Decision 4). The operator keeps the provider's workload running
/// while it is present, so a host is never left billing with nothing to
/// release it.
pub const EC2_HOSTS_FINALIZER: &str = "banlieue.io/ec2-hosts";

impl FailureDomainCapacity {
    /// The devices of host class `device_class`, if the provider published
    /// them.
    #[must_use]
    pub fn device_for(&self, device_class: &str) -> Option<&DeviceCapacity> {
        self.devices.iter().find(|d| d.device_class == device_class)
    }

    /// The measured store behind `storage_class`, if the provider published
    /// one.
    #[must_use]
    pub fn storage_for(&self, storage_class: &str) -> Option<&StorageCapacity> {
        self.storage
            .iter()
            .find(|s| s.storage_class == storage_class)
    }
}

/// The store behind one storage class in a failure domain (ADR-0128).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct StorageCapacity {
    /// A name from `availableStorageClasses`.
    pub storage_class: String,

    /// The store's size, GiB.
    #[serde(default, rename = "totalGiB", skip_serializing_if = "Option::is_none")]
    pub total_gi_b: Option<u64>,

    /// Space a new disk could take now, GiB, for the writer the provider
    /// runs as.
    #[serde(default, rename = "freeGiB", skip_serializing_if = "Option::is_none")]
    pub free_gi_b: Option<u64>,

    /// The same space backs other failure domains of this Provider (a
    /// Proxmox shared storage, a datastore mounted by several clusters), so
    /// disks placed in any of them draw on it.
    #[serde(default, skip_serializing_if = "is_false")]
    pub shared: bool,
}

/// The devices of one host device class in a failure domain (ADR-0136
/// Decision 3).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DeviceCapacity {
    /// A host device class.
    pub device_class: String,
    /// Devices the host declares in the class and that pass its checks.
    pub total: u32,
    /// Of those, the ones no machine has reserved.
    pub free: u32,
    /// `vendor:device` of the class's devices, as `lspci -n` prints it, when
    /// they all share one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vendor_device: Option<String>,
}

#[cfg(test)]
#[path = "provider_tests.rs"]
mod provider_tests;
