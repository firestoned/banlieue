// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! # `banlieue provider lambda-microvms` entry point
//!
//! Library form of the Lambda MicroVMs provider, invoked by the unified
//! `banlieue` binary (ADR-0004). [`run`] owns the full lifecycle: tracing,
//! the rustls crypto provider, kube client, health and metrics servers
//! (ADR-0093, ADR-0091), leader election, then the `Provider` and
//! `LambdaMicrovmMachine` controllers through the SDK's instrumented
//! [`run_controller`]. Both are watch-driven over the Kubernetes objects;
//! the service itself has no watch, so a machine is read again by requeue
//! (ADR-0169 Decision 3).
//!
//! There is no credentials Secret (ADR-0159). The provider exchanges its
//! projected ServiceAccount token, read from `--web-identity-token-file`
//! (`AWS_WEB_IDENTITY_TOKEN_FILE`), at STS for a fifteen-minute session of
//! the role each `Provider` names in `spec.connection.lambdaMicrovms`.
//!
//! A third controller serves `VMImage`s with a `lambda-microvms` source
//! ([`crate::reconciler::image`]): a `Template` image is read and recorded;
//! a `BuildContext` is published by a Job in the build namespace when
//! `--publish-image` is given (ADR-0169 Decision 5), and the Jobs' changes
//! wake the image they belong to.

use std::num::NonZeroU32;
use std::sync::Arc;

use anyhow::{Context as _, Result};
use banlieue_api::banlieue::{Provider, VMImage};
use banlieue_api::infrastructure::LambdaMicrovmMachine;
use banlieue_provider_sdk::bootstrap::{
    Observability, init_tracing, shutdown_signal, start_observability,
};
use banlieue_provider_sdk::client::build_client_with;
use banlieue_provider_sdk::defaults::{
    DEFAULT_HEALTH_PORT, DEFAULT_LEADER_ELECTION_NAMESPACE, DEFAULT_METRICS_PORT,
};
use banlieue_provider_sdk::health::Election;
use banlieue_provider_sdk::leader::{LeaderConfig, elect};
use banlieue_provider_sdk::reconciler::{provider_watch_config, requeue_error_policy};
use banlieue_provider_sdk::runner::run_controller;
use banlieue_provider_sdk::scope::{ProviderScope, start_gate};
use clap::Args;
use k8s_openapi::api::batch::v1::Job;
use kube::{
    Api, ResourceExt,
    runtime::{Controller, reflector::ObjectRef, watcher::Config},
};
use tracing::info;

use crate::client::{
    DEFAULT_WEB_IDENTITY_TOKEN_FILE, HttpClientFactory, LambdaMicrovmsClientFactory,
    install_default_crypto_provider,
};
use crate::context::{
    Context, DEFAULT_QUOTA_SERVICE_CODE, DEFAULT_QUOTA_UNIT_MIB, PublishConfig, QuotaConfig,
};
use crate::metrics::SweepMetrics;
use crate::pacer::{DEFAULT_LAUNCHES_PER_SECOND, LaunchPacer};
use crate::reconciler::publish_job::{
    DEFAULT_PUBLISHER_SERVICE_ACCOUNT, LABEL_VMIMAGE, job_watch_selector,
};
use crate::reconciler::{image, machine, provider};

const DEFAULT_LEADER_ELECTION_ID: &str = "banlieue-provider-lambda-microvms";

/// The namespace the image builder builds in and the image Jobs run in.
pub const DEFAULT_BUILD_NAMESPACE: &str = "banlieue-imagebuild";

/// This role's name: the OTLP `service.name` (ADR-0092) and the `role`
/// label of `banlieue_leader` (ADR-0091).
pub const ROLE: &str = "banlieue-provider-lambda-microvms";
/// Per-crate `tracing` directives layered on top of the base log level.
pub(crate) const LOG_DIRECTIVES: &[&str] = &["kube=warn"];

/// Command-line arguments for `banlieue provider lambda-microvms`.
#[derive(Debug, Args)]
pub struct Cli {
    /// Kubeconfig path, or a `KUBECONFIG`-style list. When set it wins over
    /// every other source; otherwise in-cluster config, then `~/.kube/config`.
    #[arg(long, env = "KUBECONFIG")]
    pub kubeconfig: Option<String>,

