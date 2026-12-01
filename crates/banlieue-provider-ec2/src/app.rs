// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! # `banlieue provider ec2` entry point
//!
//! Library form of the EC2 provider, invoked by the unified `banlieue`
//! binary (ADR-0004). [`run`] owns the full lifecycle: tracing, the rustls
//! crypto provider, kube client, health and metrics servers (ADR-0093,
//! ADR-0091), leader election, then the `Provider`, `EC2Machine` and
//! `VMImage` controllers through the SDK's instrumented [`run_controller`].
//! All are watch-driven: nothing here polls.
//!
//! There is no credentials Secret (ADR-0159). The provider exchanges its
//! projected ServiceAccount token, read from `--web-identity-token-file`
//! (`AWS_WEB_IDENTITY_TOKEN_FILE`), at STS for a fifteen-minute session of
//! the role each `Provider` names in `spec.connection.ec2` (ADR-0174
//! Decision 6).
//!
//! A third controller serves `VMImage`s with an `ec2` source: a `Template`
//! (a hand-published AMI ID) is read with `DescribeImages` and becomes a row
//! for this `Provider`; a `Url` source is published into an AMI by a Job in
//! the build namespace when `--publish-image` is given (ADR-0162 Decision 9).

use std::sync::Arc;

use anyhow::{Context as _, Result};
use banlieue_api::banlieue::{Provider, VMImage};
use banlieue_api::infrastructure::EC2Machine;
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
    DEFAULT_WEB_IDENTITY_TOKEN_FILE, Ec2ClientFactory, HttpClientFactory, SecretRef,
    install_default_crypto_provider,
};
use crate::context::{Context, PublishConfig};
use crate::metrics::SweepMetrics;
use crate::reconciler::publish_job::{
    DEFAULT_PUBLISHER_SERVICE_ACCOUNT, JobCredentials, LABEL_VMIMAGE, job_watch_selector,
};
use crate::reconciler::{ec2machine, image, provider};

const DEFAULT_LEADER_ELECTION_ID: &str = "banlieue-provider-ec2";
/// The namespace the image builder builds in (ADR-0016).
pub const DEFAULT_BUILD_NAMESPACE: &str = "banlieue-imagebuild";

/// This role's name: the OTLP `service.name` (ADR-0092) and the `role`
/// label of `banlieue_leader` (ADR-0091).
pub const ROLE: &str = "banlieue-provider-ec2";
/// Per-crate `tracing` directives layered on top of the base log level.
pub(crate) const LOG_DIRECTIVES: &[&str] = &["kube=warn"];

/// Command-line arguments for `banlieue provider ec2`.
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

    /// Also serve `EC2Machine`s in every namespace whose labels match this
    /// selector (ADR-0133). The operator renders it from
    /// `Provider.spec.namespaceSelector`. Unset means the home namespace only;
    /// never every namespace.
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
    /// exchanged at STS by `AssumeRoleWithWebIdentity` (ADR-0159, ADR-0174
    /// Decision 6). Re-read on every exchange: the kubelet rotates it.
    #[arg(
        long,
        env = "AWS_WEB_IDENTITY_TOKEN_FILE",
        default_value = DEFAULT_WEB_IDENTITY_TOKEN_FILE,
    )]
    pub web_identity_token_file: std::path::PathBuf,

    /// banlieue's own image, which the publish Job runs (`banlieue provider ec2
    /// image-publish`). Unset, a `VMImage` with an `ec2` `Url` source is not
    /// published (`PublishNotEnabled`); a `Template` source still works.
    /// `--import-image` is accepted for it: the operator passes every backend
    /// the image the provider runs under that name, as Azure takes it.
    #[arg(long, alias = "import-image", env = "BANLIEUE_PUBLISH_IMAGE")]
    pub publish_image: Option<String>,

    /// Taints the publish Jobs may tolerate (`key[=value]:Effect`,
    /// repeatable). Placement follows the artifacts PVC they mount.
    #[arg(long = "build-toleration", value_name = "KEY[=VALUE]:EFFECT")]
    pub build_toleration: Vec<String>,

    /// The namespace the image builder builds in and the publish Job runs in.
    #[arg(long, env = "BANLIEUE_BUILD_NAMESPACE", default_value = DEFAULT_BUILD_NAMESPACE)]
    pub build_namespace: String,

    /// The ServiceAccount the publish Job runs as; the publisher role's trust
    /// policy names it.
    #[arg(
        long,
        env = "BANLIEUE_PUBLISHER_SERVICE_ACCOUNT",
        default_value = DEFAULT_PUBLISHER_SERVICE_ACCOUNT,
    )]
    pub publisher_service_account: String,

    /// A Secret in the build namespace holding `accessKeyId` and
    /// `secretAccessKey`, for a publish Job that assumes the publisher role
    /// with an access key (experimental). Unset, the Job exchanges a projected
    /// ServiceAccount token.
    #[arg(long, env = "BANLIEUE_PUBLISH_CREDENTIALS_SECRET")]
    pub publish_credentials_secret: Option<String>,

    /// `<namespace>/<name>` of a Secret holding `accessKeyId` and
    /// `secretAccessKey`, used as the access key for a `Provider` that has no
    /// `credentialsRef` (the admission policy forbids one on ec2). Experimental
    /// and outside the CRD; unset, such a Provider uses the token exchange.
    #[arg(long, env = "BANLIEUE_ACCESS_KEY_SECRET")]
    pub access_key_secret: Option<String>,

    /// Optional subcommand. When absent, `run` starts the controllers; when
    /// `image-publish`, it runs one publish or delete and exits.
    #[command(subcommand)]
    pub command: Option<crate::image_publish::Ec2Command>,
}

