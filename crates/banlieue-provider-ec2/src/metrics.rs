// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! The EC2 provider's own metrics: the orphan sweep (ADR-0158 Decision 5)
//! and Mac Dedicated Hosts (ADR-0196 Decision 4).
//!
//! | Metric | Type | Labels |
//! | --- | --- | --- |
//! | `banlieue_ec2_orphan_sweeps_total` | counter | `provider`, `result` |
//! | `banlieue_ec2_orphan_sweep_resources_total` | counter | `provider`, `result` |
//! | `banlieue_ec2_dedicated_hosts` | gauge | `provider`, `state` |
//!
//! A host's `state` is `in_use`, `empty`, `scrubbing`, `other` (a state that
//! still holds a host, such as `under-assessment`) or `unseen` (allocated,
//! not listed by EC2 yet); their sum is what the `Provider` is billed for,
//! less the scrubbing hosts. Set on each `Provider` pass that reads hosts.
//!
//! A sweep's `result` is `completed`, `throttled` (EC2 stopped the pass) or
//! `skipped` (the instances or the machines could not be listed, so nothing
//! was judged). A resource's `result` is `found` (an orphan past its grace),
//! `deleted` (its terminate was accepted), `failed` or `deferred` (left for a
//! later pass by the per-pass limit).
//!
//! `provider` is the `banlieue-provider` tag value, `<namespace>.<name>` of a
//! `Provider`: an object an administrator creates, never a tenant's machine
//! name, so cardinality is bounded by the number of Providers. The names
//! match the Azure provider's, with `ec2` for `azure`, so one dashboard
//! query covers both clouds. The counters themselves are
//! `banlieue_cloud::sweep`'s (ADR-0158 Decision 7); the names are this
//! provider's, an operator contract.

pub use banlieue_cloud::sweep::{SweepMetricNames, SweepMetrics, resource_result, sweep_result};

use prometheus_client::encoding::EncodeLabelSet;
use prometheus_client::metrics::family::Family;
use prometheus_client::metrics::gauge::Gauge;

use crate::reconciler::hosts::HostCounts;

/// Mac Dedicated Hosts held, by `Provider` and state.
pub const HOSTS_NAME: &str = "banlieue_ec2_dedicated_hosts";
const HOSTS_HELP: &str = "Mac Dedicated Hosts an ec2 Provider holds, by state";

/// `state` values of [`HOSTS_NAME`].
pub mod host_state {
    /// An instance on it, or named by a live machine.
    pub const IN_USE: &str = "in_use";
    /// Empty and unassigned: released once 24 hours old.
    pub const EMPTY: &str = "empty";
    /// Being scrubbed after its Mac stopped or terminated.
    pub const SCRUBBING: &str = "scrubbing";
    /// Another state that still holds a host.
    pub const OTHER: &str = "other";
    /// Allocated, not listed by EC2 yet.
    pub const UNSEEN: &str = "unseen";
}

#[derive(Debug, Clone, Hash, PartialEq, Eq, EncodeLabelSet)]
struct HostLabels {
    provider: String,
    state: &'static str,
}

/// The hosts gauge, labelled `provider` (`<namespace>.<name>`, bounded by
/// the number of `Provider`s) and `state` (five values). Cheap to clone;
/// clones share series.
#[derive(Debug, Clone, Default)]
pub struct HostMetrics {
    hosts: Family<HostLabels, Gauge>,
}

impl HostMetrics {
    /// Adds the gauge to the process registry.
    pub fn register(&self, metrics: &banlieue_provider_sdk::metrics::Metrics) {
        metrics.register(HOSTS_NAME, HOSTS_HELP, self.hosts.clone());
    }

    /// Sets `provider`'s series to `counts`.
    pub fn record(&self, provider: &str, counts: &HostCounts) {
        for (state, n) in [
            (host_state::IN_USE, counts.in_use),
            (host_state::EMPTY, counts.empty),
            (host_state::SCRUBBING, counts.scrubbing),
            (host_state::OTHER, counts.other),
            (host_state::UNSEEN, counts.unseen),
        ] {
            self.hosts
                .get_or_create(&HostLabels {
                    provider: provider.to_string(),
                    state,
                })
                .set(i64::try_from(n).unwrap_or(i64::MAX));
        }
    }

    /// The current value of `provider`'s `state` series (tests).
    #[must_use]
    pub fn value(&self, provider: &str, state: &'static str) -> i64 {
        self.hosts
            .get_or_create(&HostLabels {
                provider: provider.to_string(),
                state,
            })
            .get()
    }
}

/// Sweep passes. The encoder appends `_total`.
pub const SWEEPS_NAME: &str = "banlieue_ec2_orphan_sweeps";
/// Instances a sweep judged. The encoder appends `_total`.
pub const SWEEP_RESOURCES_NAME: &str = "banlieue_ec2_orphan_sweep_resources";

/// What [`SweepMetrics::register`] registers this provider's counters as.
pub const SWEEP_METRIC_NAMES: SweepMetricNames = SweepMetricNames {
    sweeps: SWEEPS_NAME,
    resources: SWEEP_RESOURCES_NAME,
    resources_help: "Instances the orphan sweep found, terminated, failed to terminate or deferred, by Provider",
};

#[cfg(test)]
#[path = "metrics_tests.rs"]
mod metrics_tests;
