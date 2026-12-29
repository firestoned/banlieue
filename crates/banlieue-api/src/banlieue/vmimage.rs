// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! `banlieue.io/v1alpha1` VMImage CRD.
//!
//! Cluster-scoped image catalog. Each VMImage has one or more sources, each
//! mapped to a provider class. The image controller maintains per-provider
//! readiness in status by polling each registered Provider and (where
//! supported) importing the image on demand.

use crate::aws;
use crate::common::{
    CloudConfigSource, DiskProvisioning, Firmware, FirstBootSealing, LocalObjectReference, is_false,
};
use crate::infrastructure::ec2_machine::PROVIDER_CLASS as EC2_PROVIDER_CLASS;
use crate::infrastructure::lambda_microvm_machine::PROVIDER_CLASS as LAMBDA_MICROVMS_PROVIDER_CLASS;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::Condition;
use kube::CustomResource;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(CustomResource, Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[kube(
    group = "banlieue.io",
    version = "v1alpha1",
    kind = "VMImage",
    plural = "vmimages",
    shortname = "vmi",
    status = "VMImageStatus",
    derive = "PartialEq",
    printcolumn = r#"{"name":"OS","type":"string","jsonPath":".spec.osDistribution"}"#,
    printcolumn = r#"{"name":"Version","type":"string","jsonPath":".spec.osVersion"}"#,
    printcolumn = r#"{"name":"Arch","type":"string","jsonPath":".spec.architecture"}"#,
    printcolumn = r#"{"name":"Ready","type":"string","jsonPath":".status.conditions[?(@.type=='Ready')].status"}"#,
    printcolumn = r#"{"name":"Age","type":"date","jsonPath":".metadata.creationTimestamp"}"#
)]
#[serde(rename_all = "camelCase")]
#[schemars(extend("x-kubernetes-validations" = [{
    "rule": ENCLAVE_IMAGE_NEEDS_EC2_SOURCE_RULE,
    "message": "enclaveImage needs an ec2 source: only an ec2 build carries the enclave image",
}]))]
/// VMImage — a cluster-scoped, backend-agnostic catalog entry for a bootable
/// guest image.
///
/// A VMImage names an operating system (family / distribution / version /
/// architecture) once, then lists — per provider class — where that image
/// actually lives on each backend (`spec.sources`). A VirtualMachine
/// references a VMImage by name (`spec.imageRef`); the scheduler and the
/// chosen provider resolve it to a concrete template / backing file / import
/// URL at provisioning time.
///
/// # Why create one
///
/// - **One name, many backends.** "ubuntu-22.04" can map to a vSphere
///   template, a Proxmox template VMID, and a libvirt qcow2 — users reference
///   a single VMImage regardless of where the VM lands.
/// - **Explicit, auditable image sourcing.** Sources (and optional checksums)
///   are declared, not auto-discovered, so what actually boots is reviewable.
/// - **Readiness gating.** The image controller records per-Provider
///   readiness in `status`; the scheduler refuses to place a VM until the
///   image is confirmed available (or importable) on a candidate Provider.
///
/// Cluster-scoped: a VMImage is shared by VirtualMachines in any namespace.
pub struct VMImageSpec {
    /// Broad operating-system family. Coarser than `osDistribution`; lets
    /// providers apply high-level guest handling. `macos` is for an `ec2`
    /// `Template` source naming a macOS AMI, and is not usable yet: no
    /// provider runs one (ADR-0196).
    pub os_family: OsFamily,
    /// Free-form distribution string. Examples: ubuntu, rhel, debian,
    /// fedora-coreos, windows-server.
    pub os_distribution: String,
    /// Free-form version string. Examples: "22.04", "9.4", "2022".
    pub os_version: String,
    /// Guest CPU architecture. Failure domains whose hosts cannot run this
    /// architecture are filtered out by the scheduler.
    pub architecture: Architecture,

    /// Guest agent contract this image is built to support; determines how
    /// `VirtualMachine.spec.userData` is delivered.
    #[serde(default)]
    pub guest_agent: GuestAgent,

    /// Per-provider source mappings — one backend binding for this catalog
    /// entry per `providerClass` you intend to schedule VMs onto ("one
    /// name, many backends", see the type-level doc comment above).
    ///
    /// `x-kubernetes-list-type: map` keyed on `providerClass`: the API
    /// server rejects a second entry for a `providerClass` that already
    /// has one, rather than leaving it to `find_url_source` /
    /// `find_vsphere_source` to silently pick whichever came first.
    #[schemars(extend(
        "x-kubernetes-list-type" = "map",
        "x-kubernetes-list-map-keys" = ["providerClass"],
    ))]
    pub sources: Vec<ImageSource>,

    /// Layered cloud-configs baked into the built artifact for `Url`-kind
    /// sources (ADR-0037). `banlieue-imagebuilder` fetches each referenced
    /// Secret in list order, deep-merges their YAML content (maps deep-merge,
    /// lists concatenate, type-mismatch errors), SSA-applies a single merged
    /// Secret (`<vmimage-name>-cloud-config-merged`), and passes *that* to
    /// the kairos-operator `OSArtifact` as `cloudConfigRef`
    /// (`auroraboot build-iso --cloud-config`). Empty list = no cloud-config.
    /// Index 0 is the base; each subsequent entry layers on top.
    /// SecretRef-first; see [`CloudConfigSource`] and ADR-0020.
    /// Ignored for non-`Url` sources.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cloud_configs: Vec<CloudConfigSource>,

    /// How the backend **template** is built from a `Url` source (root
    /// folder, network, disk, CPU / memory / firmware / NIC, force knobs).
    /// Every field is optional and falls back to a built-in default. Only
    /// meaningful for `Url` sources, with one exception: for a vSphere
    /// `Template` source (an existing template banlieue adopts and never
    /// builds) only `rootFolder` is read, to find the template in
    /// `<rootFolder>/<failure-domain>`; every other field is ignored.
    /// Ignored for `BackingFile`. See [`VMImageTemplate`], ADR-0020 and
    /// ADR-0104.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template: Option<VMImageTemplate>,

    /// Additional files overlaid onto a built ISO for `Url`-kind vSphere
    /// sources (e.g. a hand-verified `grub.cfg`). Resolved by
    /// `banlieue-imagebuilder` into the kairos-operator `OSArtifact`'s
    /// `spec.volumes[]` + `spec.artifacts.overlayISOVolume` — the same
    /// `auroraboot build-iso --overlay-iso` mechanism a hand-run ISO-build
    /// pipeline would use. See [`IsoOverlaySource`] and ADR-0022. Ignored for
    /// `cloudImage`-kind builds and non-`Url` sources.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iso_overlay: Option<IsoOverlaySource>,

    /// Requests a Trusted Boot (UKI) artifact instead of a classic
    /// kernel+initrd one, for `Url`-kind vSphere sources. Resolved by
    /// `banlieue-imagebuilder` into the kairos-operator `OSArtifact`'s
    /// `spec.artifacts.uki.{iso,keysVolume}` (replacing the plain
    /// `artifacts.iso` request) — the `auroraboot build-uki` mechanism. See
    /// [`TrustedBootSource`] and ADR-0051. Ignored for `cloudImage`-kind
    /// builds and non-`Url` sources.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trusted_boot: Option<TrustedBootSource>,

    /// Declares that every clone of this image seals the listed partitions
    /// to its own vTPM on its first boot (ADR-0088), which is what lets a
    /// `VMClass` with `tpmEnabled: true` use an `Immediate` (pre-installed)
    /// image. Without it that pairing is refused, because the template was
    /// installed before any per-VM vTPM existed (ADR-0048).
    ///
    /// For a `Url` source `banlieue-imagebuilder` writes the sealing policy
    /// into the built image itself (`status.firstBootSealing: Built`); for a
    /// `Template` or `BackingFile` source the image must already carry it, and
    /// this field is an operator assertion (`Asserted`). Either way every
    /// clone's `GuestReady` waits for the guest to report each listed
    /// partition sealed. Needs a source image on Kairos v4.4.0 or later.
    /// Honoured unless `banlieue-controller` runs with
    /// `--enable-first-boot-sealing=false`, which refuses a `VirtualMachine`
    /// of this image (`FirstBootSealingDisabled`). Not combinable with
    /// `trustedBoot`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_boot_sealing: Option<FirstBootSealing>,

    /// Pre-lay the built image (ADR-0113): `banlieue-imagebuilder` boots the
    /// raw `cloudImage` once, at build time, through the Kairos recovery
    /// reset every clone would otherwise run on its first boot, so each
    /// clone boots straight into the installed system. Only for a `Url`
    /// source built as a `cloudImage`; an `iso` build is refused
    /// (`PrelayNeedsCloudImage`). The pre-lay Job runs the published
    /// `banlieue-prelay` image (`banlieue-imagebuilder --prelay-image`) and
    /// needs `/dev/kvm` on the build node. The published artifact is the pre-laid file, with a
    /// checksum the builder computed after verifying the built file against
    /// the source's `checksum`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prelay: Option<PrelaySpec>,

    /// The Nitro Enclave image (EIF) this image's `ec2` build carries
    /// (ADR-0187 Decision 4): an OCI reference pinned by digest,
    /// `<repository>@sha256:<64 lowercase hex>`, never a tag. The image
    /// builder pulls it by digest into the build, so nothing is fetched at
    /// boot, measures the EIF and records its PCRs in
    /// `status.enclaveMeasurements`; a VM of this image starts it, in
    /// production mode only, in the enclave its `VMClass`'s `nitroEnclave`
    /// declares. A class without `nitroEnclave` cannot run an image that
    /// sets this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(
        length(max = MAX_OCI_REFERENCE_LEN),
        pattern(OCI_DIGEST_REFERENCE_PATTERN),
        extend("x-kubernetes-validations" = [{
            "rule": NO_SCHEME_RULE,
            "message": "enclaveImage is an OCI reference, <repository>@sha256:<digest>, not a URL",
        }])
    )]
    pub enclave_image: Option<String>,
}

