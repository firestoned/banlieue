// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! `VMImage` reconciler — drives the shared, provider-agnostic image build for
//! `Url`-kind sources via kairos-operator's `OSArtifact` CRD.
//!
//! For every `VMImage` with at least one `spec.sources[]` entry where
//! `kind == Url`, server-side-apply an `OSArtifact` (`build.kairos.io/v1alpha2`
//! — a CRD banlieue does not own, so it is modeled as a [`DynamicObject`]
//! rather than a typed `#[derive(CustomResource)]`; banlieue must never
//! generate or install kairos-operator's own CRD), watch its
//! `status.phase`, and mirror progress into `VMImage.status.buildArtifact`.
//! The requested artifact is typed by the `Url` source's provider class:
//! `iso` for vSphere (`auroraboot build-iso`, with a baked cloud-config from
//! `spec.cloudConfigs` — merged per ADR-0037) or `cloudImage` (raw) for libvirt. `VMImage.status
//! .perProvider[]` is never touched here — that stays each provider's own
//! field, written by its own field manager. See ADR-0010 and ADR-0020.
//!
//! The pure helpers ([`find_url_source`], [`artifact_kind_for_class`],
//! [`desired_os_artifact`], [`map_kairos_phase`],
//! [`compute_build_artifact_status`]) take plain values so they're testable
//! without a live `kube::Api`.

use std::sync::Arc;

use banlieue_api::banlieue::{
    Architecture, BuildArtifactKind, BuildArtifactPhase, BuildArtifactStatus, EnclaveMeasurements,
    ImageSource, ImageSourceKind, InstallMode, IsoOverlaySource, OciArtifactPhase,
    OciArtifactStatus, PrelaySpec, ServedArtifactPhase, ServedArtifactStatus, TrustedBootSource,
    VMImage, VMImageStatus,
};
use banlieue_api::common::{
    CloudConfigSource, DEFAULT_CLOUD_CONFIG_KEY, FirstBootSealing, KeySelector,
    LocalObjectReference,
};
use banlieue_provider_sdk::reconciler::{requeue_default, requeue_long, requeue_on_error};
use banlieue_provider_sdk::scheduling::BuildScheduling;
use banlieue_provider_sdk::ssa::{FIELD_MANAGER_IMAGEBUILDER, apply_status};
use k8s_openapi::api::batch::v1::Job;
use k8s_openapi::api::core::v1::{Node, PersistentVolume, PersistentVolumeClaim, Pod, Secret};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{OwnerReference, Time};
use kube::api::{
    Api, ApiResource, DeleteParams, DynamicObject, GroupVersionKind, ListParams, Patch, PatchParams,
};
use kube::runtime::controller::Action;
use kube::{Resource, ResourceExt};
use serde_json::{Value, json};
use tracing::{info, warn};

use crate::azure_guest::{PROVIDER_CLASS_AZURE, azure_guest_layer, has_azure_source};
use crate::cloud_config_merge::merge_cloud_configs;
use crate::ec2_guest::{PROVIDER_CLASS_EC2, ec2_guest_layer, has_ec2_source};
use crate::enclave_image::{
    enclave_image_refused_status, enclave_image_to_build, measure_enclave_image,
    recorded_measurements,
};

use crate::context::Context;
use crate::error::{Error, Result};
use crate::first_boot_sealing::{SealingLayerError, sealing_layer};
use crate::importer_image::ImporterImage;
use crate::reconciler::{digest, prelay, publish, push};

/// `OSArtifact`'s API group (kairos-operator, not banlieue's own).
pub const OSARTIFACT_GROUP: &str = "build.kairos.io";
/// `OSArtifact`'s API version.
pub const OSARTIFACT_VERSION: &str = "v1alpha2";
/// `OSArtifact`'s kind.
pub const OSARTIFACT_KIND: &str = "OSArtifact";
/// `OSArtifact`'s plural, given explicitly (not guessed) — ADD non-negotiable
/// #4, explicit over implicit.
pub const OSARTIFACT_PLURAL: &str = "osartifacts";

const OSARTIFACT_NAME_SUFFIX: &str = "-build";

/// Suffix for the merged cloud-config Secret created by this reconciler
/// when `VMImage.spec.cloudConfigs` has entries (ADR-0037).
const MERGED_CLOUD_CONFIG_SUFFIX: &str = "-cloud-config-merged";

/// Fixed name for the ISO-overlay `spec.volumes[]` entry `overlayISOVolume`
/// points at (ADR-0022). Always an `emptyDir`, populated by
/// [`ISO_OVERLAY_IMPORTER_NAME`] from the raw Secret volume — never the
/// Secret volume directly. `auroraboot build-iso --overlay-iso` corrupts the
/// ISO's real `/boot` when the overlay dir contains kubelet's Secret-mount
/// symlink structure (kairos-io/kairos#4324); materializing into a plain
/// `emptyDir` first works around it.
const ISO_OVERLAY_VOLUME_NAME: &str = "iso-overlay";

/// Fixed name for the raw Secret-backed `spec.volumes[]` entry. Mounted
/// read-only by [`ISO_OVERLAY_IMPORTER_NAME`] only — never by the build
/// container itself.
const ISO_OVERLAY_SOURCE_VOLUME_NAME: &str = "iso-overlay-source";

/// `spec.importers[]` container name that dereferences
/// [`ISO_OVERLAY_SOURCE_VOLUME_NAME`]'s kubelet symlinks into plain files on
/// [`ISO_OVERLAY_VOLUME_NAME`] before the build phase runs
/// `auroraboot build-iso --overlay-iso` (ADR-0022, kairos-io/kairos#4324).
const ISO_OVERLAY_IMPORTER_NAME: &str = "iso-overlay-materialize";
/// Default image providing `sh`, `find`, and `cp -L`/`-t` for the importer,
/// used when [`crate::ImporterImage`] is not overridden. `pub(crate)` so
/// `app.rs` can use it as the CLI flag's default value (ADR-0022 Decision
/// #4 — configurable so a cluster that cannot reach the public registry can
/// point this at an internal mirror).
pub(crate) const ISO_OVERLAY_IMPORTER_IMAGE: &str = "busybox:1.36";
const ISO_OVERLAY_SOURCE_MOUNT_PATH: &str = "/overlay-src";
const ISO_OVERLAY_DEST_MOUNT_PATH: &str = "/overlay-dst";

/// Fixed name for the `spec.volumes[]` entry `artifacts.uki.keysVolume`
/// points at (ADR-0051). A direct Secret volume, unlike
/// [`ISO_OVERLAY_VOLUME_NAME`]: `auroraboot build-uki` reads the six named
/// key files individually rather than merging a directory tree onto an
/// already-populated ISO root, so kubelet's Secret-mount symlink layout
/// (kairos-io/kairos#4324) has no directory to collide with here.
const TRUSTED_BOOT_KEYS_VOLUME_NAME: &str = "trusted-boot-keys";

/// Fixed name for the Secret-backed `spec.volumes[]` entry holding a
/// `trustedBoot` build's cloud-config, before it's materialized into the
/// shared [`ISO_OVERLAY_VOLUME_NAME`] emptyDir (ADR-0051 Decision #4).
const TRUSTED_BOOT_CLOUD_CONFIG_SOURCE_VOLUME_NAME: &str = "trusted-boot-cloud-config-source";

/// `spec.importers[]` container name that dereferences
/// [`TRUSTED_BOOT_CLOUD_CONFIG_SOURCE_VOLUME_NAME`]'s kubelet symlinks into
/// [`ISO_OVERLAY_VOLUME_NAME`] as [`ISO_ROOT_CLOUD_CONFIG_FILENAME`] (ADR-0051
/// Decision #4).
const TRUSTED_BOOT_CLOUD_CONFIG_IMPORTER_NAME: &str = "trusted-boot-cloud-config-materialize";

/// Filename `auroraboot build-iso --cloud-config` itself writes onto the ISO
/// root internally (confirmed against AuroraBoot's source:
/// `deployer.cloudConfigPath()`, `<dest>/config.yaml`, copied into the ISO's
/// root overlay). Reused here so a `trustedBoot` build's cloud-config,
/// injected via `overlayISOVolume` instead (`--cloud-config` doesn't exist
/// on `build-uki`), lands exactly where kairos-agent's installer already
/// looks for it — ADR-0051 Decision #4.
const ISO_ROOT_CLOUD_CONFIG_FILENAME: &str = "config.yaml";

/// The six file names `auroraboot build-uki` requires in a `trustedBoot`
/// Secret (ADR-0051 Decision #3 — preflight validation), in a fixed order
/// so error messages are deterministic.
const REQUIRED_TRUSTED_BOOT_KEYS: [&str; 6] = [
    "PK.auth",
    "KEK.auth",
    "db.auth",
    "db.key",
    "db.pem",
    "tpm2-pcr-private.pem",
];

/// Reason string for `BuildArtifactStatus.reason` when a `trustedBoot`
/// Secret is missing one or more required keys (ADR-0051 Decision #3).
const REASON_TRUSTED_BOOT_KEYS_MISSING: &str = "TrustedBootKeysMissing";

/// Names from [`REQUIRED_TRUSTED_BOOT_KEYS`] absent from `present`, in fixed
/// declaration order — deterministic regardless of `present`'s iteration
/// order. Only ever checks key *names*: this and its caller never inspect a
/// Secret's `data` values (ADR-0051's "never touches Secret content"
/// posture extends to this preflight check).
pub fn missing_trusted_boot_keys(
    present: &std::collections::BTreeSet<String>,
) -> Vec<&'static str> {
    REQUIRED_TRUSTED_BOOT_KEYS
        .into_iter()
        .filter(|k| !present.contains(*k))
        .collect()
}

/// Shell script for a Secret-materializing importer: copies only the
/// caller-declared top-level entries (skipping kubelet's `..data` /
/// `..<timestamp>` bookkeeping, excluded via `-not -name '.*'`) from
/// `src_mount` to `dst_mount`, dereferencing symlinks (`-L`) so the
/// destination holds plain files/directories. Shared by
/// [`ISO_OVERLAY_IMPORTER_NAME`] (ADR-0022) and
/// [`TRUSTED_BOOT_CLOUD_CONFIG_IMPORTER_NAME`] (ADR-0051 Decision #4) — both
/// work around the same kubelet Secret-mount symlink layout
/// (kairos-io/kairos#4324), just onto different destinations.
fn materialize_script(src_mount: &str, dst_mount: &str) -> String {
    format!(
        "find {src_mount} -mindepth 1 -maxdepth 1 -not -name '.*' -exec cp -rL -t {dst_mount}/ {{}} +"
    )
}

/// Stable `reason` strings for `BuildArtifactStatus.reason`.
pub mod reasons {
    pub const PENDING: &str = "Pending";
    pub const BUILDING: &str = "Building";
    pub const READY: &str = "Reconciled";
    pub const FAILED: &str = "BuildFailed";
}

/// Provider class whose `Url` sources need a bootable ISO (built via
/// `auroraboot build-iso`) rather than a raw cloud image. Every other class
/// (libvirt) consumes the raw `cloudImage`. See ADR-0020.
pub const PROVIDER_CLASS_VSPHERE: &str = "vsphere";

/// Choose the [`BuildArtifactKind`] for a `Url` source based on its provider
/// class: `vsphere` needs an `iso`, everything else a raw `cloudImage`.
pub fn artifact_kind_for_class(provider_class: &str) -> BuildArtifactKind {
    if provider_class == PROVIDER_CLASS_VSPHERE {
        BuildArtifactKind::Iso
    } else {
        BuildArtifactKind::CloudImage
    }
}

