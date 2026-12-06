// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `microvms.rs`: the orphan sweep and the baseline memory
//! in use, against `FakeLambdaMicrovms`.

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::time::Duration;

    use banlieue_aws::lambda_microvms::{Architecture, MicrovmState};
    use banlieue_aws::{FakeLambdaMicrovms, LambdaMicrovmsApi};

    use super::super::*;
    use crate::test_support::{PROVIDER_TAG, image, launch};

    const OTHER_PROVIDER_TAG: &str = "banlieue-system.lmvm-other";
    const SMALL_MIB: u32 = 2048;
    const LARGE_MIB: u32 = 4096;

    fn past_grace(fake: &FakeLambdaMicrovms) -> jiff::Timestamp {
        fake.advance(SWEEP_GRACE + Duration::from_secs(1));
        fake.now()
    }

    fn ids(report: &SweepReport) -> Vec<String> {
        report.deleted.clone()
    }

    #[tokio::test]
    async fn own_images_are_those_tagged_for_this_provider_only() {
        let fake = FakeLambdaMicrovms::ca_central_1();
        let mine = image(&fake, "mine", SMALL_MIB, Some(PROVIDER_TAG)).await;
        image(&fake, "theirs", SMALL_MIB, Some(OTHER_PROVIDER_TAG)).await;
        image(&fake, "hand-published", SMALL_MIB, None).await;
        let own = own_images(&fake, PROVIDER_TAG).await.expect("lists");
        let arns: Vec<&str> = own.iter().map(|i| i.image_arn.as_str()).collect();
        assert_eq!(arns, vec![mine.as_str()]);
    }

    #[tokio::test]
    async fn an_unrecorded_microvm_of_an_own_image_is_terminated_past_its_grace() {
        let fake = FakeLambdaMicrovms::ca_central_1();
        let arn = image(&fake, "mine", SMALL_MIB, Some(PROVIDER_TAG)).await;
        let orphan = launch(&fake, &arn, "orphan").await;
        let report = sweep(&fake, PROVIDER_TAG, &BTreeSet::new(), past_grace(&fake))
            .await
            .expect("sweeps");
        assert_eq!(ids(&report), vec![orphan.clone()]);
        assert_eq!(report.found, 1);
        assert!(fake.peek_state(&orphan).is_some_and(|s| s.is_ending()));
    }

    #[tokio::test]
    async fn the_sweep_never_touches_a_microvm_a_live_machine_records() {
        let fake = FakeLambdaMicrovms::ca_central_1();
        let arn = image(&fake, "mine", SMALL_MIB, Some(PROVIDER_TAG)).await;
        let recorded = launch(&fake, &arn, "recorded").await;
        let live = BTreeSet::from([recorded.clone()]);
        let report = sweep(&fake, PROVIDER_TAG, &live, past_grace(&fake))
            .await
            .expect("sweeps");
        assert_eq!(report.found, 0);
        assert!(report.deleted.is_empty());
        assert_eq!(fake.peek_state(&recorded), Some(MicrovmState::Pending));
    }

    #[tokio::test]
    async fn the_sweep_never_touches_a_microvm_of_another_providers_image() {
        let fake = FakeLambdaMicrovms::ca_central_1();
        let theirs = image(&fake, "theirs", SMALL_MIB, Some(OTHER_PROVIDER_TAG)).await;
        let untagged = image(&fake, "template", SMALL_MIB, None).await;
        let a = launch(&fake, &theirs, "a").await;
        let b = launch(&fake, &untagged, "b").await;
        let report = sweep(&fake, PROVIDER_TAG, &BTreeSet::new(), past_grace(&fake))
            .await
            .expect("sweeps");
        assert_eq!(report.found, 0);
        for id in [a, b] {
            assert_eq!(fake.peek_state(&id), Some(MicrovmState::Pending));
        }
    }

    #[tokio::test]
    async fn a_launch_inside_the_grace_period_is_never_judged() {
        let fake = FakeLambdaMicrovms::ca_central_1();
        let arn = image(&fake, "mine", SMALL_MIB, Some(PROVIDER_TAG)).await;
        let fresh = launch(&fake, &arn, "fresh").await;
        let report = sweep(&fake, PROVIDER_TAG, &BTreeSet::new(), fake.now())
            .await
            .expect("sweeps");
        assert_eq!(report.found, 0);
        assert_eq!(fake.peek_state(&fresh), Some(MicrovmState::Pending));
    }

    #[tokio::test]
    async fn an_ending_microvm_is_not_a_candidate() {
        let fake = FakeLambdaMicrovms::ca_central_1();
        let arn = image(&fake, "mine", SMALL_MIB, Some(PROVIDER_TAG)).await;
        let id = launch(&fake, &arn, "ending").await;
        fake.terminate_microvm(&id).await.expect("terminates");
        let report = sweep(&fake, PROVIDER_TAG, &BTreeSet::new(), past_grace(&fake))
            .await
            .expect("sweeps");
        assert_eq!(report.found, 0);
    }

    #[tokio::test]
    async fn a_pass_terminates_at_most_the_per_pass_limit() {
        let fake = FakeLambdaMicrovms::ca_central_1();
        let arn = image(&fake, "mine", SMALL_MIB, Some(PROVIDER_TAG)).await;
        let extra = 2;
        for n in 0..MAX_SWEEP_DELETES_PER_PASS + extra {
            launch(&fake, &arn, &format!("orphan-{n}")).await;
        }
        let report = sweep(&fake, PROVIDER_TAG, &BTreeSet::new(), past_grace(&fake))
            .await
            .expect("sweeps");
        assert_eq!(report.deleted.len(), MAX_SWEEP_DELETES_PER_PASS);
        assert_eq!(report.deferred, extra);
    }

    #[tokio::test]
    async fn a_throttled_terminate_stops_the_pass_with_the_services_hint() {
        let fake = FakeLambdaMicrovms::ca_central_1();
        let arn = image(&fake, "mine", SMALL_MIB, Some(PROVIDER_TAG)).await;
        launch(&fake, &arn, "orphan").await;
        let now = past_grace(&fake);
        let images = own_images(&fake, PROVIDER_TAG).await.expect("lists");
        let items = microvms_of(&fake, &images).await.expect("lists");
        let hint = Duration::from_secs(7);
        fake.throttle_next(1, Some(hint));
        let candidates = sweep_candidates(&items, &BTreeSet::new(), now, SWEEP_GRACE);
        assert_eq!(candidates.len(), 1);
        let report = banlieue_cloud::sweep::delete_paced(candidates, |item| {
            let fake = &fake;
            async move {
                let outcome = match fake.terminate_microvm(&item.microvm_id).await {
                    Err(e) if e.is_throttled() => banlieue_cloud::sweep::DeleteOutcome::Throttled(
                        e.retry_after().unwrap_or(THROTTLE_HINT),
                    ),
                    _ => banlieue_cloud::sweep::DeleteOutcome::Deleted,
                };
                (item.microvm_id.clone(), outcome)
            }
        })
        .await;
        assert_eq!(report.throttled, Some(hint));
    }

    #[test]
    fn baseline_memory_counts_live_microvms_of_this_architecture_by_their_version() {
        let fake_item = |id: &str, image: &str, state: MicrovmState| {
            banlieue_aws::lambda_microvms::MicrovmItem {
                microvm_id: id.into(),
                state,
                image_arn: image.into(),
                image_version: "1.0".into(),
                started_at: None,
            }
        };
        let items = vec![
            fake_item("a", "small", MicrovmState::Running),
            fake_item("b", "small", MicrovmState::Suspended),
            fake_item("c", "large", MicrovmState::Pending),
            fake_item("d", "small", MicrovmState::Terminated),
            fake_item("e", "x86", MicrovmState::Running),
            fake_item("f", "unknown", MicrovmState::Running),
        ];
        let info = |arch: Architecture, mib: u32| VersionInfo {
            architectures: vec![arch],
            minimum_memory_mib: Some(mib),
        };
        let versions = BTreeMap::from([
            (
                ("small".into(), "1.0".into()),
                info(Architecture::Arm64, SMALL_MIB),
            ),
            (
                ("large".into(), "1.0".into()),
                info(Architecture::Arm64, LARGE_MIB),
            ),
            (
                ("x86".into(), "1.0".into()),
                info(Architecture::X86_64, LARGE_MIB),
            ),
        ]);
        let used = baseline_used_mib(&items, &versions, &Architecture::Arm64);
        // a + b (small), c (large), f (unknown: the largest size); d ended,
        // e is the other architecture.
        assert_eq!(
            used,
            u64::from(SMALL_MIB) * 2 + u64::from(LARGE_MIB) + largest_size_mib()
        );
        assert_eq!(largest_size_mib(), 8192);
    }

    #[tokio::test]
    async fn baseline_memory_is_read_from_the_account() {
        let fake = FakeLambdaMicrovms::ca_central_1();
        let small = image(&fake, "small", SMALL_MIB, Some(PROVIDER_TAG)).await;
        let large = image(&fake, "large", LARGE_MIB, None).await;
        launch(&fake, &small, "a").await;
        launch(&fake, &large, "b").await;
        let gone = launch(&fake, &small, "c").await;
        fake.terminate_microvm(&gone).await.expect("terminates");
        let used = used_baseline_mib(&fake, &Architecture::Arm64)
            .await
            .expect("reads");
        assert_eq!(used, u64::from(SMALL_MIB + LARGE_MIB));
        assert_eq!(
            used_baseline_mib(&fake, &Architecture::X86_64)
                .await
                .expect("reads"),
            0
        );
    }
}
