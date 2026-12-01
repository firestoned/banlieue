// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `zone_skip.rs` (ADR-0178 Decision 2).

#[cfg(test)]
mod tests {
    use super::super::*;
    use crate::banlieue::{Provider, ProviderStatus};
    use crate::common::allocation::ZONE_UNAVAILABLE;
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::Time;
    use k8s_openapi::jiff::{SignedDuration, Timestamp};

    const ZONE: &str = "2";
    const SIZE: &str = "Standard_D2s_v5";

    fn t0() -> Timestamp {
        "2026-11-30T12:00:00Z".parse().unwrap()
    }

    fn mins(m: i64) -> SignedDuration {
        SignedDuration::from_mins(m)
    }

    fn refusal(at: Timestamp) -> ZoneRefusal<'static> {
        ZoneRefusal {
            zone: ZONE,
            size: SIZE,
            reason: ZONE_UNAVAILABLE,
            at,
        }
    }

    fn skip(zone: &str, size: &str, failures: u32, at: Timestamp) -> ZoneSkip {
        ZoneSkip {
            zone: zone.to_string(),
            size: size.to_string(),
            reason: ZONE_UNAVAILABLE.to_string(),
            failures,
            last_failure_time: Time(at),
        }
    }

    #[test]
    fn a_first_refusal_records_one_failure() {
        let next = record_zone_skip(&[], &refusal(t0()), t0()).expect("a new entry");
        assert_eq!(next, vec![skip(ZONE, SIZE, 1, t0())]);
    }

    #[test]
    fn a_refusal_inside_an_active_skip_changes_nothing() {
        // A pool's simultaneous refusals are one episode, not ten.
        let skips = vec![skip(ZONE, SIZE, 1, t0())];
        let at = t0() + mins(4);
        assert_eq!(record_zone_skip(&skips, &refusal(at), at), None);
        // An older refusal reported late is inside it too.
        let late = t0() - mins(1);
        assert_eq!(record_zone_skip(&skips, &refusal(late), t0()), None);
    }

    #[test]
    fn a_refusal_after_the_skip_ended_counts_up() {
        let skips = vec![skip(ZONE, SIZE, 1, t0())];
        let at = t0() + mins(6);
        let next = record_zone_skip(&skips, &refusal(at), at).expect("counted");
        assert_eq!(next, vec![skip(ZONE, SIZE, 2, at)]);
    }

    #[test]
    fn a_refusal_long_after_the_skip_ended_starts_again() {
        // Ended at t0+5m; forgotten an hour after that.
        let skips = vec![skip(ZONE, SIZE, 3, t0())];
        let at = t0() + mins(20 + 61);
        let next = record_zone_skip(&skips, &refusal(at), at).expect("recorded");
        assert_eq!(next, vec![skip(ZONE, SIZE, 1, at)]);
    }

    #[test]
    fn a_refusal_whose_skip_would_already_be_over_is_not_recorded() {
        let at = t0();
        let now = t0() + mins(6);
        assert_eq!(record_zone_skip(&[], &refusal(at), now), None);
    }

    #[test]
    fn stale_entries_are_dropped_when_another_is_written() {
        let stale = skip("1", SIZE, 1, t0());
        let at = t0() + mins(70);
        let next = record_zone_skip(&[stale], &refusal(at), at).expect("recorded");
        assert_eq!(next, vec![skip(ZONE, SIZE, 1, at)]);
    }

    #[test]
    fn sizes_compare_without_case_and_zones_exactly() {
        let skips = vec![skip(ZONE, "standard_d2s_v5", 1, t0())];
        let at = t0() + mins(1);
        assert_eq!(record_zone_skip(&skips, &refusal(at), at), None);
        assert!(skips_size_in(&skips, ZONE, SIZE, at));
        assert!(!skips_size_in(&skips, "1", SIZE, at));
        assert!(!skips_size_in(&skips, ZONE, "Standard_D4s_v5", at));
    }

    #[test]
    fn the_list_keeps_the_newest_entries() {
        let skips: Vec<ZoneSkip> = (0..MAX_ZONE_SKIPS)
            .map(|i| {
                let offset = i64::try_from(i).unwrap();
                skip(
                    &format!("z{i}"),
                    SIZE,
                    1,
                    t0() + SignedDuration::from_secs(offset),
                )
            })
            .collect();
        let at = t0() + mins(1);
        let next = record_zone_skip(&skips, &refusal(at), at).expect("recorded");
        assert_eq!(next.len(), MAX_ZONE_SKIPS);
        assert!(next.iter().all(|s| s.zone != "z0"), "the oldest is dropped");
        assert!(next.iter().any(|s| s.zone == ZONE));
    }

    #[test]
    fn a_skip_is_active_for_its_window_only() {
        let s = skip(ZONE, SIZE, 2, t0());
        assert!(s.is_active(t0()));
        assert!(s.is_active(t0() + mins(9)));
        assert!(!s.is_active(t0() + mins(10)));
        assert_eq!(s.until(), Some(t0() + mins(10)));
    }

    #[test]
    fn skips_size_in_ignores_an_ended_skip() {
        let skips = vec![skip(ZONE, SIZE, 1, t0())];
        assert!(skips_size_in(&skips, ZONE, SIZE, t0() + mins(4)));
        assert!(!skips_size_in(&skips, ZONE, SIZE, t0() + mins(5)));
        assert!(!skips_size_in(&[], ZONE, SIZE, t0()));
    }

    #[test]
    fn zone_skip_round_trips_in_camel_case() {
        let s = skip(ZONE, SIZE, 2, t0());
        let json = serde_json::to_value(&s).unwrap();
        assert_eq!(json["zone"], ZONE);
        assert_eq!(json["size"], SIZE);
        assert_eq!(json["failures"], 2);
        assert!(json["lastFailureTime"].is_string());
        let back: ZoneSkip = serde_json::from_value(json).unwrap();
        assert_eq!(back, s);
    }

    #[test]
    fn provider_status_omits_zone_skips_when_empty_and_caps_them_in_the_schema() {
        let json = serde_json::to_value(ProviderStatus::default()).unwrap();
        assert!(json.get("zoneSkips").is_none());

        use kube::CustomResourceExt;
        let crd = serde_json::to_value(Provider::crd()).unwrap();
        let field = &crd["spec"]["versions"][0]["schema"]["openAPIV3Schema"]["properties"]["status"]
            ["properties"]["zoneSkips"];
        assert_eq!(field["maxItems"], MAX_ZONE_SKIPS);
    }
}