/// KVM provider classes whose `Deferred` install boots the installer ISO
/// onto an empty OS disk: libvirt attaches it as a CD-ROM (ADR-0040), Cloud
/// Hypervisor as a read-only disk (ADR-0065 Decision 3).
const DEFERRED_ISO_CLASSES: [&str; 2] = ["libvirt", "cloud-hypervisor"];

/// [`artifact_kind_for_class`], refined by install mode: a `Deferred`
/// install on a KVM class needs the installer `iso`, not a raw disk.
#[must_use]
pub fn artifact_kind_for(provider_class: &str, install_mode: &InstallMode) -> BuildArtifactKind {
    if DEFERRED_ISO_CLASSES.contains(&provider_class) && *install_mode == InstallMode::Deferred {
        return BuildArtifactKind::Iso;
    }
    artifact_kind_for_class(provider_class)
}

/// The `spec.artifacts` boolean key kairos-operator uses to request this kind:
/// `iso` -> `iso`, `cloudImage` -> `cloudImage`.
fn artifacts_flag(kind: &BuildArtifactKind) -> &'static str {
    match kind {
        BuildArtifactKind::Iso => "iso",
        BuildArtifactKind::CloudImage => "cloudImage",
    }
}

/// The artifact file extension kairos-operator writes for this kind, without
/// the leading dot: `iso` -> `iso`, `cloudImage` -> `raw`.
fn artifact_extension(kind: &BuildArtifactKind) -> &'static str {
    match kind {
        BuildArtifactKind::Iso => "iso",
        BuildArtifactKind::CloudImage => "raw",
    }
}

/// [`ApiResource`] describing kairos-operator's `OSArtifact` CRD. banlieue
/// never generates or installs this CRD — the platform operator installs
/// kairos-operator independently (`kubectl apply -k`, per its own docs). See
/// ADR-0010.
pub fn os_artifact_api_resource() -> ApiResource {
    let gvk = GroupVersionKind::gvk(OSARTIFACT_GROUP, OSARTIFACT_VERSION, OSARTIFACT_KIND);
    ApiResource::from_gvk_with_plural(&gvk, OSARTIFACT_PLURAL)
}

/// Deterministic `OSArtifact` name for a `VMImage`.
pub fn os_artifact_name(vmimage_name: &str) -> String {
    format!("{vmimage_name}{OSARTIFACT_NAME_SUFFIX}")
}

/// Deterministic name for the merged cloud-config Secret (ADR-0037).
pub fn merged_cloud_config_secret_name(vmimage_name: &str) -> String {
    format!("{vmimage_name}{MERGED_CLOUD_CONFIG_SUFFIX}")
}

/// Find the first `Url`-kind source with `importFrom` set — the one and only
/// source `banlieue-imagebuilder` acts on. `Template` / `BackingFile`
/// sources, and any `Url` source missing `importFrom`, are ignored (nothing
/// to build).
pub fn find_url_source(sources: &[ImageSource]) -> Option<&ImageSource> {
    sources
        .iter()
        .find(|s| s.kind == ImageSourceKind::Url && s.import_from.is_some())
}

pub(crate) fn arch_str(architecture: &Architecture) -> &'static str {
    match architecture {
        Architecture::Amd64 => "amd64",
        Architecture::Arm64 => "arm64",
    }
}

/// Identity of the `VMImage` owning an `OSArtifact`, for the owner reference
/// that binds the artifact's lifecycle to the image (SEC-005).
#[derive(Debug, Clone, Copy)]
pub struct OwnerRef<'a> {
    /// `metadata.name` of the owning `VMImage`.
    pub name: &'a str,
    /// `metadata.uid` of the owning `VMImage`.
    pub uid: &'a str,
}

/// Build the desired `OSArtifact` SSA-apply body for a `Url` source.
///
/// Requests exactly one artifact — `iso` (vSphere) or `cloudImage` (libvirt),
/// per `kind` — since only that one is consumed downstream by the owning
/// provider's per-zone import. When `cloud_config` is set, its `secretRef` is
/// passed through as `spec.artifacts.cloudConfigRef` so kairos'
/// `auroraboot build-iso --cloud-config` bakes a default cloud-config into the
/// artifact (ADR-0020). The referenced Secret must live in `namespace` (the
/// imagebuild namespace), where the build pod mounts it.
///
/// The owner reference is what makes garbage collection work: a `VMImage` is
/// cluster-scoped and an `OSArtifact` namespaced, and a namespaced dependent
/// with a cluster-scoped owner is valid — deleting the image reaps the build.
/// `blockOwnerDeletion` stays off: setting it requires `update` on the owner's
/// `finalizers` subresource, RBAC this controller does not otherwise need.
///
/// When `iso_overlay` is set (with at least one file), a Secret-backed
/// `spec.volumes[]` entry and an `emptyDir` are added, an `importers[]` init
/// container (running `importer_image.reference`) dereferences the Secret's
/// kubelet symlinks into the `emptyDir`, and `spec.artifacts.overlayISOVolume`
/// points at the `emptyDir` — kairos-operator's own
/// `auroraboot build-iso --overlay-iso` mechanism (ADR-0022). The
/// dereferencing step works around a bug where `auroraboot`'s overlay-copy
/// corrupts the ISO's real `/boot` when handed a raw Secret/ConfigMap mount
/// (kairos-io/kairos#4324). Only the Secret's name and the caller-declared
/// key list are ever referenced here; its content is never read.
///
/// `importer_image.pull_secrets`, when non-empty, is set as the `OSArtifact`'s
/// pod-wide `spec.imagePullSecrets` regardless of whether `iso_overlay` is
/// set — Kubernetes pull secrets are always pod-scoped, so the same list
/// covers the main build container's image when it too comes from a private
/// or mirrored registry (ADR-0022 Decision #4).
// Eleven parameters: each is a distinct, unrelated input to the manifest
// (identity, source, arch, artifact kind, cloud-config, owner, scheduling,
// iso-overlay, importer image, trusted-boot). Bundling them into a struct
// would only move the same fields behind one more layer without improving
// call-site clarity.
#[allow(clippy::too_many_arguments)]
pub fn desired_os_artifact(
    name: &str,
    namespace: &str,
    source: &ImageSource,
    architecture: &Architecture,
    kind: &BuildArtifactKind,
    cloud_config: Option<&CloudConfigSource>,
    owner: Option<OwnerRef<'_>>,
    scheduling: &BuildScheduling,
    iso_overlay: Option<&IsoOverlaySource>,
    importer_image: &ImporterImage,
    trusted_boot: Option<&TrustedBootSource>,
) -> Value {
    let owner_references = owner.map(|o| {
        json!([{
            "apiVersion": VMImage::api_version(&()).to_string(),
            "kind": VMImage::kind(&()).to_string(),
            "name": o.name,
            "uid": o.uid,
            "controller": true,
            "blockOwnerDeletion": false,
        }])
    });
    // Build the spec incrementally so optional scheduling fields are *omitted*
    // when unconfigured, not emitted as `null`. The OSArtifact CRD types
    // `nodeSelector` as an object and `tolerations` as an array and rejects a
    // literal `null` with a 422 ("must be of type object/array"), so a `json!`
    // that leaves the key present with a null value never applies. Absent →
    // kairos' default scheduling (ADR-0016 follow-up); present only when set.
    let mut spec = serde_json::Map::new();
    spec.insert("image".to_string(), json!({ "ref": source.import_from }));
    let mut artifacts = serde_json::Map::new();
    artifacts.insert("arch".to_string(), json!(arch_str(architecture)));
    // `spec.volumes[]`/`spec.importers[]` accumulate across the independent
    // iso_overlay and trusted_boot mechanisms below — each only appends its
    // own entries, never overwrites, so any combination can be set on the
    // same build. Both mechanisms may target the *same* shared
    // `ISO_OVERLAY_VOLUME_NAME` emptyDir (there is only ever one
    // `overlayISOVolume`), so that emptyDir is added at most once, after
    // both have had a chance to request it.
    let mut volumes: Vec<Value> = Vec::new();
    let mut importers: Vec<Value> = Vec::new();
    let mut iso_overlay_emptydir_needed = false;

    // ISO overlay files (ADR-0022): only added when at least one file is
    // declared — an IsoOverlaySource with an empty `files` would otherwise
    // wire an `overlayISOVolume` up to a Secret volume with no `items`,
    // which mounts nothing useful.
    if let Some(overlay) = iso_overlay.filter(|o| !o.files.is_empty()) {
        iso_overlay_emptydir_needed = true;
        volumes.push(json!({
            "name": ISO_OVERLAY_SOURCE_VOLUME_NAME,
            "secret": {
                "secretName": overlay.secret_ref.name,
                "items": overlay.files.iter().map(|f| json!({
                    "key": f.key,
                    "path": f.path,
                })).collect::<Vec<_>>(),
            },
        }));
        importers.push(json!({
            "name": ISO_OVERLAY_IMPORTER_NAME,
            "image": importer_image.reference,
            "command": [
                "sh",
                "-c",
                materialize_script(ISO_OVERLAY_SOURCE_MOUNT_PATH, ISO_OVERLAY_DEST_MOUNT_PATH),
            ],
            "volumeMounts": [
                {
                    "name": ISO_OVERLAY_SOURCE_VOLUME_NAME,
                    "mountPath": ISO_OVERLAY_SOURCE_MOUNT_PATH,
                    "readOnly": true,
                },
                {
                    "name": ISO_OVERLAY_VOLUME_NAME,
                    "mountPath": ISO_OVERLAY_DEST_MOUNT_PATH,
                },
            ],
        }));
    }
    // Trusted Boot / UKI (ADR-0051): requests artifacts.uki.iso instead of
    // the plain artifacts.iso this build would otherwise request — the base
    // rootfs is a Unified Kernel Image with no discrete initrd for
    // `auroraboot build-iso` to find. The Secret is referenced directly as
    // `keysVolume`, unlike isoOverlay's emptyDir indirection: build-uki reads
    // individual named key files rather than merging a directory tree onto
    // an already-populated ISO root, so there is no kubelet-symlink/existing
    // directory collision (kairos-io/kairos#4324) to work around here.
    if let Some(tb) = trusted_boot {
        artifacts.insert(
            "uki".to_string(),
            json!({
                "iso": true,
                "keysVolume": TRUSTED_BOOT_KEYS_VOLUME_NAME,
            }),
        );
        volumes.push(json!({
            "name": TRUSTED_BOOT_KEYS_VOLUME_NAME,
            "secret": {
                "secretName": tb.secret_ref.name,
            },
        }));
        // ADR-0051 Decision #4: `cloudConfigRef` is never set alongside
        // `uki` — kairos-operator's `buildUKICommand` unconditionally
        // appends `--cloud-config` whenever `cloudConfigRef` is set, but
        // `auroraboot build-uki` has no such flag at all ("flag provided
        // but not defined: -cloud-config", confirmed against a live build
        // failure; filed upstream, see ~/dev/issues). Instead the cloud
        // config is baked in via the *same* `overlayISOVolume` mechanism as
        // `isoOverlay`, placed at the ISO root as `config.yaml` — the exact
        // path `auroraboot build-iso --cloud-config` itself writes
        // internally (confirmed against AuroraBoot's source:
        // `deployer.cloudConfigPath()` -> `<dest>/config.yaml`, copied onto
        // the ISO root), which kairos-agent's installer already scans for
        // via `/run/initramfs/live` (the ISO's own live-boot mount) —
        // `--overlay-iso` is supported by both `build-iso` and `build-uki`,
        // so this reproduces `--cloud-config`'s effect for either.
        if let Some(secret_ref) = cloud_config.and_then(|cc| cc.secret_ref.as_ref()) {
            iso_overlay_emptydir_needed = true;
            volumes.push(json!({
                "name": TRUSTED_BOOT_CLOUD_CONFIG_SOURCE_VOLUME_NAME,
                "secret": {
                    "secretName": secret_ref.name,
                    "items": [{
                        "key": secret_ref.key_or(DEFAULT_CLOUD_CONFIG_KEY),
                        "path": ISO_ROOT_CLOUD_CONFIG_FILENAME,
                    }],
                },
            }));
            importers.push(json!({
                "name": TRUSTED_BOOT_CLOUD_CONFIG_IMPORTER_NAME,
                "image": importer_image.reference,
                "command": [
                    "sh",
                    "-c",
                    materialize_script(ISO_OVERLAY_SOURCE_MOUNT_PATH, ISO_OVERLAY_DEST_MOUNT_PATH),
                ],
                "volumeMounts": [
                    {
                        "name": TRUSTED_BOOT_CLOUD_CONFIG_SOURCE_VOLUME_NAME,
                        "mountPath": ISO_OVERLAY_SOURCE_MOUNT_PATH,
                        "readOnly": true,
                    },
                    {
                        "name": ISO_OVERLAY_VOLUME_NAME,
                        "mountPath": ISO_OVERLAY_DEST_MOUNT_PATH,
                    },
                ],
            }));
        }
    } else {
        // `cloudConfigRef` is the classic path — only reachable when
        // `trusted_boot` is unset (see the `uki` branch above for why).
        if let Some(secret_ref) = cloud_config.and_then(|cc| cc.secret_ref.as_ref()) {
            artifacts.insert(
                "cloudConfigRef".to_string(),
                json!({
                    "name": secret_ref.name,
                    "key": secret_ref.key_or(DEFAULT_CLOUD_CONFIG_KEY),
                }),
            );
        }
        artifacts.insert(artifacts_flag(kind).to_string(), json!(true));
    }
    // Added at most once, regardless of how many of the mechanisms above
    // requested it — `overlayISOVolume` names exactly one volume.
    if iso_overlay_emptydir_needed {
        artifacts.insert(
            "overlayISOVolume".to_string(),
            json!(ISO_OVERLAY_VOLUME_NAME),
        );
        volumes.push(json!({
            "name": ISO_OVERLAY_VOLUME_NAME,
            "emptyDir": {},
        }));
    }
    if !volumes.is_empty() {
        spec.insert("volumes".to_string(), json!(volumes));
    }
    if !importers.is_empty() {
        spec.insert("importers".to_string(), json!(importers));
    }
    spec.insert("artifacts".to_string(), Value::Object(artifacts));
    if !scheduling.node_selector.is_empty() {
        spec.insert(
            "nodeSelector".to_string(),
            serde_json::to_value(&scheduling.node_selector).unwrap_or_else(|_| json!({})),
        );
    }
    if !scheduling.tolerations.is_empty() {
        spec.insert(
            "tolerations".to_string(),
            serde_json::to_value(&scheduling.tolerations).unwrap_or_else(|_| json!([])),
        );
    }
    // Pod-wide, independent of iso_overlay: any image in this pod (importer
    // or main build container) may come from the same private/mirrored
    // registry (ADR-0022 Decision #4).
    if !importer_image.pull_secrets.is_empty() {
        spec.insert(
            "imagePullSecrets".to_string(),
            json!(
                importer_image
                    .pull_secrets
                    .iter()
                    .map(|name| json!({ "name": name }))
                    .collect::<Vec<_>>()
            ),
        );
    }

    let mut metadata = serde_json::Map::new();
    metadata.insert("name".to_string(), json!(name));
    metadata.insert("namespace".to_string(), json!(namespace));
    // Same rule for ownerReferences: omit when there is no owner rather than
    // sending metadata.ownerReferences: null.
    if let Some(refs) = owner_references {
        metadata.insert("ownerReferences".to_string(), refs);
    }

    json!({
        "apiVersion": format!("{OSARTIFACT_GROUP}/{OSARTIFACT_VERSION}"),
        "kind": OSARTIFACT_KIND,
        "metadata": Value::Object(metadata),
        "spec": Value::Object(spec),
    })
}

