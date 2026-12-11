// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! # `banlieue imagebuilder` entry point
//!
//! This is the library form of the image-builder role, invoked by the
//! unified `banlieue` binary as `banlieue imagebuilder` (see ADR-0004).
//! [`run`] owns the full lifecycle:
//!
//! 1. Initialises structured logging via [`banlieue_provider_sdk::bootstrap`].
//! 2. Builds a [`kube::Client`] via [`banlieue_provider_sdk::client`].
//! 3. Starts the health server on `:health_port` (`/livez`, `/readyz`,
//!    ADR-0093) and the metrics server on `:metrics_port` (ADR-0091).
//! 4. (Unless `--no-leader-elect`) acquires the leader Lease before any
//!    reconciler runs; spawns a background renewer.
//! 5. Runs the [`kube::runtime::Controller`] for `VMImage` through the SDK's
//!    instrumented [`run_controller`].

use std::sync::Arc;

use anyhow::{Context as _, Result};
use banlieue_api::banlieue::VMImage;
use banlieue_provider_sdk::bootstrap::{
    Observability, init_tracing, shutdown_signal, start_observability,
};
use banlieue_provider_sdk::client::build_client;
use banlieue_provider_sdk::defaults::{
    DEFAULT_HEALTH_PORT, DEFAULT_LEADER_ELECTION_NAMESPACE, DEFAULT_METRICS_PORT,
};
use banlieue_provider_sdk::health::Election;
use banlieue_provider_sdk::leader::{self, LeaderConfig};
use banlieue_provider_sdk::runner::run_controller;
use banlieue_provider_sdk::scheduling::BuildScheduling;
use clap::{Args, Subcommand};
use kube::{
    Api,
    runtime::{Controller, watcher::Config},
};
use tracing::{info, warn};

use crate::file_digest::DigestArgs;
use crate::importer_image::ImporterImage;
use crate::oci_push::PushArgs;
use crate::reconciler::push::{CaBundle, CaBundleSource, DEFAULT_CA_BUNDLE_KEY, RegistryConfig};
use crate::reconciler::vmimage::ISO_OVERLAY_IMPORTER_IMAGE;
use crate::store_publish::PublishArgs;
use crate::{context::Context, reconciler::vmimage};

const DEFAULT_LEADER_ELECTION_ID: &str = "banlieue-imagebuilder";

/// This role's name: the OTLP `service.name` (ADR-0092) and the `role`
/// label of `banlieue_leader` (ADR-0091).
pub const ROLE: &str = "banlieue-imagebuilder";
// The namespace image builds run in. Deliberately NOT `banlieue-system`:
// kairos-operator's OSArtifact build pods require `privileged: true`, which
// `baseline` denies as well as `restricted`, so this namespace enforces
// `privileged` — no admission floor. Confining that exception keeps the
// control-plane namespace restricted (ADR-0016).
//
// Must match every other component's default: the imagebuilder creates the
// artifacts PVC here and each provider's import Job mounts it, and a PVC
// cannot be mounted across namespaces. A cross-crate test in the `banlieue`
// binary asserts the defaults agree.
use banlieue_provider_sdk::defaults::DEFAULT_BUILD_NAMESPACE;

/// Image the registry push Job runs: the banlieue image itself.
const DEFAULT_PUSH_IMAGE: &str =
    concat!("ghcr.io/firestoned/banlieue:v", env!("CARGO_PKG_VERSION"));

/// Image the pre-lay Job runs (ADR-0113, amendment 2026-11-04): the one
/// banlieue publishes for this version, built from `Dockerfile.prelay`.
const DEFAULT_PRELAY_IMAGE: &str = concat!(
    "ghcr.io/firestoned/banlieue-prelay:v",
    env!("CARGO_PKG_VERSION")
);

/// Per-crate `tracing` directives layered on top of the base log level.
const LOG_DIRECTIVES: &[&str] = &["kube=warn"];

/// Command-line arguments for `banlieue imagebuilder`.
#[derive(Debug, Args)]
pub struct Cli {
    /// One-shot subcommand. Without one, this runs the controller.
    #[command(subcommand)]
    pub command: Option<ImagebuilderCommand>,

