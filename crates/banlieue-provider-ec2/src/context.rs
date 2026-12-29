// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Shared reconcile context for the EC2 provider.

use std::sync::Arc;

use banlieue_api::common::ProviderReference;
use banlieue_provider_sdk::scope::{NamespaceGate, ProviderScope, SharedServing};
use kube::Client;
use kube::runtime::controller::Action;

use k8s_openapi::api::core::v1::Toleration;

use crate::client::Ec2ClientFactory;
use crate::metrics::{HostMetrics, SweepMetrics};
use crate::reconciler::hosts::HostLocks;

/// When each `Provider`'s orphan sweep last ran (ADR-0158 Decision 5): the
/// shared clock of every cloud provider.
pub use banlieue_cloud::sweep::SweepClock;

/// What publishing a `VMImage` needs besides the `Provider`'s own settings
/// (roadmap 24 phase D): the Job's image, where it runs, who it runs as.
#[derive(Clone, Debug, PartialEq)]
pub struct PublishConfig {
    /// banlieue's own image, which runs `image-publish`.
    pub image: String,
    /// The imagebuild namespace the Job runs in.
    pub build_namespace: String,
    /// The ServiceAccount the Job runs as.
    pub service_account: String,
    /// Taints the Job may tolerate (placement follows the build volume).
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
    /// Builds an EC2 client from a `Provider`. Held as `Arc<dyn ...>` so
    /// reconciles clone it cheaply and tests can inject the in-memory fake.
    pub ec2: Arc<dyn Ec2ClientFactory>,
    /// When set, this process serves only the named `Provider` (the operator
    /// runs one process per Provider).
    pub provider_name: Option<String>,
    /// The orphan sweep's cadence, per `Provider`.
    pub sweep_clock: Arc<SweepClock>,
    /// The orphan sweep's counters; registered at startup, unregistered
    /// (recording into nothing scraped) in tests.
    pub sweep_metrics: SweepMetrics,
    /// Publishing settings; `None` leaves `Url` sources unpublished.
    pub publish: Option<PublishConfig>,
    /// One lock per `Provider` over its Mac hosts (ADR-0196 Decision 3),
    /// shared by the `Provider` and machine reconcilers.
    pub host_locks: HostLocks,
    /// The Mac hosts gauge; unregistered in tests.
    pub host_metrics: HostMetrics,
    /// What this provider serves (ADR-0133).
    serving: SharedServing,
    /// The same scope, kept to list every `EC2Machine` this provider can see
    /// before the orphan sweep decides anything is gone.
    scope: Option<ProviderScope>,
}

impl Context {
    /// Construct a new [`Context`].
    pub fn new(
        client: Client,
        namespace: Option<String>,
        ec2: Arc<dyn Ec2ClientFactory>,
        provider_name: Option<String>,
    ) -> Self {
        Self {
            client,
            namespace,
            ec2,
            provider_name,
            sweep_clock: Arc::new(SweepClock::default()),
            sweep_metrics: SweepMetrics::default(),
            publish: None,
            host_locks: HostLocks::default(),
            host_metrics: HostMetrics::default(),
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

    /// Install the Mac hosts gauge, already registered.
    #[must_use]
    pub fn with_host_metrics(mut self, host_metrics: HostMetrics) -> Self {
        self.host_metrics = host_metrics;
        self
    }

    /// Turn on publishing `Url` sources.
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