/// Run the EC2 provider to completion.
///
/// # Errors
/// Returns an error if logging init, kube client construction, binding the
/// health or metrics port, or leader-lease acquisition fails.
pub async fn run(cli: Cli) -> Result<()> {
    if let Some(crate::image_publish::Ec2Command::ImagePublish(args)) = cli.command {
        return crate::image_publish::run(args, &cli.log_format, cli.log_level.as_deref()).await;
    }
    let token_file = cli.web_identity_token_file.clone();
    let default_key = cli
        .access_key_secret
        .as_deref()
        .map(SecretRef::parse)
        .transpose()
        .context("--access-key-secret")?;
    run_with_factory(cli, move |client| {
        let factory = HttpClientFactory::new(token_file).with_kube_client(client);
        Arc::new(match default_key {
            Some(secret) => factory.with_default_key_secret(secret),
            None => factory,
        })
    })
    .await
}

/// [`run`] with the EC2 client source supplied by the caller, built from the
/// kube client once it exists.
///
/// `run` passes the production [`HttpClientFactory`] (a projected token
/// exchanged at STS, ADR-0159). The only other caller is the local e2e
/// harness (`examples/local_provider.rs`), which supplies an operator's own
/// session because a kind cluster has no issuer STS trusts. The released
/// binary exposes no way to choose a different source.
///
/// # Errors
/// As [`run`].
pub async fn run_with_factory(
    cli: Cli,
    make_factory: impl FnOnce(kube::Client) -> Arc<dyn Ec2ClientFactory>,
) -> Result<()> {
    let telemetry = init_tracing(
        ROLE,
        &cli.log_format,
        cli.log_level.as_deref(),
        LOG_DIRECTIVES,
    )
    .context("initialising tracing")?;
    // Before any TLS: the kube client's, STS's and EC2's.
    install_default_crypto_provider();

    info!(
        version = env!("CARGO_PKG_VERSION"),
        namespace = ?cli.namespace,
        provider_name = ?cli.provider_name,
        leader_elect = !cli.no_leader_elect,
        token_file = %cli.web_identity_token_file.display(),
        "banlieue-provider-ec2 starting"
    );

    let client = build_client_with(cli.kubeconfig.as_deref().map(std::ffi::OsStr::new))
        .await
        .context("constructing kube client")?;

    // ADR-0131: never every namespace. The home namespace is `--namespace`,
    // else the namespace this provider runs in; ADR-0133 adds the namespaces
    // a label selector picks, for machines only.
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

    // Selector mode (ADR-0133): watch machines in every namespace and gate
    // each reconcile on a Namespace reflector the API server has already
    // filtered by the selector. An invalid selector fails startup here.
    let (gate, scope_changes) = start_gate(
        &client,
        scope.selector(),
        Some("--watch-namespace-selector"),
    )
    .await?;

    // Parsed once at startup: a malformed toleration must fail the process
    // rather than surface later as an unschedulable Job.
    let publish = publish_config(&cli)?;

    // The orphan sweep's counters (ADR-0158 Decision 5), served beside the
    // shared reconcile series.
    let sweep_metrics = SweepMetrics::default();
    sweep_metrics.register(&metrics);
    let ctx = Arc::new(
        Context::new(
            client.clone(),
            Some(namespace.clone()),
            make_factory(client.clone()),
            cli.provider_name.clone(),
        )
        .with_scope(scope.clone(), gate)
        .with_sweep_metrics(sweep_metrics)
        .with_publish(publish),
    );

    info!("starting Provider controller (class=ec2)");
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

    info!("starting EC2Machine controller");
    // EC2Machine follows the scope: the home namespace, or every namespace
    // behind the selector gate (ADR-0133). The Provider above never does.
    let machine_api: Api<EC2Machine> = scope.api(&client);
    let machine_ctrl = run_controller(
        Controller::new(machine_api, Config::default()).reconcile_all_on(scope_changes.trigger()),
        "EC2Machine",
        metrics.clone(),
        ec2machine::reconcile,
        requeue_error_policy,
        ctx.clone(),
    );

    info!("starting VMImage controller (class=ec2)");
    // VMImage is cluster-scoped; each reconcile writes only the rows of the
    // Providers this workload serves.
    let image_api: Api<VMImage> = Api::all(client.clone());
    // A publish or delete Job's change wakes the VMImage it belongs to.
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
        () = machine_ctrl => info!("EC2Machine controller stream ended"),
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
        credentials: match cli.publish_credentials_secret.as_deref() {
            Some(secret) if !secret.trim().is_empty() => JobCredentials::AccessKey {
                secret_name: secret.to_string(),
            },
            _ => JobCredentials::WebIdentity,
        },
    }))
}

/// The `VMImage` a publish or delete Job belongs to, from its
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
