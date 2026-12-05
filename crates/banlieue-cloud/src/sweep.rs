// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! The orphan sweep (ADR-0158 Decision 5), the same rules on every cloud.
//!
//! A resource that bills by the second and outlives its object is a cost.
//! Each provider, on a slow cadence ([`SWEEP_INTERVAL`]), lists the
//! resources tagged with its own `banlieue-provider` value and deletes one
//! only when every one of these holds ([`is_candidate`]):
//!
//! - it is tagged for **this** `Provider`;
//! - its `banlieue-owner-kind` is the kind the sweep judges (images a
//!   `VMImage` owns are another reconciler's);
//! - its `banlieue-owner-uid` is not empty (ADR-0158 Decision 7: an empty
//!   owner is never ours) and names no live object;
//! - when the listing of live objects covers one namespace only (a
//!   home-only provider), its `banlieue-owner-namespace` is that namespace
//!   (ADR-0158 Decision 5, amended 2026-11-25);
//! - it is not already going away;
//! - it was created at least [`SWEEP_GRACE`] ago, so a create in flight is
//!   never judged. A resource with no creation time never is.
//!
//! At most [`MAX_SWEEP_DELETES_PER_PASS`] deletes per pass, and a throttled
//! pass stops, keeping the cloud's retry hint ([`SweepReport::throttled`]).
//!
//! Each cloud supplies a [`Tagged`] view of its resource and the list and
//! delete calls; with the `provider` feature this module also holds the
//! paced delete loop ([`delete_paced`]), the cadence ([`SweepClock`]) and
//! the counters ([`SweepMetrics`]).

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use crate::tags::{TAG_OWNER_KIND, TAG_OWNER_NAMESPACE, TAG_OWNER_UID, TAG_PROVIDER};

/// How often a `Provider`'s orphan sweep runs (ADR-0158 Decision 5).
pub const SWEEP_INTERVAL: Duration = Duration::from_secs(600);
/// How old an orphan must be before it is swept: longer than any create,
/// so one in flight is never judged.
pub const SWEEP_GRACE: Duration = Duration::from_secs(900);
/// Deletes per sweep pass, so one pass cannot spend the mutating-call budget
/// the machine reconciles share (ARM throttled the fourth delete of a burst
/// in the Azure trial).
pub const MAX_SWEEP_DELETES_PER_PASS: usize = 3;

/// What the sweep needs to know of one cloud resource.
pub trait Tagged {
    /// The resource's tags.
    fn tags(&self) -> &BTreeMap<String, String>;

    /// When it was created (or, for an EC2 instance, last launched);
    /// `None` when the cloud did not say, which keeps it from ever being
    /// judged.
    fn created(&self) -> Option<jiff::Timestamp>;

    /// Whether it is already going away (an EC2 instance shutting down or
    /// terminated). Nothing to delete then.
    fn is_gone(&self) -> bool {
        false
    }

    /// The value of tag `key`, if set.
    fn tag(&self, key: &str) -> Option<&str> {
        self.tags().get(key).map(String::as_str)
    }
}

/// What one sweep pass judges against.
#[derive(Clone, Copy, Debug)]
pub struct SweepScope<'a> {
    /// `<namespace>.<name>` of the `Provider` sweeping.
    pub provider: &'a str,
    /// The `banlieue-owner-kind` this sweep judges.
    pub owner_kind: &'a str,
    /// The UID of every object of `owner_kind` this provider can see,
    /// deleting ones included: a UID missing from it reads as an orphan.
    pub live_uids: &'a BTreeSet<String>,
    /// `Some(home)` when `live_uids` was listed from one namespace only.
    pub only_namespace: Option<&'a str>,
    /// The time the pass judges at.
    pub now: jiff::Timestamp,
    /// How old a resource must be ([`SWEEP_GRACE`] in production).
    pub grace: Duration,
}

/// Whether a resource created at `created` is at least `grace` old at
/// `now`. A resource with no creation time never is.
#[must_use]
pub fn past_grace(created: Option<jiff::Timestamp>, now: jiff::Timestamp, grace: Duration) -> bool {
    let Some(created) = created else {
        return false;
    };
    Duration::try_from(now.duration_since(created)).is_ok_and(|age| age >= grace)
}

