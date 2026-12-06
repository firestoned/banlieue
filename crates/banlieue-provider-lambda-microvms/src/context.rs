// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Shared reconcile context for the Lambda MicroVMs provider.

use std::sync::Arc;

use banlieue_api::banlieue::Architecture;
use banlieue_api::common::ProviderReference;
use banlieue_provider_sdk::scope::{NamespaceGate, ProviderScope, SharedServing};
use k8s_openapi::api::core::v1::Toleration;
use kube::Client;
use kube::runtime::controller::Action;

use crate::client::LambdaMicrovmsClientFactory;
use crate::metrics::SweepMetrics;
use crate::pacer::LaunchPacer;

/// When each `Provider`'s orphan sweep last ran (ADR-0158 Decision 5): the
/// shared clock of every cloud provider.
pub use banlieue_cloud::sweep::SweepClock;

/// The Service Quotas service code the baseline-memory quota is read under,
/// as the client's live tier reads it.
pub const DEFAULT_QUOTA_SERVICE_CODE: &str = "lambda";

/// MiB in one unit of the baseline-memory quota. The service's limits page
/// gives the quota in GB (800 GB by default, 2,048 GB in some regions) and
/// counts a 2 GB MicroVM as 2 of them, so one unit is 1,024 MiB of the
/// sizes banlieue names in MiB. Configurable because the quota's unit is not
/// documented in the API.
pub const DEFAULT_QUOTA_UNIT_MIB: u64 = 1024;

/// Where the baseline-memory quota is read (ADR-0169 Decision 6). The quota
/// codes are not published by AWS (roadmap 25 phase 0), so they come from
/// configuration; an architecture with no code publishes no capacity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuotaConfig {
    /// The Service Quotas service code ([`DEFAULT_QUOTA_SERVICE_CODE`]).
    pub service_code: String,
    /// The quota code of the `arm64` baseline-memory quota, if known.
    pub arm64_code: Option<String>,
    /// The quota code of the `amd64` (x86_64) baseline-memory quota, if
    /// known.
    pub amd64_code: Option<String>,
    /// MiB in one quota unit ([`DEFAULT_QUOTA_UNIT_MIB`]).
    pub unit_mib: u64,
}

impl Default for QuotaConfig {
    fn default() -> Self {
        Self {
            service_code: DEFAULT_QUOTA_SERVICE_CODE.to_string(),
            arm64_code: None,
            amd64_code: None,
            unit_mib: DEFAULT_QUOTA_UNIT_MIB,
        }
    }
}

impl QuotaConfig {
    /// The quota code of `architecture`, when configured.
    #[must_use]
    pub fn code_for(&self, architecture: &Architecture) -> Option<&str> {
        match architecture {
            Architecture::Arm64 => self.arm64_code.as_deref(),
            Architecture::Amd64 => self.amd64_code.as_deref(),
        }
    }
}

/// What publishing a `VMImage`'s build context needs besides the
/// `Provider`'s own settings (ADR-0169 Decision 5): the Job's image, where
/// it runs and who it runs as.
#[derive(Clone, Debug, PartialEq)]
pub struct PublishConfig {
    /// banlieue's own image, which runs `publish-image`.
    pub image: String,
    /// The build namespace the Job runs in.
    pub build_namespace: String,
    /// The ServiceAccount the Job runs as.
    pub service_account: String,
    /// Taints the Job may tolerate.
    pub tolerations: Vec<Toleration>,
}

