// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! The create retry every cloud machine reconciler applies (ADR-0161
//! Decision 2, ADR-0173 Decision 5), and the `Provider`-wide zone skip of
//! ADR-0178 Decision 2.
//!
//! A refused create is recorded on `VMCreated=False` with a reason, and is
//! not tried again for [`create_backoff`] of the machine's consecutive
//! failures: 5 minutes, doubling to an hour. Which of a cloud's errors mean
//! "this zone cannot take this size", "the quota is spent", "try again
//! soon" or "refused" is the cloud's own ([`CreateFailure`]).
//!
//! A zone that refused a size (`VMCreated=False`/`ZoneUnavailable` on a
//! machine that never provisioned, [`zone_refusal`]) is recorded on
//! `Provider.status.zoneSkips` in the same pass ([`publish_zone_skip`]), so
//! the controller stops placing that size there for the skip's lifetime.
//! The write touches only `status.zoneSkips`: a JSON merge patch carrying
//! the `Provider`'s `resourceVersion`, under a field manager that is never
//! the `Provider` reconciler's, retried on a conflict. That reconciler's
//! server-side apply never names the field, so neither writer removes the
//! other's. Quota is not evidence: it is regional and published as
//! capacity (ADR-0161 Decision 3).

use std::time::Duration;

/// How long the first refused create waits before it is tried again
/// (ADR-0161 Decision 2 starts its back-off at 5 minutes).
pub const CREATE_RETRY_BACKOFF: Duration = Duration::from_secs(300);
/// The longest wait between create attempts (ADR-0173 Decision 5).
pub const CREATE_RETRY_BACKOFF_MAX: Duration = Duration::from_secs(3600);
/// Each consecutive failed create multiplies the wait by this.
pub const CREATE_RETRY_BACKOFF_FACTOR: u32 = 2;

/// How long to wait after the `failures`-th consecutive failed create:
/// [`CREATE_RETRY_BACKOFF`] doubled for each failure after the first, at
/// most [`CREATE_RETRY_BACKOFF_MAX`] (ADR-0173 Decision 5). Zero failures
/// waits as one does.
#[must_use]
pub fn create_backoff(failures: u32) -> Duration {
    let doublings = failures.saturating_sub(1);
    CREATE_RETRY_BACKOFF_FACTOR
        .checked_pow(doublings)
        .map_or(CREATE_RETRY_BACKOFF_MAX, |factor| {
            CREATE_RETRY_BACKOFF
                .saturating_mul(factor)
                .min(CREATE_RETRY_BACKOFF_MAX)
        })
}

/// What a refused create means, whatever cloud refused it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CreateFailureClass {
    /// This zone cannot take this size now (no capacity, not offered, not
    /// available to the account): the controller re-places the machine, and
    /// the zone is skipped for the size `Provider`-wide (ADR-0178).
    ZoneUnavailable,
    /// The account's quota would be exceeded; regional, never a zone's
    /// fault.
    QuotaExceeded,
    /// May pass on its own soon (throttling, a 5xx, the transport, the
    /// credential): not counted as a failed create.
    Transient,
    /// Refused for another reason (image, identity, request).
    Refused,
}

/// A cloud's classification of its own create errors.
pub trait CreateFailure {
    /// What this error means for a create.
    fn create_failure(&self) -> CreateFailureClass;
}

#[cfg(feature = "provider")]
pub use provider::*;

/// The create retry's half that reads and writes Kubernetes objects.
#[cfg(feature = "provider")]
mod provider {
    use std::time::Duration;

    use banlieue_api::banlieue::{Provider, ZoneRefusal, ZoneSkip, record_zone_skip};
    use banlieue_api::common::allocation::VM_CREATED;
    use banlieue_api::common::condition_types;
    use banlieue_provider_sdk::status::{condition_status, find_condition, set_condition};
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::{Condition, Time};
    use kube::ResourceExt;
    use kube::api::{Api, Patch, PatchParams};
    use tracing::{debug, info};

    use super::{CreateFailureClass, create_backoff};

    /// Stable `VMCreated` and `Ready` reasons for a refused create, the
    /// same on every cloud (an operator contract).
    pub mod reasons {
        /// No capacity, or the size not offered, in this zone (ADR-0173).
        pub const ZONE_UNAVAILABLE: &str = banlieue_api::common::allocation::ZONE_UNAVAILABLE;
        /// The account's vCPU or instance quota would be exceeded.
        pub const QUOTA_EXCEEDED: &str = "QuotaExceeded";
        /// The cloud refused the create for another reason.
        pub const CREATE_REFUSED: &str = "CreateRefused";
    }

    /// How many times the `zoneSkips` write is tried when the `Provider`
    /// changed between the read and the write.
    pub const MAX_ZONE_SKIP_WRITE_ATTEMPTS: u32 = 3;
    /// The API server's status code for a stale `resourceVersion`.
    const HTTP_CONFLICT: u16 = 409;

