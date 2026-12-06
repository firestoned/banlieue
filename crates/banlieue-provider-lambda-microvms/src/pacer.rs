// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Launch pacing: at most the account's `RunMicrovm` rate per provider
//! process (ADR-0169 Decision 3).
//!
//! The service allows [`DEFAULT_LAUNCHES_PER_SECOND`] `RunMicrovm` calls a
//! second per account and region by default (adjustable). A pool filling
//! at once would otherwise spend the whole budget in a burst and be
//! throttled, slowing every other call. The pacer never blocks a worker: a
//! launch that would come too soon is told how long to wait, and its
//! machine is requeued after that.

use std::num::NonZeroU32;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

/// `RunMicrovm` calls a second, the service's default per account and
/// region (roadmap 25 phase 0).
pub const DEFAULT_LAUNCHES_PER_SECOND: u32 = 5;

/// Spaces launches at least [`LaunchPacer::interval`] apart.
#[derive(Debug)]
pub struct LaunchPacer {
    interval: Duration,
    next: Mutex<Option<Instant>>,
}

impl LaunchPacer {
    /// A pacer allowing `per_second` launches a second.
    #[must_use]
    pub fn new(per_second: NonZeroU32) -> Self {
        Self {
            interval: Duration::from_secs(1) / per_second.get(),
            next: Mutex::new(None),
        }
    }

    /// The least time between two launches.
    #[must_use]
    pub fn interval(&self) -> Duration {
        self.interval
    }

    /// Takes the launch slot at `now`, returning `None` when the launch may
    /// go, or how long it must wait. A refused reservation takes nothing.
    pub fn reserve(&self, now: Instant) -> Option<Duration> {
        let mut next = self.next.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(free_at) = *next
            && free_at > now
        {
            return Some(free_at - now);
        }
        *next = Some(now + self.interval);
        None
    }
}

impl Default for LaunchPacer {
    fn default() -> Self {
        Self::new(NonZeroU32::new(DEFAULT_LAUNCHES_PER_SECOND).unwrap_or(NonZeroU32::MIN))
    }
}

#[cfg(test)]
#[path = "pacer_tests.rs"]
mod pacer_tests;
