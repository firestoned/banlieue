// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! # `banlieue provider cloud-hypervisor` entry point
//!
//! Runs **on the KVM host**, not in the cluster (ADR-0060). Everything that
//! names the host — which `Provider` it is, where guests' disks live, which
//! bridges exist, which kubeconfig to use — comes from the host-local config
//! file the bootstrap script writes (ADR-0062 Decision 4), so the flags here
//! are only process concerns: the config path, logging, health, metrics,
//! the lease.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context as _, Result};
use banlieue_api::banlieue::{Provider, VMImage};
use banlieue_api::common::LabelSelector;
use banlieue_api::infrastructure::CloudHypervisorMachine;
use banlieue_provider_sdk::bootstrap::{
    Observability, init_tracing, shutdown_signal, start_observability,
};
use banlieue_provider_sdk::client::build_client_with;
use banlieue_provider_sdk::defaults::{DEFAULT_HEALTH_PORT, DEFAULT_METRICS_PORT};
use banlieue_provider_sdk::health::Election;
use banlieue_provider_sdk::leader::{LeaderConfig, elect};
use banlieue_provider_sdk::naming::workload_name;
use banlieue_provider_sdk::reconciler::requeue_error_policy;
use banlieue_provider_sdk::runner::run_controller;
use banlieue_provider_sdk::scope::{
    ProviderScope, ScopeError, SharedServing, selector_to_string, start_gate,
};
use clap::{Args, Subcommand, ValueEnum};
use kube::runtime::{Controller, watcher::Config as WatchConfig};
use kube::{Api, Client};
use tracing::{info, warn};

use crate::host::RealHost;
use crate::host_config::{HostConfig, SignerChoice};
use crate::openbao::AudienceToken;
use crate::plan::UidLedger;
use crate::reconciler::{self, Context};
use crate::{attestation, provider, sys, systemd, token, vmimage};

/// Where the bootstrap script writes the host config.
pub const DEFAULT_CONFIG_PATH: &str = "/etc/banlieue/cloud-hypervisor.toml";

/// This role's name: the OTLP `service.name` (ADR-0092) and the `role`
/// label of `banlieue_leader` (ADR-0091).
pub const ROLE: &str = "banlieue-provider-cloud-hypervisor";

/// Per-crate `tracing` directives layered on top of the base log level.
const LOG_DIRECTIVES: &[&str] = &["kube=warn", "zbus=warn"];

/// Which systemd manager guests are started under.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum BusArg {
    /// The system manager. Production (ADR-0063).
    System,
    /// The calling user's manager. Development without root only: guests
    /// then run as that user, not as per-guest uids.
    Session,
}

impl From<BusArg> for systemd::Bus {
    fn from(b: BusArg) -> Self {
        match b {
            BusArg::System => Self::System,
            BusArg::Session => Self::Session,
        }
    }
}

/// Command-line arguments for `banlieue provider cloud-hypervisor`.
#[derive(Debug, Args)]
pub struct Cli {
    /// One-shot subcommand. Without one, this runs the provider.
    #[command(subcommand)]
    pub command: Option<ChCommand>,

    /// The host-local config (ADR-0062 Decision 4).
    #[arg(long, env = "BANLIEUE_CH_CONFIG", default_value = DEFAULT_CONFIG_PATH)]
    pub config: PathBuf,

    /// systemd manager to start guest units under.
    #[arg(long, env = "BANLIEUE_CH_BUS", value_enum, default_value_t = BusArg::System)]
    pub bus: BusArg,

    /// Health server bind port.
    #[arg(long, env = "BANLIEUE_HEALTH_PORT", default_value_t = DEFAULT_HEALTH_PORT)]
    pub health_port: u16,

    /// Metrics server bind port: Prometheus `GET /metrics` (ADR-0091).
    #[arg(long, env = "BANLIEUE_METRICS_PORT", default_value_t = DEFAULT_METRICS_PORT)]
    pub metrics_port: u16,

    /// Log format: `json` for SIEM-friendly output, `text` for local dev.
    #[arg(long, env = "RUST_LOG_FORMAT", default_value = "text")]
    pub log_format: String,

