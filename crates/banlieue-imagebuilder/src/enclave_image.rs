// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! The enclave image a `VMImage`'s `ec2` build carries (ADR-0197 Decision
//! 2): pulled by digest and measured **before** the build, added to the
//! build's bundles only when it passed, and recorded on
//! `status.enclaveMeasurements` for the build it belongs to.
//!
//! - **Which images.** Only a `VMImage` with an `ec2` source and
//!   `spec.enclaveImage` ([`enclave_image_to_build`]). Every other image
//!   builds exactly as before.
//! - **The pull.** The same digest kairos-operator unpacks into the build,
//!   read with [`banlieue_oci::Client::pull_image_file`]: a
//!   single-architecture image manifest, one `tar` or `tar+gzip` layer
//!   holding only [`EIF_PATH_IN_IMAGE`] and its parent directories, at most
//!   [`MAX_EIF_BYTES`], every digest checked. Anonymous, because
//!   kairos-operator unpacks `spec.artifacts.bundles` anonymously too (its
//!   bundle init containers get no registry credentials, unlike
//!   `image.ref`), so the measuring pull and the building pull read the
//!   same repository as the same identity. A repository the build could not
//!   read is refused here first.
//! - **The measurement.** [`crate::eif::measure`] in the same pass, then the
//!   architecture check against `spec.architecture`.
//! - **Reuse.** Measurements already recorded for the same digest-pinned
//!   reference are kept rather than pulled again: the bytes are content
//!   addressed, and only this controller's ServiceAccount may write them.
//! - **Failure.** A refusal (the shape, the EIF, the architecture, a digest)
//!   is [`REASON_ENCLAVE_IMAGE_REFUSED`], `Failed`, until the `VMImage`
//!   changes; a registry that cannot be reached is
//!   [`REASON_ENCLAVE_IMAGE_UNAVAILABLE`], `Pending`, retried. Neither starts
//!   a build.

use std::time::Duration;

use banlieue_api::banlieue::{
    Architecture, BuildArtifactKind, BuildArtifactPhase, BuildArtifactStatus, EnclaveMeasurements,
    VMImageSpec, VMImageStatus,
};
use banlieue_oci::{Client, Credentials, Reference};

use crate::eif::{self, EifError};
use crate::reconciler::vmimage::CloudGuests;

/// Where the EIF sits in the enclave image, relative to its root (the
/// guest opens `/usr/share/banlieue/enclave/enclave.eif`).
pub const EIF_PATH_IN_IMAGE: &str = "usr/share/banlieue/enclave/enclave.eif";

/// Largest EIF accepted: 2 GiB. An EIF is a kernel and the application's
/// root filesystem as a ramdisk, loaded whole into the enclave's memory and
/// shipped inside the image's read-only `/usr`, whose partition is a few
/// GiB; phase 0's smallest was about 10 MiB.
pub const MAX_EIF_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// How long one pull and measurement may take before it is reported as
/// unavailable and retried. 2 GiB at a slow 10 MiB/s is under four minutes.
pub const ENCLAVE_PULL_TIMEOUT: Duration = Duration::from_secs(600);

/// `buildArtifact.reason` when the enclave image is not one banlieue
/// accepts: an index, a layer holding anything but the EIF, an EIF that
/// does not parse or is for another architecture, a digest mismatch, or a
/// reference without a registry host.
pub const REASON_ENCLAVE_IMAGE_REFUSED: &str = "EnclaveImageRefused";

/// `buildArtifact.reason` when the enclave image's registry could not be
/// read (transport, authentication, a registry error); retried.
pub const REASON_ENCLAVE_IMAGE_UNAVAILABLE: &str = "EnclaveImageUnavailable";

/// Why an enclave image was not measured.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnclaveImageError {
    /// The image or its EIF is not accepted; nothing changes until the
    /// `VMImage` does.
    Refused(String),
    /// The registry could not be read; worth retrying.
    Unavailable(String),
}

impl EnclaveImageError {
    /// The `buildArtifact.reason` for this failure.
    #[must_use]
    pub fn reason(&self) -> &'static str {
        match self {
            Self::Refused(_) => REASON_ENCLAVE_IMAGE_REFUSED,
            Self::Unavailable(_) => REASON_ENCLAVE_IMAGE_UNAVAILABLE,
        }
    }

    /// Whether retrying could change the outcome.
    #[must_use]
    pub fn is_transient(&self) -> bool {
        matches!(self, Self::Unavailable(_))
    }

    fn detail(&self) -> &str {
        match self {
            Self::Refused(m) | Self::Unavailable(m) => m,
        }
    }
}

/// The enclave image this build carries: `spec.enclaveImage`, only for an
/// image with an `ec2` source (admission refuses it on any other).
#[must_use]
pub fn enclave_image_to_build(guests: CloudGuests, spec: &VMImageSpec) -> Option<&str> {
    spec.enclave_image.as_deref().filter(|_| guests.ec2)
}