    /// Namespace `OSArtifact` CRs (and the artifacts PVCs kairos-operator
    /// creates for them) are placed in. A provider's per-zone import Jobs
    /// must run in this same namespace to mount the shared artifacts PVC.
    /// Must NOT be `banlieue-system`: kairos-operator's build
    /// pods require `securityContext.privileged: true` (loop-device/mount
    /// operations building a raw disk image), which the `restricted` Pod
    /// Security level enforced on `banlieue-system` rejects outright.
    #[arg(
        long,
        env = "BANLIEUE_BUILD_NAMESPACE",
        default_value = DEFAULT_BUILD_NAMESPACE,
    )]
    pub build_namespace: String,

    /// PersistentVolumeClaim, in the build namespace, that holds the artifact
    /// store (ADR-0190): one gzipped copy of each built disk, served read-only
    /// to host-resident providers. Unset: nothing is published, and a
    /// `cloud-hypervisor` source uses the registry path (ADR-0064) as before.
    #[arg(long, env = "BANLIEUE_ARTIFACT_STORE_CLAIM", default_value = "")]
    pub artifact_store_claim: String,

    /// StorageClass of the artifacts volume every `OSArtifact` build gets
    /// (ADR-0189). Unset: no `spec.volume` is written and the cluster's
    /// default StorageClass applies, as before. Changing it never rebuilds an
    /// existing image: a claim keeps the class it was created with.
    #[arg(long, env = "BANLIEUE_BUILD_STORAGE_CLASS", default_value = "")]
    pub build_storage_class: String,

    /// Restrict build/import pods to nodes carrying these labels
    /// (`key=value`, repeatable).
    ///
    /// A privileged build pod escapes to its node regardless of namespace
    /// (ADR-0016), so pinning builds to dedicated nodes is what bounds an
    /// escape. Unset means no constraint.
    #[arg(long = "build-node-selector", value_name = "KEY=VALUE")]
    pub build_node_selector: Vec<String>,

    /// Tolerate these taints on build/import pods (`key[=value]:Effect`,
    /// repeatable), so a dedicated build node can be tainted to keep other
    /// workloads off it.
    #[arg(long = "build-toleration", value_name = "KEY[=VALUE]:EFFECT")]
    pub build_toleration: Vec<String>,

    /// Health server bind port.
    #[arg(long, env = "BANLIEUE_HEALTH_PORT", default_value_t = DEFAULT_HEALTH_PORT)]
    pub health_port: u16,

    /// Metrics server bind port: Prometheus `GET /metrics` (ADR-0091).
    #[arg(long, env = "BANLIEUE_METRICS_PORT", default_value_t = DEFAULT_METRICS_PORT)]
    pub metrics_port: u16,

    /// Log format: `json` for SIEM-friendly output, `text` for local dev.
    #[arg(long, env = "RUST_LOG_FORMAT", default_value = "text")]
    pub log_format: String,

    /// Log level (`error`, `warn`, `info`, `debug`, `trace`). Overrides
    /// `RUST_LOG`; ignored if both `RUST_LOG` and this flag are unset.
    #[arg(long, env = "BANLIEUE_LOG_LEVEL")]
    pub log_level: Option<String>,

    /// Disable leader election. Default is to elect a leader before running
    /// reconcilers so multiple replicas can run safely.
    #[arg(long, env = "BANLIEUE_NO_LEADER_ELECT", default_value_t = false)]
    pub no_leader_elect: bool,

    /// Namespace the leader-election Lease lives in.
    #[arg(
        long,
        env = "BANLIEUE_LEADER_ELECTION_NAMESPACE",
        default_value = DEFAULT_LEADER_ELECTION_NAMESPACE,
    )]
    pub leader_election_namespace: String,

    /// Lease object name.
    #[arg(
        long,
        env = "BANLIEUE_LEADER_ELECTION_ID",
        default_value = DEFAULT_LEADER_ELECTION_ID,
    )]
    pub leader_election_id: String,

    /// Holder identity. Falls back to `POD_NAME` / `HOSTNAME` / "unknown".
    #[arg(long, env = "BANLIEUE_LEADER_ELECTION_IDENTITY")]
    pub leader_election_identity: Option<String>,

    /// Image for `OSArtifact` `spec.importers[]` containers (e.g. the
    /// ISO-overlay materializer, ADR-0022 Decision #3), as a full reference
    /// (`repo[:tag][@sha256:digest]`). Override when nodes cannot reach the
    /// public default — e.g. an internal registry mirror (ADR-0022 Decision
    /// #4).
    #[arg(
        long,
        env = "BANLIEUE_BUILD_IMPORTER_IMAGE",
        default_value = ISO_OVERLAY_IMPORTER_IMAGE,
    )]
    pub build_importer_image: String,

    /// Secret used to pull `--build-importer-image` (repeatable). Also
    /// becomes the `OSArtifact`'s pod-wide `imagePullSecrets`, covering the
    /// main build container's image too when it comes from the same private
    /// or mirrored registry — Kubernetes pull secrets are always pod-scoped.
    #[arg(long = "build-importer-image-pull-secret", value_name = "NAME")]
    pub build_importer_image_pull_secrets: Vec<String>,

    /// OCI repository build artifacts are pushed to for host-resident
    /// providers, `registry/path` with no tag (ADR-0064). Unset means no
    /// push: a `cloud-hypervisor` `Url` source then reports that the
    /// registry is not configured.
    #[arg(long, env = "BANLIEUE_REGISTRY_REPOSITORY")]
    pub registry_repository: Option<String>,

    /// `kubernetes.io/basic-auth` Secret in the build namespace holding the
    /// push credentials. Unset pushes anonymously.
    #[arg(long, env = "BANLIEUE_REGISTRY_CREDENTIALS_SECRET")]
    pub registry_credentials_secret: Option<String>,

    /// Push over `http://`. Only for a registry on a private network or a
    /// test.
    #[arg(long, env = "BANLIEUE_REGISTRY_PLAIN_HTTP", default_value_t = false)]
    pub registry_plain_http: bool,

    /// Image the push Job and the digest Job run (ADR-0064; ADR-0010,
    /// amendment 2026-11-26). Defaults to the public banlieue image; a
    /// cluster that mirrors images sets this to the mirrored reference, or
    /// the Jobs cannot start. Read even without `--registry-repository`:
    /// every build is measured.
    #[arg(long, env = "BANLIEUE_PUSH_IMAGE", default_value = DEFAULT_PUSH_IMAGE)]
    pub push_image: String,

    /// ConfigMap in the build namespace holding a CA bundle (PEM) the push
    /// Job trusts besides the public roots, for a registry served by a
    /// private CA (ADR-0110). Exclusive with `--registry-ca-bundle-secret`.
    #[arg(
        long,
        env = "BANLIEUE_REGISTRY_CA_BUNDLE_CONFIG_MAP",
        conflicts_with = "registry_ca_bundle_secret"
    )]
    pub registry_ca_bundle_config_map: Option<String>,

    /// Secret in the build namespace holding that CA bundle instead.
    #[arg(long, env = "BANLIEUE_REGISTRY_CA_BUNDLE_SECRET")]
    pub registry_ca_bundle_secret: Option<String>,

    /// Key of the CA bundle within the ConfigMap or Secret. Defaults to
    /// `ca.crt`.
    #[arg(long, env = "BANLIEUE_REGISTRY_CA_BUNDLE_KEY")]
    pub registry_ca_bundle_key: Option<String>,

    /// Image the pre-lay Job runs for a `VMImage` with `spec.prelay`
    /// (ADR-0113): it must carry `prelay-kairos-raw.sh`, QEMU, OVMF,
    /// e2fsprogs, gdisk and util-linux (`Dockerfile.prelay` builds one), and
    /// the build nodes need `/dev/kvm`. Defaults to the image banlieue
    /// publishes for this version; a cluster that mirrors images sets the
    /// mirrored reference. Empty turns pre-laying off: such a `VMImage` then
    /// fails with `PrelayImageUnset`. Read it through [`prelay_image`].
    #[arg(long, env = "BANLIEUE_PRELAY_IMAGE", default_value = DEFAULT_PRELAY_IMAGE)]
    pub prelay_image: String,

    /// OCI image carrying the Azure guest helper, `banlieue-azure-guest`,
    /// unpacked into every build of a `VMImage` with an `azure` source
    /// (ADR-0171): `<repository>@sha256:<digest>`, pinned by digest or the
    /// imagebuilder refuses to start. Empty (the default): such a build fails
    /// with `AzureGuestImageUnset`. Read it through [`azure_guest_image`].
    #[arg(long, env = "BANLIEUE_AZURE_GUEST_IMAGE", default_value = "")]
    pub azure_guest_image: String,

    /// OCI image carrying the EC2 guest helper, `banlieue-ec2-guest`,
    /// unpacked into every build of a `VMImage` with an `ec2` source
    /// (ADR-0175): `<repository>@sha256:<digest>`, pinned by digest or the
    /// imagebuilder refuses to start. Empty (the default): such a build fails
    /// with `Ec2GuestImageUnset`. Read it through [`ec2_guest_image`].
    #[arg(long, env = "BANLIEUE_EC2_GUEST_IMAGE", default_value = "")]
    pub ec2_guest_image: String,

    /// The same for an `arm64` `VMImage` (ADR-0175, amendment 2026-12-03):
    /// the `aarch64` build of `banlieue-ec2-guest`, pinned by digest. An
    /// `ec2` build takes the bundle of its `spec.architecture`; empty (the
    /// default): an `arm64` one fails with `Ec2GuestImageUnset`. Read it
    /// through [`ec2_guest_image_arm64`].
    #[arg(long, env = "BANLIEUE_EC2_GUEST_IMAGE_ARM64", default_value = "")]
    pub ec2_guest_image_arm64: String,
}