/// An OCI repository pinned by digest, `<repository>@sha256:<64 lowercase
/// hex>`, as the API server checks it; `!self.contains('://')` beside it
/// refuses a URL. The Rust check is [`VMImageSpec::validate_enclave_image`].
pub const OCI_DIGEST_REFERENCE_PATTERN: &str = r"^[^@\s]+@sha256:[0-9a-f]{64}$";

/// Longest OCI reference accepted: a 255-character repository name, its
/// registry host, and the digest, with room to spare.
pub const MAX_OCI_REFERENCE_LEN: usize = 512;

/// Refuses `enclaveImage` on an image with no `ec2` source: only an `ec2`
/// build carries the EIF (ADR-0197 Decision 2), so on any other image the
/// field would be silently ignored. Spec-level, since it reads
/// `spec.sources`, whose `providerClass` names each source's class.
/// [`VMImageSpec::validate_enclave_image`] holds the same rule.
pub const ENCLAVE_IMAGE_NEEDS_EC2_SOURCE_RULE: &str =
    "!has(self.enclaveImage) || self.sources.exists(s, s.providerClass == 'ec2')";

/// The CEL rule that keeps a scheme out of an OCI reference.
const NO_SCHEME_RULE: &str = "!self.contains('://')";

/// Hex digits of a SHA-384 digest, the hash of every Nitro Enclaves PCR.
pub const SHA384_HEX_LEN: usize = 96;

/// A SHA-384 digest in lowercase hex, as the API server checks a PCR.
pub const SHA384_HEX_PATTERN: &str = r"^[0-9a-f]{96}$";

impl VMImageSpec {
    /// Checks `enclaveImage`, when set, is an OCI repository pinned by
    /// digest: `<repository>@sha256:<64 lowercase hex>`, no scheme, no
    /// whitespace, never a tag (ADR-0187 Decision 4), on an image with an
    /// `ec2` source, the only build that carries it (ADR-0197 Decision 2).
    /// The schema states the same rules.
    ///
    /// # Errors
    /// A human-readable reason naming `enclaveImage`.
    pub fn validate_enclave_image(&self) -> Result<(), String> {
        let Some(reference) = &self.enclave_image else {
            return Ok(());
        };
        if reference.len() > MAX_OCI_REFERENCE_LEN || !is_oci_digest_reference(reference) {
            return Err(format!(
                "enclaveImage {reference:?} must be pinned by digest: <repository>@sha256:<64 lowercase hex> (never a tag)"
            ));
        }
        if !self
            .sources
            .iter()
            .any(|s| s.provider_class == EC2_PROVIDER_CLASS)
        {
            return Err(format!(
                "enclaveImage needs a source with providerClass {EC2_PROVIDER_CLASS}: only an {EC2_PROVIDER_CLASS} build carries the enclave image"
            ));
        }
        Ok(())
    }
}

/// Smallest disk a Kairos image can be pre-laid for: the reset lays out
/// about 8 GiB of `COS_RECOVERY` and `COS_STATE` before `COS_PERSISTENT`.
pub const MIN_PRELAY_DISK_SIZE_GIB: u32 = 10;
/// Largest pre-lay disk size accepted, 64 TiB in GiB.
pub const MAX_PRELAY_DISK_SIZE_GIB: u32 = 65_536;

/// How to pre-lay a `VMImage`'s built raw image (ADR-0113).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PrelaySpec {
    /// The clones' OS disk size, in GiB. `COS_PERSISTENT` fills a disk of
    /// this size and does not grow on a larger one, and a smaller one cannot
    /// hold the image: give the classes that use this image this disk size
    /// (ADR-0113 Decision 4).
    #[serde(rename = "diskSizeGiB")]
    #[schemars(range(min = MIN_PRELAY_DISK_SIZE_GIB, max = MAX_PRELAY_DISK_SIZE_GIB))]
    pub disk_size_gi_b: u32,
}

/// Requests a Trusted Boot (UKI) artifact for a `VMImage`'s `Url` source.
/// Only the Secret's name is read by `banlieue-imagebuilder` — never its
/// content (ADR-0051; mirrors the Secret-free posture established for
/// `isoOverlay`/ADR-0022 and `cloudConfigRef`/ADR-0020).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct TrustedBootSource {
    /// Secret in the imagebuild namespace holding the six files
    /// `auroraboot build-uki` requires: `PK.auth`, `KEK.auth`, `db.auth`,
    /// `db.key`, `db.pem`, `tpm2-pcr-private.pem`. Generated out-of-band via
    /// `auroraboot genkey` — banlieue never generates or manages this key
    /// material.
    pub secret_ref: LocalObjectReference,
}

/// Additional files overlaid onto a built ISO, backed by a single Secret.
/// Only the Secret's name and the declared key/path list are read by
/// `banlieue-imagebuilder` — never its content (ADR-0022; mirrors the
/// Secret-free posture established for `autoManageInstall`, ADR-0021).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct IsoOverlaySource {
    /// Secret in the imagebuild namespace holding the overlay file contents.
    pub secret_ref: LocalObjectReference,
    /// Explicit key -> ISO-relative-path mapping. At least one entry expected;
    /// an empty list is accepted but wires nothing into the `OSArtifact`.
    #[serde(default)]
    pub files: Vec<IsoOverlayFile>,
}

/// One overlay file: a key within [`IsoOverlaySource::secret_ref`] mapped to
/// a destination path relative to the built ISO's root.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct IsoOverlayFile {
    /// Key within the overlay Secret holding this file's content.
    pub key: String,
    /// Destination path, relative to the ISO root (e.g. `boot/grub2/grub.cfg`).
    pub path: String,
}