    /// Home namespace: where the provider reads its own `Provider`. Defaults
    /// to the namespace it runs in; never every namespace (ADR-0131).
    #[arg(long, env = "BANLIEUE_NAMESPACE")]
    pub namespace: Option<String>,

    /// Also serve `LambdaMicrovmMachine`s in every namespace whose labels
    /// match this selector (ADR-0133). The operator renders it from
    /// `Provider.spec.namespaceSelector`. Unset means the home namespace
    /// only; never every namespace.
    #[arg(long, env = "BANLIEUE_WATCH_NAMESPACE_SELECTOR")]
    pub watch_namespace_selector: Option<String>,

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

    /// Holder identity. Falls back to `POD_NAME` / `HOSTNAME`.
    #[arg(long, env = "BANLIEUE_LEADER_ELECTION_IDENTITY")]
    pub leader_election_identity: Option<String>,

    /// Restrict the Provider watch to a single object by name, narrowed
    /// **server-side** with a field selector. The operator always passes this
    /// (one process per Provider); unset means every Provider of this class.
    #[arg(long, env = "BANLIEUE_PROVIDER_NAME")]
    pub provider_name: Option<String>,

    /// The projected ServiceAccount token (audience `sts.amazonaws.com`)
    /// exchanged at STS by `AssumeRoleWithWebIdentity` (ADR-0159). Re-read
    /// on every exchange: the kubelet rotates it.
    #[arg(
        long,
        env = "AWS_WEB_IDENTITY_TOKEN_FILE",
        default_value = DEFAULT_WEB_IDENTITY_TOKEN_FILE,
    )]
    pub web_identity_token_file: std::path::PathBuf,

    /// `RunMicrovm` calls a second this process makes at most: the
    /// account's rate (5 by default, adjustable by AWS). Several processes
    /// in one account share the account's budget, so lower it for them.
    #[arg(
        long,
        env = "BANLIEUE_LAMBDA_MICROVMS_LAUNCHES_PER_SECOND",
        default_value_t = NonZeroU32::new(DEFAULT_LAUNCHES_PER_SECOND).unwrap_or(NonZeroU32::MIN),
    )]
    pub launches_per_second: NonZeroU32,

    /// The Service Quotas service code of the baseline-memory quotas.
    #[arg(
        long,
        env = "BANLIEUE_LAMBDA_MICROVMS_QUOTA_SERVICE_CODE",
        default_value = DEFAULT_QUOTA_SERVICE_CODE,
    )]
    pub quota_service_code: String,

    /// The quota code (`L-` and eight hex digits) of the `arm64`
    /// baseline-memory quota. AWS does not publish it: read it with
    /// `aws service-quotas list-service-quotas --service-code lambda`.
    /// Unset, an `arm64` `Provider` publishes no capacity.
    #[arg(long, env = "BANLIEUE_LAMBDA_MICROVMS_ARM64_MEMORY_QUOTA_CODE")]
    pub arm64_memory_quota_code: Option<String>,

    /// The quota code of the `amd64` (x86_64) baseline-memory quota, as
    /// `--arm64-memory-quota-code`.
    #[arg(long, env = "BANLIEUE_LAMBDA_MICROVMS_AMD64_MEMORY_QUOTA_CODE")]
    pub amd64_memory_quota_code: Option<String>,

    /// MiB in one unit of the baseline-memory quota (1024: the quota is in
    /// GB).
    #[arg(
        long,
        env = "BANLIEUE_LAMBDA_MICROVMS_QUOTA_UNIT_MIB",
        default_value_t = DEFAULT_QUOTA_UNIT_MIB,
    )]
    pub quota_unit_mib: u64,

    /// banlieue's own image, which the publish Job runs (`banlieue provider
    /// lambda-microvms publish-image`). Unset, a `VMImage` with a
    /// `BuildContext` source is not published (`PublishNotEnabled`); a
    /// `Template` source still works. `--import-image` is accepted for it:
    /// the operator passes every backend the image it runs under that name.
    #[arg(long, alias = "import-image", env = "BANLIEUE_PUBLISH_IMAGE")]
    pub publish_image: Option<String>,

    /// Taints the publish Jobs may tolerate (`key[=value]:Effect`,
    /// repeatable).
    #[arg(long = "build-toleration", value_name = "KEY[=VALUE]:EFFECT")]
    pub build_toleration: Vec<String>,

    /// The namespace the publish, prune and delete Jobs run in.
    #[arg(long, env = "BANLIEUE_BUILD_NAMESPACE", default_value = DEFAULT_BUILD_NAMESPACE)]
    pub build_namespace: String,

    /// The ServiceAccount the publish Job runs as; the publisher role's
    /// trust policy names it.
    #[arg(
        long,
        env = "BANLIEUE_PUBLISHER_SERVICE_ACCOUNT",
        default_value = DEFAULT_PUBLISHER_SERVICE_ACCOUNT,
    )]
    pub publisher_service_account: String,
}