    /// Log level. Overrides `RUST_LOG`.
    #[arg(long, env = "BANLIEUE_LOG_LEVEL")]
    pub log_level: Option<String>,

    /// Disable leader election.
    #[arg(long, env = "BANLIEUE_NO_LEADER_ELECT", default_value_t = false)]
    pub no_leader_elect: bool,

    /// Holder identity. Falls back to `POD_NAME` / `HOSTNAME`.
    #[arg(long, env = "BANLIEUE_LEADER_ELECTION_IDENTITY")]
    pub leader_election_identity: Option<String>,
}

/// Subcommands of `banlieue provider cloud-hypervisor`.
#[derive(Debug, Subcommand)]
pub enum ChCommand {
    /// Pull one registry image into every storage class's cache, and exit.
    ///
    /// Runs in the import unit the `VMImage` reconciler starts (ADR-0064);
    /// the flags are stable so a failed import can be reproduced by hand.
    Import(crate::import::ImportArgs),
}

/// The Lease this host's provider holds: one host, one lease, so two copies
/// started on the same host by mistake do not both drive guests. Named as
/// the operator names this Provider's workload, because that is the Lease
/// its Role grants by name (ADR-0060 Decision 5); `class` is the Provider's
/// `providerClassRef`.
#[must_use]
pub fn leader_config(config: &HostConfig, class: &str, identity: Option<String>) -> LeaderConfig {
    let lease_name = workload_name(class, &config.provider.name);
    LeaderConfig::new(&config.provider.namespace, lease_name).with_identity(identity)
}

/// Watch only this host's `Provider`, narrowed server-side.
#[must_use]
pub fn provider_watch_config(config: &HostConfig) -> WatchConfig {
    banlieue_provider_sdk::reconciler::provider_watch_config(Some(&config.provider.name))
}

/// The scope this host serves, from its own `Provider.spec.namespaceSelector`
/// (ADR-0134 Decision 2): its home namespace always, plus the namespaces the
/// selector matches. An absent or empty selector means home only, never every
/// namespace (ADR-0133 Decision 11). Read once at startup.
///
/// # Errors
/// [`ScopeError`] when no home namespace can be determined (an empty one).
pub fn provider_scope(
    selector: Option<&LabelSelector>,
    home: &str,
) -> Result<ProviderScope, ScopeError> {
    let rendered = selector.and_then(selector_to_string);
    ProviderScope::resolve(Some(home), home, rendered.as_deref())
}

/// A client from the kubeconfig the host config names — never an ambient
/// `KUBECONFIG` or `~/.kube/config`, so the identity this process acts as
/// is exactly the one the bootstrap provisioned (ADR-0060 Decision 5).
pub(crate) async fn build_client(config: &HostConfig) -> Result<Client> {
    let path = &config.provider.kubeconfig;
    build_client_with(Some(path.as_os_str()))
        .await
        .with_context(|| format!("loading kubeconfig {}", path.display()))
}