/// Shape of the backend **template** built from a `Url`-kind [`ImageSource`]
/// (the clone source imported per zone by the owning provider). Actual VMs
/// size their own disk / choose their own network at provision time; these are
/// the template defaults. See ADR-0020.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct VMImageTemplate {
    /// Root vCenter inventory folder (path under the datacenter's VM folder,
    /// e.g. `templates/kairos`); created if missing. When unset, the
    /// datacenter's VM-folder root is the root. vSphere-only. Read for both
    /// `Url` (where the template is created) and `Template` (where the
    /// existing template is looked up) sources (ADR-0104).
    ///
    /// Named `rootFolder`, not `folder`, because it is never the literal
    /// target: the per-zone import always places the template at
    /// `<rootFolder>/<failure-domain-name>` (ADR-0020). Two failure domains
    /// commonly share a datacenter (only their cluster differs), and
    /// vSphere's VM/Template folder hierarchy is scoped per-datacenter, not
    /// per-cluster — without the per-zone subfolder, every zone's import
    /// raced `CreateVM_Task` against the identical folder + template name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_folder: Option<String>,

    /// The template's network interfaces. Empty means exactly one NIC, using
    /// every per-entry default below — the same behavior this field had
    /// before it became a list (ADR-0031). vSphere-only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub network: Vec<VMImageTemplateNic>,

    /// Install disk of the template (the clone source's disk). When unset, a
    /// thin 100 GiB disk on a pvscsi controller is used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk: Option<VMImageTemplateDisk>,

    /// Virtual CPU count of the template (`govc vm.create -c`). When unset,
    /// defaults to 2. vSphere-only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpus: Option<i32>,

    /// Memory of the template, in MiB (`govc vm.create -m`). When unset,
    /// defaults to 4096. vSphere-only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_mib: Option<i64>,

    /// Firmware for the template (`govc vm.create -firmware`). Reuses the
    /// backend-agnostic [`Firmware`] hint (`bios` / `efi` / `efi-secure`). When
    /// unset, defaults to `efi`. vSphere maps `efi-secure` to EFI with secure
    /// boot enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub firmware: Option<Firmware>,

    /// vCenter `guestId` for the template (`govc vm.create -g`, e.g.
    /// `rhel9_64Guest`, `ubuntu64Guest`). When unset, it is derived from the
    /// VMImage's `osFamily` / `osDistribution` / `osVersion`. vSphere-only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guest_id: Option<String>,

    /// Re-upload the built ISO even if one of that name already exists on the
    /// backend, deleting the existing one first (the vСenter datastore file API
    /// does not overwrite in place). Threaded as `--force-upload`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub force_upload: bool,

    /// Recreate the template even if one of that name already exists,
    /// destroying the existing one first. Threaded as `--force-create`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub force_create: bool,

    /// Bound, in seconds, on how long the import Job waits for the
    /// unattended Kairos install to finish and the VM to power itself off
    /// (`install.poweroff: true` in the cloud-config) before failing the
    /// Job. When unset, defaults to 1800 (30 min). See ADR-0021: the golden
    /// disk is never rebooted by the build, so this bounds only the
    /// (typically 8-12 min) unattended-install window, not a boot cycle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install_timeout_seconds: Option<i32>,

    /// How the template's install step is driven. See [`InstallMode`] and
    /// ADR-0021 / ADR-0040.
    #[serde(default)]
    pub install_mode: InstallMode,

    /// Keep the per-zone vCenter template(s) this `VMImage` caused to be
    /// built when the `VMImage` itself is deleted. When unset (the default),
    /// deleting a `VMImage` also destroys every per-zone template it owns —
    /// declarative deletion, matching `VirtualMachine`'s own cascade onto its
    /// `VSphereMachine` (ADR-0026). Set `true` to opt out — e.g. the template
    /// is still referenced by another generation, or its lifecycle is
    /// managed by hand outside banlieue. vSphere-only; ignored by any other
    /// provider. See ADR-0028.
    #[serde(default, skip_serializing_if = "is_false")]
    pub retain_on_delete: bool,
}

/// One network interface on a `Url`-source template (ADR-0031).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct VMImageTemplateNic {
    /// Port group this NIC attaches to. When unset, the zone's first
    /// reachable network class (ADR-0019) is used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<String>,

    /// Virtual NIC adapter type (`govc vm.create -net.adapter`). When
    /// unset, defaults to `vmxnet3`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adapter: Option<NicAdapter>,

    /// PCI slot number for this NIC (`ethernetN.pciSlotNumber`). Slot 192
    /// on the first NIC yields a stable `ens192` interface name in the
    /// guest. When unset, defaults to `192 + this NIC's index` in
    /// `VMImageTemplate.network` — so a template with several NICs and no
    /// explicit slots still gets predictable, non-colliding
    /// `ens192`/`ens193`/`ens194`/... naming.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pci_slot: Option<i32>,
}

/// Install-disk shape for a `Url`-source template (mirrors the `govc vm.create
/// -disk*` flags used by `create-kairos-template.sh`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct VMImageTemplateDisk {
    /// Disk size, in GiB. Defaults to 100 when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<i64>,

    /// Provisioning hint: `thin` (default), `thick`, or `eagerZeroed`. Reuses
    /// the backend-agnostic [`DiskProvisioning`] shared with `VMClass` /
    /// `VSphereMachine`; eager-zeroing is the `eagerZeroed` variant, not a
    /// separate flag. Providers honor it on a best-effort basis.
    #[serde(default, rename = "type")]
    pub provisioning: DiskProvisioning,

    /// Disk controller type. Defaults to `pvscsi`.
    #[serde(default)]
    pub controller: DiskController,
}

/// How a `Url`-source template's install step is driven (ADR-0021, amended
/// by ADR-0040).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum InstallMode {
    /// Power on, wait for the unattended install to finish and the VM to
    /// power itself off (`install.poweroff: true` in the cloud-config),
    /// remove the CD-ROM, then mark as template (ADR-0021). Produces a
    /// pre-installed template: every clone boots straight into the already-
    /// installed OS. Unsuitable for a `VMClass` with `tpmEnabled: true` —
    /// the disk is installed before any per-VM vTPM exists, so
    /// `install.encrypted_partitions` has nothing to seal against (ADR-0040).
    #[default]
    Immediate,
    /// Create the VM, attach the ISO (already `startConnected: true`), and
    /// mark as template immediately — no power-on, and the CD-ROM is never
    /// stripped. The install runs once per **clone**, at that clone's own
    /// first boot, with that clone's own already-attached vTPM present
    /// (ADR-0039's `clone -> add vTPM -> power-on` sequencing in
    /// `ensure_vm`). This is the sanctioned mode for a `tpmEnabled: true`
    /// `VMClass` (ADR-0040) — pair it with a cloud-config using
    /// `install.reboot: true` / `install.poweroff: false` and no
    /// identity-wipe stage, the opposite of `Immediate`'s template-building
    /// contract, since each clone is a live production VM, not a disposable
    /// template.
    Deferred,
    /// Identical vSphere mechanics to `Deferred` (create, attach ISO, mark
    /// as template, no power-on) — kept as a separate name for a build that
    /// isn't Kairos-driven at all, or whose install/generalize is managed
    /// some other way, so a reader doesn't confuse "not Kairos's install
    /// flow" with "deliberately deferred for encryption" (ADR-0040).
    Manual,
}

/// Disk controller type for the template's install disk.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum DiskController {
    /// VMware Paravirtual SCSI (what `create-kairos-template.sh` uses).
    #[default]
    Pvscsi,
    /// LSI Logic Parallel.
    LsiLogic,
    /// LSI Logic SAS.
    LsiLogicSas,
    /// BusLogic Parallel.
    BusLogic,
}

impl InstallMode {
    /// Stable token (matches the serde camelCase wire form), for CLI args/logs.
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            InstallMode::Immediate => "immediate",
            InstallMode::Deferred => "deferred",
            InstallMode::Manual => "manual",
        }
    }
}