/// Subcommands of `banlieue imagebuilder`.
#[derive(Debug, Subcommand)]
pub enum ImagebuilderCommand {
    /// Push one build artifact to an OCI registry and exit.
    ///
    /// Runs inside the Job the `VMImage` reconciler creates; not normally
    /// invoked by hand, though the flags are stable so a failed push can be
    /// reproduced.
    Push(PushArgs),

    /// Measure one build artifact's sha256 and exit (ADR-0010, amendment
    /// 2026-11-26).
    ///
    /// Runs inside the Job the `VMImage` reconciler creates once a build is
    /// `Ready`; the flags are stable, so a measurement can be reproduced by
    /// hand.
    Digest(DigestArgs),

    /// Gzip one build artifact into the artifact store and exit (ADR-0190).
    ///
    /// Runs inside the Job the `VMImage` reconciler creates once a build is
    /// `Ready` and an artifact store is configured; it reports a JSON result
    /// as its termination message and sweeps the store.
    Publish(PublishArgs),

    /// Serve the artifact store read-only over HTTP and run until stopped
    /// (ADR-0190). The pod behind the host providers' port-forward.
    ArtifactServe(crate::artifact_serve::Args),
}

/// The pre-lay image to run, or `None` when `--prelay-image` is empty
/// (pre-laying off, ADR-0113).
#[must_use]
pub fn prelay_image(cli: &Cli) -> Option<String> {
    let image = cli.prelay_image.trim();
    if image.is_empty() {
        return None;
    }
    Some(image.to_string())
}

