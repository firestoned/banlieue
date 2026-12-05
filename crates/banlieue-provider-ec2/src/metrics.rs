// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! The EC2 provider's own metrics: the orphan sweep (ADR-0158 Decision 5).
//!
//! | Metric | Type | Labels |
//! | --- | --- | --- |
//! | `banlieue_ec2_orphan_sweeps_total` | counter | `provider`, `result` |
//! | `banlieue_ec2_orphan_sweep_resources_total` | counter | `provider`, `result` |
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