/// True when the live `OSArtifact` carries an owner reference to this
/// `VMImage` UID. UID, not name: a deleted-and-recreated `VMImage` reuses the
/// name but never the UID, and trusting the name is exactly the stale-`Ready`
/// hole from SEC-005.
///
/// Takes the TYPED metadata, not the DynamicObject's `data`: kube parses
/// `metadata` out of the flattened JSON, so `data["metadata"]` is always
/// null and reading it there silently reports every object as unowned.
pub fn owner_uid_matches(refs: Option<&[OwnerReference]>, uid: &str) -> bool {
    refs.is_some_and(|refs| refs.iter().any(|r| r.uid == uid))
}

/// True when the live `OSArtifact`'s spec requests exactly this build —
/// same image ref, same architecture, and same artifact kind. A changed kind
/// (e.g. the `Url` source moved from libvirt to vSphere) forces a rebuild:
/// the old `cloudImage`/`iso` output is the wrong shape for the new consumer.
pub fn spec_matches(
    data: &Value,
    import_from: &str,
    arch: &str,
    kind: &BuildArtifactKind,
    trusted_boot: Option<&TrustedBootSource>,
) -> bool {
    // Trusted Boot (ADR-0051) requests `artifacts.uki.iso`, not the plain
    // `artifacts.iso`/`artifacts.cloudImage` flag `artifacts_flag` names —
    // toggling `trustedBoot` on or off must be judged stale so the live
    // OSArtifact gets deleted and rebuilt in the new shape.
    let artifact_flag_matches = if trusted_boot.is_some() {
        data["spec"]["artifacts"]["uki"]["iso"].as_bool() == Some(true)
    } else {
        data["spec"]["artifacts"][artifacts_flag(kind)].as_bool() == Some(true)
    };
    data["spec"]["image"]["ref"].as_str() == Some(import_from)
        && data["spec"]["artifacts"]["arch"].as_str() == Some(arch)
        && artifact_flag_matches
}

/// Status message when an artifact is rebuilt because its node-local volume
/// was lost (ADR-0115).
const REBUILD_VOLUME_LOST_MESSAGE: &str =
    "replaced an OSArtifact whose volume was lost with its node; rebuild starts once it is gone";
/// The node label a node-local PV pins itself to (`local-path`, `local`).
const HOSTNAME_LABEL: &str = "kubernetes.io/hostname";
/// The only `nodeAffinity` operator that pins a volume to a named host.
const NODE_AFFINITY_IN: &str = "In";

/// The one host a PV is pinned to, from its `nodeAffinity`
/// (`kubernetes.io/hostname`, operator `In`, exactly one value).
///
/// `None` for a PV with no node affinity (network storage), a different
/// label, another operator, or more than one host: this never guesses, because
/// [`volume_lost`] would then compare the wrong node (ADR-0115 Decision 3).
pub fn pinned_hostname(pv: &PersistentVolume) -> Option<String> {
    let terms = &pv
        .spec
        .as_ref()?
        .node_affinity
        .as_ref()?
        .required
        .as_ref()?
        .node_selector_terms;
    let mut hosts = terms
        .iter()
        .flat_map(|term| term.match_expressions.iter().flatten())
        .filter(|e| e.key == HOSTNAME_LABEL && e.operator == NODE_AFFINITY_IN)
        .flat_map(|e| e.values.iter().flatten());
    let host = hosts.next()?;
    hosts.next().is_none().then(|| host.clone())
}

/// True when a node-local volume's data cannot be there any more: no node
/// carrying the PV's hostname was created at or before the PV was.
///
/// A node that is gone, or that came back as a new object with an empty disk
/// (a rebuild), both read as lost. Equal timestamps are not a replacement; only
/// a strictly newer node is. If any matching node predates the PV the volume is
/// kept (ADR-0115 Decision 1).
pub fn volume_lost(pv_created: &Time, matching_nodes_created: &[Time]) -> bool {
    !matching_nodes_created.iter().any(|node| node <= pv_created)
}

/// Resolve the artifacts PVC to its PV and node, and apply [`volume_lost`].
///
/// Anything the cluster does not show (PVC unbound, PV gone, no host pinned)
/// is **not** lost, and so is any failed read, including a `403` from a site
/// that has not yet applied the ClusterRole carrying `get persistentvolumes`
/// and `list nodes`: an upgrade must never start deleting artifacts for a
/// missing permission (ADR-0115 Decisions 3 and 4).
async fn artifact_volume_lost(client: &kube::Client, pvc: &PersistentVolumeClaim) -> bool {
    let Some(pv_name) = pvc.spec.as_ref().and_then(|s| s.volume_name.clone()) else {
        return false;
    };
    let pv = match Api::<PersistentVolume>::all(client.clone())
        .get_opt(&pv_name)
        .await
    {
        Ok(Some(pv)) => pv,
        Ok(None) => return false,
        Err(e) => {
            warn!(error = %e, pv = %pv_name, "cannot read the artifacts PV; not judging its volume lost");
            return false;
        }
    };
    let (Some(host), Some(pv_created)) =
        (pinned_hostname(&pv), pv.metadata.creation_timestamp.clone())
    else {
        return false;
    };
    let selector = ListParams::default().labels(&format!("{HOSTNAME_LABEL}={host}"));
    let nodes = match Api::<Node>::all(client.clone()).list(&selector).await {
        Ok(list) => list,
        Err(e) => {
            warn!(error = %e, host = %host, "cannot list nodes; not judging the artifacts volume lost");
            return false;
        }
    };
    let created: Vec<Time> = nodes
        .items
        .iter()
        .filter_map(|n| n.metadata.creation_timestamp.clone())
        .collect();
    volume_lost(&pv_created, &created)
}

/// What the reconciler knows about the live `OSArtifact`, reduced to the
/// four facts [`artifact_gate`] decides on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LiveArtifactView {
    /// Owner reference matches this `VMImage`'s UID ([`owner_uid_matches`]).
    pub owned: bool,
    /// Spec requests exactly the current build ([`spec_matches`]).
    pub current: bool,
    /// `metadata.deletionTimestamp` is set — teardown is in flight.
    pub terminating: bool,
    /// The artifacts volume sits on a node that was replaced after the volume
    /// was made, so its data is gone while `phase` still says `Ready`
    /// ([`volume_lost`], ADR-0115).
    pub volume_lost: bool,
}

/// What to do about the `OSArtifact` before applying the desired one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArtifactGate {
    /// Nothing in the way: apply the desired `OSArtifact`.
    Proceed,
    /// Live artifact is stale or foreign: delete it, then wait.
    DeleteForRebuild,
    /// A previous artifact (or its PVC) is still being torn down: do not
    /// apply, do not delete again — requeue.
    AwaitTeardown,
}