/// The Azure guest helper image, or `None` when `--azure-guest-image` is
/// empty (ADR-0171).
///
/// # Errors
/// A reference that is not pinned by digest.
pub fn azure_guest_image(cli: &Cli) -> Result<Option<String>> {
    let image = cli.azure_guest_image.trim();
    if image.is_empty() {
        return Ok(None);
    }
    crate::azure_guest::validate_helper_image(image)
        .map_err(|e| anyhow::anyhow!("--azure-guest-image: {e}"))?;
    Ok(Some(image.to_string()))
}

/// The artifact store's claim name, or `None` when `--artifact-store-claim`
/// is empty or blank (ADR-0190).
#[must_use]
pub fn artifact_store_claim(cli: &Cli) -> Option<String> {
    let claim = cli.artifact_store_claim.trim();
    (!claim.is_empty()).then(|| claim.to_string())
}

/// The StorageClass for the artifacts volume, or `None` when
/// `--build-storage-class` is empty or blank (ADR-0189).
#[must_use]
pub fn build_storage_class(cli: &Cli) -> Option<String> {
    let class = cli.build_storage_class.trim();
    (!class.is_empty()).then(|| class.to_string())
}

/// The EC2 guest helper image, or `None` when `--ec2-guest-image` is empty
/// (ADR-0175).
///
/// # Errors
/// A reference that is not pinned by digest.
pub fn ec2_guest_image(cli: &Cli) -> Result<Option<String>> {
    pinned_ec2_guest_image(
        &cli.ec2_guest_image,
        crate::ec2_guest::FLAG_GUEST_IMAGE_AMD64,
    )
}

