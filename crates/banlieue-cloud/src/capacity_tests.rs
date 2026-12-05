// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `capacity.rs`: headroom and a zone's capacity.

#[cfg(test)]
mod tests {
    use super::super::*;

    #[test]
    fn headroom_is_what_is_left_and_never_negative() {
        assert_eq!(headroom(10, 4), 6);
        assert_eq!(headroom(10, 10), 0);
        assert_eq!(headroom(4, 10), 0, "an over-quota account has none left");
        assert_eq!(headroom(0, 0), 0);
    }

    #[test]
    fn a_zone_publishes_the_least_headroom_of_its_buckets() {
        assert_eq!(zone_capacity([16, 4, 32]), Some(4));
        assert_eq!(zone_capacity([0, 8]), Some(0));
    }

    #[test]
    fn no_known_bucket_publishes_nothing() {
        assert_eq!(zone_capacity(std::iter::empty()), None);
    }

    #[test]
    fn a_huge_headroom_is_clamped_to_u32() {
        assert_eq!(zone_capacity([u64::MAX]), Some(u32::MAX));
    }
}