/// Decide how to proceed given the live `OSArtifact` and whether its
/// artifacts PVC is mid-deletion.
///
/// The `OSArtifact` name is deterministic (`<image>-build`), and so is its
/// PVC (`<image>-build-artifacts`), which is owner-referenced **by UID**.
/// Recreating the artifact while the old one or its PVC is still terminating
/// makes the new one adopt a volume whose owner UID is about to be
/// garbage-collected, so the volume vanishes under the build and the import
/// Jobs never schedule. The only safe order is: delete, wait until both are
/// gone, then create.
pub fn artifact_gate(live: Option<LiveArtifactView>, pvc_terminating: bool) -> ArtifactGate {
    let Some(live) = live else {
        return if pvc_terminating {
            ArtifactGate::AwaitTeardown
        } else {
            ArtifactGate::Proceed
        };
    };
    if live.terminating {
        return ArtifactGate::AwaitTeardown;
    }
    if !live.owned || !live.current || live.volume_lost {
        return ArtifactGate::DeleteForRebuild;
    }
    ArtifactGate::Proceed
}

/// Delete parameters for a stale `OSArtifact`: **foreground** propagation, so
/// the object stays (with a `deletionTimestamp`) until its dependents — the
/// build pod and the artifacts PVC — are gone, which is what lets
/// [`artifact_gate`] wait on the object alone.
pub fn rebuild_delete_params() -> kube::api::DeleteParams {
    kube::api::DeleteParams::foreground()
}

/// Minimal view of an `OSArtifact.status` this reconciler needs — extracted
/// once from the live object so the mapping logic below is pure and
/// testable without a live `kube::Api`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KairosArtifactStatusView {
    pub phase: Option<String>,
    pub message: Option<String>,
}

/// Extract a [`KairosArtifactStatusView`] from a live `OSArtifact`
/// [`DynamicObject`]'s underlying JSON (`.data`).
pub fn extract_kairos_status(data: &Value) -> KairosArtifactStatusView {
    KairosArtifactStatusView {
        phase: data["status"]["phase"].as_str().map(str::to_string),
        message: data["status"]["message"].as_str().map(str::to_string),
    }
}

/// Map kairos-operator's own `OSArtifact.status.phase` values onto
/// banlieue's 4-state [`BuildArtifactPhase`]. `Exporting` collapses into
/// `Building`; `Error` and any unrecognized value fail closed to `Failed` —
/// an unknown phase string must never be silently treated as progress.
pub fn map_kairos_phase(phase: &str) -> BuildArtifactPhase {
    match phase {
        "Pending" => BuildArtifactPhase::Pending,
        "Building" | "Exporting" => BuildArtifactPhase::Building,
        "Ready" => BuildArtifactPhase::Ready,
        _ => BuildArtifactPhase::Failed,
    }
}

fn reason_for_phase(phase: &BuildArtifactPhase) -> &'static str {
    match phase {
        BuildArtifactPhase::Pending => reasons::PENDING,
        BuildArtifactPhase::Building => reasons::BUILDING,
        BuildArtifactPhase::Ready => reasons::READY,
        BuildArtifactPhase::Failed => reasons::FAILED,
    }
}

/// kairos-operator's PVC-naming convention for an `OSArtifact`'s default
/// artifacts volume: `<name>-artifacts`.
fn artifacts_pvc_name(os_artifact_name: &str) -> String {
    format!("{os_artifact_name}-artifacts")
}

/// kairos-operator's file-naming convention for an artifact output:
/// `<name>.raw` for a `cloudImage`, `<name>.iso` for an `iso` — except a
/// Trusted Boot / UKI build (ADR-0051), where kairos-operator's
/// `buildUKICommand` always names the `auroraboot build-uki --name` flag
/// `<name>-uki` (confirmed from source: `ukiArtifactName`,
/// `kairos-operator/internal/controller/job.go`; the `-uki` suffix applies
/// regardless of `--output-type`), and `auroraboot` writes exactly
/// `<--name>.iso` for output-type `iso` (`AuroraBoot/pkg/uki/uki.go`,
/// `createISO`). So the real file is `<name>-uki.iso`, not `<name>.iso` —
/// confirmed live (`cannot read .../<name>.iso`, ADR-0051 Decision #5).
fn artifact_file_name(
    os_artifact_name: &str,
    kind: &BuildArtifactKind,
    trusted_boot: bool,
) -> String {
    if trusted_boot {
        format!("{os_artifact_name}-uki.{}", artifact_extension(kind))
    } else {
        format!("{os_artifact_name}.{}", artifact_extension(kind))
    }
}

/// Compute the [`BuildArtifactStatus`] to publish, given the `OSArtifact`'s
/// name, the artifact `kind`, and its current kairos status view. A missing
/// `phase` (the `OSArtifact` was just created; status not yet populated) is
/// treated as `Pending`. `checksum` is always `None` here: it is measured
/// from the built file once the build is `Ready` ([`digest`]; ADR-0010,
/// amendment 2026-11-26), never copied from the source. `os_artifact_uid` is
/// the live `OSArtifact`'s `metadata.uid`, once observed — each provider's
/// per-zone import Job sets it as its own `ownerReference` so a rebuild's
/// deleted-and-recreated `OSArtifact` garbage-collects the stale Job instead
/// of it outliving the artifact for up to its `ttlSecondsAfterFinished`
/// (ADR-0027).
pub fn compute_build_artifact_status(
    os_artifact_name: &str,
    kind: BuildArtifactKind,
    view: &KairosArtifactStatusView,
    os_artifact_uid: Option<&str>,
    trusted_boot: bool,
) -> BuildArtifactStatus {
    let phase = view
        .phase
        .as_deref()
        .map(map_kairos_phase)
        .unwrap_or(BuildArtifactPhase::Pending);

    let (pvc_ref, file) = if phase == BuildArtifactPhase::Ready {
        (
            Some(LocalObjectReference {
                name: artifacts_pvc_name(os_artifact_name),
            }),
            Some(artifact_file_name(os_artifact_name, &kind, trusted_boot)),
        )
    } else {
        (None, None)
    };

    BuildArtifactStatus {
        kind,
        reason: Some(reason_for_phase(&phase).to_string()),
        phase,
        os_artifact_ref: os_artifact_name.to_string(),
        os_artifact_uid: os_artifact_uid.map(str::to_string),
        pvc_ref,
        file,
        message: view.message.clone(),
        checksum: None,
        oci_artifact: None,
        served: None,
        first_boot_sealing_layer: false,
        prelaid_disk_size_gi_b: None,
    }
}

/// What an image's first-boot sealing needs from its build (ADR-0088).
#[derive(Debug, Clone, Copy)]
pub struct SealingRequest<'a> {
    /// The image's `spec.firstBootSealing`.
    pub sealing: &'a FirstBootSealing,
    /// The artifact this build produces.
    pub kind: &'a BuildArtifactKind,
    /// The image's install mode.
    pub install_mode: InstallMode,
}

/// The merged cloud-config of a build, or why first-boot sealing refused it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergedCloudConfig {
    /// The YAML to put in the merged Secret, and whether it carries
    /// banlieue's first-boot sealing layer.
    Ready {
        /// Merged cloud-config, `#cloud-config` header included.
        yaml: String,
        /// True when the ADR-0088 layer was appended.
        sealing_layer: bool,
    },
    /// `spec.firstBootSealing` cannot be honoured; the build is refused.
    SealingRefused(SealingLayerError),
}

/// Merge the operator layers (ADR-0037), then, when `sealing` is requested,
/// banlieue's first-boot sealing layer **last** (ADR-0088). With no request
/// the result is exactly the operator merge.
///
/// # Errors
/// [`Error::CloudConfigMerge`] when the operator layers do not merge.
pub fn merge_with_sealing(
    operator_docs: &[&str],
    sealing: Option<SealingRequest<'_>>,
) -> Result<MergedCloudConfig> {
    let operator = merge_cloud_configs(operator_docs)?;
    let Some(req) = sealing else {
        return Ok(MergedCloudConfig::Ready {
            yaml: operator,
            sealing_layer: false,
        });
    };
    let layer = match sealing_layer(req.sealing, req.kind, req.install_mode, &operator) {
        Ok(layer) => layer,
        Err(e) => return Ok(MergedCloudConfig::SealingRefused(e)),
    };
    Ok(MergedCloudConfig::Ready {
        yaml: merge_cloud_configs(&[&operator, &layer])?,
        sealing_layer: true,
    })
}

/// `buildArtifact.reason` when a `VMImage` has an `azure` source but the
/// imagebuilder has no `--azure-guest-image` to put in it (ADR-0171), or
/// the image is for an architecture no Azure helper is published for
/// (ADR-0184 Decision 4).
pub const REASON_AZURE_GUEST_IMAGE_UNSET: &str = "AzureGuestImageUnset";

/// `buildArtifact.reason` when a `VMImage` has a `Url` source for a cloud
/// class beside a source whose build is an ISO (ADR-0184 Decision 3).
pub const REASON_MIXED_BUILD_KINDS: &str = "MixedBuildKinds";

/// The provider classes whose `Url` sources need a raw disk from the build
/// (ADR-0162 Decision 4): never an ISO.
const CLOUD_CLASSES: [&str; 2] = [PROVIDER_CLASS_EC2, PROVIDER_CLASS_AZURE];

/// The Azure helper bundle a build for `architecture` carries: the
/// configured `--azure-guest-image` for `amd64`, and `None` for any other
/// architecture, since the helper is published for `amd64` only (ADR-0184
/// Decision 4). No build ever carries a helper for another architecture.
#[must_use]
pub fn azure_guest_image_for<'a>(
    configured: Option<&'a str>,
    architecture: &Architecture,
) -> Option<&'a str> {
    match architecture {
        Architecture::Amd64 => configured,
        Architecture::Arm64 => None,
    }
}

/// Why a `VMImage`'s sources cannot share one build: a `Url` source for a
/// cloud class (`ec2`, `azure`) needs a raw disk, and a `Url` source whose
/// build is an ISO ([`artifact_kind_for`] under `install_mode`: vSphere, or
/// a `Deferred` libvirt or Cloud Hypervisor install) needs the installer.
/// Returns the message naming every such source, or `None` when the build
/// kinds agree. Only `Url` sources with `importFrom` are built from, so only
/// they count. The answer never depends on the order of `sources`
/// (ADR-0184 Decision 3). Pure.
#[must_use]
pub fn mixed_build_kinds(sources: &[ImageSource], install_mode: &InstallMode) -> Option<String> {
    let built = || {
        sources
            .iter()
            .enumerate()
            .filter(|(_, s)| s.kind == ImageSourceKind::Url && s.import_from.is_some())
    };
    let describe =
        |(i, s): (usize, &ImageSource)| format!("spec.sources[{i}] ({})", s.provider_class);
    let cloud: Vec<String> = built()
        .filter(|(_, s)| CLOUD_CLASSES.contains(&s.provider_class.as_str()))
        .map(describe)
        .collect();
    let iso: Vec<String> = built()
        .filter(|(_, s)| {
            artifact_kind_for(&s.provider_class, install_mode) == BuildArtifactKind::Iso
        })
        .map(describe)
        .collect();
    if cloud.is_empty() || iso.is_empty() {
        return None;
    }
    Some(format!(
        "this VMImage has cloud sources that need a raw disk ({}) and sources whose build is \
         an installer ISO ({}); one build cannot be both: put them in two VMImages (ADR-0184)",
        cloud.join(", "),
        iso.join(", "),
    ))
}

/// `status.buildArtifact` for a build refused before any `OSArtifact`
/// exists because its sources need both an ISO and a raw disk
/// ([`mixed_build_kinds`]). The kind is reported as `cloudImage`, the one
/// the cloud sources wait on, so it never depends on the order of the list.
#[must_use]
pub fn mixed_build_kinds_refused_status(
    os_artifact_name: &str,
    message: &str,
) -> BuildArtifactStatus {
    guest_refused_status(
        os_artifact_name,
        BuildArtifactKind::CloudImage,
        REASON_MIXED_BUILD_KINDS,
        message,
    )
}

