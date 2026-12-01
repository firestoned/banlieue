// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Time, behind a trait so a test waits in virtual time.

use std::time::{Duration, Instant};

/// A monotonic clock that can sleep.
pub trait Clock {
    /// Time since the clock started.
    fn elapsed(&self) -> Duration;
    /// Wait `d`.
    fn sleep(&mut self, d: Duration);
}

/// The real clock.
pub struct SystemClock {
    start: Instant,
}

impl Default for SystemClock {
    fn default() -> Self {
        Self {
            start: Instant::now(),
        }
    }
}

impl Clock for SystemClock {
    fn elapsed(&self) -> Duration {
        self.start.elapsed()
    }
    fn sleep(&mut self, d: Duration) {
        std::thread::sleep(d);
    }
}

/// A clock that only moves when it sleeps.
#[derive(Debug, Default)]
pub struct VirtualClock {
    /// Virtual time slept so far.
    pub now: Duration,
    /// Every sleep, in order.
    pub sleeps: Vec<Duration>,
}

impl Clock for VirtualClock {
    fn elapsed(&self) -> Duration {
        self.now
    }
    fn sleep(&mut self, d: Duration) {
        self.now += d;
        self.sleeps.push(d);
    }
}
