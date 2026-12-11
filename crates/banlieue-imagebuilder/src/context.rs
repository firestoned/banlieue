// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Shared reconcile context for `banlieue-imagebuilder`.

use banlieue_provider_sdk::scheduling::BuildScheduling;
use kube::Client;

use crate::ec2_guest::Ec2GuestImages;
use crate::importer_image::ImporterImage;
use crate::reconciler::push::RegistryConfig;

/// Context passed into every reconcile call.
#[derive(Clone)]
pub struct Context {
    /// Kubernetes API client.
    pub client: Client,

    /// Namespace `OSArtifact` CRs (and their resulting artifacts PVCs) are
    /// created in. Every `VMImage` build lands here regardless of the
    /// `VMImage`'s own scope (VMImage is cluster-scoped) — this is also the
    /// namespace a provider's per-zone import Jobs must run in to mount the
    /// shared artifacts PVC (ADR-0010).
    pub build_namespace: String,

    /// Where build pods may run. Empty means no constraint (ADR-0016
    /// follow-up).
    pub scheduling: BuildScheduling,

    /// Image (and pull secrets) for `OSArtifact` `spec.importers[]`
    /// containers, e.g. the ISO-overlay materializer. Defaults to the public
    /// `busybox` image; overridable for clusters that pull from an internal
    /// mirror (ADR-0022 Decision #4).
    pub importer_image: ImporterImage,

    /// Where build artifacts are pushed for host-resident providers
    /// (ADR-0064). `None`: no registry configured, nothing is pushed.
    pub registry: Option<RegistryConfig>,

    /// Image for pre-lay Jobs (ADR-0113, `--prelay-image`). `None`: a
    /// `VMImage` asking for `spec.prelay` is refused.
    pub prelay_image: Option<String>,

    /// Image the digest Job runs (ADR-0010, amendment 2026-11-26): the
    /// banlieue image, the same one `--push-image` names for the push Job.
    pub helper_image: String,

    /// Digest-pinned OCI image carrying `banlieue-azure-guest`, unpacked
    /// into every build of a `VMImage` with an `azure` source through
    /// `spec.artifacts.bundles` (ADR-0171, `--azure-guest-image`). `None`:
    /// such a build is refused (`AzureGuestImageUnset`).
    pub azure_guest_image: Option<String>,

    /// Digest-pinned OCI images carrying `banlieue-ec2-guest`, one per
    /// architecture, unpacked into every build of a `VMImage` with an `ec2`
    /// source through `spec.artifacts.bundles` (ADR-0175 Decision 3 and its
    /// 2026-12-03 amendment: `--ec2-guest-image` for `amd64`,
    /// `--ec2-guest-image-arm64` for `arm64`). A build whose architecture has
    /// none is refused (`Ec2GuestImageUnset`).
    pub ec2_guest_images: Ec2GuestImages,

    /// StorageClass written to every `OSArtifact`'s `spec.volume`
    /// (ADR-0189, `--build-storage-class`). `None`: no `spec.volume`, the
    /// cluster default applies.
    pub build_storage_class: Option<String>,

    /// PVC holding the artifact store (ADR-0190, `--artifact-store-claim`).
    /// `None`: nothing is published to a store.
    pub artifact_store_claim: Option<String>,
}

impl Context {
    /// Construct a new [`Context`].
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        client: Client,
        build_namespace: String,
        scheduling: BuildScheduling,
        importer_image: ImporterImage,
        registry: Option<RegistryConfig>,
        prelay_image: Option<String>,
        helper_image: String,
        azure_guest_image: Option<String>,
        ec2_guest_images: Ec2GuestImages,
        build_storage_class: Option<String>,
        artifact_store_claim: Option<String>,
    ) -> Self {
        Self {
            client,
            build_namespace,
            scheduling,
            importer_image,
            registry,
            prelay_image,
            helper_image,
            azure_guest_image,
            ec2_guest_images,
            build_storage_class,
            artifact_store_claim,
        }
    }
}