impl std::str::FromStr for InstallMode {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "immediate" => Ok(Self::Immediate),
            "deferred" => Ok(Self::Deferred),
            "manual" => Ok(Self::Manual),
            other => Err(format!(
                "unknown install mode {other:?} (expected: immediate, deferred, manual)"
            )),
        }
    }
}

impl DiskController {
    /// Stable token, for CLI args / logs (matches the serde camelCase form).
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            DiskController::Pvscsi => "pvscsi",
            DiskController::LsiLogic => "lsiLogic",
            DiskController::LsiLogicSas => "lsiLogicSas",
            DiskController::BusLogic => "busLogic",
        }
    }
}

impl std::str::FromStr for DiskController {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "pvscsi" => Ok(Self::Pvscsi),
            "lsilogic" => Ok(Self::LsiLogic),
            "lsilogicsas" => Ok(Self::LsiLogicSas),
            "buslogic" => Ok(Self::BusLogic),
            other => Err(format!(
                "unknown disk controller {other:?} (expected: pvscsi, lsiLogic, lsiLogicSas, busLogic)"
            )),
        }
    }
}

/// Virtual NIC adapter type for the template (`govc vm.create -net.adapter`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum NicAdapter {
    /// VMware Paravirtual (what `create-kairos-template.sh` uses).
    #[default]
    Vmxnet3,
    /// VMware Vmxnet2.
    Vmxnet2,
    /// Intel E1000.
    E1000,
    /// Intel E1000e.
    E1000e,
}

impl NicAdapter {
    /// Stable token, for CLI args / logs (matches the serde camelCase form).
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            NicAdapter::Vmxnet3 => "vmxnet3",
            NicAdapter::Vmxnet2 => "vmxnet2",
            NicAdapter::E1000 => "e1000",
            NicAdapter::E1000e => "e1000e",
        }
    }
}

impl std::str::FromStr for NicAdapter {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "vmxnet3" => Ok(Self::Vmxnet3),
            "vmxnet2" => Ok(Self::Vmxnet2),
            "e1000" => Ok(Self::E1000),
            "e1000e" => Ok(Self::E1000e),
            other => Err(format!(
                "unknown NIC adapter {other:?} (expected: vmxnet3, vmxnet2, e1000, e1000e)"
            )),
        }
    }
}

/// Broad operating-system family of a VMImage.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum OsFamily {
    Linux,
    Windows,
    Bsd,
    /// macOS, on EC2 Mac instances only: an `ec2` `Template` source naming a
    /// macOS AMI made outside banlieue. Not usable yet: no provider runs one
    /// (ADR-0196, Proposed).
    Macos,
    Other,
}

/// Guest CPU architecture a VMImage targets.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Architecture {
    Amd64,
    Arm64,
}

/// Guest bootstrap-agent contract an image ships with. Determines how
/// `VirtualMachine.spec.userData` is delivered into the guest.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum GuestAgent {
    #[default]
    CloudInit,
    Ignition,
    Sysprep,
    None,
}

/// One backend's mapping for a VMImage: which provider class it applies to,
/// and how to find (or import) the image there.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
#[schemars(extend("x-kubernetes-validations" = [
    {
        "rule": "self.kind != 'BuildContext' || has(self.microvm)",
        "message": "a BuildContext source needs microvm (baseImage, baseImageVersion, port)",
    },
    {
        "rule": "!has(self.microvm) || self.kind == 'BuildContext'",
        "message": "microvm is only valid on a BuildContext source",
    },
]))]
pub struct ImageSource {
    /// Name of the ProviderClass this source applies to. Conventional
    /// values: `vsphere`, `proxmox`, `libvirt`.
    pub provider_class: String,

    /// What kind of backend artifact `ref` refers to.
    pub kind: ImageSourceKind,

    /// Provider-interpreted reference:
    ///   vsphere + Template:     template name e.g. "ubuntu-22.04-cloudinit"
    ///   proxmox + Template:     template VMID e.g. "9000"
    ///   libvirt + BackingFile:  path e.g. "/var/lib/libvirt/images/ubuntu.qcow2"
    ///   firecracker + OciArtifact: `<repository>@sha256:<manifest digest>`
    ///   lambda-microvms + BuildContext: `<repository>@sha256:<digest>`, or an
    ///                           `https://` URL with `checksum`
    ///   lambda-microvms + Template: a MicroVM image ARN
    ///   * + Url:                ignored; uses `importFrom`
    #[serde(rename = "ref")]
    pub reference: String,

    /// Optional source URL. When set, providers that support image import
    /// will pull from here if the image isn't already present locally.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub import_from: Option<String>,

    /// Optional checksum for imported images. Format: `<alg>:<hex>`,
    /// e.g. `sha256:9f86d081884c7d659a2feaa0c55ad015a3bf4f1b...`.
    /// Supported algorithms: `sha256`, `sha512`. For a `Url` source,
    /// `banlieue-imagebuilder` verifies the built artifact against this value
    /// once the build finishes and fails the build closed on mismatch or an
    /// unsupported algorithm (ADR-0010, amendment 2026-11-26); it is optional
    /// because the build measures the artifact itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checksum: Option<String>,

    /// `BuildContext` sources only, and required there: the managed base
    /// image the MicroVM image is built on, the port its runtime hooks
    /// listen on, which hooks it enables, and how long the build waits for
    /// it to be ready (ADR-0169 Decision 5).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub microvm: Option<MicrovmBuildSpec>,
}

/// Longest `baseImage` or `baseImageVersion` accepted.
pub const MAX_MICROVM_BASE_IMAGE_LEN: usize = 64;

/// A `baseImageVersion` that is not a version: the base must be pinned.
const UNPINNED_BASE_IMAGE_VERSION: &str = "latest";

/// `sha256:` digest prefix, the only algorithm a build context is pinned by.
const SHA256_PREFIX: &str = "sha256:";

/// Hex digits of a SHA-256 digest.
pub const SHA256_HEX_LEN: usize = 64;

/// A SHA-256 digest in lowercase hex with no algorithm prefix, as the API
/// server checks an EIF's digest. The Rust check is [`is_sha256_hex`].
pub const SHA256_HEX_PATTERN: &str = r"^[0-9a-f]{64}$";

/// Whether `s` is a SHA-256 digest in lowercase hex, with no prefix: what
/// [`SHA256_HEX_PATTERN`] states.
#[must_use]
pub fn is_sha256_hex(s: &str) -> bool {
    s.len() == SHA256_HEX_LEN
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// `@sha256:`, between an OCI repository and its digest.
const OCI_DIGEST_SEPARATOR: &str = "@sha256:";

/// The scheme a build context URL must use.
const HTTPS_PREFIX: &str = "https://";

/// How a Lambda MicroVM image is built from a `BuildContext` source: a zip
/// with a `Dockerfile` at its root, built by the service on a managed base
/// image, started, and snapshotted once its `/ready` hook answers
/// (ADR-0168 Decision 9).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct MicrovmBuildSpec {
    /// The managed base image name, such as `al2023-1`.
    #[schemars(length(min = 1, max = MAX_MICROVM_BASE_IMAGE_LEN), pattern(r"^[a-z0-9][a-z0-9.-]*$"))]
    pub base_image: String,

    /// The base image's version, pinned: never `latest`. A version carries
    /// at least one digit, which keeps `latest` out without a CEL rule (one
    /// per source would exceed the API server's cost budget). A pinned base
    /// that the service deprecates sets `BaseImageDeprecated` on the
    /// `VMImage`, and one that is recalled or gone sets
    /// `BaseImageUnavailable`.
    #[schemars(
        length(min = 1, max = MAX_MICROVM_BASE_IMAGE_LEN),
        pattern(r"^[A-Za-z._-]*[0-9][A-Za-z0-9._-]*$")
    )]
    pub base_image_version: String,

    /// The port the guest's runtime hooks (`/ready`, `/run` and those
    /// enabled below) listen on.
    #[schemars(range(min = 1))]
    pub port: u16,

    /// Which runtime hooks the guest serves.
    #[serde(default)]
    pub hooks: MicrovmHooks,

    /// Seconds the build waits for the guest's `/ready` hook before failing.
    /// Unset: the service's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1))]
    pub ready_timeout_seconds: Option<u32>,
}