impl Cli {
    /// Where the baseline-memory quota is read, from the flags.
    #[must_use]
    pub fn quota_config(&self) -> QuotaConfig {
        let code = |c: &Option<String>| c.clone().filter(|c| !c.trim().is_empty());
        QuotaConfig {
            service_code: self.quota_service_code.clone(),
            arm64_code: code(&self.arm64_memory_quota_code),
            amd64_code: code(&self.amd64_memory_quota_code),
            unit_mib: self.quota_unit_mib,
        }
    }
}

/// Run the Lambda MicroVMs provider to completion.
///
/// # Errors
/// Returns an error if logging init, kube client construction, binding the
/// health or metrics port, or leader-lease acquisition fails.
pub async fn run(cli: Cli) -> Result<()> {
    let token_file = cli.web_identity_token_file.clone();
    run_with_factory(cli, move |_client| {
        Arc::new(HttpClientFactory::new(token_file))
    })
    .await
}

/// [`run`] with the Lambda MicroVMs client source supplied by the caller,
/// built from the kube client once it exists. `run` passes the production
/// [`HttpClientFactory`]; a local e2e harness may supply an operator's own
/// session, since a kind cluster has no issuer STS trusts. The released
/// binary exposes no way to choose a different source.
///
/// # Errors
/// As [`run`].
pub async fn run_with_factory(
    cli: Cli,
    make_factory: impl FnOnce(kube::Client) -> Arc<dyn LambdaMicrovmsClientFactory>,
) -> Result<()> {
    let telemetry = init_tracing(
        ROLE,
        &cli.log_format,
        cli.log_level.as_deref(),
        LOG_DIRECTIVES,
    )
    .context("initialising tracing")?;
    // Before any TLS: the kube client's, STS's and Lambda's.
    install_default_crypto_provider();

    info!(
        version = env!("CARGO_PKG_VERSION"),
        namespace = ?cli.namespace,
        provider_name = ?cli.provider_name,
        leader_elect = !cli.no_leader_elect,
        launches_per_second = cli.launches_per_second.get(),
        token_file = %cli.web_identity_token_file.display(),
        "banlieue-provider-lambda-microvms starting"
    );

    let client = build_client_with(cli.kubeconfig.as_deref().map(std::ffi::OsStr::new))
        .await
        .context("constructing kube client")?;

    // ADR-0131: never every namespace. ADR-0133 adds the namespaces a label
    // selector picks, for machines only.
    let scope = ProviderScope::resolve(
        cli.namespace.as_deref(),
        client.default_namespace(),
        cli.watch_namespace_selector.as_deref(),
    )
    .context("resolving the namespace to serve")?;
    let namespace = scope.home().to_string();
    info!(scope = %scope.describe(), "serving Providers in the home namespace, machines in");
    let leader_cfg = (!cli.no_leader_elect).then(|| build_leader_config(&cli));
    let election = leader_cfg
        .as_ref()
        .map_or(Election::Disabled, LeaderConfig::election);
    let Observability { metrics, readiness } =
        start_observability(ROLE, cli.health_port, cli.metrics_port, election)
            .await
            .context("starting health and metrics servers")?;

    elect(client.clone(), leader_cfg, &readiness)
        .await
        .context("acquiring leader lease")?;

    let (gate, scope_changes) = start_gate(
        &client,
        scope.selector(),
        Some("--watch-namespace-selector"),
    )
    .await?;

    // Parsed once at startup: a malformed toleration must fail the process
    // rather than surface later as an unschedulable Job.
    let publish = publish_config(&cli)?;

    let sweep_metrics = SweepMetrics::default();
    sweep_metrics.register(&metrics, &crate::metrics::SWEEP_METRIC_NAMES);
    let ctx = Arc::new(
        Context::new(
            client.clone(),
            Some(namespace.clone()),
            make_factory(client.clone()),
            cli.provider_name.clone(),
        )
        .with_scope(scope.clone(), gate)
        .with_sweep_metrics(sweep_metrics)
        .with_pacer(LaunchPacer::new(cli.launches_per_second))
        .with_quota(cli.quota_config())
        .with_publish(publish),
    );

    info!("starting Provider controller (class=lambda-microvms)");
    let provider_api: Api<Provider> = Api::namespaced(client.clone(), &namespace);
    let provider_ctrl = run_controller(
        Controller::new(
            provider_api,
            provider_watch_config(cli.provider_name.as_deref()),
        ),
        "Provider",
        metrics.clone(),
        provider::reconcile,
        requeue_error_policy,
        ctx.clone(),
    );

    info!("starting LambdaMicrovmMachine controller");
    let machine_api: Api<LambdaMicrovmMachine> = scope.api(&client);
    let machine_ctrl = run_controller(
        Controller::new(machine_api, Config::default()).reconcile_all_on(scope_changes.trigger()),
        "LambdaMicrovmMachine",
        metrics.clone(),
        machine::reconcile,
        requeue_error_policy,
        ctx.clone(),
    );

    info!("starting VMImage controller (class=lambda-microvms)");
    // VMImage is cluster-scoped; each reconcile writes only the rows of the
    // Providers this workload serves. A publish, prune or delete Job's
    // change wakes the VMImage it belongs to.
    let image_api: Api<VMImage> = Api::all(client.clone());
    let image_ctrl = run_controller(
        match ctx.publish.as_ref() {
            Some(publish) => Controller::new(image_api, Config::default()).watches(
                Api::<Job>::namespaced(client.clone(), &publish.build_namespace),
                Config::default().labels(&job_watch_selector()),
                vmimage_ref_from_job,
            ),
            None => Controller::new(image_api, Config::default()),
        },
        "VMImage",
        metrics.clone(),
        image::reconcile,
        requeue_error_policy,
        ctx,
    );

    readiness.controllers_started();

    tokio::select! {
        () = provider_ctrl => info!("Provider controller stream ended"),
        () = machine_ctrl => info!("LambdaMicrovmMachine controller stream ended"),
        () = image_ctrl => info!("VMImage controller stream ended"),
        _ = shutdown_signal() => info!("shutdown signal received; releasing controllers"),
    }
    telemetry.shutdown();
    Ok(())
}

