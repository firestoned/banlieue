// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `fake_lambda_microvms.rs`: the fake must refuse what the
//! service refuses (rules/testing.md, rule 1), so the provider and the
//! publisher tested against it meet the typed errors a real account
//! produces.

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::time::Duration;

    use super::super::*;
    use crate::error::Error;
    use crate::lambda_api::LambdaMicrovmsApi;
    use crate::lambda_microvms::{
        Architecture, CreateMicrovmImageRequest, IdlePolicy, MAX_MAXIMUM_DURATION_SECONDS,
        MAX_RUN_HOOK_PAYLOAD_CHARS, ManagedImageVersionStatus, MicrovmFilter, MicrovmImageConfig,
        MicrovmImageState, MicrovmImageVersionState, MicrovmState, RunMicrovmRequest,
        UpdateMicrovmImageRequest,
    };

    const SIZE_MIB: u32 = 512;

    fn fake_with_image() -> (FakeLambdaMicrovms, String) {
        let fake = FakeLambdaMicrovms::ca_central_1();
        let arn = fake.add_image("sandbox-512", SIZE_MIB, Architecture::Arm64);
        (fake, arn)
    }

    fn run(arn: &str, token: &str) -> RunMicrovmRequest {
        RunMicrovmRequest {
            image_arn: arn.to_string(),
            image_version: Some(FIRST_IMAGE_VERSION.to_string()),
            client_token: token.to_string(),
            run_hook_payload: Some("payload".to_string()),
            maximum_duration_seconds: 600,
            ..RunMicrovmRequest::default()
        }
    }

    fn config(fake: &FakeLambdaMicrovms) -> MicrovmImageConfig {
        MicrovmImageConfig {
            base_image_arn: fake.base_image_arn(),
            base_image_version: Some(FAKE_BASE_VERSION.to_string()),
            build_role_arn: "arn:aws:iam::111122223333:role/build".to_string(),
            code_artifact_uri: "s3://banlieue-staging-example/c.zip".to_string(),
            architecture: Some(Architecture::Arm64),
            minimum_memory_mib: Some(SIZE_MIB),
            ..MicrovmImageConfig::default()
        }
    }

    fn create(fake: &FakeLambdaMicrovms, name: &str) -> CreateMicrovmImageRequest {
        CreateMicrovmImageRequest {
            name: name.to_string(),
            tags: BTreeMap::from([("banlieue-provider".to_string(), "ns.p".to_string())]),
            config: config(fake),
        }
    }

    fn code(err: &Error) -> String {
        err.fault().map(|f| f.code.clone()).unwrap_or_default()
    }

    // ----- run and idempotency ---------------------------------------------

    #[tokio::test]
    async fn a_run_is_pending_then_running_with_an_id_and_endpoint() {
        let (fake, arn) = fake_with_image();
        let m = fake.run_microvm(&run(&arn, "t-1")).await.unwrap();
        assert_eq!(m.state, MicrovmState::Pending);
        assert!(m.microvm_id.starts_with("microvm-"), "{}", m.microvm_id);
        assert!(m.endpoint.ends_with(".lambda-microvm.ca-central-1.on.aws"));
        assert!(
            !m.endpoint.starts_with("https://"),
            "no scheme, as measured"
        );
        assert_eq!(m.image_arn, arn);
        assert_eq!(m.image_version, FIRST_IMAGE_VERSION);
        assert_eq!(
            m.expires_at(),
            m.started_at
                .map(|s| s + jiff::SignedDuration::from_secs(600))
        );
        fake.settle(&m.microvm_id);
        let got = fake.get_microvm(&m.microvm_id).await.unwrap().unwrap();
        assert_eq!(got.state, MicrovmState::Running);
    }

    #[tokio::test]
    async fn the_same_token_and_parameters_are_the_same_microvm() {
        let (fake, arn) = fake_with_image();
        let first = fake.run_microvm(&run(&arn, "t-1")).await.unwrap();
        let again = fake.run_microvm(&run(&arn, "t-1")).await.unwrap();
        assert_eq!(first.microvm_id, again.microvm_id);
        assert_eq!(fake.microvm_count(), 1);
    }

    #[tokio::test]
    async fn the_same_token_with_other_parameters_is_a_validation_exception() {
        let (fake, arn) = fake_with_image();
        fake.run_microvm(&run(&arn, "t-1")).await.unwrap();
        let mut other = run(&arn, "t-1");
        other.run_hook_payload = Some("another".to_string());
        let err = fake.run_microvm(&other).await.unwrap_err();
        assert!(matches!(err, Error::InvalidRequest(_)), "{err}");
        assert_eq!(code(&err), "ValidationException");
        assert_eq!(fake.microvm_count(), 1);
    }

    #[tokio::test]
    async fn the_service_refuses_a_long_payload_and_a_duration_out_of_range() {
        let (fake, arn) = fake_with_image();
        let mut long = run(&arn, "t-1");
        long.run_hook_payload = Some("x".repeat(MAX_RUN_HOOK_PAYLOAD_CHARS + 1));
        let err = fake.run_microvm_unchecked(&long).unwrap_err();
        assert_eq!(code(&err), "ValidationException");
        for duration in [0, MAX_MAXIMUM_DURATION_SECONDS + 1] {
            let mut r = run(&arn, "t-2");
            r.maximum_duration_seconds = duration;
            let err = fake.run_microvm_unchecked(&r).unwrap_err();
            assert_eq!(code(&err), "ValidationException", "{duration}");
        }
        // Through the trait, the client's own check refuses first, as the
        // real client does.
        assert!(matches!(
            fake.run_microvm(&long).await,
            Err(Error::Invalid(_))
        ));
        assert_eq!(fake.microvm_count(), 0);
    }

    #[tokio::test]
    async fn an_image_named_by_its_bare_name_is_an_invalid_arn() {
        let (fake, _) = fake_with_image();
        let err = fake
            .run_microvm_unchecked(&run("sandbox-512", "t-1"))
            .unwrap_err();
        assert_eq!(code(&err), "ValidationException");
        assert!(err.to_string().contains("Invalid ARN format"), "{err}");
    }

    #[tokio::test]
    async fn an_unknown_image_or_version_is_not_found_and_an_unbuilt_one_is_refused() {
        let (fake, arn) = fake_with_image();
        let unknown = arn.replace("sandbox-512", "nothing");
        let err = fake.run_microvm(&run(&unknown, "t-1")).await.unwrap_err();
        assert!(err.is_not_found(), "{err}");
        let mut version = run(&arn, "t-2");
        version.image_version = Some("9.0".to_string());
        assert!(fake.run_microvm(&version).await.unwrap_err().is_not_found());

        let image = fake
            .create_microvm_image(&create(&fake, "building"))
            .await
            .unwrap();
        let err = fake
            .run_microvm(&run(&image.image_arn, "t-3"))
            .await
            .unwrap_err();
        assert_eq!(code(&err), "ValidationException", "{err}");
    }

    #[tokio::test]
    async fn without_a_version_the_latest_active_one_runs() {
        let (fake, arn) = fake_with_image();
        let mut r = run(&arn, "t-1");
        r.image_version = None;
        let m = fake.run_microvm(&r).await.unwrap();
        assert_eq!(m.image_version, FIRST_IMAGE_VERSION);
    }

    #[tokio::test]
    async fn the_baseline_memory_quota_counts_live_microvms_per_architecture() {
        let (fake, arn) = fake_with_image();
        let x86 = fake.add_image("sandbox-x86", SIZE_MIB, Architecture::X86_64);
        fake.set_memory_quota_mib(Architecture::Arm64, u64::from(SIZE_MIB) * 2);
        fake.run_microvm(&run(&arn, "t-1")).await.unwrap();
        let second = fake.run_microvm(&run(&arn, "t-2")).await.unwrap();
        let err = fake.run_microvm(&run(&arn, "t-3")).await.unwrap_err();
        assert!(matches!(err, Error::QuotaExceeded(_)), "{err}");
        assert_eq!(err.fault().unwrap().status, 402);
        // Another architecture has its own quota.
        fake.run_microvm(&run(&x86, "t-4")).await.unwrap();
        // An ending MicroVM no longer counts.
        fake.terminate_microvm(&second.microvm_id).await.unwrap();
        fake.run_microvm(&run(&arn, "t-3")).await.unwrap();
        // A retried token still answers, even with the quota full.
        fake.run_microvm(&run(&arn, "t-1")).await.unwrap();
    }

    #[tokio::test]
    async fn no_capacity_is_insufficient_capacity() {
        let (fake, arn) = fake_with_image();
        fake.set_insufficient_capacity(true);
        let err = fake.run_microvm(&run(&arn, "t-1")).await.unwrap_err();
        assert!(matches!(err, Error::InsufficientCapacity(_)), "{err}");
        fake.set_insufficient_capacity(false);
        fake.run_microvm(&run(&arn, "t-1")).await.unwrap();
    }

    // ----- lifecycle ------------------------------------------------------------

    #[tokio::test]
    async fn suspend_needs_running_and_resume_of_a_running_one_is_a_no_op() {
        let (fake, arn) = fake_with_image();
        let id = fake
            .run_microvm(&run(&arn, "t-1"))
            .await
            .unwrap()
            .microvm_id;
        let err = fake.suspend_microvm(&id).await.unwrap_err();
        assert!(err.is_conflict(), "pending: {err}");
        let err = fake.resume_microvm(&id).await.unwrap_err();
        assert!(err.is_conflict(), "pending: {err}");
        fake.settle(&id);
        // Measured 2026-12-09: ResumeMicrovm on a RUNNING MicroVM succeeds
        // and changes nothing.
        fake.resume_microvm(&id).await.unwrap();
        assert_eq!(fake.peek_state(&id), Some(MicrovmState::Running));
        fake.settle(&id);
        assert_eq!(fake.peek_state(&id), Some(MicrovmState::Running));

        fake.suspend_microvm(&id).await.unwrap();
        assert_eq!(fake.peek_state(&id), Some(MicrovmState::Suspending));
        assert!(fake.suspend_microvm(&id).await.unwrap_err().is_conflict());
        fake.settle(&id);
        assert_eq!(fake.peek_state(&id), Some(MicrovmState::Suspended));
        // Measured 2026-12-09: SuspendMicrovm on a SUSPENDED MicroVM
        // succeeds and changes nothing.
        fake.suspend_microvm(&id).await.unwrap();
        assert_eq!(fake.peek_state(&id), Some(MicrovmState::Suspended));

        fake.resume_microvm(&id).await.unwrap();
        assert_eq!(
            fake.peek_state(&id),
            Some(MicrovmState::Suspended),
            "stays SUSPENDED while /resume runs"
        );
        fake.settle(&id);
        assert_eq!(fake.peek_state(&id), Some(MicrovmState::Running));
    }

    #[tokio::test]
    async fn terminate_is_idempotent_and_a_forgotten_microvm_is_gone() {
        let (fake, arn) = fake_with_image();
        let id = fake
            .run_microvm(&run(&arn, "t-1"))
            .await
            .unwrap()
            .microvm_id;
        fake.settle(&id);
        fake.terminate_microvm(&id).await.unwrap();
        assert_eq!(fake.peek_state(&id), Some(MicrovmState::Terminating));
        fake.terminate_microvm(&id).await.unwrap();
        fake.settle(&id);
        let ended = fake.get_microvm(&id).await.unwrap().unwrap();
        assert_eq!(ended.state, MicrovmState::Terminated);
        assert!(ended.terminated_at.is_some());
        assert!(!ended.reached_maximum_duration());
        assert!(fake.suspend_microvm(&id).await.unwrap_err().is_conflict());
        fake.terminate_microvm(&id).await.unwrap();

        fake.forget(&id);
        assert!(fake.get_microvm(&id).await.unwrap().is_none());
        fake.terminate_microvm(&id).await.unwrap();
        assert!(fake.suspend_microvm(&id).await.unwrap_err().is_not_found());
        assert!(fake.get_microvm("microvm-unknown").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn a_microvm_at_its_maximum_duration_ends_as_expired() {
        let (fake, arn) = fake_with_image();
        let id = fake
            .run_microvm(&run(&arn, "t-1"))
            .await
            .unwrap()
            .microvm_id;
        fake.settle(&id);
        fake.advance(Duration::from_secs(599));
        assert_eq!(fake.peek_state(&id), Some(MicrovmState::Running));
        fake.advance(Duration::from_secs(1));
        let ending = fake.get_microvm(&id).await.unwrap().unwrap();
        assert_eq!(ending.state, MicrovmState::Terminating);
        assert_eq!(ending.state_reason.as_deref(), Some(FAKE_EXPIRED_REASON));
        fake.settle(&id);
        let ended = fake.get_microvm(&id).await.unwrap().unwrap();
        assert_eq!(ended.state, MicrovmState::Terminated);
        assert!(ended.reached_maximum_duration());
    }

    #[tokio::test]
    async fn suspended_time_counts_toward_the_maximum_duration() {
        let (fake, arn) = fake_with_image();
        let id = fake
            .run_microvm(&run(&arn, "t-1"))
            .await
            .unwrap()
            .microvm_id;
        fake.settle(&id);
        fake.suspend_microvm(&id).await.unwrap();
        fake.settle(&id);
        fake.advance(Duration::from_secs(600));
        assert_eq!(fake.peek_state(&id), Some(MicrovmState::Terminating));
    }

    #[tokio::test]
    async fn a_failed_run_hook_ends_a_pending_microvm_that_never_ran() {
        let (fake, arn) = fake_with_image();
        let id = fake
            .run_microvm(&run(&arn, "t-1"))
            .await
            .unwrap()
            .microvm_id;
        fake.fail_run(&id, "run hook timed out");
        fake.settle(&id);
        let ended = fake.get_microvm(&id).await.unwrap().unwrap();
        assert_eq!(ended.state, MicrovmState::Terminated);
        assert_eq!(ended.state_reason.as_deref(), Some("run hook timed out"));
        assert!(!ended.reached_maximum_duration());
    }

    #[tokio::test]
    async fn the_idle_policy_suspends_resumes_on_traffic_and_ends_a_long_suspension() {
        let (fake, arn) = fake_with_image();
        let mut r = run(&arn, "t-1");
        r.idle_policy = Some(IdlePolicy {
            max_idle_duration_seconds: 60,
            suspended_duration_seconds: 120,
            auto_resume_enabled: true,
        });
        let id = fake.run_microvm(&r).await.unwrap().microvm_id;
        let plain = fake
            .run_microvm(&run(&arn, "t-2"))
            .await
            .unwrap()
            .microvm_id;
        fake.settle(&id);
        fake.settle(&plain);
        assert!(fake.idle_suspend(&plain).is_err(), "no idle policy");
        fake.idle_suspend(&id).unwrap();
        fake.settle(&id);
        fake.traffic_resume(&id).unwrap();
        fake.settle(&id);
        assert_eq!(fake.peek_state(&id), Some(MicrovmState::Running));
        fake.idle_suspend(&id).unwrap();
        fake.settle(&id);
        fake.advance(Duration::from_secs(120));
        assert_eq!(fake.peek_state(&id), Some(MicrovmState::Terminating));
    }

    /// Measured: with a `suspendedDurationSeconds` of 0 the service ends an
    /// idle MicroVM instead of suspending it, and says it exceeded its
    /// maximum lifetime.
    #[tokio::test]
    async fn a_suspended_duration_of_zero_ends_an_idle_microvm() {
        let (fake, arn) = fake_with_image();
        let mut r = run(&arn, "t-1");
        r.idle_policy = Some(IdlePolicy {
            max_idle_duration_seconds: 60,
            suspended_duration_seconds: 0,
            auto_resume_enabled: true,
        });
        let id = fake.run_microvm(&r).await.unwrap().microvm_id;
        fake.settle(&id);
        fake.idle_suspend(&id).unwrap();
        let ending = fake.get_microvm(&id).await.unwrap().unwrap();
        assert!(ending.state.is_ending(), "{:?}", ending.state);
        assert_eq!(ending.state_reason.as_deref(), Some(FAKE_IDLE_ENDED_REASON));
        assert!(!ending.reached_maximum_duration());
    }

    #[tokio::test]
    async fn list_filters_by_image_and_shows_terminated_ones_until_forgotten() {
        let (fake, arn) = fake_with_image();
        let other = fake.add_image("other", SIZE_MIB, Architecture::Arm64);
        let a = fake
            .run_microvm(&run(&arn, "t-1"))
            .await
            .unwrap()
            .microvm_id;
        fake.run_microvm(&run(&other, "t-2")).await.unwrap();
        fake.terminate_microvm(&a).await.unwrap();
        fake.settle(&a);
        let mine = fake
            .list_microvms(&MicrovmFilter::image(&arn))
            .await
            .unwrap();
        assert_eq!(mine.len(), 1);
        assert_eq!(mine[0].state, MicrovmState::Terminated);
        assert_eq!(
            fake.list_microvms(&MicrovmFilter::default())
                .await
                .unwrap()
                .len(),
            2
        );
        fake.forget(&a);
        assert!(
            fake.list_microvms(&MicrovmFilter::image(&arn))
                .await
                .unwrap()
                .is_empty()
        );
        let unknown = arn.replace("sandbox-512", "nothing");
        assert!(
            fake.list_microvms(&MicrovmFilter::image(&unknown))
                .await
                .unwrap_err()
                .is_not_found()
        );
    }

    // ----- images ---------------------------------------------------------------

    #[tokio::test]
    async fn an_image_builds_then_a_new_version_builds_beside_it() {
        let fake = FakeLambdaMicrovms::ca_central_1();
        let image = fake
            .create_microvm_image(&create(&fake, "sandbox-512"))
            .await
            .unwrap();
        assert_eq!(image.state, MicrovmImageState::Creating);
        assert_eq!(image.image_version.as_deref(), Some(FIRST_IMAGE_VERSION));
        assert_eq!(image.tags["banlieue-provider"], "ns.p");
        let arn = image.image_arn.clone();
        let v1 = fake
            .get_microvm_image_version(&arn, "1.0")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(v1.state, MicrovmImageVersionState::Pending);
        assert_eq!(v1.minimum_memory_mib, Some(SIZE_MIB));

        let update = UpdateMicrovmImageRequest {
            image_arn: arn.clone(),
            config: config(&fake),
        };
        // Measured: an update while a build runs is a 400, not a 409.
        let err = fake.update_microvm_image(&update).await.unwrap_err();
        assert_eq!(
            code(&err),
            "ValidationException",
            "a build is in progress: {err}"
        );

        fake.complete_build(&arn, "1.0");
        let built = fake.get_microvm_image(&arn).await.unwrap().unwrap();
        assert_eq!(built.state, MicrovmImageState::Created);
        assert_eq!(built.latest_active_image_version.as_deref(), Some("1.0"));
        assert!(
            fake.get_microvm_image_version(&arn, "1.0")
                .await
                .unwrap()
                .unwrap()
                .is_runnable()
        );

        let v2 = fake.update_microvm_image(&update).await.unwrap();
        assert_eq!(v2.state, MicrovmImageState::Updating);
        let v2_version = v2.image_version.unwrap();
        assert_ne!(v2_version, "1.0");
        fake.fail_build(&arn, &v2_version, "CONTAINER_BUILD_FAILED");
        let failed = fake.get_microvm_image(&arn).await.unwrap().unwrap();
        assert_eq!(failed.state, MicrovmImageState::UpdateFailed);
        assert_eq!(
            failed.latest_failed_image_version.as_deref(),
            Some(v2_version.as_str())
        );
        assert_eq!(failed.latest_active_image_version.as_deref(), Some("1.0"));
        let versions = fake.list_microvm_image_versions(&arn).await.unwrap();
        assert_eq!(versions.len(), 2);
        let bad = versions
            .iter()
            .find(|v| v.image_version == v2_version)
            .unwrap();
        assert_eq!(bad.state, MicrovmImageVersionState::Failed);
        assert_eq!(bad.state_reason.as_deref(), Some("CONTAINER_BUILD_FAILED"));
    }

    #[tokio::test]
    async fn an_image_name_in_use_is_a_conflict() {
        let fake = FakeLambdaMicrovms::ca_central_1();
        fake.create_microvm_image(&create(&fake, "dup"))
            .await
            .unwrap();
        let err = fake
            .create_microvm_image(&create(&fake, "dup"))
            .await
            .unwrap_err();
        assert!(err.is_conflict(), "{err}");
    }

    #[tokio::test]
    async fn an_unknown_or_recalled_base_image_is_refused() {
        let fake = FakeLambdaMicrovms::ca_central_1();
        let mut unknown = create(&fake, "a");
        unknown.config.base_image_version = Some("99.0".to_string());
        assert!(
            fake.create_microvm_image(&unknown)
                .await
                .unwrap_err()
                .is_not_found()
        );
        fake.add_managed_version(
            "1.0",
            ManagedImageVersionStatus::Recalled,
            &[Architecture::Arm64],
        );
        let mut recalled = create(&fake, "b");
        recalled.config.base_image_version = Some("1.0".to_string());
        let err = fake.create_microvm_image(&recalled).await.unwrap_err();
        assert_eq!(code(&err), "ValidationException", "{err}");
        let versions = fake
            .list_managed_microvm_image_versions(&fake.base_image_arn())
            .await
            .unwrap();
        assert!(
            versions
                .iter()
                .any(|v| v.status == Some(ManagedImageVersionStatus::Recalled))
        );
    }

    /// An image with versions `1.0` and `2.0`, both built, settled.
    async fn fake_with_two_versions() -> (FakeLambdaMicrovms, String) {
        let (fake, arn) = fake_with_image();
        let update = UpdateMicrovmImageRequest {
            image_arn: arn.clone(),
            config: config(&fake),
        };
        let v2 = fake.update_microvm_image(&update).await.unwrap();
        fake.complete_build(&arn, v2.image_version.as_deref().unwrap());
        (fake, arn)
    }

    #[tokio::test]
    async fn the_last_version_is_refused_and_goes_with_its_image() {
        let (fake, arn) = fake_with_image();
        // Measured: "This is the last version. Please delete the entire image".
        let err = fake
            .delete_microvm_image_version(&arn, FIRST_IMAGE_VERSION)
            .await
            .unwrap_err();
        assert_eq!(code(&err), "ValidationException", "{err}");
        assert!(
            fake.get_microvm_image_version(&arn, FIRST_IMAGE_VERSION)
                .await
                .unwrap()
                .is_some()
        );
        // Measured: deleting the image takes its last version with it.
        fake.delete_microvm_image(&arn).await.unwrap();
        assert!(fake.get_microvm_image(&arn).await.unwrap().is_none());
        fake.delete_microvm_image(&arn).await.unwrap();
        assert!(
            fake.list_microvm_image_versions(&arn)
                .await
                .unwrap_err()
                .is_not_found()
        );
    }

    #[tokio::test]
    async fn a_version_delete_leaves_the_image_updating_until_read() {
        let (fake, arn) = fake_with_two_versions().await;
        fake.delete_microvm_image_version(&arn, FIRST_IMAGE_VERSION)
            .await
            .unwrap();
        // A second delete straight after is measured as a 409.
        let err = fake.delete_microvm_image(&arn).await.unwrap_err();
        assert!(err.is_conflict(), "the image is updating: {err}");
        let update = UpdateMicrovmImageRequest {
            image_arn: arn.clone(),
            config: config(&fake),
        };
        let err = fake.update_microvm_image(&update).await.unwrap_err();
        assert_eq!(code(&err), "ValidationException", "{err}");
        // The read that sees UPDATING is the last one to see it.
        let busy = fake.get_microvm_image(&arn).await.unwrap().unwrap();
        assert_eq!(busy.state, MicrovmImageState::Updating);
        let idle = fake.get_microvm_image(&arn).await.unwrap().unwrap();
        assert_eq!(idle.state, MicrovmImageState::Updated);
        // Gone is done.
        fake.delete_microvm_image_version(&arn, FIRST_IMAGE_VERSION)
            .await
            .unwrap();
        fake.delete_microvm_image(&arn).await.unwrap();
        assert!(fake.get_microvm_image(&arn).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn an_image_with_several_versions_left_is_not_deleted() {
        let (fake, arn) = fake_with_two_versions().await;
        let err = fake.delete_microvm_image(&arn).await.unwrap_err();
        assert!(err.is_conflict(), "versions are left: {err}");
        assert!(fake.get_microvm_image(&arn).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn an_update_retried_with_its_token_returns_the_same_version() {
        let (fake, arn) = fake_with_image();
        let update = UpdateMicrovmImageRequest {
            image_arn: arn.clone(),
            config: MicrovmImageConfig {
                client_token: Some("update-1".to_string()),
                ..config(&fake)
            },
        };
        let first = fake.update_microvm_image(&update).await.unwrap();
        let version = first.image_version.clone().unwrap();
        // The build is in progress: the same token and body is the same
        // version, not a conflict and not a third version.
        let again = fake.update_microvm_image(&update).await.unwrap();
        assert_eq!(again.image_version.as_deref(), Some(version.as_str()));
        assert_eq!(
            fake.list_microvm_image_versions(&arn).await.unwrap().len(),
            2
        );

        let other = UpdateMicrovmImageRequest {
            config: MicrovmImageConfig {
                code_artifact_uri: "s3://banlieue-staging-example/other.zip".to_string(),
                ..update.config.clone()
            },
            ..update.clone()
        };
        let err = fake.update_microvm_image(&other).await.unwrap_err();
        assert!(matches!(err, Error::InvalidRequest(_)), "{err}");
    }

    #[tokio::test]
    async fn images_are_listed_by_name_substring() {
        let (fake, _) = fake_with_image();
        fake.add_image("other", SIZE_MIB, Architecture::Arm64);
        assert_eq!(fake.list_microvm_images(None).await.unwrap().len(), 2);
        let found = fake.list_microvm_images(Some("sandbox")).await.unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "sandbox-512");
    }

    #[tokio::test]
    async fn only_a_known_image_is_tagged_and_tags_merge_and_drop() {
        let (fake, arn) = fake_with_image();
        let tags = BTreeMap::from([
            ("a".to_string(), "1".to_string()),
            ("b".to_string(), "2".to_string()),
        ]);
        fake.tag_resource(&arn, &tags).await.unwrap();
        fake.untag_resource(&arn, &["a".to_string()]).await.unwrap();
        let now = fake.list_tags(&arn).await.unwrap();
        assert_eq!(now.get("b").map(String::as_str), Some("2"));
        assert!(!now.contains_key("a"));
        let unknown = arn.replace("sandbox-512", "nothing");
        assert!(fake.list_tags(&unknown).await.unwrap_err().is_not_found());
        assert!(matches!(
            fake.tag_resource("microvm-0f1e", &tags).await,
            Err(Error::Invalid(_))
        ));
    }

    // ----- throttling and quotas ---------------------------------------------------

    #[tokio::test]
    async fn throttled_calls_carry_retry_after_and_count_toward_sustained() {
        let (fake, arn) = fake_with_image();
        fake.throttle_next(1, Some(Duration::from_secs(2)));
        let err = fake.run_microvm(&run(&arn, "t-1")).await.unwrap_err();
        assert!(err.is_throttled());
        assert_eq!(err.retry_after(), Some(Duration::from_secs(2)));
        assert_eq!(fake.microvm_count(), 0);
        fake.run_microvm(&run(&arn, "t-1")).await.unwrap();

        let calls = u32::try_from(crate::retry::SUSTAINED_THROTTLE_COUNT).unwrap();
        fake.throttle_next(calls, None);
        for _ in 0..calls {
            assert!(fake.list_microvms(&MicrovmFilter::default()).await.is_err());
        }
        assert!(fake.throttling_sustained());
        fake.reset_throttling();
        assert!(!fake.throttling_sustained());
    }

    #[tokio::test]
    async fn the_service_quota_is_what_was_set_and_none_otherwise() {
        let fake = FakeLambdaMicrovms::ca_central_1();
        fake.set_service_quota("lambda", "L-0123ABCD", 8.0);
        let q = fake
            .service_quota("lambda", "L-0123ABCD")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(q.whole_units(), 8);
        assert!(
            fake.service_quota("lambda", "L-89ABCDEF")
                .await
                .unwrap()
                .is_none()
        );
        assert!(matches!(
            fake.service_quota("lambda", "nope").await,
            Err(Error::Invalid(_))
        ));
    }
}