/// The runtime hooks a MicroVM guest enables, each called on its port.
/// Per-instance identity, keys and entropy belong in `run`, never at build
/// time: every MicroVM restores the same snapshot (ADR-0168 Decision 1).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct MicrovmHooks {
    /// `/run`: called once per MicroVM with its run hook payload; the
    /// MicroVM is `RUNNING` only after it answers 200.
    #[serde(default, skip_serializing_if = "is_false")]
    pub run: bool,
    /// `/suspend`: called before the MicroVM is suspended.
    #[serde(default, skip_serializing_if = "is_false")]
    pub suspend: bool,
    /// `/resume`: called after the MicroVM is resumed.
    #[serde(default, skip_serializing_if = "is_false")]
    pub resume: bool,
    /// `/terminate`: called before the MicroVM is terminated.
    #[serde(default, skip_serializing_if = "is_false")]
    pub terminate: bool,
}

/// Whether `s` is `sha256:` and 64 lowercase hex digits.
fn is_sha256_digest(s: &str) -> bool {
    s.strip_prefix(SHA256_PREFIX).is_some_and(is_sha256_hex)
}

/// Whether `reference` is an OCI repository pinned by digest:
/// `<repository>@sha256:<64 hex>`, no scheme, no whitespace.
fn is_oci_digest_reference(reference: &str) -> bool {
    let Some(at) = reference.rfind(OCI_DIGEST_SEPARATOR) else {
        return false;
    };
    let (repository, digest) = (&reference[..at], &reference[at + 1..]);
    !repository.is_empty()
        && !repository.contains("://")
        && !repository.contains('@')
        && !repository.chars().any(char::is_whitespace)
        && is_sha256_digest(digest)
}

/// Whether `reference` is an `https://` URL with a host and no whitespace.
fn is_https_url(reference: &str) -> bool {
    reference.strip_prefix(HTTPS_PREFIX).is_some_and(|rest| {
        !rest.is_empty() && !rest.starts_with('/') && !rest.chars().any(char::is_whitespace)
    })
}

impl MicrovmBuildSpec {
    /// Checks the build attributes: a base image name, a pinned base
    /// version, a hook port and a ready timeout of at least 1.
    ///
    /// # Errors
    /// A human-readable reason for the first rule broken.
    pub fn validate(&self) -> Result<(), String> {
        let base_ok = self.base_image.len() <= MAX_MICROVM_BASE_IMAGE_LEN
            && self
                .base_image
                .bytes()
                .next()
                .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
            && self
                .base_image
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b".-".contains(&b));
        let version_ok = !self.base_image_version.is_empty()
            && self.base_image_version.len() <= MAX_MICROVM_BASE_IMAGE_LEN
            && self
                .base_image_version
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            && self.base_image_version.bytes().any(|b| b.is_ascii_digit());
        if !base_ok {
            return Err(format!(
                "microvm.baseImage {:?} is not a managed base image name such as al2023-1",
                self.base_image
            ));
        }
        if !version_ok
            || self
                .base_image_version
                .eq_ignore_ascii_case(UNPINNED_BASE_IMAGE_VERSION)
        {
            return Err(format!(
                "microvm.baseImageVersion {:?} must be a pinned version, never latest",
                self.base_image_version
            ));
        }
        if self.port == 0 {
            return Err("microvm.port must be between 1 and 65535".to_string());
        }
        if self.ready_timeout_seconds == Some(0) {
            return Err("microvm.readyTimeoutSeconds must be at least 1".to_string());
        }
        Ok(())
    }
}

impl ImageSource {
    /// Checks the rules a source carries on its own: `microvm` only on a
    /// `BuildContext` source; a `BuildContext` pinned by OCI digest
    /// (`<repository>@sha256:<64 hex>`) or an `https://` URL with a
    /// `sha256:` checksum, never a tag, with its `microvm` block and no
    /// `importFrom`; and a `lambda-microvms` source that is a
    /// `BuildContext` or a `Template` naming a MicroVM image by ARN
    /// (ADR-0169 Decisions 4 and 5). Other kinds' rules are their
    /// providers'.
    ///
    /// # Errors
    /// A human-readable reason for the first rule broken.
    pub fn validate(&self) -> Result<(), String> {
        if self.provider_class == LAMBDA_MICROVMS_PROVIDER_CLASS {
            self.validate_lambda_microvms_kind()?;
        }
        if self.kind != ImageSourceKind::BuildContext {
            if self.microvm.is_some() {
                return Err("microvm is only valid on a BuildContext source".to_string());
            }
            return Ok(());
        }
        let Some(microvm) = &self.microvm else {
            return Err(
                "a BuildContext source needs microvm (baseImage, baseImageVersion, port)"
                    .to_string(),
            );
        };
        if self.import_from.is_some() {
            return Err(
                "importFrom is not used by a BuildContext source: ref is the context".to_string(),
            );
        }
        if is_https_url(&self.reference) {
            if !self.checksum.as_deref().is_some_and(is_sha256_digest) {
                return Err(
                    "a BuildContext source fetched by URL needs checksum sha256:<64 lowercase hex>"
                        .to_string(),
                );
            }
        } else if !is_oci_digest_reference(&self.reference) {
            return Err(format!(
                "ref {:?} must pin the build context: <repository>@sha256:<64 lowercase hex>, or an https:// URL with checksum (never a tag)",
                self.reference
            ));
        }
        microvm.validate()
    }

    /// The `lambda-microvms` class runs a build context or a published image
    /// named by ARN, and nothing else (ADR-0169 Decision 4).
    fn validate_lambda_microvms_kind(&self) -> Result<(), String> {
        match self.kind {
            ImageSourceKind::BuildContext => Ok(()),
            ImageSourceKind::Template if aws::is_microvm_image_arn(&self.reference) => Ok(()),
            ImageSourceKind::Template => Err(format!(
                "ref {:?} of a lambda-microvms Template source is not a MicroVM image ARN",
                self.reference
            )),
            _ => Err(format!(
                "a lambda-microvms source is a BuildContext or a Template, not {:?}",
                self.kind
            )),
        }
    }
}

/// What kind of backend artifact an [`ImageSource`]'s `ref` points at.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum ImageSourceKind {
    /// A template/clone source pre-existing on the provider backend.
    Template,
    /// A backing disk file (libvirt-style).
    BackingFile,
    /// A URL-only source. Requires `importFrom` to be set; providers that
    /// can't import will skip this image.
    Url,
    /// A digest-pinned OCI artifact, for `providerClass: firecracker`
    /// (ADR-0142 Decision 2). `ref` is `<repository>@sha256:<manifest digest>`
    /// and `importFrom` is not used: the digest is the integrity. The host
    /// pins its repository and pulls only a digest in it (ADR-0064); every
    /// other provider class treats this kind as unsupported.
    OciArtifact,
    /// A container build context for a Lambda MicroVM image, for
    /// `providerClass: lambda-microvms` (ADR-0169 Decision 5): a zip with a
    /// `Dockerfile` at its root. `ref` is either `<repository>@sha256:<digest>`
    /// (an OCI artifact by digest) or an `https://` URL with `checksum`;
    /// both pinned, never a tag. `microvm` is required. The provider's
    /// publish Job builds one MicroVM image per size the `Provider` maps;
    /// every other provider class treats this kind as unsupported.
    BuildContext,
}