/// Whether the sweep may delete `resource` (see the module docs).
#[must_use]
pub fn is_candidate<T: Tagged + ?Sized>(resource: &T, scope: &SweepScope<'_>) -> bool {
    if resource.tag(TAG_PROVIDER) != Some(scope.provider) {
        return false;
    }
    if resource.tag(TAG_OWNER_KIND) != Some(scope.owner_kind) {
        return false;
    }
    let Some(owner) = resource.tag(TAG_OWNER_UID) else {
        return false;
    };
    if owner.is_empty() || scope.live_uids.contains(owner) {
        return false;
    }
    if let Some(namespace) = scope.only_namespace
        && resource.tag(TAG_OWNER_NAMESPACE) != Some(namespace)
    {
        return false;
    }
    !resource.is_gone() && past_grace(resource.created(), scope.now, scope.grace)
}

/// The resources of `resources` the sweep may delete, in listing order.
#[must_use]
pub fn sweep_candidates<'a, T: Tagged>(resources: &'a [T], scope: &SweepScope<'_>) -> Vec<&'a T> {
    resources
        .iter()
        .filter(|r| is_candidate(*r, scope))
        .collect()
}

/// What one sweep pass did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SweepReport {
    /// Orphans past their grace period, deferred ones included.
    pub found: usize,
    /// Resources whose delete the cloud accepted (or which were already
    /// gone).
    pub deleted: Vec<String>,
    /// Resources whose delete failed, with why; retried next pass.
    pub failed: Vec<(String, String)>,
    /// Set, to the cloud's retry hint, when the cloud throttled the pass,
    /// which then stopped. A cloud that gives no hint reports zero.
    pub throttled: Option<Duration>,
    /// Candidates left for a later pass by the per-pass limit.
    pub deferred: usize,
}

impl SweepReport {
    /// The report of a pass that found `found` candidates, before any
    /// delete: those past [`MAX_SWEEP_DELETES_PER_PASS`] are deferred.
    #[must_use]
    pub fn for_candidates(found: usize) -> Self {
        Self {
            found,
            deferred: found.saturating_sub(MAX_SWEEP_DELETES_PER_PASS),
            ..Self::default()
        }
    }
}

#[cfg(feature = "provider")]
pub use provider::*;

/// The sweep's runtime half: the paced delete loop, the cadence and the
/// counters.
#[cfg(feature = "provider")]
mod provider {
    use std::collections::BTreeMap;
    use std::future::Future;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    use banlieue_provider_sdk::metrics::Metrics;
    use prometheus_client::encoding::EncodeLabelSet;
    use prometheus_client::metrics::counter::Counter;
    use prometheus_client::metrics::family::Family;
    use tracing::warn;

    use super::{MAX_SWEEP_DELETES_PER_PASS, SweepReport};