/// `buildArtifact.reason` when a `VMImage` has an `ec2` source but the
/// imagebuilder has no `--ec2-guest-image` to put in it (ADR-0175).
pub const REASON_EC2_GUEST_IMAGE_UNSET: &str = "Ec2GuestImageUnset";

/// `buildArtifact.reason` when a `VMImage` has an `ec2` source but no
/// `spec.prelay` (ADR-0175 Decision 2, amended 2026-12-01).
pub const REASON_EC2_NEEDS_PRELAY: &str = "Ec2NeedsPrelay";

/// Which cloud guest layers a build carries: Azure's for an image with an
/// `azure` source (ADR-0171), EC2's for one with an `ec2` source
/// (ADR-0175), both for one with both.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CloudGuests {
    /// The Azure guest layer and helper.
    pub azure: bool,
    /// The EC2 guest layer and helper.
    pub ec2: bool,
}

impl CloudGuests {
    /// Neither: the build is byte for byte what it was before either ADR.
    pub const NONE: Self = Self {
        azure: false,
        ec2: false,
    };
    /// Azure's only.
    pub const AZURE: Self = Self {
        azure: true,
        ec2: false,
    };
    /// EC2's only.
    pub const EC2: Self = Self {
        azure: false,
        ec2: true,
    };

    /// The layers `sources` call for.
    #[must_use]
    pub fn of(sources: &[ImageSource]) -> Self {
        Self {
            azure: has_azure_source(sources),
            ec2: has_ec2_source(sources),
        }
    }

    /// Any layer at all.
    #[must_use]
    pub fn any(self) -> bool {
        self.azure || self.ec2
    }
}

/// Merge the operator layers and the first-boot sealing layer
/// ([`merge_with_sealing`]), then banlieue's cloud guest layers **last**:
/// Azure's for an image with an `azure` source (ADR-0171 Decision 3), then
/// EC2's for one with an `ec2` source (ADR-0175 Decision 1). With
/// [`CloudGuests::NONE`] the result is exactly [`merge_with_sealing`]'s, so
/// an image without a cloud source builds byte for byte as before.
///
/// # Errors
/// [`Error::CloudConfigMerge`] when the layers do not merge.
pub fn merge_build_layers(
    operator_docs: &[&str],
    sealing: Option<SealingRequest<'_>>,
    guests: CloudGuests,
) -> Result<MergedCloudConfig> {
    let merged = merge_with_sealing(operator_docs, sealing)?;
    if !guests.any() {
        return Ok(merged);
    }
    match merged {
        MergedCloudConfig::Ready {
            yaml,
            sealing_layer,
        } => {
            let azure = guests.azure.then(azure_guest_layer);
            let ec2 = guests.ec2.then(ec2_guest_layer);
            let mut layers: Vec<&str> = vec![&yaml];
            layers.extend(azure.as_deref());
            layers.extend(ec2.as_deref());
            Ok(MergedCloudConfig::Ready {
                yaml: merge_cloud_configs(&layers)?,
                sealing_layer,
            })
        }
        refused @ MergedCloudConfig::SealingRefused(_) => Ok(refused),
    }
}

/// The `spec.artifacts.bundles` a build carries: the Azure guest helper
/// image for an image with an `azure` source (ADR-0171 Decision 2), the EC2
/// one for an image with an `ec2` source (ADR-0175 Decision 3), in that
/// order; nothing otherwise.
#[must_use]
pub fn build_bundles(
    guests: CloudGuests,
    azure_image: Option<&str>,
    ec2_image: Option<&str>,
) -> Vec<String> {
    let azure = azure_image.filter(|_| guests.azure);
    let ec2 = ec2_image.filter(|_| guests.ec2);
    azure.into_iter().chain(ec2).map(str::to_string).collect()
}

/// The enclave image bundle an `ec2` build adds after the guest helper
/// (ADR-0197 Decision 2): `enclave_image` only when it was measured and
/// accepted, the image has an `ec2` source and its helper is set (without
/// one the build is refused anyway). Appended to [`build_bundles`]'s list,
/// so an image without an enclave image keeps exactly the bundles it had,
/// and [`bundles_match`] rebuilds when the enclave image changes.
#[must_use]
pub fn enclave_bundle(
    guests: CloudGuests,
    ec2_image: Option<&str>,
    enclave_image: Option<&str>,
) -> Option<String> {
    if !guests.ec2 || ec2_image.is_none() {
        return None;
    }
    enclave_image.map(str::to_string)
}

/// Add `bundles` to a desired `OSArtifact` as `spec.artifacts.bundles`.
/// An empty list adds nothing, so the manifest of a build without bundles
/// is unchanged.
pub fn with_bundles(os_artifact: &mut Value, bundles: &[String]) {
    if bundles.is_empty() {
        return;
    }
    if let Some(artifacts) = os_artifact
        .get_mut("spec")
        .and_then(|s| s.get_mut("artifacts"))
        .and_then(Value::as_object_mut)
    {
        artifacts.insert("bundles".to_string(), json!(bundles));
    }
}

/// Access mode of the artifacts volume: what kairos-operator creates by default.
const ARTIFACTS_VOLUME_ACCESS_MODE: &str = "ReadWriteOnce";
/// Size of the artifacts volume: what kairos-operator creates by default.
const ARTIFACTS_VOLUME_SIZE: &str = "10Gi";

/// Set the StorageClass of a desired `OSArtifact`'s artifacts volume as
/// `spec.volume` (ADR-0189). `None` or a blank name adds nothing, so a site
/// without `--build-storage-class` renders the manifest it always did and the
/// cluster default applies. The claim's access mode and size are written out
/// (they are kairos-operator's defaults) so it is the same claim whether the
/// operator merges `spec.volume` or uses it as given.
///
/// Deliberately not part of [`spec_matches`] or [`bundles_match`]: a claim's
/// class cannot change, so changing the setting must not rebuild every image.
pub fn with_storage_class(os_artifact: &mut Value, storage_class: Option<&str>) {
    let Some(class) = storage_class.map(str::trim).filter(|c| !c.is_empty()) else {
        return;
    };
    if let Some(spec) = os_artifact.get_mut("spec").and_then(Value::as_object_mut) {
        spec.insert(
            "volume".to_string(),
            json!({
                "storageClassName": class,
                "accessModes": [ARTIFACTS_VOLUME_ACCESS_MODE],
                "resources": { "requests": { "storage": ARTIFACTS_VOLUME_SIZE } },
            }),
        );
    }
}