/// Observed availability of a VMImage across the Providers that can serve it.
/// Maintained by the image controller; read by the scheduler.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct VMImageStatus {
    /// Per-Provider readiness. One entry per Provider that supports this
    /// image's providerClass and has reconciled at least once.
    ///
    /// **Merge-keyed, and it must stay that way (ADR-0015).** Several
    /// providers write this list concurrently, each applying only its own
    /// entry. Without `x-kubernetes-list-type: map` server-side apply treats
    /// the array as atomic — one manager owns the whole thing and `force()`
    /// hands it over wholesale, silently discarding every other provider's
    /// row. That was a real, reproduced bug, not a theoretical one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend(
        "x-kubernetes-list-type" = "map",
        "x-kubernetes-list-map-keys" = ["providerName", "providerNamespace"],
    ))]
    pub per_provider: Vec<ImagePerProviderStatus>,

    /// Progress of the shared, provider-agnostic image build for `Url`-kind
    /// sources — set exclusively by `banlieue-imagebuilder` (field manager
    /// `banlieue.io/imagebuilder`), never by a provider. Typed by `kind`
    /// (`cloudImage` for libvirt, `iso` for vSphere). `None` when no `Url`
    /// source exists on this `VMImage` or the build hasn't started. See
    /// ADR-0010 and ADR-0020.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_artifact: Option<BuildArtifactStatus>,

    /// `Ready` is True iff every per-provider entry is ready.
    ///
    /// Written **only** by `banlieue-controller` (field manager
    /// `banlieue.io/controller`), which is the only component with a
    /// whole-image view. A provider cannot compute "ready everywhere" from
    /// rows it does not own, so it writes its `perProvider` entry and nothing
    /// here (ADR-0015). Merge-keyed on `type`, per Kubernetes convention.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend(
        "x-kubernetes-list-type" = "map",
        "x-kubernetes-list-map-keys" = ["type"],
    ))]
    pub conditions: Vec<Condition>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_generation: Option<i64>,

    /// How banlieue knows a clone of this image will seal itself on first
    /// boot (ADR-0088 Decision 2), when `spec.firstBootSealing` is set:
    /// `Built` once `banlieue-imagebuilder` wrote the policy into a `Url`
    /// build, `Asserted` for an image with no `Url` source. Absent while a
    /// `Url` build has not produced it yet, and when nothing is declared.
    /// Written only by `banlieue-controller`. Informational: what gates
    /// `GuestReady` is the guest's own sealing report.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_boot_sealing: Option<FirstBootSealingProvenance>,

    /// The measurements of the EIF named by `spec.enclaveImage`, computed by
    /// `banlieue-imagebuilder` from the EIF file at build time (ADR-0187
    /// Decision 4), never predicted from a container digest and never read
    /// from a guest. What a KMS key policy names before any instance exists.
    /// banlieue publishes them and vouches for nothing: a consumer still
    /// verifies the enclave's attestation document, which carries its live
    /// PCRs, against the AWS Nitro Enclaves root. Written only by the image
    /// builder's ServiceAccount (an admission policy refuses every other
    /// writer). Absent when no EIF is declared or it has not been measured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enclave_measurements: Option<EnclaveMeasurements>,
}

/// The build-time measurements of an enclave image file (EIF), SHA-384 in
/// lowercase hex (ADR-0187 Decision 4), with the digest-pinned reference
/// they were computed from, so a consumer can tell which EIF they belong to
/// after `spec.enclaveImage` changes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EnclaveMeasurements {
    /// The `enclaveImage` these were computed from,
    /// `<repository>@sha256:<digest>`.
    #[schemars(length(max = MAX_OCI_REFERENCE_LEN), pattern(OCI_DIGEST_REFERENCE_PATTERN))]
    pub image: String,
    /// PCR0: the enclave image file, as KMS's
    /// `kms:RecipientAttestation:ImageSha384` names it.
    #[schemars(pattern(SHA384_HEX_PATTERN))]
    pub pcr0: String,
    /// PCR1: the Linux kernel and bootstrap. Fixed by AWS's blobs, so a key
    /// policy that pins PCR1 alone breaks when AWS updates them.
    #[schemars(pattern(SHA384_HEX_PATTERN))]
    pub pcr1: String,
    /// PCR2: the application.
    #[schemars(pattern(SHA384_HEX_PATTERN))]
    pub pcr2: String,
    /// PCR8: the EIF's signing certificate, present only when the EIF is
    /// signed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(pattern(SHA384_HEX_PATTERN))]
    pub pcr8: Option<String>,
    /// SHA-256 of the EIF file itself, in lowercase hex (ADR-0197
    /// Decision 2). The image builder computes it in the same pass as the
    /// PCRs; a machine's enclave request carries it as `imageSha256`, and
    /// the guest refuses to start an EIF that hashes differently.
    #[schemars(pattern(SHA256_HEX_PATTERN))]
    pub eif_sha256: String,
}

/// Whether `s` is a SHA-384 digest in lowercase hex.
fn is_sha384_hex(s: &str) -> bool {
    s.len() == SHA384_HEX_LEN
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

impl EnclaveMeasurements {
    /// Checks each PCR is a SHA-384 digest in lowercase hex, `eifSha256` a
    /// SHA-256 one, and `image` is pinned by digest, the shapes the schema
    /// states, so the image builder
    /// never writes a status the API server would refuse.
    ///
    /// # Errors
    /// A human-readable reason naming the first field that is malformed.
    pub fn validate(&self) -> Result<(), String> {
        if self.image.len() > MAX_OCI_REFERENCE_LEN || !is_oci_digest_reference(&self.image) {
            return Err(format!(
                "image {:?} must be pinned by digest: <repository>@sha256:<64 lowercase hex>",
                self.image
            ));
        }
        let pcrs = [
            ("pcr0", Some(&self.pcr0)),
            ("pcr1", Some(&self.pcr1)),
            ("pcr2", Some(&self.pcr2)),
            ("pcr8", self.pcr8.as_ref()),
        ];
        if let Some((name, _)) = pcrs
            .iter()
            .find(|(_, value)| value.is_some_and(|v| !is_sha384_hex(v)))
        {
            return Err(format!(
                "{name} must be a SHA-384 digest: {SHA384_HEX_LEN} lowercase hex digits"
            ));
        }
        if !is_sha256_hex(&self.eif_sha256) {
            return Err(format!(
                "eifSha256 must be a SHA-256 digest: {SHA256_HEX_LEN} lowercase hex digits"
            ));
        }
        Ok(())
    }
}

/// How banlieue knows an image seals itself on first boot (ADR-0088).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum FirstBootSealingProvenance {
    /// banlieue wrote the policy into the image it built.
    Built,
    /// The image was not built by banlieue; the operator asserts it carries
    /// the policy, and the guest's sealing report is what checks the claim.
    Asserted,
}