    impl CreateFailureClass {
        /// The `VMCreated` reason for this failure; `None` for a transient
        /// one, which is not a failed create.
        #[must_use]
        pub fn reason(self) -> Option<&'static str> {
            match self {
                Self::ZoneUnavailable => Some(reasons::ZONE_UNAVAILABLE),
                Self::QuotaExceeded => Some(reasons::QUOTA_EXCEEDED),
                Self::Refused => Some(reasons::CREATE_REFUSED),
                Self::Transient => None,
            }
        }
    }

    /// Time left before a failed create may be tried again: `Some` only
    /// while `VMCreated` in `conditions` is `False` for one of
    /// `backoff_reasons`, for this `generation`, and younger than
    /// [`create_backoff`] of `create_failures`.
    #[must_use]
    pub fn create_backoff_remaining(
        conditions: &[Condition],
        create_failures: u32,
        backoff_reasons: &[&str],
        generation: i64,
        now: jiff::Timestamp,
    ) -> Option<Duration> {
        let c = find_condition(conditions, VM_CREATED)?;
        if c.status != condition_status::FALSE
            || !backoff_reasons.contains(&c.reason.as_str())
            || c.observed_generation != Some(generation)
        {
            return None;
        }
        let elapsed = Duration::try_from(now.duration_since(c.last_transition_time.0)).ok()?;
        create_backoff(create_failures)
            .checked_sub(elapsed)
            .filter(|d| !d.is_zero())
    }

    /// Records a failed create on `VMCreated` and `Ready`.
    /// `lastTransitionTime` of `VMCreated` becomes `now` on every failure,
    /// so the back-off counts from the latest and the controller sees each
    /// failure as new (ADR-0173 Decision 3). `create_failures` counts
    /// consecutive failures of this generation; a new generation starts
    /// again at one.
    pub fn record_create_failure(
        conditions: &mut Vec<Condition>,
        create_failures: &mut u32,
        reason: &str,
        message: &str,
        generation: i64,
        now: jiff::Timestamp,
    ) {
        let same_generation = find_condition(conditions, VM_CREATED).is_some_and(|c| {
            c.status == condition_status::FALSE && c.observed_generation == Some(generation)
        });
        *create_failures = if same_generation {
            create_failures.saturating_add(1)
        } else {
            1
        };
        set_condition(
            conditions,
            VM_CREATED,
            condition_status::FALSE,
            reason,
            message,
            generation,
        );
        if let Some(c) = conditions.iter_mut().find(|c| c.type_ == VM_CREATED) {
            c.last_transition_time = Time(now);
        }
        set_condition(
            conditions,
            condition_types::READY,
            condition_status::FALSE,
            reason,
            message,
            generation,
        );
    }

    /// The refusal a machine's status records for its `zone` and `size`,
    /// if any: `VMCreated=False` with reason `ZoneUnavailable`, on a machine
    /// that never provisioned, at the condition's `lastTransitionTime`.
    /// Quota and other create failures are not evidence (ADR-0161
    /// Decision 3).
    #[must_use]
    pub fn zone_refusal<'a>(
        zone: &'a str,
        size: &'a str,
        provisioned: Option<bool>,
        conditions: &[Condition],
    ) -> Option<ZoneRefusal<'a>> {
        if provisioned == Some(true) || zone.is_empty() || size.is_empty() {
            return None;
        }
        let created = find_condition(conditions, VM_CREATED)?;
        if created.status != condition_status::FALSE || created.reason != reasons::ZONE_UNAVAILABLE
        {
            return None;
        }
        Some(ZoneRefusal {
            zone,
            size,
            reason: reasons::ZONE_UNAVAILABLE,
            at: created.last_transition_time.0,
        })
    }

    /// The merge patch that replaces `status.zoneSkips` with `skips`, valid
    /// only against `resource_version`. An empty list is written as `[]`,
    /// which clears it; a merge patch would drop a `null`.
    #[must_use]
    pub fn zone_skips_patch(skips: &[ZoneSkip], resource_version: &str) -> serde_json::Value {
        serde_json::json!({
            "metadata": { "resourceVersion": resource_version },
            "status": { "zoneSkips": skips },
        })
    }

    /// Records `refusal` on `provider`'s `status.zoneSkips` under
    /// `field_manager`, which must never be the `Provider` reconciler's.
    /// Returns `true` when it wrote, `false` when the list already covered
    /// the refusal.
    ///
    /// Starts from `provider` as already read; on a conflict, reads it again
    /// and recomputes, at most [`MAX_ZONE_SKIP_WRITE_ATTEMPTS`] times.
    ///
    /// # Errors
    /// The `kube` error when a read or write fails for another reason, or
    /// every attempt conflicted.
    pub async fn publish_zone_skip(
        api: &Api<Provider>,
        provider: &Provider,
        refusal: &ZoneRefusal<'_>,
        field_manager: &str,
    ) -> Result<bool, kube::Error> {
        let name = provider.name_any();
        let mut current = provider.clone();
        let mut attempt: u32 = 1;
        loop {
            let skips = current
                .status
                .as_ref()
                .map(|s| s.zone_skips.as_slice())
                .unwrap_or_default();
            let Some(next) = record_zone_skip(skips, refusal, jiff::Timestamp::now()) else {
                debug!(
                    zone = refusal.zone,
                    size = refusal.size,
                    "zone skip already recorded"
                );
                return Ok(false);
            };
            let version = current.resource_version().unwrap_or_default();
            let params = PatchParams {
                field_manager: Some(field_manager.to_string()),
                ..PatchParams::default()
            };
            match api
                .patch_status(
                    &name,
                    &params,
                    &Patch::Merge(zone_skips_patch(&next, &version)),
                )
                .await
            {
                Ok(_) => {
                    info!(
                        zone = refusal.zone,
                        size = refusal.size,
                        "zone skipped for this size on the Provider (ADR-0178)"
                    );
                    return Ok(true);
                }
                Err(kube::Error::Api(e))
                    if e.code == HTTP_CONFLICT && attempt < MAX_ZONE_SKIP_WRITE_ATTEMPTS =>
                {
                    attempt += 1;
                    current = api.get(&name).await?;
                }
                Err(e) => return Err(e),
            }
        }
    }
}

#[cfg(test)]
#[path = "create_retry_tests.rs"]
mod create_retry_tests;