/// True when the live `OSArtifact` unpacks exactly `bundles` (absent counts
/// as empty). Adding or removing an `azure` source, or a new helper digest,
/// changes the image's content, so it must rebuild ([`spec_matches`]'s
/// reasoning: kairos-operator does not rebuild a changed spec).
#[must_use]
pub fn bundles_match(data: &Value, bundles: &[String]) -> bool {
    let live: Vec<&str> = data["spec"]["artifacts"]["bundles"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    live.len() == bundles.len() && live.iter().zip(bundles).all(|(l, b)| *l == b)
}

/// A build refused before any `OSArtifact` exists, for want of a guest
/// helper image or because its sources cannot share one build.
fn guest_refused_status(
    os_artifact_name: &str,
    kind: BuildArtifactKind,
    reason: &str,
    message: &str,
) -> BuildArtifactStatus {
    BuildArtifactStatus {
        kind,
        reason: Some(reason.to_string()),
        phase: BuildArtifactPhase::Failed,
        os_artifact_ref: os_artifact_name.to_string(),
        os_artifact_uid: None,
        pvc_ref: None,
        file: None,
        message: Some(message.to_string()),
        checksum: None,
        oci_artifact: None,
        served: None,
        first_boot_sealing_layer: false,
        prelaid_disk_size_gi_b: None,
    }
}

/// `status.buildArtifact` for a build refused before any `OSArtifact`
/// exists because the image has an `azure` source and no helper image for
/// its architecture: none configured (ADR-0171), or an architecture the
/// helper is not published for ([`azure_guest_image_for`], ADR-0184
/// Decision 4), which the message names.
#[must_use]
pub fn azure_guest_refused_status(
    os_artifact_name: &str,
    kind: BuildArtifactKind,
    architecture: &Architecture,
) -> BuildArtifactStatus {
    let message = match architecture {
        Architecture::Amd64 => {
            "this VMImage has an azure source, and an image for Azure must carry the \
             banlieue-azure-guest helper, but the imagebuilder has no --azure-guest-image \
             (BANLIEUE_AZURE_GUEST_IMAGE) set (ADR-0171)"
                .to_string()
        }
        Architecture::Arm64 => format!(
            "this {arch} VMImage has an azure source, and an image for Azure must carry the \
             banlieue-azure-guest helper built for {arch}, but that helper is published for \
             amd64 only (ADR-0184)",
            arch = arch_str(architecture),
        ),
    };
    guest_refused_status(
        os_artifact_name,
        kind,
        REASON_AZURE_GUEST_IMAGE_UNSET,
        &message,
    )
}

/// `status.buildArtifact` for a build refused before any `OSArtifact`
/// exists because the image has an `ec2` source and no helper image is
/// configured for its architecture (ADR-0175 Decision 3, amendment
/// 2026-12-03): the message names that architecture's flag.
#[must_use]
pub fn ec2_guest_refused_status(
    os_artifact_name: &str,
    kind: BuildArtifactKind,
    architecture: &Architecture,
) -> BuildArtifactStatus {
    let message = format!(
        "this {arch} VMImage has an ec2 source, and an image for EC2 must carry the \
         banlieue-ec2-guest helper built for {arch}, but the imagebuilder has no {flag} \
         ({env}) set (ADR-0175)",
        arch = arch_str(architecture),
        flag = crate::ec2_guest::guest_image_flag(architecture),
        env = crate::ec2_guest::guest_image_env(architecture),
    );
    guest_refused_status(
        os_artifact_name,
        kind,
        REASON_EC2_GUEST_IMAGE_UNSET,
        &message,
    )
}

/// Whether a build must be refused because it has an `ec2` source and is
/// not pre-laid (ADR-0175 Decision 2, amended 2026-12-01). A raw image
/// resets itself from recovery on its first boot, which is slow and, on
/// Kairos releases with the upstream udev race (kairos-io/kairos#6239), can
/// leave the instance in recovery for good. Pure.
#[must_use]
pub fn ec2_build_needs_prelay(guests: CloudGuests, prelay: Option<&PrelaySpec>) -> bool {
    guests.ec2 && prelay.is_none()
}

/// `status.buildArtifact` for a build refused before any `OSArtifact`
/// exists because the image has an `ec2` source and no `spec.prelay`
/// (ADR-0175 Decision 2, amended 2026-12-01).
#[must_use]
pub fn ec2_prelay_refused_status(
    os_artifact_name: &str,
    kind: BuildArtifactKind,
) -> BuildArtifactStatus {
    guest_refused_status(
        os_artifact_name,
        kind,
        REASON_EC2_NEEDS_PRELAY,
        "this VMImage has an ec2 source, and an image for EC2 is published pre-laid: \
         set spec.prelay.diskSizeGiB (a raw image resets itself from recovery on \
         every instance's first boot; ADR-0175, ADR-0113)",
    )
}

/// `status.buildArtifact` for a build refused before any `OSArtifact`
/// exists because first-boot sealing cannot be honoured (ADR-0088).
#[must_use]
pub fn sealing_refused_status(
    os_artifact_name: &str,
    kind: BuildArtifactKind,
    err: &SealingLayerError,
) -> BuildArtifactStatus {
    BuildArtifactStatus {
        kind,
        reason: Some(err.reason().to_string()),
        phase: BuildArtifactPhase::Failed,
        os_artifact_ref: os_artifact_name.to_string(),
        os_artifact_uid: None,
        pvc_ref: None,
        file: None,
        message: Some(err.to_string()),
        checksum: None,
        oci_artifact: None,
        served: None,
        first_boot_sealing_layer: false,
        prelaid_disk_size_gi_b: None,
    }
}

/// Fetch each Secret referenced by `cloud_configs`, merge their YAML
/// content (ADR-0037 Decision #3), SSA-apply a single merged Secret
/// (`<vmimage-name>-cloud-config-merged`, owner-referenced to the
/// `VMImage`), and return a [`CloudConfigSource`] pointing at it.
///
/// The merged Secret lives in `namespace` (the imagebuild namespace),
/// where the `OSArtifact` build pod can mount it.
///
/// A single-entry `cloud_configs` list still goes through the merge step
/// (as a trivial one-document "merge") rather than special-casing "exactly
/// one" to pass through unchanged — one code path, not two (ADR-0037
/// Decision #2).
async fn merge_and_apply_cloud_configs(
    ctx: &Context,
    vmimage_name: &str,
    vmimage_uid: &str,
    cloud_configs: &[CloudConfigSource],
    sealing: Option<SealingRequest<'_>>,
    guests: CloudGuests,
) -> Result<CloudConfigOutcome> {
    let secrets_api: Api<Secret> = Api::namespaced(ctx.client.clone(), &ctx.build_namespace);

    // 1. Fetch each referenced Secret and extract the cloud-config key.
    let mut yaml_docs: Vec<String> = Vec::with_capacity(cloud_configs.len());
    for cc in cloud_configs {
        let secret_ref = cc.secret_ref.as_ref().ok_or_else(|| {
            Error::CloudConfigMerge(crate::cloud_config_merge::MergeError::TypeMismatch {
                key: "secretRef".to_string(),
                detail: "cloudConfigs entry has no secretRef".to_string(),
            })
        })?;

        let secret = secrets_api.get(&secret_ref.name).await?;
        let key = secret_ref.key_or(DEFAULT_CLOUD_CONFIG_KEY);
        let data = secret.data.as_ref().and_then(|d| d.get(key));
        let yaml_bytes = data.ok_or_else(|| {
            Error::CloudConfigMerge(crate::cloud_config_merge::MergeError::TypeMismatch {
                key: format!("Secret/{}.data[{key}]", secret_ref.name),
                detail: "key not found in Secret data".to_string(),
            })
        })?;
        let yaml_str = String::from_utf8_lossy(&yaml_bytes.0).into_owned();
        yaml_docs.push(yaml_str);
    }

    // 2. Merge, with banlieue's first-boot sealing layer (ADR-0088) and then
    //    its cloud guest layers (ADR-0171, ADR-0175) last.
    let doc_refs: Vec<&str> = yaml_docs.iter().map(String::as_str).collect();
    let (merged_yaml, sealing_layer) = match merge_build_layers(&doc_refs, sealing, guests)? {
        MergedCloudConfig::Ready {
            yaml,
            sealing_layer,
        } => (yaml, sealing_layer),
        MergedCloudConfig::SealingRefused(e) => return Ok(CloudConfigOutcome::SealingRefused(e)),
    };

    // 3. SSA-apply the merged Secret.
    let merged_name = merged_cloud_config_secret_name(vmimage_name);
    let merged_secret = json!({
        "apiVersion": "v1",
        "kind": "Secret",
        "metadata": {
            "name": merged_name,
            "namespace": ctx.build_namespace,
            "ownerReferences": [{
                "apiVersion": VMImage::api_version(&()).to_string(),
                "kind": VMImage::kind(&()).to_string(),
                "name": vmimage_name,
                "uid": vmimage_uid,
                "controller": true,
                "blockOwnerDeletion": false,
            }],
        },
        "stringData": {
            DEFAULT_CLOUD_CONFIG_KEY: merged_yaml,
        },
    });

    let params = PatchParams::apply(FIELD_MANAGER_IMAGEBUILDER).force();
    secrets_api
        .patch(&merged_name, &params, &Patch::Apply(&merged_secret))
        .await?;

    info!(
        secret = %merged_name,
        sources = cloud_configs.len(),
        sealing_layer,
        azure_guest = guests.azure,
        ec2_guest = guests.ec2,
        "SSA-applied merged cloud-config Secret"
    );

    // 4. Return a CloudConfigSource pointing at the merged Secret.
    Ok(CloudConfigOutcome::Applied {
        source: CloudConfigSource {
            secret_ref: Some(KeySelector {
                name: merged_name,
                key: None, // defaults to DEFAULT_CLOUD_CONFIG_KEY
            }),
        },
        sealing_layer,
    })
}

/// Result of [`merge_and_apply_cloud_configs`].
enum CloudConfigOutcome {
    /// The merged Secret was applied.
    Applied {
        source: CloudConfigSource,
        sealing_layer: bool,
    },
    /// First-boot sealing refused the build; nothing was applied.
    SealingRefused(SealingLayerError),
}

/// Top-level reconcile entrypoint.
///
/// 1. Bail early (long requeue) if this `VMImage` has no `Url` source —
///    nothing for `banlieue-imagebuilder` to do.
/// 2. Read the live `OSArtifact`. If it exists but is **not owned by this
///    `VMImage`'s UID** or **does not request the current build**, delete it
///    and stop (SEC-005): kairos' status carries no `observedGeneration` and
///    no digest to bind a `Ready` to the spec, so object identity is the only
///    anchor — a stale or foreign artifact is rebuilt from scratch rather
///    than trusted. The next pass recreates it fresh.
///    Before that, an `ec2` image's `spec.enclaveImage` is pulled and
///    measured (ADR-0197 Decision 2, [`crate::enclave_image`]): a failure
///    stops here with `EnclaveImageRefused` or `EnclaveImageUnavailable`;
///    the measurements go to `status.enclaveMeasurements` with the build
///    whose bundles carry that image.
/// 3. Server-side-apply the `OSArtifact` (idempotent; field manager
///    `banlieue.io/imagebuilder`), owned by this `VMImage` so garbage
///    collection reaps the build when the image is deleted.
/// 4. Mirror the `OSArtifact`'s current status into
///    `VMImage.status.buildArtifact`.
/// 5. Requeue based on phase: short while building, long once terminal
///    (`Ready` / `Failed`) so the owning provider's own watch — not a poll
///    loop here — drives the next step.
pub async fn reconcile(image: Arc<VMImage>, ctx: Arc<Context>) -> Result<Action> {
    let name = image.name_any();
    let generation = image.metadata.generation.unwrap_or(0);

    let span = tracing::info_span!("reconcile", kind = "VMImage", name = %name, generation);
    let _enter = span.enter();

    let Some(source) = find_url_source(&image.spec.sources) else {
        return Ok(requeue_long());
    };

    info!(build_namespace = %ctx.build_namespace, "reconciling VMImage build");

    let uid = image.metadata.uid.clone().unwrap_or_default();
    let os_name = os_artifact_name(&name);
    let install_mode = image
        .spec
        .template
        .as_ref()
        .map_or(InstallMode::default(), |t| t.install_mode);
    let kind = artifact_kind_for(&source.provider_class, &install_mode);

    // ADR-0184 Decision 3: a cloud source needs a raw disk, so it never
    // shares a build with a source whose build is an ISO. Refused before
    // any OSArtifact exists, whatever the order of the list.
    if let Some(message) = mixed_build_kinds(&image.spec.sources, &install_mode) {
        warn!(%message, "VMImage mixes cloud and ISO-built sources; refusing the build");
        let build_status = mixed_build_kinds_refused_status(&os_name, &message);
        patch_vmimage_status(&ctx, &name, build_status, None).await?;
        // Nothing changes until the VMImage does, and that is a new event.
        return Ok(requeue_long());
    }

    // ADR-0051 Decision #3: validate a trustedBoot Secret declares all six
    // required key names *before* touching any OSArtifact — an invalid
    // Secret would otherwise surface only as an opaque kairos-operator
    // admission error or a failed build pod.
    if let Some(trusted_boot) = image.spec.trusted_boot.as_ref() {
        let secrets_api: Api<Secret> = Api::namespaced(ctx.client.clone(), &ctx.build_namespace);
        let present: std::collections::BTreeSet<String> = secrets_api
            .get_opt(&trusted_boot.secret_ref.name)
            .await?
            .and_then(|secret| secret.data)
            .map(|d| d.into_keys().collect())
            .unwrap_or_default();
        let missing = missing_trusted_boot_keys(&present);
        if !missing.is_empty() {
            warn!(
                secret = %trusted_boot.secret_ref.name,
                missing = ?missing,
                "trustedBoot Secret failed preflight validation"
            );
            let build_status = BuildArtifactStatus {
                kind: kind.clone(),
                reason: Some(REASON_TRUSTED_BOOT_KEYS_MISSING.to_string()),
                phase: BuildArtifactPhase::Failed,
                os_artifact_ref: os_name.clone(),
                os_artifact_uid: None,
                pvc_ref: None,
                file: None,
                message: Some(format!(
                    "Secret/{} is missing required trustedBoot key(s): {} — generate via `auroraboot genkey` (ADR-0051)",
                    trusted_boot.secret_ref.name,
                    missing.join(", "),
                )),
                checksum: None,
                oci_artifact: None,
                served: None,
                first_boot_sealing_layer: false,
                prelaid_disk_size_gi_b: None,
            };
            patch_vmimage_status(&ctx, &name, build_status, None).await?;
            return Ok(requeue_default());
        }
    }

    // ADR-0171: an image with an azure source carries the Azure guest helper
    // and layer. Without a helper image to put in it the build is refused
    // before any OSArtifact exists: an image that cannot report ready would
    // fail every Azure VM after 20 minutes.
    // ADR-0184 Decision 4: the helper is amd64 only, so an image for any
    // other architecture is refused the same way.
    let guests = CloudGuests::of(&image.spec.sources);
    let azure_guest_image =
        azure_guest_image_for(ctx.azure_guest_image.as_deref(), &image.spec.architecture);
    if guests.azure && azure_guest_image.is_none() {
        warn!(
            architecture = arch_str(&image.spec.architecture),
            "VMImage has an azure source but no Azure guest image for its architecture; refusing the build"
        );
        let build_status =
            azure_guest_refused_status(&os_name, kind.clone(), &image.spec.architecture);
        patch_vmimage_status(&ctx, &name, build_status, None).await?;
        // Nothing changes until the imagebuilder restarts with the flag.
        return Ok(requeue_long());
    }
    // ADR-0175: likewise for an ec2 source and the EC2 guest helper; an
    // image without it never reports GuestReady on EC2.
    let ec2_guest_image = ctx
        .ec2_guest_images
        .for_architecture(&image.spec.architecture);
    if guests.ec2 && ec2_guest_image.is_none() {
        let flag = crate::ec2_guest::guest_image_flag(&image.spec.architecture);
        warn!(%flag, "VMImage has an ec2 source but its architecture's guest image is unset; refusing the build");
        let build_status =
            ec2_guest_refused_status(&os_name, kind.clone(), &image.spec.architecture);
        patch_vmimage_status(&ctx, &name, build_status, None).await?;
        return Ok(requeue_long());
    }
    // ADR-0175 Decision 2: an image for EC2 is published pre-laid.
    if ec2_build_needs_prelay(guests, image.spec.prelay.as_ref()) {
        warn!("VMImage has an ec2 source but no spec.prelay; refusing the build");
        let build_status = ec2_prelay_refused_status(&os_name, kind.clone());
        patch_vmimage_status(&ctx, &name, build_status, None).await?;
        // Nothing changes until the VMImage does, and that is a new event.
        return Ok(requeue_long());
    }
    // ADR-0197 Decision 2: an ec2 build's enclave image is pulled and
    // measured before the build, and added to its bundles only if it
    // passed. Measurements already recorded for the same digest are reused.
    let enclave = match enclave_image_to_build(guests, &image.spec) {
        None => None,
        Some(reference) => match recorded_measurements(image.status.as_ref(), reference) {
            Some(recorded) => Some(recorded),
            None => match measure_enclave_image(reference, &image.spec.architecture).await {
                Ok(measured) => {
                    info!(enclave_image = %reference, pcr0 = %measured.pcr0, "enclave image measured");
                    Some(measured)
                }
                Err(err) => {
                    warn!(enclave_image = %reference, reason = err.reason(), ?err, "enclave image not measured; refusing the build");
                    let build_status =
                        enclave_image_refused_status(&os_name, kind.clone(), reference, &err);
                    patch_vmimage_status(&ctx, &name, build_status, None).await?;
                    return Ok(if err.is_transient() {
                        requeue_default()
                    } else {
                        // Nothing changes until the VMImage does.
                        requeue_long()
                    });
                }
            },
        },
    };
    let mut bundles = build_bundles(guests, azure_guest_image, ec2_guest_image);
    bundles.extend(enclave_bundle(
        guests,
        ec2_guest_image,
        enclave.as_ref().map(|m| m.image.as_str()),
    ));

    let os_api: Api<DynamicObject> = Api::namespaced_with(
        ctx.client.clone(),
        &ctx.build_namespace,
        &os_artifact_api_resource(),
    );

    let live = os_api.get_opt(&os_name).await?;

    let pvc_api: Api<PersistentVolumeClaim> =
        Api::namespaced(ctx.client.clone(), &ctx.build_namespace);
    let pvc = pvc_api.get_opt(&artifacts_pvc_name(&os_name)).await?;
    let pvc_terminating = pvc
        .as_ref()
        .is_some_and(|pvc| pvc.metadata.deletion_timestamp.is_some());
    // ADR-0115: only a live, not-yet-terminating artifact's volume is judged.
    let volume_lost = match (&live, &pvc) {
        (Some(obj), Some(pvc)) if obj.metadata.deletion_timestamp.is_none() => {
            artifact_volume_lost(&ctx.client, pvc).await
        }
        _ => false,
    };

    let live_view = live.as_ref().map(|obj| LiveArtifactView {
        owned: owner_uid_matches(obj.metadata.owner_references.as_deref(), &uid),
        current: spec_matches(
            &obj.data,
            source.import_from.as_deref().unwrap_or_default(),
            arch_str(&image.spec.architecture),
            &kind,
            image.spec.trusted_boot.as_ref(),
        ) && bundles_match(&obj.data, &bundles),
        terminating: obj.metadata.deletion_timestamp.is_some(),
        volume_lost,
    });

    let gate = artifact_gate(live_view, pvc_terminating);
    if gate != ArtifactGate::Proceed {
        let message = match gate {
            ArtifactGate::DeleteForRebuild => {
                info!(
                    owned = live_view.is_some_and(|v| v.owned),
                    current = live_view.is_some_and(|v| v.current),
                    volume_lost,
                    "OSArtifact is stale, foreign or lost its volume; deleting for rebuild"
                );
                os_api.delete(&os_name, &rebuild_delete_params()).await?;
                if volume_lost {
                    REBUILD_VOLUME_LOST_MESSAGE
                } else {
                    "replaced a stale or foreign OSArtifact; rebuild starts once it is gone"
                }
            }
            _ => {
                info!(
                    pvc_terminating,
                    "previous OSArtifact is still being torn down; waiting before recreating"
                );
                "waiting for the previous OSArtifact and its volume to be removed"
            }
        };
        let view = KairosArtifactStatusView {
            phase: None,
            message: Some(message.to_string()),
        };
        let build_status = compute_build_artifact_status(
            &os_name,
            kind.clone(),
            &view,
            None,
            image.spec.trusted_boot.is_some(),
        );
        patch_vmimage_status(&ctx, &name, build_status, enclave.as_ref()).await?;
        return Ok(requeue_default());
    }

    // ADR-0037: if cloud_configs is non-empty, fetch + merge + SSA a merged
    // Secret; pass *that* to the OSArtifact, not the user's original
    // Secrets. If empty, no cloud-config at all.
    // ADR-0088: an image that seals on first boot always gets a merged
    // Secret, since banlieue's own layer is a cloud-config even when the
    // operator supplied none. ADR-0171 and ADR-0175: so does an image with
    // an azure or ec2 source.
    let sealing = image
        .spec
        .first_boot_sealing
        .as_ref()
        .map(|sealing| SealingRequest {
            sealing,
            kind: &kind,
            install_mode,
        });
    let needs_merge = !image.spec.cloud_configs.is_empty() || sealing.is_some() || guests.any();
    let (merged_cc, sealing_layer) = if needs_merge {
        match merge_and_apply_cloud_configs(
            &ctx,
            &name,
            &uid,
            &image.spec.cloud_configs,
            sealing,
            guests,
        )
        .await?
        {
            CloudConfigOutcome::Applied {
                source,
                sealing_layer,
            } => (Some(source), sealing_layer),
            CloudConfigOutcome::SealingRefused(err) => {
                warn!(reason = err.reason(), error = %err, "firstBootSealing refused the build");
                let build_status = sealing_refused_status(&os_name, kind.clone(), &err);
                patch_vmimage_status(&ctx, &name, build_status, enclave.as_ref()).await?;
                // Nothing changes until the VMImage or a cloud-config does.
                return Ok(requeue_long());
            }
        }
    } else {
        (None, false)
    };

    let mut desired = desired_os_artifact(
        &os_name,
        &ctx.build_namespace,
        source,
        &image.spec.architecture,
        &kind,
        merged_cc.as_ref(),
        Some(OwnerRef {
            name: &name,
            uid: &uid,
        }),
        &ctx.scheduling,
        image.spec.iso_overlay.as_ref(),
        &ctx.importer_image,
        image.spec.trusted_boot.as_ref(),
    );
    with_bundles(&mut desired, &bundles);
    with_storage_class(&mut desired, ctx.build_storage_class.as_deref());
    let params = PatchParams::apply(FIELD_MANAGER_IMAGEBUILDER).force();
    os_api
        .patch(&os_name, &params, &Patch::Apply(&desired))
        .await?;

    let view = live
        .as_ref()
        .map(|obj| extract_kairos_status(&obj.data))
        .unwrap_or_default();
    let os_artifact_uid = live.as_ref().and_then(|obj| obj.metadata.uid.as_deref());

    let mut build_status = compute_build_artifact_status(
        &os_name,
        kind,
        &view,
        os_artifact_uid,
        image.spec.trusted_boot.is_some(),
    );
    build_status.first_boot_sealing_layer = sealing_layer;
    // ADR-0113: a pre-laid image is the artifact; until the pre-lay Job is
    // done nothing may start on the raw file. The pre-lay Job verifies the
    // declared checksum and measures the file it writes.
    if let Some(request) = image.spec.prelay.as_ref() {
        if let Some(refusal) =
            prelay::prelay_refusal(&build_status.kind, ctx.prelay_image.as_deref())
        {
            prelay::apply_refusal(&mut build_status, refusal);
        } else if build_status.phase == BuildArtifactPhase::Ready {
            let declared = source.checksum.as_deref();
            let outcome = reconcile_prelay(
                &ctx,
                &name,
                &build_status,
                request.disk_size_gi_b,
                declared,
                &image.spec.architecture,
            )
            .await?;
            prelay::apply_prelay(&mut build_status, &outcome, request.disk_size_gi_b);
        }
    } else if build_status.phase == BuildArtifactPhase::Ready {
        // ADR-0010 (amendment 2026-11-26): every other build is measured
        // before anything uses it; a declared checksum is verified here.
        let previous = image
            .status
            .as_ref()
            .and_then(|s| s.build_artifact.as_ref());
        measure_build(&ctx, &name, source, previous, &mut build_status).await?;
    }
    // ADR-0064: a host-resident provider cannot mount the PVC, so a Ready
    // artifact it needs goes to the registry too.
    // ADR-0190: with an artifact store configured, a gzipped copy goes there
    // instead, and the registry is not needed; without one, the registry path
    // above is unchanged.
    if build_status.phase == BuildArtifactPhase::Ready {
        if publish::needs_publish(&image.spec.sources, ctx.artifact_store_claim.as_deref()) {
            build_status.served = Some(reconcile_publish(&ctx, &name, &build_status).await?);
        } else if push::needs_push(&image.spec.sources) {
            build_status.oci_artifact =
                Some(reconcile_push(&ctx, &name, generation, &build_status).await?);
        }
    }
    let phase = build_status.phase.clone();
    let pushing = build_status
        .oci_artifact
        .as_ref()
        .is_some_and(|o| o.phase == OciArtifactPhase::Pushing)
        || build_status
            .served
            .as_ref()
            .is_some_and(|s| s.phase == ServedArtifactPhase::Publishing);
    patch_vmimage_status(&ctx, &name, build_status, enclave.as_ref()).await?;

    if pushing {
        return Ok(requeue_default());
    }
    Ok(match phase {
        BuildArtifactPhase::Ready | BuildArtifactPhase::Failed => requeue_long(),
        BuildArtifactPhase::Pending => requeue_default(),
        BuildArtifactPhase::Building => requeue_default(),
    })
}

/// Label the Job controller puts on a Job's pods.
const JOB_NAME_LABEL: &str = "batch.kubernetes.io/job-name";

/// Where a build's helper Job stands after one look at it.
enum JobState {
    /// It did not exist and was just created.
    Created,
    /// A previous build's Job, not yet garbage-collected, was found and
    /// deleted: its result is for a different artifact.
    Replacing,
    /// This build's Job, with its pod's termination message once it has
    /// succeeded and the message is still readable.
    Live(Box<Job>, Option<String>),
}

/// Make sure this build's Job `job_name` exists: create it from `desired`
/// if absent, delete one a previous build (another `os_artifact_uid`) left,
/// and otherwise report it with its result. `what` names the Job in the log.
async fn ensure_job(
    ctx: &Context,
    job_name: &str,
    os_artifact_uid: &str,
    what: &str,
    desired: impl FnOnce() -> Value,
) -> Result<JobState> {
    let jobs: Api<Job> = Api::namespaced(ctx.client.clone(), &ctx.build_namespace);
    let Some(job) = jobs.get_opt(job_name).await? else {
        jobs.patch(
            job_name,
            &PatchParams::apply(FIELD_MANAGER_IMAGEBUILDER).force(),
            &Patch::Apply(&desired()),
        )
        .await?;
        info!(job = %job_name, "created {what} Job");
        return Ok(JobState::Created);
    };
    if !owner_uid_matches(job.metadata.owner_references.as_deref(), os_artifact_uid) {
        jobs.delete(job_name, &DeleteParams::background()).await?;
        return Ok(JobState::Replacing);
    }
    let message = if job_succeeded(&job) {
        push_termination_message(ctx, job_name).await?
    } else {
        None
    };
    Ok(JobState::Live(Box::new(job), message))
}

/// A push that has not finished, with why.
fn pushing(message: impl Into<String>) -> OciArtifactStatus {
    OciArtifactStatus {
        phase: OciArtifactPhase::Pushing,
        reference: None,
        message: Some(message.into()),
    }
}

/// Drive the registry push for a `Ready` artifact (ADR-0064 Decision 2) and
/// return its status row: create the push Job if absent, and once it
/// succeeds read and check the reference its pod reported.
async fn reconcile_push(
    ctx: &Context,
    vmimage: &str,
    generation: i64,
    artifact: &BuildArtifactStatus,
) -> Result<OciArtifactStatus> {
    let Some(registry) = ctx.registry.as_ref() else {
        return Ok(push::failed_status(
            "a cloud-hypervisor source needs a registry: set --registry-repository (ADR-0064)",
        ));
    };
    let Some(uid) = artifact.os_artifact_uid.as_deref() else {
        return Ok(pushing("waiting to observe the OSArtifact"));
    };
    let job_name = push::push_job_name(&artifact.os_artifact_ref);
    let desired = || {
        push::build_push_job(&push::PushJobInputs {
            job_name: &job_name,
            namespace: &ctx.build_namespace,
            vmimage,
            generation,
            registry,
            artifact,
            os_artifact_uid: uid,
            tolerations: &ctx.scheduling.tolerations,
        })
    };
    let (job, message) = match ensure_job(ctx, &job_name, uid, "registry push", desired).await? {
        JobState::Created => return Ok(pushing(format!("push Job {job_name} created"))),
        JobState::Replacing => return Ok(pushing("replacing a previous build's push Job")),
        JobState::Live(job, message) => (job, message),
    };
    let status = push::oci_status(registry, &job, message.as_deref());
    // Succeeded but its pod, and so its result, is gone: push again. The
    // blobs are already there, so the rerun is a manifest PUT.
    if status.phase == OciArtifactPhase::Pushing && message.is_none() && job_succeeded(&job) {
        let jobs: Api<Job> = Api::namespaced(ctx.client.clone(), &ctx.build_namespace);
        jobs.delete(&job_name, &DeleteParams::background()).await?;
    }
    Ok(status)
}

/// Drive the publish to the artifact store for a `Ready` artifact (ADR-0190
/// Decision 3) and return its status row: create the publish Job if absent,
/// and once it succeeds read and check the result its pod reported. The Job
/// is told which store files are still named, so its sweep (Decision 9)
/// removes only what nothing references; the controller never touches bytes.
async fn reconcile_publish(
    ctx: &Context,
    vmimage: &str,
    artifact: &BuildArtifactStatus,
) -> Result<ServedArtifactStatus> {
    let Some(claim) = ctx.artifact_store_claim.as_deref() else {
        return Ok(publish::failed_status("no artifact store is configured"));
    };
    if artifact.checksum.is_none() {
        return Ok(publish::publishing(Some(
            "waiting for the build's checksum",
        )));
    }
    let Some(uid) = artifact.os_artifact_uid.as_deref() else {
        return Ok(publish::publishing(Some(
            "waiting to observe the OSArtifact",
        )));
    };
    let images: Api<VMImage> = Api::all(ctx.client.clone());
    let keep = publish::kept_files(
        images
            .list(&ListParams::default())
            .await?
            .items
            .iter()
            .filter_map(|i| i.status.as_ref()?.build_artifact.as_ref()?.served.as_ref()),
    );
    let job_name = publish::publish_job_name(&artifact.os_artifact_ref);
    let desired = || {
        publish::build_publish_job(&publish::PublishJobInputs {
            job_name: &job_name,
            namespace: &ctx.build_namespace,
            vmimage,
            store_claim: claim,
            artifact,
            os_artifact_uid: uid,
            image: &ctx.helper_image,
            keep: &keep,
            tolerations: &ctx.scheduling.tolerations,
        })
    };
    let (job, message) = match ensure_job(ctx, &job_name, uid, "artifact publish", desired).await? {
        JobState::Created => {
            return Ok(publish::publishing(Some(&format!(
                "publish Job {job_name} created"
            ))));
        }
        JobState::Replacing => {
            return Ok(publish::publishing(Some(
                "replacing a previous build's publish Job",
            )));
        }
        JobState::Live(job, message) => (job, message),
    };
    let status = publish::served_status(vmimage, artifact, &job, message.as_deref());
    // Succeeded but its pod, and so its result, is gone: publish again. The
    // file name is the same, so the rerun replaces it atomically.
    if status.phase == ServedArtifactPhase::Publishing && message.is_none() && job_succeeded(&job) {
        let jobs: Api<Job> = Api::namespaced(ctx.client.clone(), &ctx.build_namespace);
        jobs.delete(&job_name, &DeleteParams::background()).await?;
    }
    Ok(status)
}

/// Measure a `Ready` build and fold the result into `status` (ADR-0010,
/// amendment 2026-11-26): refuse a declared checksum banlieue cannot verify,
/// otherwise drive the digest Job and check what it reports against the
/// declared checksum, if any.
async fn measure_build(
    ctx: &Context,
    vmimage: &str,
    source: &ImageSource,
    previous: Option<&BuildArtifactStatus>,
    status: &mut BuildArtifactStatus,
) -> Result<()> {
    let declared = match source
        .checksum
        .as_deref()
        .map(digest::parse_declared_checksum)
        .transpose()
    {
        Ok(declared) => declared,
        Err(why) => {
            let value = source.checksum.as_deref().unwrap_or_default();
            digest::apply_checksum_refusal(status, value, &why);
            return Ok(());
        }
    };
    let outcome = reconcile_digest(ctx, vmimage, status, declared.as_ref(), previous).await?;
    digest::apply_digest(status, &outcome, declared.as_ref());
    Ok(())
}

/// Drive the digest Job for a `Ready` build: create it if absent, replace a
/// previous build's, and once it succeeds read the digests it reported. A
/// succeeded Job whose result is gone keeps the digest already recorded for
/// this build, or runs again when there is none.
async fn reconcile_digest(
    ctx: &Context,
    vmimage: &str,
    artifact: &BuildArtifactStatus,
    declared: Option<&digest::DeclaredChecksum>,
    previous: Option<&BuildArtifactStatus>,
) -> Result<digest::DigestOutcome> {
    let Some(uid) = artifact.os_artifact_uid.as_deref() else {
        return Ok(digest::DigestOutcome::Running);
    };
    let job_name = digest::digest_job_name(&artifact.os_artifact_ref);
    let desired = || {
        digest::build_digest_job(&digest::DigestJobInputs {
            job_name: &job_name,
            namespace: &ctx.build_namespace,
            vmimage,
            image: &ctx.helper_image,
            artifact,
            os_artifact_uid: uid,
            sha512: declared.is_some_and(|d| d.algorithm == digest::ChecksumAlgorithm::Sha512),
            tolerations: &ctx.scheduling.tolerations,
        })
    };
    let (job, message) = match ensure_job(ctx, &job_name, uid, "digest", desired).await? {
        JobState::Created | JobState::Replacing => return Ok(digest::DigestOutcome::Running),
        JobState::Live(job, message) => (job, message),
    };
    let outcome = digest::digest_outcome(&job, message.as_deref());
    if outcome != digest::DigestOutcome::ResultLost {
        return Ok(outcome);
    }
    let carryable = declared.is_none_or(|d| d.algorithm == digest::ChecksumAlgorithm::Sha256);
    if let Some(checksum) = digest::carried_digest(previous, uid).filter(|_| carryable) {
        return Ok(digest::DigestOutcome::Carried(checksum));
    }
    let jobs: Api<Job> = Api::namespaced(ctx.client.clone(), &ctx.build_namespace);
    jobs.delete(&job_name, &DeleteParams::background()).await?;
    Ok(outcome)
}

/// Drive the pre-lay Job for a `Ready` raw build (ADR-0113): create it if
/// absent, replace a previous build's, and once it succeeds read the digest
/// it reported. `declared` is the source's checksum, verified first.
async fn reconcile_prelay(
    ctx: &Context,
    vmimage: &str,
    artifact: &BuildArtifactStatus,
    disk_size_gib: u32,
    declared: Option<&str>,
    architecture: &Architecture,
) -> Result<prelay::PrelayOutcome> {
    let (Some(image), Some(uid)) = (
        ctx.prelay_image.as_deref(),
        artifact.os_artifact_uid.as_deref(),
    ) else {
        return Ok(prelay::PrelayOutcome::Running);
    };
    let job_name = prelay::prelay_job_name(&artifact.os_artifact_ref);
    let desired = || {
        prelay::build_prelay_job(&prelay::PrelayJobInputs {
            job_name: &job_name,
            namespace: &ctx.build_namespace,
            vmimage,
            image,
            artifact,
            os_artifact_uid: uid,
            disk_size_gib,
            verify_checksum: declared,
            tolerations: &ctx.scheduling.tolerations,
            node_selector: &ctx.scheduling.node_selector,
            architecture,
        })
    };
    Ok(
        match ensure_job(ctx, &job_name, uid, "pre-lay", desired).await? {
            JobState::Created | JobState::Replacing => prelay::PrelayOutcome::Running,
            JobState::Live(job, message) => prelay::prelay_outcome(&job, message.as_deref()),
        },
    )
}

fn job_succeeded(job: &Job) -> bool {
    job.status.as_ref().and_then(|s| s.succeeded).unwrap_or(0) > 0
}

/// The termination message of a helper Job's successful pod, if any.
async fn push_termination_message(ctx: &Context, job_name: &str) -> Result<Option<String>> {
    let pods: Api<Pod> = Api::namespaced(ctx.client.clone(), &ctx.build_namespace);
    let list = pods
        .list(&ListParams::default().labels(&format!("{JOB_NAME_LABEL}={job_name}")))
        .await?;
    Ok(list.items.iter().find_map(|pod| {
        pod.status
            .as_ref()?
            .container_statuses
            .as_ref()?
            .iter()
            .find_map(|c| {
                let t = c.state.as_ref()?.terminated.as_ref()?;
                (t.exit_code == 0).then(|| t.message.clone()).flatten()
            })
    }))
}

/// `error_policy` invoked on `reconcile` failure.
pub fn error_policy(_image: Arc<VMImage>, err: &Error, _ctx: Arc<Context>) -> Action {
    warn!(error = %err, "imagebuilder vmimage reconcile error policy fired");
    requeue_on_error()
}

/// Server-side apply the image builder's part of `status`: the build and,
/// for a build that carries an enclave image, its measurements. Applying
/// without `enclave` removes measurements this field manager set before, so
/// they never outlive the build they belong to (ADR-0197 Decision 2).
async fn patch_vmimage_status(
    ctx: &Context,
    name: &str,
    build_artifact: BuildArtifactStatus,
    enclave: Option<&EnclaveMeasurements>,
) -> Result<()> {
    let status = VMImageStatus {
        build_artifact: Some(build_artifact),
        enclave_measurements: enclave.cloned(),
        ..VMImageStatus::default()
    };
    let api: Api<VMImage> = Api::all(ctx.client.clone());
    apply_status(&api, name, FIELD_MANAGER_IMAGEBUILDER, &status, true).await?;
    Ok(())
}

#[cfg(test)]
#[path = "vmimage_tests.rs"]
mod vmimage_tests;