/// Progress of the shared image build driven by `banlieue-imagebuilder` from a
/// `Url`-kind [`ImageSource`], via a kairos-operator `OSArtifact`
/// (`build.kairos.io/v1alpha2`). One build artifact per `VMImage`, regardless
/// of how many provider-class sources reference it — the OCI pull and build are
/// identical no matter which backend eventually imports the result. The
/// artifact is typed by [`BuildArtifactKind`]: a raw cloud image (libvirt) or a
/// bootable ISO (vSphere). See ADR-0010 and ADR-0020.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct BuildArtifactStatus {
    /// What kind of artifact was built, aligned with kairos-operator's own
    /// `OSArtifactKind`. Determines the `file` extension and which provider
    /// class consumes it.
    pub kind: BuildArtifactKind,

    /// Current build phase.
    pub phase: BuildArtifactPhase,

    /// Name of the `OSArtifact` CR `banlieue-imagebuilder` created for this
    /// `VMImage` (same namespace as the artifacts PVC below).
    pub os_artifact_ref: String,

    /// `metadata.uid` of the `OSArtifact` named by `os_artifact_ref`, once
    /// observed. Each provider's per-zone import Job sets this as its own
    /// `ownerReference` so a rebuilt (deleted-and-recreated) `OSArtifact`
    /// garbage-collects the stale Job — and the artifacts PVC mount it
    /// holds — instead of the Job outliving it for up to its
    /// `ttlSecondsAfterFinished` (ADR-0027). Absent until the `OSArtifact`
    /// has actually been observed once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os_artifact_uid: Option<String>,

    /// Reference to the PVC kairos-operator created holding the built artifact,
    /// once known. Populated no earlier than phase `Building`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pvc_ref: Option<LocalObjectReference>,

    /// File name of the artifact within the artifacts PVC (kairos-operator
    /// convention: `<osArtifactRef>.raw` for `cloudImage`, `<osArtifactRef>.iso`
    /// for `iso`). Populated at phase `Ready`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,

    /// Short reason, mirroring the stable-string convention used elsewhere
    /// in this status (e.g. `ImagePerProviderStatus.reason`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,

    /// Long human-readable detail, e.g. the `OSArtifact.status.message` on
    /// failure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,

    /// `sha256:<hex>` of the built artifact file, measured by
    /// `banlieue-imagebuilder` from the file on the artifacts PVC once the
    /// build finished (ADR-0010, amendment 2026-11-26); for a pre-laid build,
    /// of the pre-laid file (ADR-0113). Set only at phase `Ready`: while it
    /// is being measured the phase is `Building` with reason `DigestPending`.
    /// When the `Url` source declares a checksum, the build is verified
    /// against it first and fails closed on mismatch. Consumers that stream
    /// the artifact to a backend MUST verify it against this value and fail
    /// closed on mismatch (security review 2026-07-31, SEC-004); a cloud
    /// publisher names the published version by it (ADR-0162 Decision 6).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checksum: Option<String>,

    /// The same artifact, pushed to an OCI registry for providers that run
    /// outside the cluster and cannot mount the artifacts PVC (ADR-0064).
    /// Set only when a `cloud-hypervisor` `Url` source exists; `None`
    /// otherwise, so installs without a host-resident provider need no
    /// registry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oci_artifact: Option<OciArtifactStatus>,

    /// A gzipped copy of the same artifact in the cluster's artifact store,
    /// served read-only to providers that run outside the cluster and fetch
    /// it by port-forward (ADR-0190). Written only by `banlieue-imagebuilder`.
    /// When present and `Ready`, a host-resident provider uses it and ignores
    /// `ociArtifact`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub served: Option<ServedArtifactStatus>,

    /// Whether this build carries the banlieue-generated first-boot sealing
    /// layer (ADR-0088): set when `spec.firstBootSealing` was honoured by the
    /// merged cloud-config this artifact was built from. Omitted when false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub first_boot_sealing_layer: bool,

    /// The disk size, in GiB, the artifact was pre-laid for (ADR-0113), when
    /// `spec.prelay` was honoured: `file` is then the pre-laid image and
    /// `checksum` its digest, computed by the builder. Omitted otherwise.
    #[serde(
        default,
        rename = "prelaidDiskSizeGiB",
        skip_serializing_if = "Option::is_none"
    )]
    pub prelaid_disk_size_gi_b: Option<u32>,
}

/// Progress of pushing the build artifact to an OCI registry (ADR-0064
/// Decision 2). Written by `banlieue-imagebuilder` alongside the rest of
/// [`BuildArtifactStatus`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct OciArtifactStatus {
    /// Current push phase.
    pub phase: OciArtifactPhase,

    /// Digest-pinned reference, `registry/repository@sha256:<hex>`, once the
    /// push succeeded. Consumers pull **by this digest** and nothing else:
    /// integrity comes from content addressing, so a tag moved after the
    /// push cannot change what a host boots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,

    /// Human-readable detail, e.g. why the push failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// Phase of an [`OciArtifactStatus`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum OciArtifactPhase {
    /// The push Job exists and has not finished.
    Pushing,
    /// Pushed; `reference` is set.
    Ready,
    /// The push failed, or no registry is configured.
    Failed,
}

/// Progress of publishing the build artifact to the cluster's artifact store
/// (ADR-0190 Decision 3). Written by `banlieue-imagebuilder` alongside the
/// rest of [`BuildArtifactStatus`]. The hashes are bare lowercase hex; the
/// host checks `compressedSha256` over what it receives and `rawSha256` over
/// what it unpacks, and trusts neither the channel nor the file name.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ServedArtifactStatus {
    /// Current publish phase.
    pub phase: ServedArtifactPhase,

    /// File name in the store, `<vmimage-name>-<rawSha256>.raw.gz`, once
    /// published. A plain name, never a path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,

    /// SHA-256 of the raw disk, hex, once published.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_sha256: Option<String>,

    /// Size of the raw disk in bytes, once published.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_size: Option<u64>,

    /// SHA-256 of the gzipped file as stored, hex, once published.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compressed_sha256: Option<String>,

    /// Size of the gzipped file in bytes, once published.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compressed_size: Option<u64>,

    /// Human-readable detail, e.g. why the publish failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// Phase of a [`ServedArtifactStatus`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum ServedArtifactPhase {
    /// The publish Job exists and has not finished.
    Publishing,
    /// Published; every other field is set.
    Ready,
    /// The publish failed, or the store is full or missing.
    Failed,
}

/// Kind of build artifact produced for a `VMImage`, aligned 1:1 with
/// kairos-operator's `OSArtifactKind` string values so the vocabulary is not
/// banlieue-invented. `cloudImage` is a raw cloud disk (consumed by libvirt);
/// `iso` is a bootable install ISO from `auroraboot build-iso` (consumed by
/// vSphere). See ADR-0020.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum BuildArtifactKind {
    CloudImage,
    Iso,
}

/// Build phase of a [`BuildArtifactStatus`].
///
/// Deliberately a 4-state subset of kairos-operator's own
/// `OSArtifact.status.phase` (`Pending | Building | Exporting | Ready |
/// Error`): `banlieue-imagebuilder` maps `Exporting -> Building` and
/// `Error -> Failed` before writing this field, so consumers never need to
/// know about kairos-operator's own phase model.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum BuildArtifactPhase {
    Pending,
    Building,
    Ready,
    Failed,
}

/// Readiness of a VMImage on one specific Provider.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ImagePerProviderStatus {
    /// Name of the Provider.
    pub provider_name: String,
    /// Namespace of the Provider.
    pub provider_namespace: String,
    /// True when the image can be used to clone/create a VM on this provider.
    pub ready: bool,
    /// Resolved concrete reference on the backend, for backends with one
    /// reference per provider. Proxmox: VMID. Libvirt: path. Azure: the
    /// Compute Gallery image version resource ID. Unset for
    /// vSphere, whose per-zone references are in [`Self::zones`] (ADR-0104).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_ref: Option<String>,
    /// Short reason if not ready. Stable values from
    /// `condition_reasons::IMAGE_*`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Long human-readable detail.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Per-zone (per-`Provider.status.failureDomains[]`) readiness. Populated
    /// by the vSphere provider for both `Url` sources (import progress) and
    /// `Template` sources (whether the adopted template exists in each zone's
    /// folder, ADR-0104). For `Url`, `ready` means every zone is ready; for
    /// `Template` it means at least one zone is, and the scheduler places
    /// VMs only in ready zones. Empty for backends without zones (libvirt,
    /// Proxmox).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub zones: Vec<ZoneImageStatus>,
    /// Cloud `Provider`s only (ADR-0162 Decision 4): the digest
    /// (`sha256:<hex>`) of the build the published image in `resolvedRef`
    /// was made from. Unset for a `Template` source, which banlieue did not
    /// publish.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_digest: Option<String>,
    /// Cloud `Provider`s only (ADR-0162 Decision 4, ADR-0160 Decision 4): the
    /// smallest OS disk, in GiB, a VM booting the published image may have.
    /// Unset until the publish reports it.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "minOsDiskSizeGiB"
    )]
    pub min_os_disk_size_gib: Option<u32>,
    /// Cloud `Provider`s only (ADR-0162 Decision 8): images this `VMImage`
    /// published into this `Provider` for an earlier digest, still waiting to
    /// be deleted because a machine references them or the delete has not
    /// finished. Emptied as each is deleted; recorded here because the
    /// provider can read a published image only by its name.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub superseded_refs: Vec<String>,
    /// `ec2` `Provider`s only: what EC2's `DescribeImages` reports of the AMI
    /// in `resolvedRef`, read by the provider so the controller and the
    /// scheduler can decide without calling EC2 (roadmap 24 phase E). Unset
    /// on every other backend, and until the provider has read the AMI.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ec2: Option<Ec2ImageAttributes>,
    /// `lambda-microvms` `Provider`s only: the MicroVM image published (or,
    /// for a `Template` source, named) for each size this `Provider` maps,
    /// one entry per size (ADR-0169 Decision 5). Unset on every other
    /// backend, and until the first image exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lambda_microvms: Option<LambdaMicrovmImages>,
}

