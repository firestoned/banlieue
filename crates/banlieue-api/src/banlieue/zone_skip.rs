// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! A zone that refused a size, skipped for every placement on the
//! `Provider` (ADR-0178 Decision 2).
//!
//! The provider records each zone-specific refusal of a create on
//! `Provider.status.zoneSkips`, keyed by zone and size, and the controller
//! adds every active entry to the scheduler's exclusions for a `VMClass`
//! mapped to that size in that zone. A skip lasts as long as one machine's
//! exclusion would ([`exclusion_window`], ADR-0173 Decision 4): a refusal
//! inside an active skip is the same episode, one after it counts up, and
//! an entry an hour past its end is forgotten.
//!
//! Everything here is pure; the provider does the read and the write.

use crate::common::allocation::{ZONE_EXCLUSION_MAX, exclusion_window};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::Time;
use k8s_openapi::jiff::{SignedDuration, Timestamp};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// The most entries `Provider.status.zoneSkips` keeps; the oldest is dropped
/// first.
pub const MAX_ZONE_SKIPS: usize = 16;

/// One zone that refused one size on this `Provider` lately (ADR-0178).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ZoneSkip {
    /// The availability zone as the cloud reports it (`1`, `2`), the
    /// failure domain's `raw.zone`, never its name.
    pub zone: String,
    /// The cloud's size name the zone refused, such as `Standard_D2s_v5`.
    pub size: String,
    /// The infra CR's `VMCreated` reason, such as `ZoneUnavailable`.
    pub reason: String,
    /// Refusals in separate episodes; the skip doubles with each.
    pub failures: u32,
    /// When the latest counted refusal happened; the skip runs from here.
    pub last_failure_time: Time,
}

impl ZoneSkip {
    /// When the skip ends: `lastFailureTime` plus [`exclusion_window`] of
    /// `failures`. `None` only on a time out of range.
    #[must_use]
    pub fn until(&self) -> Option<Timestamp> {
        let window = SignedDuration::try_from(exclusion_window(self.failures)).ok()?;
        self.last_failure_time.0.checked_add(window).ok()
    }

    /// Whether the skip is in force at `now`.
    #[must_use]
    pub fn is_active(&self, now: Timestamp) -> bool {
        self.until().is_some_and(|until| now < until)
    }

    /// Whether this entry is for `size` in `zone`. Sizes compare without
    /// case, as Azure compares them; zones exactly.
    #[must_use]
    pub fn matches(&self, zone: &str, size: &str) -> bool {
        self.zone == zone && self.size.eq_ignore_ascii_case(size)
    }

    /// Whether the entry ended more than [`ZONE_EXCLUSION_MAX`] ago, so a
    /// new refusal starts a new count.
    fn is_stale(&self, now: Timestamp) -> bool {
        let Ok(memory) = SignedDuration::try_from(ZONE_EXCLUSION_MAX) else {
            return true;
        };
        self.until()
            .and_then(|until| until.checked_add(memory).ok())
            .is_none_or(|forget| now >= forget)
    }
}

/// One refusal a provider observed: `size` in `zone`, at `at`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ZoneRefusal<'a> {
    /// The zone that refused.
    pub zone: &'a str,
    /// The size it refused.
    pub size: &'a str,
    /// The `VMCreated` reason.
    pub reason: &'a str,
    /// When: the condition's `lastTransitionTime`.
    pub at: Timestamp,
}

/// Whether `skips` holds an entry for `size` in `zone` that is active at
/// `now`.
#[must_use]
pub fn skips_size_in(skips: &[ZoneSkip], zone: &str, size: &str, now: Timestamp) -> bool {
    skips
        .iter()
        .any(|s| s.matches(zone, size) && s.is_active(now))
}

/// `skips` with `refusal` folded in, or `None` when nothing changes and no
/// write is needed.
///
/// - Entries forgotten by `now` (an hour past their end) are dropped.
/// - A refusal at or before the end of the zone and size's active skip is
///   the same episode: `None`.
/// - One after it counts up and restarts the skip from `refusal.at`; with
///   no entry, the count starts at one.
/// - A refusal whose skip would already be over at `now` is not recorded.
/// - At most [`MAX_ZONE_SKIPS`] entries are kept, the oldest dropped.
#[must_use]
pub fn record_zone_skip(
    skips: &[ZoneSkip],
    refusal: &ZoneRefusal<'_>,
    now: Timestamp,
) -> Option<Vec<ZoneSkip>> {
    let mut next: Vec<ZoneSkip> = skips.iter().filter(|s| !s.is_stale(now)).cloned().collect();
    let position = next
        .iter()
        .position(|s| s.matches(refusal.zone, refusal.size));
    let failures = match position {
        Some(i) => {
            let existing = next.remove(i);
            if existing.until().is_none_or(|until| refusal.at <= until) {
                return None;
            }
            existing.failures.saturating_add(1)
        }
        None => 1,
    };
    let entry = ZoneSkip {
        zone: refusal.zone.to_string(),
        size: refusal.size.to_string(),
        reason: refusal.reason.to_string(),
        failures,
        last_failure_time: Time(refusal.at),
    };
    if !entry.is_active(now) {
        return None;
    }
    next.push(entry);
    next.sort_by_key(|s| s.last_failure_time.0);
    let excess = next.len().saturating_sub(MAX_ZONE_SKIPS);
    next.drain(..excess);
    Some(next)
}

#[cfg(test)]
#[path = "zone_skip_tests.rs"]
mod zone_skip_tests;