/// Context passed into every reconcile call.
#[derive(Clone)]
pub struct Context {
    /// Kubernetes API client.
    pub client: Client,
    /// Optional namespace scope: `Some` for single-namespace, `None` for
    /// cluster-wide watches.
    pub namespace: Option<String>,
    /// Builds a Lambda MicroVMs client from a `Provider`. Held as
    /// `Arc<dyn ...>` so reconciles clone it cheaply and tests can inject
    /// the in-memory fake.
    pub lambda: Arc<dyn LambdaMicrovmsClientFactory>,
    /// When set, this process serves only the named `Provider` (the operator
    /// runs one process per Provider).
    pub provider_name: Option<String>,
    /// The orphan sweep's cadence, per `Provider`.
    pub sweep_clock: Arc<SweepClock>,
    /// The orphan sweep's counters; registered at startup, unregistered
    /// (recording into nothing scraped) in tests.
    pub sweep_metrics: SweepMetrics,
    /// Spaces this process's launches to the account's `RunMicrovm` rate.
    pub pacer: Arc<LaunchPacer>,
    /// Where the baseline-memory quota is read.
    pub quota: QuotaConfig,
    /// Publishing settings; `None` leaves `BuildContext` sources
    /// unpublished (`PublishNotEnabled`).
    pub publish: Option<PublishConfig>,
    /// What this provider serves (ADR-0133).
    serving: SharedServing,
    /// The same scope, kept to list every `LambdaMicrovmMachine` this
    /// provider can see before the orphan sweep decides a MicroVM is
    /// unrecorded.
    scope: Option<ProviderScope>,
}

impl Context {
    /// Construct a new [`Context`].
    pub fn new(
        client: Client,
        namespace: Option<String>,
        lambda: Arc<dyn LambdaMicrovmsClientFactory>,
        provider_name: Option<String>,
    ) -> Self {
        Self {
            client,
            namespace,
            lambda,
            provider_name,
            sweep_clock: Arc::new(SweepClock::default()),
            sweep_metrics: SweepMetrics::default(),
            pacer: Arc::new(LaunchPacer::default()),
            quota: QuotaConfig::default(),
            publish: None,
            serving: SharedServing::default(),
            scope: None,
        }
    }

    /// Install the provider's scope and the gate over its namespace selector
    /// (ADR-0133 Decision 4).
    #[must_use]
    pub fn with_scope(mut self, scope: ProviderScope, gate: NamespaceGate) -> Self {
        self.scope = Some(scope.clone());
        self.serving = SharedServing::new(scope, gate);
        self
    }

    /// Install the orphan sweep's counters, already registered with the
    /// process's metrics registry.
    #[must_use]
    pub fn with_sweep_metrics(mut self, sweep_metrics: SweepMetrics) -> Self {
        self.sweep_metrics = sweep_metrics;
        self
    }

    /// Install the launch pacer.
    #[must_use]
    pub fn with_pacer(mut self, pacer: LaunchPacer) -> Self {
        self.pacer = Arc::new(pacer);
        self
    }

    /// Install where the baseline-memory quota is read.
    #[must_use]
    pub fn with_quota(mut self, quota: QuotaConfig) -> Self {
        self.quota = quota;
        self
    }

    /// Turn on publishing `BuildContext` sources.
    #[must_use]
    pub fn with_publish(mut self, publish: Option<PublishConfig>) -> Self {
        self.publish = publish;
        self
    }

    /// The scope installed by [`Context::with_scope`], if any.
    #[must_use]
    pub fn scope(&self) -> Option<&ProviderScope> {
        self.scope.as_ref()
    }

    /// The namespace this provider reads its own `Provider` from, whatever
    /// namespace a machine is in (ADR-0133 Decision 5).
    #[must_use]
    pub fn home_namespace<'a>(&'a self, machine_namespace: &'a str) -> &'a str {
        self.serving
            .home_namespace(self.namespace.as_deref(), machine_namespace)
    }

    /// Whether this provider reconciles a machine in `machine_namespace` with
    /// this `providerRef` (ADR-0133 Decision 5).
    #[must_use]
    pub fn serves_machine(
        &self,
        machine_namespace: &str,
        provider_ref: &ProviderReference,
    ) -> bool {
        self.serving.serves_machine(
            self.provider_name.as_deref(),
            self.namespace.as_deref(),
            machine_namespace,
            provider_ref,
        )
    }

    /// `Some(action)` when a reconcile for `namespace` must do nothing because
    /// the namespace is not served; a deleting object is never skipped.
    #[must_use]
    pub fn skip_unserved(&self, namespace: &str, deleting: bool) -> Option<Action> {
        self.serving.skip_unserved(namespace, deleting)
    }
}

#[cfg(test)]
#[path = "context_tests.rs"]
mod context_tests;