/// Finalizer the `lambda-microvms` provider holds on a `VMImage` it published
/// MicroVM images for, released once they are deleted (ADR-0169 Decision 5).
pub const LAMBDA_MICROVMS_VM_IMAGE_FINALIZER: &str = "banlieue.io/vmimage-lambda-microvms";

/// Condition types a provider sets on a `VMImage` about its base image
/// (ADR-0169 Decision 5).
pub mod vmimage_condition_types {
    /// The pinned base image version is `DEPRECATED`: rebuild on a newer one
    /// before it expires. Launches still work.
    pub const BASE_IMAGE_DEPRECATED: &str = "BaseImageDeprecated";
    /// The pinned base image version is `RECALLED` or gone: the row stops
    /// being ready.
    pub const BASE_IMAGE_UNAVAILABLE: &str = "BaseImageUnavailable";
}

/// The MicroVM images of one `VMImage` on one `lambda-microvms` `Provider`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct LambdaMicrovmImages {
    /// One entry per size, keyed by `size`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend(
        "x-kubernetes-list-type" = "map",
        "x-kubernetes-list-map-keys" = ["size"],
    ))]
    pub images: Vec<LambdaMicrovmImage>,
}

impl LambdaMicrovmImages {
    /// The entry for `size`, if one was recorded.
    #[must_use]
    pub fn image_for(&self, size: u32) -> Option<&LambdaMicrovmImage> {
        self.images.iter().find(|i| i.size == size)
    }
}

/// One MicroVM image of one size.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct LambdaMicrovmImage {
    /// The size, baseline memory in MiB, the image was built for.
    pub size: u32,
    /// The image's ARN, unqualified.
    #[schemars(pattern(aws::MICROVM_IMAGE_ARN_PATTERN))]
    pub image_arn: String,
    /// The image version machines launch: a rebuilt context is a new
    /// version of the same image.
    pub version: String,
    /// `sha256:<hex>` of the build context this version was built from.
    /// Unset for a `Template` source, which banlieue did not build.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_digest: Option<String>,
    /// The base image version this version was built on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_version: Option<String>,
}

/// Longest root device name recorded (`/dev/` and a short device name).
pub const MAX_EC2_ROOT_DEVICE_NAME_LEN: u32 = 64;
/// Longest `bootMode` or `tpmSupport` value recorded.
pub const MAX_EC2_IMAGE_ATTRIBUTE_LEN: u32 = 32;
/// `tpmSupport` of an AMI registered for NitroTPM 2.0 (ADR-0167 Decision 5).
pub const EC2_TPM_SUPPORT_V2: &str = "v2.0";
/// `bootMode` NitroTPM requires (ADR-0167 finding 5).
pub const EC2_BOOT_MODE_UEFI: &str = "uefi";

/// An AMI's architecture. Wider than [`Architecture`], because a macOS AMI
/// is its own kind: it never boots on a Linux `arm64` instance type, nor the
/// other way round (ADR-0196 Decision 1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum Ec2ImageArchitecture {
    /// EC2's `x86_64`.
    #[serde(rename = "amd64")]
    Amd64,
    /// EC2's `arm64`.
    #[serde(rename = "arm64")]
    Arm64,
    /// EC2's `arm64_mac`: macOS on Apple silicon.
    #[serde(rename = "arm64_mac")]
    Arm64Mac,
}

impl Ec2ImageArchitecture {
    /// Whether this is a macOS AMI's architecture.
    #[must_use]
    pub fn is_mac(self) -> bool {
        self == Self::Arm64Mac
    }

    /// The guest CPU architecture.
    #[must_use]
    pub fn cpu(self) -> Architecture {
        match self {
            Self::Amd64 => Architecture::Amd64,
            Self::Arm64 | Self::Arm64Mac => Architecture::Arm64,
        }
    }
}

/// An AMI's attributes, as `DescribeImages` reported them to an `ec2`
/// provider (ADR-0167 Decision 5, ADR-0174). The owner account is not
/// recorded.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Ec2ImageAttributes {
    /// The AMI's architecture: EC2's `x86_64` is `amd64`, `arm64` is
    /// `arm64`, and `arm64_mac` (macOS on Apple silicon) is `arm64_mac`. An
    /// AMI of any other architecture is not made ready.
    pub architecture: Ec2ImageArchitecture,
    /// The AMI's root device name (`/dev/xvda`, `/dev/sda1`): the device the
    /// `EC2Machine`'s root volume mapping must name, or EC2 adds the volume
    /// beside the AMI's own instead of resizing it.
    #[schemars(length(min = 1, max = MAX_EC2_ROOT_DEVICE_NAME_LEN), pattern(r"^/dev/[a-z0-9]+$"))]
    pub root_device_name: String,
    /// `bootMode` (`uefi`, `legacy-bios`, `uefi-preferred`); unset when the
    /// AMI leaves it to the instance type.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(max = MAX_EC2_IMAGE_ATTRIBUTE_LEN))]
    pub boot_mode: Option<String>,
    /// `tpmSupport`: `v2.0` for an AMI registered for NitroTPM.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(max = MAX_EC2_IMAGE_ATTRIBUTE_LEN))]
    pub tpm_support: Option<String>,
    /// `enaSupport`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub ena_support: bool,
}

impl Ec2ImageAttributes {
    /// Whether the AMI can boot with NitroTPM: registered with
    /// `TpmSupport=v2.0` and `BootMode=uefi` (ADR-0167 Decision 5).
    #[must_use]
    pub fn supports_nitro_tpm(&self) -> bool {
        self.tpm_support.as_deref() == Some(EC2_TPM_SUPPORT_V2)
            && self.boot_mode.as_deref() == Some(EC2_BOOT_MODE_UEFI)
    }
}

/// Readiness of a `VMImage` in one failure domain (zone) of a Provider. For
/// `Url`-kind sources, built by `banlieue-imagebuilder` and imported per zone
/// by the owning provider's controller (e.g. `banlieue-provider-vsphere`, one
/// zone == one vSphere compute cluster / datastore / network in the current
/// environment), it is import progress (ADR-0010). For vSphere `Template`
/// sources it is whether the adopted template exists in this zone's folder
/// (ADR-0104).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ZoneImageStatus {
    /// Name of the failure domain, matching `Provider.status.failureDomains[].name`.
    pub name: String,
    /// True once the template is usable in this zone (import finished for
    /// `Url`; template found in the zone's folder for `Template`).
    pub ready: bool,
    /// The template's bare display name within this zone once ready — the
    /// value a provider passes to a name-based template lookup. NOT a
    /// decorated string (no `[dc]`/folder prefix): the folder lives in
    /// [`Self::template_folder`], kept separate so a lookup can be built
    /// from structured fields instead of parsing this one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_ref: Option<String>,
    /// The vCenter folder path (relative to the datacenter's VM folder,
    /// e.g. `templates/cluster-01`) the template in [`Self::resolved_ref`]
    /// lives in: `<spec.template.rootFolder>/<zone>` for both `Url` imports
    /// (ADR-0020 Decision #5) and `Template` sources (ADR-0104). Unset while
    /// the zone is not ready.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template_folder: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[cfg(test)]
#[path = "vmimage_tests.rs"]
mod vmimage_tests;