    /// How one delete of a sweep pass ended.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum DeleteOutcome {
        /// The cloud accepted the delete, or the resource was already gone.
        Deleted,
        /// The cloud throttled the delete; its retry hint (zero when it
        /// gave none). The pass stops.
        Throttled(Duration),
        /// The delete failed, with why; retried next pass.
        Failed(String),
    }

    /// Deletes `candidates` in order through `delete`, at most
    /// [`MAX_SWEEP_DELETES_PER_PASS`] of them, stopping at the first
    /// throttle. `delete` returns the name the report records and how the
    /// delete ended, and logs the delete itself (each cloud names its
    /// resource its own way).
    pub async fn delete_paced<T, F, Fut>(candidates: Vec<T>, mut delete: F) -> SweepReport
    where
        F: FnMut(T) -> Fut,
        Fut: Future<Output = (String, DeleteOutcome)>,
    {
        let mut report = SweepReport::for_candidates(candidates.len());
        for candidate in candidates.into_iter().take(MAX_SWEEP_DELETES_PER_PASS) {
            let (name, outcome) = delete(candidate).await;
            match outcome {
                DeleteOutcome::Deleted => report.deleted.push(name),
                DeleteOutcome::Throttled(retry_after) => {
                    warn!(?retry_after, "orphan sweep throttled; resuming next pass");
                    report.throttled = Some(retry_after);
                    break;
                }
                DeleteOutcome::Failed(why) => report.failed.push((name, why)),
            }
        }
        report
    }

    /// When each `Provider`'s orphan sweep last ran.
    ///
    /// Only a rate limiter: the `Provider` reconcile also runs on its own
    /// status changes, and the sweep must keep its slow cadence. Losing it
    /// on restart costs one early sweep, which the grace period already
    /// makes safe.
    #[derive(Debug, Default)]
    pub struct SweepClock {
        last: Mutex<BTreeMap<String, Instant>>,
    }

    impl SweepClock {
        /// Whether the sweep for `key` is due at `now` with `interval`
        /// between passes; records `now` when it is, so concurrent callers
        /// run it once.
        pub fn due(&self, key: &str, now: Instant, interval: Duration) -> bool {
            let mut last = self
                .last
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(previous) = last.get(key)
                && now.saturating_duration_since(*previous) < interval
            {
                return false;
            }
            last.insert(key.to_string(), now);
            true
        }
    }

    /// `result` values of a cloud's sweep pass counter.
    pub mod sweep_result {
        /// The pass ran to its end.
        pub const COMPLETED: &str = "completed";
        /// The cloud throttled the pass, which stopped.
        pub const THROTTLED: &str = "throttled";
        /// Nothing was judged: a listing failed.
        pub const SKIPPED: &str = "skipped";
    }

    /// `result` values of a cloud's swept resource counter.
    pub mod resource_result {
        /// An orphan past its grace period.
        pub const FOUND: &str = "found";
        /// The cloud accepted its delete.
        pub const DELETED: &str = "deleted";
        /// Its delete failed; retried next pass.
        pub const FAILED: &str = "failed";
        /// Left for a later pass by the per-pass limit.
        pub const DEFERRED: &str = "deferred";
    }

    /// The names and help of one cloud's sweep counters, kept by each
    /// provider (`banlieue_ec2_orphan_sweeps`, `banlieue_azure_...`), which
    /// are an operator contract.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct SweepMetricNames {
        /// Sweep passes; the encoder appends `_total`.
        pub sweeps: &'static str,
        /// Resources a sweep judged; the encoder appends `_total`.
        pub resources: &'static str,
        /// Help text of [`SweepMetricNames::resources`].
        pub resources_help: &'static str,
    }

    /// Help text of the pass counter, the same on every cloud.
    const SWEEPS_HELP: &str = "Orphan sweep passes, by Provider and result";

    #[derive(Debug, Clone, Hash, PartialEq, Eq, EncodeLabelSet)]
    struct SweepLabels {
        provider: String,
        result: &'static str,
    }

    /// The orphan sweep's counters, labelled `provider` (the
    /// `banlieue-provider` tag value, bounded by the number of `Provider`s)
    /// and `result`. Cheap to clone; clones share series.
    #[derive(Debug, Clone, Default)]
    pub struct SweepMetrics {
        sweeps: Family<SweepLabels, Counter>,
        resources: Family<SweepLabels, Counter>,
    }

    impl SweepMetrics {
        /// Adds both families to the process registry under `names`.
        pub fn register(&self, metrics: &Metrics, names: &SweepMetricNames) {
            metrics.register(names.sweeps, SWEEPS_HELP, self.sweeps.clone());
            metrics.register(
                names.resources,
                names.resources_help,
                self.resources.clone(),
            );
        }

        fn add(
            family: &Family<SweepLabels, Counter>,
            provider: &str,
            result: &'static str,
            n: usize,
        ) {
            family
                .get_or_create(&SweepLabels {
                    provider: provider.to_string(),
                    result,
                })
                .inc_by(u64::try_from(n).unwrap_or(u64::MAX));
        }

        /// Records one sweep pass for `provider` and what it did.
        pub fn record(&self, provider: &str, report: &SweepReport) {
            let result = if report.throttled.is_some() {
                sweep_result::THROTTLED
            } else {
                sweep_result::COMPLETED
            };
            Self::add(&self.sweeps, provider, result, 1);
            for (what, n) in [
                (resource_result::FOUND, report.found),
                (resource_result::DELETED, report.deleted.len()),
                (resource_result::FAILED, report.failed.len()),
                (resource_result::DEFERRED, report.deferred),
            ] {
                Self::add(&self.resources, provider, what, n);
            }
        }

        /// Records a pass for `provider` that judged nothing.
        pub fn record_skipped(&self, provider: &str) {
            Self::add(&self.sweeps, provider, sweep_result::SKIPPED, 1);
        }
    }
}

#[cfg(test)]
#[path = "sweep_tests.rs"]
mod sweep_tests;
