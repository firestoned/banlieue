// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for the `LambdaMicrovmMachine` reconciler.
//!
//! `converge` and `finalize` take `&dyn LambdaMicrovmsApi`, so these drive
//! the real lifecycle against `FakeLambdaMicrovms`, which refuses what the
//! service refuses. Its clock and its MicroVMs' states only move when a test
//! moves them (`advance`, `settle`, `fail_run`, `forget`), so every
//! transition below is explicit.

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;
    use std::time::{Duration, Instant};

    use banlieue_api::banlieue::LambdaMicrovmsIdlePolicy;
    use banlieue_api::common::{PowerState, ProviderReference};
    use banlieue_api::infrastructure::LambdaMicrovmEgressConnector;
    use banlieue_aws::fake_lambda_microvms::FIRST_IMAGE_VERSION;
    use banlieue_aws::lambda_microvms::Architecture as AwsArchitecture;
    use banlieue_aws::{FakeLambdaMicrovms, LambdaMicrovmsApi};
    use banlieue_provider_sdk::status::find_condition;

    use super::super::*;
    use crate::test_support::{
        self, CONNECTOR_ARN, EXECUTION_ROLE_ARN, KMS_KEY_ARN, PROVIDER, REGION, SIZE_SMALL,
    };

    const UID: &str = "0f3c9a1e-0000-4000-8000-000000000001";
    const OTHER_UID: &str = "0f3c9a1e-0000-4000-8000-000000000002";
    const GENERATION: i64 = 1;
    const PAYLOAD: &str = "{\"task\":\"hello\"}";
    const SHORT_LIFE_SECONDS: u32 = 120;
    const IDLE_SECONDS: u32 = 300;
    const LONG_LIFE_SECONDS: u32 = 28_800;

    struct Rig {
        fake: FakeLambdaMicrovms,
        image_arn: String,
        target: Target,
    }

    fn rig_with(target: Target) -> Rig {
        let fake = FakeLambdaMicrovms::ca_central_1();
        let image_arn = fake.add_image("sandbox-2048", SIZE_SMALL, AwsArchitecture::Arm64);
        Rig {
            fake,
            image_arn,
            target,
        }
    }

    fn rig() -> Rig {
        rig_with(target())
    }

    fn target() -> Target {
        Target::from_provider(&test_support::provider(test_support::capabilities()))
            .expect("target")
    }

    fn idle_target(auto_resume: bool) -> Target {
        let mut provider = test_support::provider(test_support::capabilities());
        let mut block = test_support::lmvm();
        block.idle_policy = Some(LambdaMicrovmsIdlePolicy {
            max_idle_seconds: IDLE_SECONDS,
            auto_resume,
            suspended_seconds: None,
        });
        provider.spec.connection.lambda_microvms = Some(block);
        Target::from_provider(&provider).expect("target")
    }

    fn spec(r: &Rig) -> LambdaMicrovmMachineSpec {
        LambdaMicrovmMachineSpec {
            provider_id: None,
            failure_domain: Some(REGION.into()),
            provider_ref: ProviderReference {
                name: PROVIDER.into(),
                namespace: None,
            },
            image_arn: r.image_arn.clone(),
            image_version: FIRST_IMAGE_VERSION.into(),
            size: SIZE_SMALL,
            run_hook_payload: Some(PAYLOAD.into()),
            maximum_duration_seconds:
                banlieue_api::infrastructure::lambda_microvm_machine::MAX_MAXIMUM_DURATION_SECONDS,
            egress_network_connectors: Vec::new(),
            desired_power_state: PowerState::PoweredOn,
        }
    }

    /// A pacer that never defers: each test's launches are paced separately
    /// in `launches_are_paced_to_the_accounts_rate`.
    fn free() -> LaunchPacer {
        LaunchPacer::default()
    }

    async fn pass(
        r: &Rig,
        spec: &LambdaMicrovmMachineSpec,
        prior: Option<&LambdaMicrovmMachineStatus>,
    ) -> Pass {
        converge(
            &r.fake,
            &r.target,
            UID,
            spec,
            prior,
            GENERATION,
            r.fake.now(),
            &free(),
        )
        .await
    }

    fn reason_of(status: &LambdaMicrovmMachineStatus, type_: &str) -> (String, String) {
        let c = find_condition(&status.conditions, type_).expect("condition");
        (c.status.clone(), c.reason.clone())
    }

    fn id_of(p: &Pass) -> String {
        p.status.microvm_id.clone().expect("a recorded MicroVM ID")
    }

    /// Launch, then settle to `RUNNING` and observe it once.
    async fn running(r: &Rig, spec: &LambdaMicrovmMachineSpec) -> Pass {
        let launched = pass(r, spec, None).await;
        r.fake.settle(&id_of(&launched));
        pass(r, spec, Some(&launched.status)).await
    }

    // ---- launch -------------------------------------------------------------

    #[test]
    fn the_client_token_is_a_stable_hash_of_the_uid() {
        let token = client_token_for(UID);
        assert_eq!(token, client_token_for(UID));
        assert_ne!(token, client_token_for(OTHER_UID));
        assert!(token.starts_with(CLIENT_TOKEN_PREFIX));
        assert!(!token.contains(UID), "the UID itself is not sent");
        assert!(token.len() <= banlieue_aws::lambda_microvms::MAX_CLIENT_TOKEN_LEN);
    }

    #[tokio::test]
    async fn a_launch_records_the_id_and_the_provider_id_at_once() {
        let r = rig();
        let p = pass(&r, &spec(&r), None).await;
        let id = id_of(&p);
        assert_eq!(
            p.provider_id.as_deref(),
            Some(format!("lambda-microvms:///{REGION}/{id}").as_str())
        );
        assert_eq!(p.status.state.as_deref(), Some("PENDING"));
        assert_eq!(
            reason_of(&p.status, VM_CREATED),
            ("True".into(), reasons::MICROVM_EXISTS.into())
        );
        assert_eq!(
            reason_of(&p.status, condition_types::READY).1,
            reasons::MICROVM_PENDING
        );
        assert_eq!(
            reason_of(&p.status, condition_types::GUEST_READY),
            ("False".into(), reasons::AWAITING_RUN_HOOK.into())
        );
        assert_ne!(p.status.initialization.provisioned, Some(true));
        assert_eq!(p.requeue, FAST_POLL);
        assert_eq!(r.fake.microvm_count(), 1);
    }

    /// ADR-0168 Decision 5: a crash between `RunMicrovm` and the status
    /// write loses the ID; the retry carries the same client token, so it is
    /// the same MicroVM, never a second one.
    #[tokio::test]
    async fn a_retry_after_a_lost_id_returns_the_same_microvm() {
        let r = rig();
        let s = spec(&r);
        let first = pass(&r, &s, None).await;
        // The status write never happened: the next pass starts from nothing.
        let retry = pass(&r, &s, None).await;
        assert_eq!(id_of(&first), id_of(&retry));
        assert_eq!(r.fake.microvm_count(), 1);
    }

    #[tokio::test]
    async fn the_launch_carries_the_spec_and_the_providers_settings() {
        let mut provider = test_support::provider(test_support::capabilities());
        let mut block = test_support::lmvm();
        block.execution_role_arn = Some(EXECUTION_ROLE_ARN.into());
        block.kms_key_arn = Some(KMS_KEY_ARN.into());
        block.idle_policy = Some(LambdaMicrovmsIdlePolicy {
            max_idle_seconds: IDLE_SECONDS,
            auto_resume: true,
            suspended_seconds: None,
        });
        provider.spec.connection.lambda_microvms = Some(block);
        let r = rig_with(Target::from_provider(&provider).expect("target"));
        let mut s = spec(&r);
        s.egress_network_connectors = vec![LambdaMicrovmEgressConnector {
            arn: CONNECTOR_ARN.into(),
            default_route: true,
        }];
        s.maximum_duration_seconds = SHORT_LIFE_SECONDS;
        let p = pass(&r, &s, None).await;
        let vm = r
            .fake
            .get_microvm(&id_of(&p))
            .await
            .expect("reads")
            .expect("exists");
        assert_eq!(vm.image_version, FIRST_IMAGE_VERSION);
        assert_eq!(vm.maximum_duration_seconds, SHORT_LIFE_SECONDS);
        assert_eq!(vm.execution_role_arn.as_deref(), Some(EXECUTION_ROLE_ARN));
        assert_eq!(vm.kms_key_identifier.as_deref(), Some(KMS_KEY_ARN));
        assert_eq!(
            vm.egress_network_connectors,
            vec![CONNECTOR_ARN.to_string()]
        );
        let idle = vm.idle_policy.expect("idle policy");
        assert_eq!(idle.max_idle_duration_seconds, IDLE_SECONDS);
        assert!(idle.auto_resume_enabled);
        // Unset is the machine's own maximum duration, never 0.
        assert_eq!(idle.suspended_duration_seconds, SHORT_LIFE_SECONDS);
    }

    #[test]
    fn no_execution_role_means_none_is_sent() {
        let r = rig();
        let request = run_request(&r.target, UID, &spec(&r)).expect("request");
        assert_eq!(request.execution_role_arn, None);
        assert_eq!(request.client_token, client_token_for(UID));
        assert_eq!(request.run_hook_payload.as_deref(), Some(PAYLOAD));
    }

    /// The single-object refusals are checked again before launching.
    #[tokio::test]
    async fn an_oversized_payload_is_refused_before_any_launch() {
        let r = rig();
        let mut s = spec(&r);
        let over = banlieue_api::infrastructure::LAMBDA_MICROVM_MAX_RUN_HOOK_PAYLOAD_CHARS + 1;
        s.run_hook_payload = Some("x".repeat(over));
        let p = pass(&r, &s, None).await;
        assert_eq!(
            reason_of(&p.status, condition_types::READY).1,
            reasons::INVALID_SPEC
        );
        assert!(p.status.microvm_id.is_none());
        assert_eq!(r.fake.microvm_count(), 0);
    }

    #[tokio::test]
    async fn a_duration_out_of_range_is_refused_before_any_launch() {
        let r = rig();
        let mut s = spec(&r);
        s.maximum_duration_seconds = 0;
        let p = pass(&r, &s, None).await;
        assert_eq!(
            reason_of(&p.status, condition_types::READY).1,
            reasons::INVALID_SPEC
        );
        assert_eq!(r.fake.microvm_count(), 0);
    }

    #[test]
    fn a_provider_of_another_class_is_refused() {
        let mut provider = test_support::provider(test_support::capabilities());
        assert!(provider_class_refusal(&provider).is_none());
        provider.spec.provider_class_ref.name = "ec2".into();
        let why = provider_class_refusal(&provider).expect("refused");
        assert!(why.contains("lambda-microvms"), "{why}");
    }

    #[tokio::test]
    async fn launches_are_paced_to_the_accounts_rate() {
        let r = rig();
        let pacer = LaunchPacer::new(NonZeroU32::MIN);
        assert!(
            pacer.reserve(Instant::now()).is_none(),
            "another launch took the slot"
        );
        let p = converge(
            &r.fake,
            &r.target,
            UID,
            &spec(&r),
            None,
            GENERATION,
            r.fake.now(),
            &pacer,
        )
        .await;
        assert_eq!(
            reason_of(&p.status, condition_types::READY).1,
            reasons::AWAITING_LAUNCH_SLOT
        );
        assert!(p.requeue > Duration::ZERO && p.requeue <= Duration::from_secs(1));
        assert_eq!(r.fake.microvm_count(), 0);
    }

    // ---- launch failures ------------------------------------------------------

    #[tokio::test]
    async fn a_quota_refusal_is_a_failed_create_with_the_shared_back_off() {
        let r = rig();
        r.fake.set_memory_quota_mib(AwsArchitecture::Arm64, 0);
        let s = spec(&r);
        let p = pass(&r, &s, None).await;
        assert_eq!(
            reason_of(&p.status, VM_CREATED),
            ("False".into(), reasons::QUOTA_EXCEEDED.into())
        );
        assert_eq!(p.status.create_failures, 1);
        assert_eq!(p.requeue, create_backoff(1));
        // Within the back-off nothing is sent, even once the quota allows.
        r.fake
            .set_memory_quota_mib(AwsArchitecture::Arm64, u64::MAX);
        let again = pass(&r, &s, Some(&p.status)).await;
        assert!(again.status.microvm_id.is_none());
        assert_eq!(r.fake.microvm_count(), 0);
        assert!(again.requeue <= create_backoff(1));
    }

    /// No zone to skip: no capacity is its own reason, never the
    /// `ZoneUnavailable` contract the controller re-places on.
    #[tokio::test]
    async fn no_capacity_waits_and_is_not_zone_unavailable() {
        let r = rig();
        r.fake.set_insufficient_capacity(true);
        let p = pass(&r, &spec(&r), None).await;
        let (state, reason) = reason_of(&p.status, VM_CREATED);
        assert_eq!(state, "False");
        assert_eq!(reason, reasons::INSUFFICIENT_CAPACITY);
        assert_ne!(reason, allocation::ZONE_UNAVAILABLE);
        assert_eq!(p.requeue, create_backoff(1));
    }

    #[tokio::test]
    async fn throttling_waits_the_services_retry_after() {
        let r = rig();
        let hint = Duration::from_secs(7);
        r.fake.throttle_next(1, Some(hint));
        let p = pass(&r, &spec(&r), None).await;
        assert_eq!(p.requeue, hint);
        assert_eq!(
            reason_of(&p.status, condition_types::READY).1,
            reasons::THROTTLED
        );
        assert_eq!(
            p.status.create_failures, 0,
            "throttling is not a failed create"
        );
        r.fake.throttle_next(1, None);
        let p = pass(&r, &spec(&r), None).await;
        assert_eq!(p.requeue, THROTTLED_REQUEUE);
    }

    // ---- observe ---------------------------------------------------------------

    #[tokio::test]
    async fn running_is_guest_ready_with_its_endpoint_start_and_expiry() {
        let r = rig();
        let s = spec(&r);
        let p = running(&r, &s).await;
        assert_eq!(p.status.state.as_deref(), Some("RUNNING"));
        assert_eq!(p.status.initialization.provisioned, Some(true));
        assert_eq!(p.status.observed_power_state, Some(PowerState::PoweredOn));
        assert_eq!(
            reason_of(&p.status, condition_types::GUEST_READY),
            ("True".into(), reasons::RUN_HOOK_SUCCEEDED.into())
        );
        assert_eq!(
            reason_of(&p.status, condition_types::READY),
            ("True".into(), reasons::MICROVM_READY.into())
        );
        assert_eq!(p.status.addresses.len(), 1);
        assert_eq!(
            p.status.addresses[0].address_type,
            MachineAddressType::ExternalDNS
        );
        assert!(p.status.addresses[0].address.contains(&id_of(&p)));
        let started = p.status.started_at.as_ref().expect("startedAt").0;
        let expires = p.status.expires_at.as_ref().expect("expiresAt").0;
        assert_eq!(
            expires.duration_since(started).as_secs(),
            i64::from(s.maximum_duration_seconds)
        );
        assert_eq!(p.requeue, STEADY_POLL);
    }

    #[tokio::test]
    async fn suspended_on_demand_stays_guest_ready_and_resumes() {
        let r = rig();
        let mut s = spec(&r);
        let on = running(&r, &s).await;
        let id = id_of(&on);

        s.desired_power_state = PowerState::Suspended;
        let suspending = pass(&r, &s, Some(&on.status)).await;
        assert_eq!(r.fake.peek_state(&id), Some(MicrovmState::Suspending));
        assert_eq!(suspending.requeue, FAST_POLL);
        let mid = pass(&r, &s, Some(&suspending.status)).await;
        assert_eq!(
            reason_of(&mid.status, condition_types::GUEST_READY).0,
            "True",
            "a suspending member is still ready"
        );
        r.fake.settle(&id);
        let off = pass(&r, &s, Some(&mid.status)).await;
        assert_eq!(off.status.observed_power_state, Some(PowerState::Suspended));
        assert_eq!(
            reason_of(&off.status, condition_types::GUEST_READY).0,
            "True"
        );
        assert_eq!(
            reason_of(&off.status, condition_types::READY),
            ("True".into(), reasons::MICROVM_READY.into())
        );
        assert_eq!(off.requeue, STEADY_POLL);

        s.desired_power_state = PowerState::PoweredOn;
        let resuming = pass(&r, &s, Some(&off.status)).await;
        assert_eq!(resuming.requeue, FAST_POLL);
        r.fake.settle(&id);
        let back = pass(&r, &s, Some(&resuming.status)).await;
        assert_eq!(r.fake.peek_state(&id), Some(MicrovmState::Running));
        assert_eq!(
            back.status.observed_power_state,
            Some(PowerState::PoweredOn)
        );
        assert_eq!(reason_of(&back.status, condition_types::READY).0, "True");
    }

    /// ADR-0169 Decision 8: with `autoResume`, a member the idle policy
    /// suspended is ready and is left for its first request to resume.
    #[tokio::test]
    async fn an_idle_suspended_member_with_auto_resume_is_left_suspended() {
        let r = rig_with(idle_target(true));
        let s = spec(&r);
        let on = running(&r, &s).await;
        let id = id_of(&on);
        r.fake.idle_suspend(&id).expect("idle");
        r.fake.settle(&id);
        let p = pass(&r, &s, Some(&on.status)).await;
        assert_eq!(r.fake.peek_state(&id), Some(MicrovmState::Suspended));
        assert_eq!(p.status.observed_power_state, Some(PowerState::Suspended));
        assert_eq!(reason_of(&p.status, condition_types::GUEST_READY).0, "True");
        assert_eq!(reason_of(&p.status, condition_types::READY).0, "True");
        // Traffic resumes it; that is simply observed.
        r.fake.traffic_resume(&id).expect("resume");
        r.fake.settle(&id);
        let p = pass(&r, &s, Some(&p.status)).await;
        assert_eq!(p.status.observed_power_state, Some(PowerState::PoweredOn));
    }

    #[tokio::test]
    async fn an_idle_suspended_member_without_auto_resume_is_resumed() {
        let r = rig_with(idle_target(false));
        let s = spec(&r);
        let on = running(&r, &s).await;
        let id = id_of(&on);
        r.fake.idle_suspend(&id).expect("idle");
        r.fake.settle(&id);
        let p = pass(&r, &s, Some(&on.status)).await;
        assert_eq!(p.requeue, FAST_POLL);
        r.fake.settle(&id);
        assert_eq!(r.fake.peek_state(&id), Some(MicrovmState::Running));
    }

    #[test]
    fn power_decisions() {
        use MicrovmState::{Running, Suspended, Suspending};
        assert_eq!(
            power_change(&PowerState::Suspended, &Running, false),
            Some(PowerChange::Suspend)
        );
        assert_eq!(
            power_change(&PowerState::PoweredOn, &Suspended, false),
            Some(PowerChange::Resume)
        );
        assert_eq!(power_change(&PowerState::PoweredOn, &Suspended, true), None);
        assert_eq!(
            power_change(&PowerState::Suspended, &Suspending, false),
            None
        );
        assert!(at_desired_power(&PowerState::PoweredOn, &Suspended, true));
        assert!(!at_desired_power(&PowerState::PoweredOn, &Suspended, false));
        assert!(!at_desired_power(&PowerState::PoweredOff, &Running, false));
    }

    // ---- the end -----------------------------------------------------------------

    /// `PENDING` straight to terminating: the guest's `/run` never answered.
    #[tokio::test]
    async fn a_failed_run_hook_is_run_hook_failed_and_never_relaunched() {
        let r = rig();
        let s = spec(&r);
        let launched = pass(&r, &s, None).await;
        let id = id_of(&launched);
        r.fake.fail_run(&id, "run hook returned 500");
        let ended = pass(&r, &s, Some(&launched.status)).await;
        assert_eq!(
            ended.status.termination_reason,
            Some(LambdaMicrovmTerminationReason::RunHookFailed)
        );
        assert_eq!(
            reason_of(&ended.status, condition_types::READY),
            ("False".into(), "RunHookFailed".into())
        );
        assert_eq!(
            reason_of(&ended.status, condition_types::GUEST_READY),
            ("False".into(), reasons::MICROVM_TERMINATED.into())
        );
        assert!(ended.status.addresses.is_empty());
        // Gone for good: the next passes launch nothing.
        r.fake.settle(&id);
        r.fake.forget(&id);
        let after = pass(&r, &s, Some(&ended.status)).await;
        assert_eq!(
            after.status.termination_reason,
            Some(LambdaMicrovmTerminationReason::RunHookFailed)
        );
        assert_eq!(after.status.microvm_id.as_deref(), Some(id.as_str()));
        assert_eq!(r.fake.microvm_count(), 0);
        assert_eq!(after.requeue, TERMINAL_REQUEUE);
    }

    /// The service gives no reason code for an expiry: the times decide.
    #[tokio::test]
    async fn reaching_the_maximum_duration_is_expired() {
        let r = rig();
        let mut s = spec(&r);
        s.maximum_duration_seconds = SHORT_LIFE_SECONDS;
        let on = running(&r, &s).await;
        let id = id_of(&on);
        r.fake
            .advance(Duration::from_secs(u64::from(SHORT_LIFE_SECONDS)));
        let terminating = pass(&r, &s, Some(&on.status)).await;
        assert_eq!(
            terminating.status.termination_reason,
            Some(LambdaMicrovmTerminationReason::Expired)
        );
        assert_eq!(terminating.requeue, FAST_POLL);
        r.fake.settle(&id);
        let done = pass(&r, &s, Some(&terminating.status)).await;
        assert_eq!(
            done.status.termination_reason,
            Some(LambdaMicrovmTerminationReason::Expired)
        );
        assert_eq!(r.fake.microvm_count(), 1, "never relaunched");
    }

    #[tokio::test]
    async fn an_end_before_the_expiry_after_running_is_failed() {
        let r = rig();
        let s = spec(&r);
        let on = running(&r, &s).await;
        r.fake
            .terminate_microvm(&id_of(&on))
            .await
            .expect("terminated outside banlieue");
        let p = pass(&r, &s, Some(&on.status)).await;
        assert_eq!(
            p.status.termination_reason,
            Some(LambdaMicrovmTerminationReason::Failed)
        );
    }

    /// ADR-0169 Decision 3: a `ResourceNotFound` for a recorded ID means
    /// terminated and gone.
    #[tokio::test]
    async fn a_vanished_id_is_terminated_and_gone() {
        let r = rig();
        let s = spec(&r);
        let on = running(&r, &s).await;
        r.fake.forget(&id_of(&on));
        let p = pass(&r, &s, Some(&on.status)).await;
        assert_eq!(p.status.state.as_deref(), Some("TERMINATED"));
        assert_eq!(
            p.status.termination_reason,
            Some(LambdaMicrovmTerminationReason::Failed)
        );
        assert_eq!(r.fake.microvm_count(), 0, "never relaunched");
    }

    #[tokio::test]
    async fn a_vanished_id_past_its_expiry_is_expired() {
        let r = rig();
        let mut s = spec(&r);
        s.maximum_duration_seconds = SHORT_LIFE_SECONDS;
        let on = running(&r, &s).await;
        r.fake.forget(&id_of(&on));
        r.fake
            .advance(Duration::from_secs(u64::from(SHORT_LIFE_SECONDS)));
        let p = pass(&r, &s, Some(&on.status)).await;
        assert_eq!(
            p.status.termination_reason,
            Some(LambdaMicrovmTerminationReason::Expired)
        );
    }

    #[tokio::test]
    async fn a_fresh_launch_not_visible_yet_is_waited_for() {
        let r = rig();
        let s = spec(&r);
        let launched = pass(&r, &s, None).await;
        r.fake.forget(&id_of(&launched));
        let p = pass(&r, &s, Some(&launched.status)).await;
        assert_eq!(p.status.termination_reason, None);
        assert_eq!(
            reason_of(&p.status, condition_types::READY).1,
            reasons::CREATING
        );
        assert_eq!(p.requeue, FAST_POLL);
    }

    #[tokio::test]
    async fn a_recorded_id_that_is_not_one_is_dropped_never_sent() {
        let r = rig();
        let prior = LambdaMicrovmMachineStatus {
            microvm_id: Some("../../etc".into()),
            ..Default::default()
        };
        let p = pass(&r, &spec(&r), Some(&prior)).await;
        assert_ne!(p.status.microvm_id.as_deref(), Some("../../etc"));
    }

    // ---- delete -------------------------------------------------------------------

    #[tokio::test]
    async fn delete_terminates_and_releases_once_terminated() {
        let r = rig();
        let on = running(&r, &spec(&r)).await;
        let id = id_of(&on);
        let now = r.fake.now();
        let Finalized::Waiting(status, after) = finalize(&r.fake, Some(&on.status), now)
            .await
            .expect("finalizes")
        else {
            panic!("must wait for the terminate");
        };
        assert_eq!(after, DELETE_POLL);
        assert_eq!(
            status.termination_reason,
            Some(LambdaMicrovmTerminationReason::Deleted)
        );
        assert_eq!(r.fake.peek_state(&id), Some(MicrovmState::Terminating));
        // Still terminating: wait, and terminate is not called again.
        assert!(matches!(
            finalize(&r.fake, Some(&status), now)
                .await
                .expect("finalizes"),
            Finalized::Waiting(..)
        ));
        r.fake.settle(&id);
        assert_eq!(
            finalize(&r.fake, Some(&status), now)
                .await
                .expect("finalizes"),
            Finalized::Done
        );
    }

    #[tokio::test]
    async fn delete_of_a_gone_or_never_launched_machine_is_done() {
        let r = rig();
        let now = r.fake.now();
        assert_eq!(
            finalize(&r.fake, None, now).await.expect("finalizes"),
            Finalized::Done
        );
        let on = running(&r, &spec(&r)).await;
        r.fake.forget(&id_of(&on));
        assert_eq!(
            finalize(&r.fake, Some(&on.status), now)
                .await
                .expect("finalizes"),
            Finalized::Done
        );
    }

    #[tokio::test]
    async fn delete_keeps_an_expiry_already_recorded() {
        let r = rig();
        let mut s = spec(&r);
        s.maximum_duration_seconds = SHORT_LIFE_SECONDS;
        let on = running(&r, &s).await;
        r.fake
            .advance(Duration::from_secs(u64::from(SHORT_LIFE_SECONDS)));
        let ended = pass(&r, &s, Some(&on.status)).await;
        let Finalized::Waiting(status, _) = finalize(&r.fake, Some(&ended.status), r.fake.now())
            .await
            .expect("finalizes")
        else {
            panic!("terminating: wait");
        };
        assert_eq!(
            status.termination_reason,
            Some(LambdaMicrovmTerminationReason::Expired)
        );
    }

    #[tokio::test]
    async fn a_throttled_delete_waits_the_retry_after() {
        let r = rig();
        let on = running(&r, &spec(&r)).await;
        let hint = Duration::from_secs(9);
        r.fake.throttle_next(1, Some(hint));
        let Finalized::Waiting(_, after) = finalize(&r.fake, Some(&on.status), r.fake.now())
            .await
            .expect("finalizes")
        else {
            panic!("throttled: wait");
        };
        assert_eq!(after, hint);
    }

    // ---- pure helpers ----------------------------------------------------------------

    #[test]
    fn an_unset_suspension_limit_is_the_machines_maximum_duration() {
        let mut policy = LambdaMicrovmsIdlePolicy {
            max_idle_seconds: IDLE_SECONDS,
            auto_resume: false,
            suspended_seconds: Some(SHORT_LIFE_SECONDS),
        };
        let sent = idle_policy(&policy, LONG_LIFE_SECONDS);
        assert_eq!(sent.suspended_duration_seconds, SHORT_LIFE_SECONDS);
        assert!(!sent.auto_resume_enabled);
        policy.suspended_seconds = None;
        let sent = idle_policy(&policy, LONG_LIFE_SECONDS);
        assert_eq!(sent.suspended_duration_seconds, LONG_LIFE_SECONDS);
    }

    #[test]
    fn observed_power_follows_the_state() {
        assert_eq!(
            observed_power(&MicrovmState::Running),
            Some(PowerState::PoweredOn)
        );
        assert_eq!(
            observed_power(&MicrovmState::Suspended),
            Some(PowerState::Suspended)
        );
        assert_eq!(observed_power(&MicrovmState::Pending), None);
        assert_eq!(observed_power(&MicrovmState::Terminated), None);
    }

    /// The same AWS refusal on two passes publishes the same `Ready`
    /// message: AWS gives each response a new request ID, and a status
    /// that carried it would change on every pass, wake the machine's own
    /// watch at once and turn the error requeue into a hot loop.
    #[test]
    fn a_repeated_aws_refusal_publishes_the_same_message() {
        let refused = |request_id: &str| {
            banlieue_aws::classify(banlieue_aws::AwsFault::new(
                403,
                "AccessDeniedException",
                "not authorized",
                request_id,
            ))
        };

        let first = aws_error(
            LambdaMicrovmMachineStatus::default(),
            &refused("req-1"),
            None,
            1,
        );
        let second = aws_error(first.status.clone(), &refused("req-2"), None, 1);

        let message = |pass: &Pass| {
            find_condition(&pass.status.conditions, condition_types::READY)
                .expect("Ready")
                .message
                .clone()
        };
        assert!(!message(&first).contains("req-1"));
        assert_eq!(message(&first), message(&second));
        assert_eq!(first.status, second.status);
    }
}