/// The `arm64` EC2 guest helper image, or `None` when
/// `--ec2-guest-image-arm64` is empty (ADR-0175, amendment 2026-12-03).
///
/// # Errors
/// A reference that is not pinned by digest.
pub fn ec2_guest_image_arm64(cli: &Cli) -> Result<Option<String>> {
    pinned_ec2_guest_image(
        &cli.ec2_guest_image_arm64,
        crate::ec2_guest::FLAG_GUEST_IMAGE_ARM64,
    )
}

fn pinned_ec2_guest_image(value: &str, flag: &str) -> Result<Option<String>> {
    let image = value.trim();
    if image.is_empty() {
        return Ok(None);
    }
    crate::ec2_guest::validate_helper_image(image).map_err(|e| anyhow::anyhow!("{flag}: {e}"))?;
    Ok(Some(image.to_string()))
}

/// The registry configuration from `cli`, if a repository is set.
///
/// # Errors
/// A malformed `--registry-repository`.
pub fn registry_config(cli: &Cli) -> Result<Option<RegistryConfig>> {
    let Some(repository) = cli.registry_repository.as_deref() else {
        return Ok(None);
    };
    let config = RegistryConfig::new(
        repository,
        cli.registry_credentials_secret.clone(),
        cli.registry_plain_http,
        cli.push_image.clone(),
    )
    .map_err(|e| anyhow::anyhow!("--registry-repository: {e}"))?;
    Ok(Some(match ca_bundle(cli)? {
        Some(ca) => config.with_ca_bundle(ca),
        None => config,
    }))
}

/// The CA bundle named by `--registry-ca-bundle-*`, if any.
///
/// # Errors
/// A key with no bundle to read it from, or a key that is not a plain file
/// name.
fn ca_bundle(cli: &Cli) -> Result<Option<CaBundle>> {
    let source = match (
        &cli.registry_ca_bundle_config_map,
        &cli.registry_ca_bundle_secret,
    ) {
        (Some(name), _) => CaBundleSource::ConfigMap(name.clone()),
        (None, Some(name)) => CaBundleSource::Secret(name.clone()),
        (None, None) if cli.registry_ca_bundle_key.is_some() => {
            anyhow::bail!(
                "--registry-ca-bundle-key needs --registry-ca-bundle-config-map or --registry-ca-bundle-secret"
            );
        }
        (None, None) => return Ok(None),
    };
    let key = cli
        .registry_ca_bundle_key
        .as_deref()
        .unwrap_or(DEFAULT_CA_BUNDLE_KEY);
    CaBundle::new(source, key)
        .map(Some)
        .map_err(|e| anyhow::anyhow!("--registry-ca-bundle-key: {e}"))
}