/// Run the Cloud Hypervisor provider to completion.
///
/// # Errors
/// Returns an error if the host config is unusable, or if logging init,
/// the kube client, the systemd connection, binding the health or metrics
/// port, or the leader lease fails.
pub async fn run(cli: Cli) -> Result<()> {
    let telemetry = init_tracing(
        ROLE,
        &cli.log_format,
        cli.log_level.as_deref(),
        LOG_DIRECTIVES,
    )
    .context("initialising tracing")?;

    // One-shot roles exit when their work is done.
    if let Some(ChCommand::Import(args)) = cli.command {
        return crate::import::run(&cli.config, args).await;
    }

    // Fail at startup on a bad config, not on the first machine.
    let config = Arc::new(
        HostConfig::load(&cli.config)
            .with_context(|| format!("loading {}", cli.config.display()))?,
    );
    info!(
        version = env!("CARGO_PKG_VERSION"),
        provider = %config.provider.name,
        namespace = %config.provider.namespace,
        bus = ?cli.bus,
        "banlieue-provider-cloud-hypervisor starting"
    );

    let client = build_client(&config).await?;
    // Its own Provider names its class, from which the operator derived the
    // names it granted: the Lease below and the ServiceAccount the token
    // belongs to. A missing Provider is a configuration error; systemd
    // restarts the service to try again.
    let provider = Api::<Provider>::namespaced(client.clone(), &config.provider.namespace)
        .get(&config.provider.name)
        .await
        .with_context(|| {
            format!(
                "reading Provider {}/{}",
                config.provider.namespace, config.provider.name
            )
        })?;
    let class = provider.spec.provider_class_ref.name.clone();
    // The namespaces it serves besides home: read once, so changing the
    // selector needs a provider restart (ADR-0134 Decision 2).
    let scope = provider_scope(
        provider.spec.namespace_selector.as_ref(),
        &config.provider.namespace,
    )
    .context("resolving the namespaces this host serves")?;
    info!(scope = %scope.describe(), "serving");

    // Keep the credential alive (ADR-0060 Decision 5). Only a token FILE can
    // be renewed in place; a kubeconfig with the token inline keeps working
    // until it expires.
    match token::token_file_of(&config.provider.kubeconfig) {
        Ok(Some(path)) => {
            info!(path = %path.display(), "renewing the provider's token at half-life");
            tokio::spawn(token::renew_forever(
                client.clone(),
                path,
                token::DEFAULT_TOKEN_LIFETIME,
            ));
        }
        Ok(None) => warn!(
            kubeconfig = %config.provider.kubeconfig.display(),
            "kubeconfig embeds its token, so it cannot be renewed and will expire; \
             re-issue it with `banlieue bootstrap cloud-hypervisor-host`"
        ),
        Err(e) => warn!(error = %e, "cannot read the kubeconfig to find its token file"),
    }
    // Guests share the provider's gid so it can manage their files
    // (ADR-0063 Decision 5).
    let group = sys::effective_gid();
    // A guest's report wakes the machine reconciler (ADR-0065 Decision 5):
    // publishing GuestReady must not wait for the next periodic pass.
    let (report_wake, report_woken) = tokio::sync::mpsc::unbounded_channel();
    // A released device wakes the machines waiting for one (ADR-0136
    // Decision 8).
    let (device_wake, device_woken) = tokio::sync::mpsc::unbounded_channel();
    // A reservation or a release republishes the device capacity at once.
    let (capacity_wake, capacity_woken) = tokio::sync::mpsc::unbounded_channel();
    let mut host = RealHost::connect(cli.bus.into(), group)
        .await
        .context("connecting to systemd")?
        .with_report_wake(report_wake);
    // A host that opted in to attestation (ADR-0146) loads its CA once, here:
    // a missing, insecure or foreign-owned CA is a startup failure that says
    // what to fix, not a guest that fails later.
    // With the OpenBao signer (ADR-0193) there is no CA: the signer is built
    // from the section, and a token for another ServiceAccount than the one
    // its certificates name stops the provider here.
    if let Some(section) = &config.attestation {
        let signer: attestation::HostSigner = match section.signer() {
            Some(SignerChoice::OpenBao(bao)) => {
                let service_account =
                    attestation::provider_service_account(&class, &config.provider.name);
                let (sa_namespace, sa_name) = token::own_service_account(
                    &config.provider.kubeconfig,
                )
                .context("reading the provider's own ServiceAccount for the OpenBao signer")?;
                attestation::check_service_account(&service_account, &sa_name)?;
                let tokens =
                    AudienceToken::new(client.clone(), sa_namespace, sa_name, bao.audience.clone());
                let signer = attestation::openbao_signer(
                    bao,
                    section.certificate_ttl_secs,
                    &service_account,
                    tokens,
                )
                .context("building the OpenBao attestation signer")?;
                info!(
                    openbao = %bao.address,
                    uri_san = %signer.uri_san(),
                    "attestation signer ready (OpenBao signs, no CA on this host)"
                );
                Arc::new(signer).into()
            }
            _ => {
                let signer = attestation::load_signer(section, sys::effective_uid())
                    .context("loading the attestation CA")?;
                info!(ca = %signer.ca().common_name(), "attestation signer ready");
                signer.into()
            }
        };
        host = host.with_attestation(attestation::Signers::new(signer));
    }
    let lease = (!cli.no_leader_elect)
        .then(|| leader_config(&config, &class, cli.leader_election_identity.clone()));
    let election = lease
        .as_ref()
        .map_or(Election::Disabled, LeaderConfig::election);
    let Observability { metrics, readiness } =
        start_observability(ROLE, cli.health_port, cli.metrics_port, election)
            .await
            .context("starting health and metrics servers")?;

    elect(client.clone(), lease, &readiness)
        .await
        .context("acquiring leader lease")?;

    // Selector mode (ADR-0133 Decision 4): machines in every namespace, gated by
    // a Namespace reflector the API server has already filtered. An invalid
    // selector fails startup here, not later as a host that serves nothing.
    let (gate, scope_changes) = start_gate(
        &client,
        scope.selector(),
        Some("the Provider's namespaceSelector"),
    )
    .await?;

    let ctx = Arc::new(Context {
        client: client.clone(),
        config: config.clone(),
        host: Arc::new(host),
        group,
        uids: UidLedger::default(),
        serving: SharedServing::new(scope.clone(), gate),
        scope: scope.clone(),
        device_lock: tokio::sync::Mutex::new(()),
        device_wake: Some(device_wake),
        capacity_wake: Some(capacity_wake),
        moves: crate::moving::Moves::default(),
    });

    let provider_api: Api<Provider> = Api::namespaced(client.clone(), &config.provider.namespace);
    let capacity_changed = futures::stream::unfold(capacity_woken, |mut rx| async move {
        rx.recv().await.map(|()| ((), rx))
    });
    let provider_ctrl = run_controller(
        Controller::new(provider_api, provider_watch_config(&config))
            .reconcile_all_on(capacity_changed),
        "Provider",
        metrics.clone(),
        provider::reconcile,
        requeue_error_policy,
        ctx.clone(),
    );

    // Machines follow the scope: the home namespace, or every namespace behind
    // the selector gate (ADR-0134). The reconciler skips any whose providerRef
    // does not resolve to this host.
    let machine_api: Api<CloudHypervisorMachine> = scope.api(&client);
    // Reports are once per machine, when its install finishes, and the
    // controller dedups what is queued, so waking every machine is cheap and
    // needs no unstable `reconcile_on`.
    let woken = futures::stream::unfold(report_woken, |mut rx| async move {
        rx.recv().await.map(|()| ((), rx))
    });
    let device_released = futures::stream::unfold(device_woken, |mut rx| async move {
        rx.recv().await.map(|()| ((), rx))
    });
    let machine_ctrl = run_controller(
        Controller::new(machine_api, WatchConfig::default())
            .reconcile_all_on(woken)
            .reconcile_all_on(device_released)
            .reconcile_all_on(scope_changes.trigger()),
        "CloudHypervisorMachine",
        metrics.clone(),
        reconciler::reconcile,
        requeue_error_policy,
        ctx.clone(),
    );

    // VMImage is cluster-scoped: every image may name this provider class.
    let image_ctrl = run_controller(
        Controller::new(Api::<VMImage>::all(client.clone()), WatchConfig::default()),
        "VMImage",
        metrics.clone(),
        vmimage::reconcile,
        requeue_error_policy,
        ctx,
    );

    readiness.controllers_started();

    // Guests are systemd units, not children of this process: stopping the
    // provider leaves them running (ADR-0063).
    tokio::select! {
        () = provider_ctrl => info!("Provider controller stream ended"),
        () = machine_ctrl => info!("CloudHypervisorMachine controller stream ended"),
        () = image_ctrl => info!("VMImage controller stream ended"),
        _ = shutdown_signal() => info!("shutdown signal received; guests keep running"),
    }
    telemetry.shutdown();
    Ok(())
}

#[cfg(test)]
#[path = "app_tests.rs"]
mod app_tests;