/// The publish settings the flags describe, or `None` when no publish image
/// is given: publishing stays off.
///
/// # Errors
/// Returns an error if a `--build-toleration` is malformed: it fails the
/// process at startup rather than surfacing as an unschedulable Job.
pub fn publish_config(cli: &Cli) -> Result<Option<PublishConfig>> {
    let tolerations = banlieue_provider_sdk::scheduling::parse_tolerations(&cli.build_toleration)
        .map_err(|e| anyhow::anyhow!("--build-toleration: {e}"))?;
    let Some(image) = cli
        .publish_image
        .as_deref()
        .filter(|i| !i.trim().is_empty())
    else {
        return Ok(None);
    };
    Ok(Some(PublishConfig {
        image: image.to_string(),
        build_namespace: cli.build_namespace.clone(),
        service_account: cli.publisher_service_account.clone(),
        tolerations,
    }))
}

/// The `VMImage` a publish, prune or delete Job belongs to, from its
/// [`LABEL_VMIMAGE`] label. `VMImage` is cluster-scoped, so the name is a
/// complete reference. A Job without the label maps to nothing.
#[must_use]
pub fn vmimage_ref_from_job(job: Job) -> Option<ObjectRef<VMImage>> {
    job.labels()
        .get(LABEL_VMIMAGE)
        .map(|name| ObjectRef::new(name))
}

/// Build a [`LeaderConfig`] from parsed CLI flags.
fn build_leader_config(cli: &Cli) -> LeaderConfig {
    LeaderConfig::new(&cli.leader_election_namespace, &cli.leader_election_id)
        .with_identity(cli.leader_election_identity.clone())
}

#[cfg(test)]
#[path = "app_tests.rs"]
mod app_tests;
