// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `sweep.rs`: what the orphan sweep may delete, the paced
//! delete loop, its cadence and its counters.

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::time::Duration;

    use super::super::*;
    use crate::tags::{OwnershipTags, TAG_OWNER_NAMESPACE, TAG_OWNER_UID, TAG_PROVIDER};

    const KIND: &str = "EC2Machine";
    const HOME: &str = "banlieue-system";
    const PROVIDER_NAME: &str = "cloud-a";
    const LIVE: &str = "22222222-2222-4222-8222-222222222222";
    const DEAD: &str = "11111111-1111-4111-8111-111111111111";
    const HOUR: Duration = Duration::from_secs(3600);

    struct Resource {
        name: &'static str,
        tags: BTreeMap<String, String>,
        created: Option<jiff::Timestamp>,
        gone: bool,
    }

    impl Tagged for Resource {
        fn tags(&self) -> &BTreeMap<String, String> {
            &self.tags
        }
        fn created(&self) -> Option<jiff::Timestamp> {
            self.created
        }
        fn is_gone(&self) -> bool {
            self.gone
        }
    }

    fn provider() -> String {
        format!("{HOME}.{PROVIDER_NAME}")
    }

    fn now() -> jiff::Timestamp {
        "2026-12-05T12:00:00Z".parse().expect("time")
    }

    fn resource(name: &'static str, uid: &str, namespace: &str) -> Resource {
        Resource {
            name,
            tags: OwnershipTags::new(uid, KIND, HOME, PROVIDER_NAME)
                .with_owner_namespace(namespace)
                .to_map(),
            created: Some(now() - HOUR),
            gone: false,
        }
    }

    fn names(found: &[&Resource]) -> Vec<&'static str> {
        found.iter().map(|r| r.name).collect()
    }

    fn scope<'a>(
        provider: &'a str,
        live: &'a BTreeSet<String>,
        only_namespace: Option<&'a str>,
    ) -> SweepScope<'a> {
        SweepScope {
            provider,
            owner_kind: KIND,
            live_uids: live,
            only_namespace,
            now: now(),
            grace: SWEEP_GRACE,
        }
    }

    #[test]
    fn the_cadence_constants_are_the_adrs() {
        assert_eq!(SWEEP_INTERVAL, Duration::from_secs(600));
        assert_eq!(SWEEP_GRACE, Duration::from_secs(900));
        assert_eq!(MAX_SWEEP_DELETES_PER_PASS, 3);
        assert!(SWEEP_GRACE > SWEEP_INTERVAL);
    }

    #[test]
    fn only_an_old_live_resource_of_a_gone_owner_for_this_provider_is_a_candidate() {
        let orphan = resource("orphan", DEAD, HOME);
        let alive = resource("alive", LIVE, HOME);
        let mut going = resource("going", DEAD, HOME);
        going.gone = true;
        let mut other_provider = resource("other-provider", DEAD, HOME);
        other_provider
            .tags
            .insert(TAG_PROVIDER.into(), format!("{HOME}.cloud-b"));
        let mut image = resource("image", DEAD, HOME);
        image.tags = OwnershipTags::new(DEAD, "VMImage", HOME, PROVIDER_NAME).to_map();
        let mut young = resource("young", DEAD, HOME);
        young.created = Some(now() - Duration::from_secs(60));
        let mut undated = resource("undated", DEAD, HOME);
        undated.created = None;
        let untagged = Resource {
            name: "untagged",
            tags: BTreeMap::new(),
            created: Some(now() - HOUR),
            gone: false,
        };
        let all = [
            orphan,
            alive,
            going,
            other_provider,
            image,
            young,
            undated,
            untagged,
        ];
        let live = BTreeSet::from([LIVE.to_string()]);
        let provider = provider();
        assert_eq!(
            names(&sweep_candidates(&all, &scope(&provider, &live, None))),
            ["orphan"]
        );
    }

    /// ADR-0158 Decision 7: an empty owner tag is never judged.
    #[test]
    fn an_empty_owner_uid_is_never_a_candidate() {
        let mut empty = resource("empty", DEAD, HOME);
        empty.tags.insert(TAG_OWNER_UID.into(), String::new());
        let provider = provider();
        let live = BTreeSet::new();
        assert!(!is_candidate(&empty, &scope(&provider, &live, None)));
    }

    /// ADR-0158 Decision 5, amended: a home-only provider judges only its
    /// home namespace's resources, and never one without the namespace tag.
    #[test]
    fn a_home_only_sweep_never_judges_another_namespace() {
        let home = resource("home", DEAD, HOME);
        let tenant = resource("tenant", DEAD, "team-a");
        let mut untagged = resource("no-namespace", DEAD, HOME);
        untagged.tags.remove(TAG_OWNER_NAMESPACE);
        let all = [home, tenant, untagged];
        let live = BTreeSet::new();
        let provider = provider();
        assert_eq!(
            names(&sweep_candidates(
                &all,
                &scope(&provider, &live, Some(HOME))
            )),
            ["home"]
        );
        assert_eq!(
            sweep_candidates(&all, &scope(&provider, &live, None)).len(),
            all.len()
        );
    }

    #[test]
    fn the_grace_counts_from_creation_and_needs_a_creation_time() {
        assert!(past_grace(Some(now() - HOUR), now(), SWEEP_GRACE));
        assert!(past_grace(Some(now() - SWEEP_GRACE), now(), SWEEP_GRACE));
        assert!(!past_grace(Some(now()), now(), SWEEP_GRACE));
        assert!(!past_grace(Some(now() + HOUR), now(), Duration::ZERO));
        assert!(!past_grace(None, now(), Duration::ZERO));
    }

    #[test]
    fn a_report_defers_what_the_per_pass_limit_leaves() {
        let extra = 2;
        let report = SweepReport::for_candidates(MAX_SWEEP_DELETES_PER_PASS + extra);
        assert_eq!(report.found, MAX_SWEEP_DELETES_PER_PASS + extra);
        assert_eq!(report.deferred, extra);
        assert_eq!(SweepReport::for_candidates(1).deferred, 0);
    }

    #[cfg(feature = "provider")]
    mod runtime {
        use std::time::{Duration, Instant};

        use banlieue_provider_sdk::metrics::Metrics;

        use super::super::super::*;

        const KEY: &str = "banlieue-system.cloud-a";
        const INTERVAL: Duration = Duration::from_secs(600);
        const HINT: Duration = Duration::from_secs(17);
        const NAMES: SweepMetricNames = SweepMetricNames {
            sweeps: "banlieue_test_orphan_sweeps",
            resources: "banlieue_test_orphan_sweep_resources",
            resources_help: "Resources the test sweep judged",
        };

        #[tokio::test]
        async fn a_pass_deletes_at_most_its_limit_and_records_each_outcome() {
            let candidates: Vec<String> = (0..=MAX_SWEEP_DELETES_PER_PASS)
                .map(|n| format!("r{n}"))
                .collect();
            let report = delete_paced(candidates, |name| async move {
                let outcome = if name == "r1" {
                    DeleteOutcome::Failed("refused".into())
                } else {
                    DeleteOutcome::Deleted
                };
                (name, outcome)
            })
            .await;
            assert_eq!(report.found, MAX_SWEEP_DELETES_PER_PASS + 1);
            assert_eq!(report.deleted, ["r0", "r2"]);
            assert_eq!(report.failed, [("r1".to_string(), "refused".to_string())]);
            assert_eq!(report.deferred, 1);
            assert_eq!(report.throttled, None);
        }

        #[tokio::test]
        async fn a_throttled_delete_stops_the_pass_and_keeps_the_hint() {
            let candidates = vec!["a", "b", "c"];
            let report = delete_paced(candidates, |name| async move {
                let outcome = if name == "b" {
                    DeleteOutcome::Throttled(HINT)
                } else {
                    DeleteOutcome::Deleted
                };
                (name.to_string(), outcome)
            })
            .await;
            assert_eq!(report.deleted, ["a"]);
            assert_eq!(report.throttled, Some(HINT));
        }

        #[test]
        fn the_first_sweep_is_due_and_not_again_within_the_interval() {
            let clock = SweepClock::default();
            let start = Instant::now();
            assert!(clock.due(KEY, start, INTERVAL));
            assert!(!clock.due(KEY, start + INTERVAL / 2, INTERVAL));
            assert!(clock.due(KEY, start + INTERVAL, INTERVAL));
        }

        #[test]
        fn each_provider_has_its_own_cadence() {
            let clock = SweepClock::default();
            let now = Instant::now();
            assert!(clock.due(KEY, now, INTERVAL));
            assert!(clock.due("banlieue-system.cloud-b", now, INTERVAL));
        }

        fn registered() -> (Metrics, SweepMetrics) {
            let metrics = Metrics::new("banlieue-cloud-test");
            let sweep = SweepMetrics::default();
            sweep.register(&metrics, &NAMES);
            (metrics, sweep)
        }

        fn line(name: &str, result: &str, n: u64) -> String {
            format!(r#"{name}_total{{provider="{KEY}",result="{result}"}} {n}"#)
        }

        #[test]
        fn a_completed_sweep_counts_what_it_found_deleted_failed_and_deferred() {
            let (metrics, sweep) = registered();
            sweep.record(
                KEY,
                &SweepReport {
                    found: 5,
                    deleted: vec!["a".into(), "b".into()],
                    failed: vec![("c".into(), "refused".into())],
                    throttled: None,
                    deferred: 2,
                },
            );
            let text = metrics.encode().expect("encode");
            for expected in [
                line(NAMES.sweeps, sweep_result::COMPLETED, 1),
                line(NAMES.resources, resource_result::FOUND, 5),
                line(NAMES.resources, resource_result::DELETED, 2),
                line(NAMES.resources, resource_result::FAILED, 1),
                line(NAMES.resources, resource_result::DEFERRED, 2),
            ] {
                assert!(text.contains(&expected), "missing {expected}:\n{text}");
            }
        }

        #[test]
        fn a_throttled_sweep_is_counted_as_throttled_and_counts_add_up() {
            let (metrics, sweep) = registered();
            let report = SweepReport {
                found: 1,
                deleted: vec!["a".into()],
                throttled: Some(Duration::ZERO),
                ..SweepReport::default()
            };
            sweep.record(KEY, &report);
            sweep.record(KEY, &report);
            let text = metrics.encode().expect("encode");
            assert!(
                text.contains(&line(NAMES.sweeps, sweep_result::THROTTLED, 2)),
                "{text}"
            );
            assert!(
                text.contains(&line(NAMES.resources, resource_result::DELETED, 2)),
                "{text}"
            );
        }

        #[test]
        fn a_skipped_sweep_judged_nothing() {
            let (metrics, sweep) = registered();
            sweep.record_skipped(KEY);
            let text = metrics.encode().expect("encode");
            assert!(
                text.contains(&line(NAMES.sweeps, sweep_result::SKIPPED, 1)),
                "{text}"
            );
            assert!(
                !text.contains(&format!("{}_total{{", NAMES.resources)),
                "no resource series for a pass that judged nothing: {text}"
            );
        }

        #[test]
        fn an_unregistered_sweep_metrics_records_without_a_registry() {
            let sweep = SweepMetrics::default();
            sweep.record(KEY, &SweepReport::default());
            sweep.record_skipped(KEY);
        }
    }
}
