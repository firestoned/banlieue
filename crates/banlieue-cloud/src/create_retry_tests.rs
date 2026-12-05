// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `create_retry.rs`: the back-off, recording a failure, and
//! the zone refusal with its `Provider.status.zoneSkips` patch.

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::super::*;

    const MINUTE: Duration = Duration::from_secs(60);

    #[test]
    fn the_backoff_doubles_from_five_minutes_to_an_hour() {
        assert_eq!(create_backoff(0), MINUTE * 5);
        assert_eq!(create_backoff(1), MINUTE * 5);
        assert_eq!(create_backoff(2), MINUTE * 10);
        assert_eq!(create_backoff(3), MINUTE * 20);
        assert_eq!(create_backoff(4), MINUTE * 40);
        assert_eq!(create_backoff(5), MINUTE * 60);
        assert_eq!(create_backoff(6), CREATE_RETRY_BACKOFF_MAX);
        assert_eq!(create_backoff(u32::MAX), CREATE_RETRY_BACKOFF_MAX);
    }

    #[cfg(feature = "provider")]
    mod provider {
        use banlieue_api::banlieue::{ZoneRefusal, ZoneSkip};
        use banlieue_api::common::allocation::VM_CREATED;
        use banlieue_api::common::condition_types;
        use banlieue_provider_sdk::status::{condition_status, find_condition, set_condition};
        use k8s_openapi::apimachinery::pkg::apis::meta::v1::{Condition, Time};

        use super::super::super::*;
        use super::MINUTE;

        const ZONE: &str = "zone-b";
        const SIZE: &str = "m7i.large";
        const BACKOFF_REASONS: [&str; 2] = [reasons::ZONE_UNAVAILABLE, reasons::QUOTA_EXCEEDED];

        fn at() -> jiff::Timestamp {
            "2026-12-05T12:00:00Z".parse().expect("time")
        }

        fn refused(reason: &str) -> (Vec<Condition>, u32) {
            let mut conditions = Vec::new();
            let mut failures = 0;
            record_create_failure(&mut conditions, &mut failures, reason, "refused", 1, at());
            (conditions, failures)
        }

        #[test]
        fn each_class_has_its_stable_reason_and_a_transient_one_none() {
            assert_eq!(
                CreateFailureClass::ZoneUnavailable.reason(),
                Some("ZoneUnavailable")
            );
            assert_eq!(
                CreateFailureClass::QuotaExceeded.reason(),
                Some("QuotaExceeded")
            );
            assert_eq!(CreateFailureClass::Refused.reason(), Some("CreateRefused"));
            assert_eq!(CreateFailureClass::Transient.reason(), None);
        }

        #[test]
        fn a_failure_sets_vm_created_and_ready_false_at_now() {
            let (conditions, failures) = refused(reasons::ZONE_UNAVAILABLE);
            assert_eq!(failures, 1);
            let created = find_condition(&conditions, VM_CREATED).expect("VMCreated");
            assert_eq!(created.status, condition_status::FALSE);
            assert_eq!(created.reason, reasons::ZONE_UNAVAILABLE);
            assert_eq!(created.last_transition_time, Time(at()));
            let ready = find_condition(&conditions, condition_types::READY).expect("Ready");
            assert_eq!(ready.status, condition_status::FALSE);
            assert_eq!(ready.reason, reasons::ZONE_UNAVAILABLE);
        }

        #[test]
        fn failures_count_up_within_a_generation_and_restart_on_a_new_one() {
            let (mut conditions, mut failures) = refused(reasons::QUOTA_EXCEEDED);
            record_create_failure(
                &mut conditions,
                &mut failures,
                "QuotaExceeded",
                "x",
                1,
                at(),
            );
            assert_eq!(failures, 2);
            record_create_failure(
                &mut conditions,
                &mut failures,
                "QuotaExceeded",
                "x",
                2,
                at(),
            );
            assert_eq!(failures, 1);
        }

        #[test]
        fn the_backoff_holds_for_its_generation_and_reasons_only() {
            let (conditions, failures) = refused(reasons::ZONE_UNAVAILABLE);
            let soon = at() + MINUTE;
            let later = at() + MINUTE * 6;
            let left = create_backoff_remaining(&conditions, failures, &BACKOFF_REASONS, 1, soon);
            assert_eq!(left, Some(MINUTE * 4));
            assert_eq!(
                create_backoff_remaining(&conditions, failures, &BACKOFF_REASONS, 1, later),
                None
            );
            assert_eq!(
                create_backoff_remaining(&conditions, failures, &BACKOFF_REASONS, 2, soon),
                None
            );
            let (refusal, n) = refused("SomethingElse");
            assert_eq!(
                create_backoff_remaining(&refusal, n, &BACKOFF_REASONS, 1, soon),
                None
            );
        }

        #[test]
        fn the_backoff_grows_with_the_failures() {
            let (conditions, _) = refused(reasons::ZONE_UNAVAILABLE);
            let after_first_window = at() + MINUTE * 6;
            assert!(
                create_backoff_remaining(&conditions, 2, &BACKOFF_REASONS, 1, after_first_window)
                    .is_some()
            );
        }

        #[test]
        fn a_zone_unavailable_create_is_a_refusal_of_the_size_in_the_zone() {
            let (conditions, _) = refused(reasons::ZONE_UNAVAILABLE);
            assert_eq!(
                zone_refusal(ZONE, SIZE, None, &conditions),
                Some(ZoneRefusal {
                    zone: ZONE,
                    size: SIZE,
                    reason: reasons::ZONE_UNAVAILABLE,
                    at: at(),
                })
            );
        }

        #[test]
        fn other_failures_a_provisioned_machine_or_no_zone_are_not_evidence() {
            for reason in [reasons::QUOTA_EXCEEDED, reasons::CREATE_REFUSED] {
                let (conditions, _) = refused(reason);
                assert_eq!(zone_refusal(ZONE, SIZE, None, &conditions), None);
            }
            let (conditions, _) = refused(reasons::ZONE_UNAVAILABLE);
            assert_eq!(zone_refusal(ZONE, SIZE, Some(true), &conditions), None);
            assert_eq!(zone_refusal("", SIZE, None, &conditions), None);
            assert_eq!(zone_refusal(ZONE, "", None, &conditions), None);
            assert_eq!(zone_refusal(ZONE, SIZE, None, &[]), None);
            let mut created = Vec::new();
            set_condition(
                &mut created,
                VM_CREATED,
                condition_status::TRUE,
                reasons::ZONE_UNAVAILABLE,
                "x",
                1,
            );
            assert_eq!(zone_refusal(ZONE, SIZE, None, &created), None);
        }

        #[test]
        fn the_patch_names_only_zone_skips_and_the_resource_version() {
            let skips = vec![ZoneSkip {
                zone: ZONE.into(),
                size: SIZE.into(),
                reason: reasons::ZONE_UNAVAILABLE.into(),
                failures: 1,
                last_failure_time: Time(at()),
            }];
            let patch = zone_skips_patch(&skips, "42");
            assert_eq!(patch["metadata"]["resourceVersion"], "42");
            let status = patch["status"].as_object().expect("status");
            assert_eq!(status.keys().collect::<Vec<_>>(), ["zoneSkips"]);
            assert_eq!(patch["status"]["zoneSkips"][0]["zone"], ZONE);
            assert_eq!(patch["status"]["zoneSkips"][0]["size"], SIZE);
        }

        #[test]
        fn an_emptied_list_is_written_as_an_empty_array() {
            let patch = zone_skips_patch(&[], "7");
            assert_eq!(patch["status"]["zoneSkips"], serde_json::json!([]));
        }
    }
}
