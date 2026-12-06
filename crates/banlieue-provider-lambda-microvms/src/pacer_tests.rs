// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for [`super::LaunchPacer`]: launches are spaced to the
//! account's `RunMicrovm` rate, and a launch that must wait is told how long.

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;
    use std::time::{Duration, Instant};

    use super::super::*;

    fn rate(n: u32) -> NonZeroU32 {
        NonZeroU32::new(n).expect("non-zero")
    }

    #[test]
    fn the_default_is_the_accounts_run_rate() {
        assert_eq!(DEFAULT_LAUNCHES_PER_SECOND, 5);
        assert_eq!(
            LaunchPacer::default().interval(),
            Duration::from_millis(200)
        );
    }

    #[test]
    fn the_first_launch_goes_at_once() {
        let pacer = LaunchPacer::new(rate(5));
        assert_eq!(pacer.reserve(Instant::now()), None);
    }

    #[test]
    fn a_second_launch_inside_the_interval_waits_for_the_rest_of_it() {
        let pacer = LaunchPacer::new(rate(5));
        let t0 = Instant::now();
        assert_eq!(pacer.reserve(t0), None);
        let wait = pacer
            .reserve(t0 + Duration::from_millis(50))
            .expect("must wait");
        assert_eq!(wait, Duration::from_millis(150));
    }

    #[test]
    fn a_launch_after_the_interval_goes_at_once() {
        let pacer = LaunchPacer::new(rate(5));
        let t0 = Instant::now();
        assert_eq!(pacer.reserve(t0), None);
        assert_eq!(pacer.reserve(t0 + Duration::from_millis(200)), None);
        assert!(pacer.reserve(t0 + Duration::from_millis(250)).is_some());
    }

    #[test]
    fn a_refused_reservation_does_not_take_a_slot() {
        let pacer = LaunchPacer::new(rate(1));
        let t0 = Instant::now();
        assert_eq!(pacer.reserve(t0), None);
        for _ in 0..3 {
            assert!(pacer.reserve(t0 + Duration::from_millis(10)).is_some());
        }
        assert_eq!(pacer.reserve(t0 + Duration::from_secs(1)), None);
    }
}