/// Measurements already recorded for exactly `reference`, which stay valid
/// for it: the reference pins the bytes by digest.
#[must_use]
pub fn recorded_measurements(
    status: Option<&VMImageStatus>,
    reference: &str,
) -> Option<EnclaveMeasurements> {
    status
        .and_then(|s| s.enclave_measurements.as_ref())
        .filter(|m| m.image == reference && m.validate().is_ok())
        .cloned()
}

/// Sort a pull failure into a refusal or an outage.
#[must_use]
pub fn classify(err: &banlieue_oci::Error) -> EnclaveImageError {
    use banlieue_oci::Error as E;
    let text = err.to_string();
    match err {
        E::Reference(_) | E::Manifest(_) | E::Layer(_) | E::DigestMismatch { .. } => {
            EnclaveImageError::Refused(text)
        }
        E::Registry { .. } | E::Auth(_) | E::Tls(_) | E::Http(_) | E::Io(_) => {
            EnclaveImageError::Unavailable(text)
        }
    }
}

/// Turn a measured EIF into the status record, refusing one for another
/// architecture than `architecture`.
///
/// # Errors
/// [`EnclaveImageError::Refused`] for a measurement error, an architecture
/// mismatch, or a record the API server would refuse.
pub fn accept_measurement(
    reference: &str,
    measured: Result<eif::EifMeasurement, EifError>,
    architecture: &Architecture,
) -> Result<EnclaveMeasurements, EnclaveImageError> {
    let measured = measured.map_err(|e| EnclaveImageError::Refused(e.to_string()))?;
    eif::check_architecture(&measured, architecture)
        .map_err(|e| EnclaveImageError::Refused(e.to_string()))?;
    let status = measured.to_status(reference);
    status.validate().map_err(EnclaveImageError::Refused)?;
    Ok(status)
}

/// Pull `reference` with `client` and measure its EIF.
///
/// # Errors
/// [`EnclaveImageError`] as the module documentation sorts it.
pub async fn measure_with(
    client: &Client,
    reference: &str,
    architecture: &Architecture,
) -> Result<EnclaveMeasurements, EnclaveImageError> {
    let parsed = Reference::parse(reference).map_err(|e| classify(&e))?;
    let pulled = client
        .pull_image_file(
            &parsed,
            EIF_PATH_IN_IMAGE,
            MAX_EIF_BYTES,
            |eif_file: &mut dyn std::io::Read| eif::measure(eif_file),
        )
        .await
        .map_err(|e| classify(&e))?;
    accept_measurement(reference, pulled.value, architecture)
}

/// Pull and measure `reference` from its registry, anonymously, over TLS
/// with the platform's roots, within [`ENCLAVE_PULL_TIMEOUT`].
///
/// # Errors
/// [`EnclaveImageError`] as the module documentation sorts it.
pub async fn measure_enclave_image(
    reference: &str,
    architecture: &Architecture,
) -> Result<EnclaveMeasurements, EnclaveImageError> {
    banlieue_oci::install_crypto_provider();
    let http = banlieue_oci::tls::http_client(None)
        .map_err(|e| EnclaveImageError::Unavailable(e.to_string()))?;
    let client = Client::new(http, Credentials::anonymous(), false);
    tokio::time::timeout(
        ENCLAVE_PULL_TIMEOUT,
        measure_with(&client, reference, architecture),
    )
    .await
    .unwrap_or_else(|_| {
        Err(EnclaveImageError::Unavailable(format!(
            "pulling {reference} took longer than {}s",
            ENCLAVE_PULL_TIMEOUT.as_secs()
        )))
    })
}

/// `status.buildArtifact` for a build not started because its enclave image
/// was not measured: `Failed` for a refusal, `Pending` while the registry
/// is retried.
#[must_use]
pub fn enclave_image_refused_status(
    os_artifact_name: &str,
    kind: BuildArtifactKind,
    reference: &str,
    err: &EnclaveImageError,
) -> BuildArtifactStatus {
    let phase = if err.is_transient() {
        BuildArtifactPhase::Pending
    } else {
        BuildArtifactPhase::Failed
    };
    BuildArtifactStatus {
        kind,
        reason: Some(err.reason().to_string()),
        phase,
        os_artifact_ref: os_artifact_name.to_string(),
        os_artifact_uid: None,
        pvc_ref: None,
        file: None,
        message: Some(format!(
            "enclaveImage {reference} was not measured, so nothing is built: {} (ADR-0197)",
            err.detail()
        )),
        checksum: None,
        oci_artifact: None,
        served: None,
        first_boot_sealing_layer: false,
        prelaid_disk_size_gi_b: None,
    }
}

#[cfg(test)]
#[path = "enclave_image_tests.rs"]
mod enclave_image_tests;
