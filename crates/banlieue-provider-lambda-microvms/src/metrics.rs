// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! The Lambda MicroVMs provider's own metrics: the orphan sweep (ADR-0158
//! Decision 5, ADR-0169 Decision 6).
//!
//! | Metric | Type | Labels |
//! | --- | --- | --- |
//! | `banlieue_lambda_microvms_orphan_sweeps_total` | counter | `provider`, `result` |
//! | `banlieue_lambda_microvms_orphan_sweep_resources_total` | counter | `provider`, `result` |
//!
//! A sweep's `result` is `completed`, `throttled` (the service stopped the
//! pass) or `skipped` (the images, the MicroVMs or the machines could not be
//! listed, so nothing was judged). A resource's `result` is `found` (an
//! unrecorded MicroVM past its grace), `deleted` (its terminate was
//! accepted), `failed` or `deferred` (left for a later pass by the per-pass
//! limit).
//!
//! `provider` is the `banlieue-provider` tag value, `<namespace>.<name>` of a
//! `Provider`, so cardinality is bounded by the number of Providers. The
//! names follow the EC2 and Azure providers', so one dashboard query covers
//! every cloud. The counters themselves are `banlieue_cloud::sweep`'s
//! (ADR-0158 Decision 7); the names are this provider's, an operator
//! contract.

pub use banlieue_cloud::sweep::{SweepMetricNames, SweepMetrics, resource_result, sweep_result};

/// Sweep passes. The encoder appends `_total`.
pub const SWEEPS_NAME: &str = "banlieue_lambda_microvms_orphan_sweeps";
/// MicroVMs a sweep judged. The encoder appends `_total`.
pub const SWEEP_RESOURCES_NAME: &str = "banlieue_lambda_microvms_orphan_sweep_resources";

/// What [`SweepMetrics::register`] registers this provider's counters as.
pub const SWEEP_METRIC_NAMES: SweepMetricNames = SweepMetricNames {
    sweeps: SWEEPS_NAME,
    resources: SWEEP_RESOURCES_NAME,
    resources_help: "MicroVMs the orphan sweep found, terminated, failed to terminate or deferred, by Provider",
};

#[cfg(test)]
#[path = "metrics_tests.rs"]
mod metrics_tests;