/// Run `banlieue-imagebuilder` to completion (until a shutdown signal or the
/// controller stream ends).
///
/// # Arguments
/// * `cli` - parsed `banlieue imagebuilder` arguments.
///
/// # Errors
/// Returns an error if logging init, kube client construction, binding the
/// health or metrics port, or leader-lease acquisition fails.
pub async fn run(cli: Cli) -> Result<()> {
    let telemetry = init_tracing(
        ROLE,
        &cli.log_format,
        cli.log_level.as_deref(),
        LOG_DIRECTIVES,
    )
    .context("initialising tracing")?;

    // One-shot roles exit when their work is done.
    match cli.command {
        Some(ImagebuilderCommand::Push(args)) => return crate::oci_push::run(args).await,
        Some(ImagebuilderCommand::Digest(args)) => return crate::file_digest::run(args).await,
        Some(ImagebuilderCommand::Publish(args)) => return crate::store_publish::run(args).await,
        Some(ImagebuilderCommand::ArtifactServe(args)) => {
            return crate::artifact_serve::run(args).await;
        }
        None => {}
    }

    info!(
        version = env!("CARGO_PKG_VERSION"),
        build_namespace = %cli.build_namespace,
        leader_elect = !cli.no_leader_elect,
        "banlieue-imagebuilder starting"
    );

    let client = build_client().await.context("constructing kube client")?;

    let leader_cfg = (!cli.no_leader_elect).then(|| build_leader_config(&cli));
    let election = leader_cfg
        .as_ref()
        .map_or(Election::Disabled, LeaderConfig::election);
    let Observability { metrics, readiness } =
        start_observability(ROLE, cli.health_port, cli.metrics_port, election)
            .await
            .context("starting health and metrics servers")?;

    leader::elect(client.clone(), leader_cfg, &readiness)
        .await
        .context("acquiring leader lease")?;

    // Parsed once at startup: a malformed selector must fail the process, not
    // silently schedule privileged builds anywhere (ADR-0016 follow-up).
    let scheduling = BuildScheduling::from_flags(&cli.build_node_selector, &cli.build_toleration)
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    if scheduling.is_unconstrained() {
        warn!(
            "no --build-node-selector set: privileged build pods may be scheduled \
             onto any node, including control-plane nodes"
        );
    }
    let importer_image = ImporterImage::from_flags(
        &cli.build_importer_image,
        &cli.build_importer_image_pull_secrets,
    );
    let registry = registry_config(&cli)?;
    match &registry {
        Some(r) => info!(repository = %r.repository, "registry push enabled"),
        None => info!("no --registry-repository: build artifacts are not pushed"),
    }
    let prelay_image = prelay_image(&cli);
    match &prelay_image {
        Some(image) => info!(%image, "pre-laying enabled (ADR-0113)"),
        None => info!("--prelay-image is empty: pre-laying is off"),
    }
    let azure_guest_image = azure_guest_image(&cli)?;
    match &azure_guest_image {
        Some(image) => info!(%image, "Azure guest helper image set (ADR-0171)"),
        None => info!("--azure-guest-image is empty: VMImages with an azure source cannot build"),
    }
    let ec2_guest_images = crate::ec2_guest::Ec2GuestImages {
        amd64: ec2_guest_image(&cli)?,
        arm64: ec2_guest_image_arm64(&cli)?,
    };
    match &ec2_guest_images.amd64 {
        Some(image) => info!(%image, "EC2 guest helper image (amd64) set (ADR-0175)"),
        None => info!("--ec2-guest-image is empty: amd64 VMImages with an ec2 source cannot build"),
    }
    match &ec2_guest_images.arm64 {
        Some(image) => info!(%image, "EC2 guest helper image (arm64) set (ADR-0175)"),
        None => info!(
            "--ec2-guest-image-arm64 is empty: arm64 VMImages with an ec2 source cannot build"
        ),
    }
    match artifact_store_claim(&cli) {
        Some(claim) => info!(%claim, "publishing to the artifact store (ADR-0190)"),
        None => info!("--artifact-store-claim is empty: nothing is published to a store"),
    }
    match build_storage_class(&cli) {
        Some(class) => info!(%class, "artifacts volumes use this StorageClass (ADR-0189)"),
        None => info!("--build-storage-class is empty: artifacts volumes use the cluster default"),
    }
    let ctx = Arc::new(Context::new(
        client.clone(),
        cli.build_namespace.clone(),
        scheduling,
        importer_image,
        registry,
        prelay_image,
        cli.push_image.clone(),
        azure_guest_image,
        ec2_guest_images,
        build_storage_class(&cli),
        artifact_store_claim(&cli),
    ));

    // VMImage is cluster-scoped — always watch every namespace.
    let image_api: Api<VMImage> = Api::all(client.clone());

    info!("starting VMImage build controller");
    let image_ctrl = run_controller(
        Controller::new(image_api, Config::default()),
        "VMImage",
        metrics.clone(),
        vmimage::reconcile,
        vmimage::error_policy,
        ctx,
    );

    readiness.controllers_started();

    tokio::select! {
        () = image_ctrl => {
            info!("VMImage controller stream ended");
        }
        _ = shutdown_signal() => {
            info!("shutdown signal received; releasing controller");
        }
    }

    telemetry.shutdown();
    Ok(())
}

/// Build a [`LeaderConfig`] from parsed CLI flags, filling the holder identity
/// from `--leader-election-identity` or the `POD_NAME` / `HOSTNAME` fallback.
fn build_leader_config(cli: &Cli) -> LeaderConfig {
    LeaderConfig::new(&cli.leader_election_namespace, &cli.leader_election_id)
        .with_identity(cli.leader_election_identity.clone())
}

#[cfg(test)]
#[path = "app_tests.rs"]
mod app_tests;
