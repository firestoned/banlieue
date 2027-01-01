// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Tests for Mac machines (ADR-0196 Decisions 3, 6 and 7, roadmap 28 phase
//! D), driven through `converge_with_hosts` against `FakeEc2`, which refuses
//! what EC2 refuses: a Mac without a host, a second instance on a host, a
//! launch onto a scrubbing host, a placement onto another `Provider`'s host.

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use async_trait::async_trait;
    use banlieue_api::banlieue::{Ec2Connection, Provider};
    use banlieue_api::common::{PowerState, ProviderReference, condition_types};
    use banlieue_api::infrastructure::ec2_machine::host_conditions;
    use banlieue_api::infrastructure::{EC2MachineSpec, EC2MachineStatus, Ec2VolumeType};
    use banlieue_aws::host::{AllocateHostRequest, MAC2_M2_METAL, QUOTA_MAC2_M2_HOSTS};
    use banlieue_aws::instance::{client_token_for, client_token_for_host};
    use banlieue_aws::tags::TAG_PROVIDER;
    use banlieue_aws::types::InstanceState;
    use banlieue_aws::{Ec2Api, FakeEc2};
    use banlieue_provider_sdk::status::{condition_status, find_condition};

    use super::super::*;
    use crate::error::Result;
    use crate::reconciler::ec2machine::{
        self, FAST_POLL, FAST_POLL_WINDOW, MachineRef, Pass, Target, VM_CREATED, converge,
        converge_with_hosts, poll_interval, reasons, run_request_on_host,
    };
    use crate::reconciler::hosts::{HostLocks, HostsFinalizer, host_tags};
    use crate::test_support::{
        self, IMAGE_ID, PROVIDER, SECURITY_GROUP_ID, SUBNET_ID, TYPE_SMALL, ZONE_A, ZONE_B,
    };

    const PROVIDER_UID: &str = "0b5e7f2a-1111-4222-8333-944455556666";
    const UID: &str = "4a3b2c1d-0000-4000-8000-000000000001";
    const OTHER_UID: &str = "4a3b2c1d-0000-4000-8000-000000000002";
    const NAME: &str = "mac-1";
    const OTHER_NAME: &str = "mac-2";
    const NAMESPACE: &str = "team-a";
    const MAC_ROOT_GIB: u32 = 200;
    /// Passes enough for any step here to settle in the fake.
    const MAX_PASSES: usize = 20;

    struct Finalizer {
        calls: AtomicU32,
    }

    #[async_trait]
    impl HostsFinalizer for Finalizer {
        async fn ensure(&self) -> Result<bool> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(true)
        }
    }

    fn finalizer() -> Finalizer {
        Finalizer {
            calls: AtomicU32::new(0),
        }
    }

    fn mac_provider(max_hosts: u32) -> Provider {
        let mut provider = test_support::provider(Default::default());
        provider.metadata.uid = Some(PROVIDER_UID.into());
        provider.spec.connection.ec2 = Some(Ec2Connection {
            max_hosts: Some(max_hosts),
            ..test_support::ec2()
        });
        provider
    }

    fn machine(uid: &'static str, name: &'static str) -> MachineRef<'static> {
        MachineRef {
            name,
            uid,
            namespace: NAMESPACE,
        }
    }

    fn mac_spec() -> EC2MachineSpec {
        EC2MachineSpec {
            provider_id: None,
            failure_domain: Some(format!("{PROVIDER}-{ZONE_A}")),
            provider_ref: ProviderReference {
                name: PROVIDER.into(),
                namespace: None,
            },
            zone: ZONE_A.into(),
            instance_type: MAC2_M2_METAL.into(),
            image_id: IMAGE_ID.into(),
            root_device_name: "/dev/sda1".into(),
            root_volume_gi_b: MAC_ROOT_GIB,
            volume_type: Ec2VolumeType::Gp3,
            iops: None,
            throughput: None,
            kms_key_id: None,
            subnet_id: SUBNET_ID.into(),
            security_group_ids: vec![SECURITY_GROUP_ID.into()],
            tpm_enabled: false,
            user_data: None,
            desired_power_state: PowerState::PoweredOn,
            enclave_enabled: false,
            nitro_enclave: None,
        }
    }

    fn now() -> jiff::Timestamp {
        jiff::Timestamp::now()
    }

    /// One machine's view of the world: its `Provider`, locks shared with
    /// every other machine of that `Provider`, and the hosts others name.
    struct Rig {
        fake: FakeEc2,
        provider: Provider,
        locks: HostLocks,
        finalizer: Finalizer,
    }

    impl Rig {
        fn new(max_hosts: u32) -> Self {
            Self {
                fake: FakeEc2::ca_central_1_with_macs(),
                provider: mac_provider(max_hosts),
                locks: HostLocks::default(),
                finalizer: finalizer(),
            }
        }

        fn target(&self) -> Target {
            Target::from_provider(&self.provider).expect("target")
        }

        async fn pass_as(
            &self,
            m: &MachineRef<'_>,
            spec: &EC2MachineSpec,
            prior: Option<&EC2MachineStatus>,
            assigned: &[&str],
        ) -> Pass {
            let access = HostAccess {
                locks: &self.locks,
                provider: &self.provider,
                finalizer: &self.finalizer,
                assigned: assigned.iter().map(|s| (*s).to_string()).collect(),
            };
            converge_with_hosts(
                &self.fake,
                &self.target(),
                m,
                spec,
                prior,
                Some(&access),
                1,
                now(),
            )
            .await
        }

        async fn pass(&self, spec: &EC2MachineSpec, prior: Option<&EC2MachineStatus>) -> Pass {
            let mine: Vec<&str> = prior
                .and_then(|s| s.host_id.as_deref())
                .into_iter()
                .collect();
            self.pass_as(&machine(UID, NAME), spec, prior, &mine).await
        }

        /// Passes from `prior` until `done` holds.
        async fn until(
            &self,
            spec: &EC2MachineSpec,
            prior: Option<&EC2MachineStatus>,
            done: impl Fn(&Pass) -> bool,
        ) -> Pass {
            let mut p = self.pass(spec, prior).await;
            for _ in 0..MAX_PASSES {
                if done(&p) {
                    return p;
                }
                p = self.pass(spec, Some(&p.status)).await;
            }
            panic!("never settled: {p:?}");
        }

        /// `running` powered off: stopped, its host given up.
        async fn parked_from(&self, running: &Pass) -> Pass {
            self.until(
                &powered(PowerState::PoweredOff),
                Some(&running.status),
                |p| {
                    p.status.instance_state.as_deref() == Some(InstanceState::Stopped.as_str())
                        && p.status.host_id.is_none()
                },
            )
            .await
        }

        /// The ID of the `Provider`'s one host, once it is vacant.
        async fn only_vacant_host(&self) -> String {
            let key = format!("{}.{PROVIDER}", test_support::HOME);
            for _ in 0..MAX_PASSES {
                let hosts = self
                    .fake
                    .find_hosts_by_tag(TAG_PROVIDER, &key)
                    .await
                    .expect("hosts");
                assert_eq!(hosts.len(), 1);
                if hosts[0].is_vacant() {
                    return hosts[0].host_id.clone();
                }
            }
            panic!("never vacant");
        }

        /// A Mac launched, running, and seen running.
        async fn running(&self, spec: &EC2MachineSpec) -> Pass {
            self.until(spec, None, |p| {
                p.status.instance_state.as_deref() == Some(InstanceState::Running.as_str())
            })
            .await
        }
    }

    fn condition(status: &EC2MachineStatus, type_: &str) -> Option<(String, String)> {
        find_condition(&status.conditions, type_).map(|c| (c.status.clone(), c.reason.clone()))
    }

    fn host_assigned(status: &EC2MachineStatus) -> Option<(String, String)> {
        condition(status, host_conditions::HOST_ASSIGNED)
    }

    fn pair(state: &str, reason: &str) -> Option<(String, String)> {
        Some((state.to_string(), reason.to_string()))
    }

    // ---- recognising a Mac and its cadence --------------------------------

    #[test]
    fn a_mac_is_recognised_by_its_instance_type() {
        assert!(is_mac(&mac_spec()));
        let linux = EC2MachineSpec {
            instance_type: TYPE_SMALL.into(),
            ..mac_spec()
        };
        assert!(!is_mac(&linux));
    }

    #[test]
    fn a_booting_mac_is_read_on_its_own_slower_cadence() {
        let t = now();
        assert_eq!(mac_poll_interval(None, t), MAC_BOOT_POLL);
        assert_eq!(mac_poll_interval(Some(t), t), MAC_BOOT_POLL);
        let late = t + MAC_BOOT_WINDOW;
        assert_eq!(mac_poll_interval(Some(t), late), ec2machine::SLOW_POLL);
        assert!(MAC_BOOT_POLL > FAST_POLL && MAC_BOOT_POLL < ec2machine::SLOW_POLL);
        assert!(MAC_BOOT_WINDOW > FAST_POLL_WINDOW);
    }

    #[test]
    fn poll_interval_keeps_the_linux_cadence_for_other_types() {
        let t = now();
        let linux = EC2MachineSpec {
            instance_type: TYPE_SMALL.into(),
            ..mac_spec()
        };
        assert_eq!(poll_interval(&linux, Some(t), t), FAST_POLL);
        assert_eq!(poll_interval(&mac_spec(), Some(t), t), MAC_BOOT_POLL);
    }

    #[test]
    fn a_launch_on_a_host_names_it_and_its_token_covers_the_host() {
        let rig = Rig::new(1);
        let host = "h-00000000000000001";
        let m = machine(UID, NAME);
        let request =
            run_request_on_host(&rig.target(), &m, &mac_spec(), Some(host)).expect("request");
        assert_eq!(request.host_id.as_deref(), Some(host));
        assert_eq!(
            request.client_token,
            client_token_for_host(UID, ZONE_A, host)
        );
        assert_ne!(request.client_token, client_token_for(UID, ZONE_A));
        let other =
            run_request_on_host(&rig.target(), &m, &mac_spec(), Some("h-00000000000000002"))
                .expect("request");
        assert_ne!(request.client_token, other.client_token);
    }

    // ---- launch onto a host -----------------------------------------------

    #[tokio::test]
    async fn the_first_pass_arms_an_attempt_and_calls_nothing() {
        let rig = Rig::new(1);
        let p = rig.pass(&mac_spec(), None).await;
        assert_eq!(p.status.host_allocation_attempt, 1);
        assert_eq!(
            host_assigned(&p.status),
            pair(condition_status::FALSE, host_conditions::REASON_ALLOCATING)
        );
        assert_eq!(p.status.host_id, None);
        assert_eq!(rig.fake.host_count(), 0);
        assert_eq!(rig.fake.instance_count(), 0);
        assert_eq!(p.requeue, FAST_POLL);
    }

    #[tokio::test]
    async fn the_host_is_written_to_status_before_the_launch_names_it() {
        let rig = Rig::new(1);
        let armed = rig.pass(&mac_spec(), None).await;
        let assigned = rig.pass(&mac_spec(), Some(&armed.status)).await;
        let host = assigned.status.host_id.clone().expect("a host");
        assert_eq!(
            host_assigned(&assigned.status),
            pair(condition_status::TRUE, host_conditions::REASON_ASSIGNED)
        );
        assert_eq!(rig.fake.host_count(), 1);
        assert_eq!(rig.fake.instance_count(), 0, "no launch in the same pass");
        assert_eq!(rig.finalizer.calls.load(Ordering::SeqCst), 1);

        // EC2 lists the new host only on a later describe: waited for.
        let launched = rig
            .until(&mac_spec(), Some(&assigned.status), |p| {
                p.status.instance_id.is_some()
            })
            .await;
        let id = launched.status.instance_id.clone().expect("launched");
        let p = rig
            .until(&mac_spec(), Some(&launched.status), |p| {
                p.status.instance_state.is_some()
            })
            .await;
        let instance = rig
            .fake
            .describe_instance(&id)
            .await
            .expect("describes")
            .expect("visible");
        assert_eq!(instance.host_id.as_deref(), Some(host.as_str()));
        assert_eq!(p.status.host_id.as_deref(), Some(host.as_str()));
        assert_eq!(
            condition(&p.status, VM_CREATED),
            pair(condition_status::TRUE, ec2machine::reasons::INSTANCE_EXISTS)
        );
    }

    #[tokio::test]
    async fn a_lost_launch_response_is_adopted_never_launched_twice() {
        let rig = Rig::new(1);
        let p = rig.running(&mac_spec()).await;
        let mut lost = p.status.clone();
        lost.instance_id = None;
        let again = rig.pass(&mac_spec(), Some(&lost)).await;
        assert_eq!(again.status.instance_id, p.status.instance_id);
        assert_eq!(rig.fake.instance_count(), 1);
        assert_eq!(rig.fake.host_count(), 1);
    }

    #[tokio::test]
    async fn a_lost_host_status_is_recovered_from_the_running_instance() {
        let rig = Rig::new(1);
        let p = rig.running(&mac_spec()).await;
        let host = p.status.host_id.clone().expect("host");
        let mut lost = p.status.clone();
        lost.host_id = None;
        let again = rig.pass(&mac_spec(), Some(&lost)).await;
        assert_eq!(again.status.host_id.as_deref(), Some(host.as_str()));
        assert_eq!(rig.fake.host_count(), 1);
    }

    #[tokio::test]
    async fn a_retried_allocation_after_a_lost_response_gets_the_same_host() {
        let rig = Rig::new(2);
        let armed = rig.pass(&mac_spec(), None).await;
        let first = rig.pass(&mac_spec(), Some(&armed.status)).await;
        let host = first.status.host_id.clone().expect("host");
        // The status write of `first` was lost: the next pass starts again
        // from the armed status, in a restarted process.
        let restarted = Rig {
            fake: rig.fake,
            provider: rig.provider,
            locks: HostLocks::default(),
            finalizer: finalizer(),
        };
        let retried = restarted.pass(&mac_spec(), Some(&armed.status)).await;
        assert_eq!(retried.status.host_id.as_deref(), Some(host.as_str()));
        assert_eq!(restarted.fake.host_count(), 1);
    }

    #[tokio::test]
    async fn two_macs_racing_never_take_one_host() {
        let rig = Rig::new(2);
        let (a, b) = (machine(UID, NAME), machine(OTHER_UID, OTHER_NAME));
        let spec = mac_spec();
        let a0 = rig.pass_as(&a, &spec, None, &[]).await;
        let b0 = rig.pass_as(&b, &spec, None, &[]).await;
        // Both list the machines before either writes its host.
        let (a1, b1) = tokio::join!(
            rig.pass_as(&a, &spec, Some(&a0.status), &[]),
            rig.pass_as(&b, &spec, Some(&b0.status), &[]),
        );
        let (ha, hb) = (
            a1.status.host_id.clone().expect("a host"),
            b1.status.host_id.clone().expect("b host"),
        );
        assert_ne!(ha, hb);
        assert_eq!(rig.fake.host_count(), 2);

        let both = [ha.as_str(), hb.as_str()];
        let (a2, b2) = tokio::join!(
            rig.pass_as(&a, &spec, Some(&a1.status), &both),
            rig.pass_as(&b, &spec, Some(&b1.status), &both),
        );
        assert!(a2.status.instance_id.is_some(), "{a2:?}");
        assert!(b2.status.instance_id.is_some(), "{b2:?}");
        assert_eq!(rig.fake.instance_count(), 2);
    }

    #[tokio::test]
    async fn at_the_limit_a_racing_mac_waits_awaiting_host() {
        let rig = Rig::new(1);
        let (a, b) = (machine(UID, NAME), machine(OTHER_UID, OTHER_NAME));
        let spec = mac_spec();
        let a0 = rig.pass_as(&a, &spec, None, &[]).await;
        let b0 = rig.pass_as(&b, &spec, None, &[]).await;
        let (a1, b1) = tokio::join!(
            rig.pass_as(&a, &spec, Some(&a0.status), &[]),
            rig.pass_as(&b, &spec, Some(&b0.status), &[]),
        );
        let (winner, loser) = if a1.status.host_id.is_some() {
            (a1, b1)
        } else {
            (b1, a1)
        };
        assert!(winner.status.host_id.is_some());
        assert_eq!(loser.status.host_id, None);
        assert_eq!(
            host_assigned(&loser.status),
            pair(condition_status::FALSE, host_conditions::REASON_AWAITING)
        );
        assert_eq!(
            condition(&loser.status, condition_types::READY),
            pair(condition_status::FALSE, host_conditions::REASON_AWAITING)
        );
        assert_eq!(loser.requeue, HOST_WAIT_REQUEUE);
        assert_eq!(rig.fake.host_count(), 1);
    }

    #[tokio::test]
    async fn a_waiting_mac_keeps_its_unsent_attempt() {
        let rig = Rig::new(1);
        let other = machine(OTHER_UID, OTHER_NAME);
        let o0 = rig.pass_as(&other, &mac_spec(), None, &[]).await;
        let o1 = rig
            .pass_as(&other, &mac_spec(), Some(&o0.status), &[])
            .await;
        let held = o1.status.host_id.clone().expect("held");

        let m = machine(UID, NAME);
        let mut p = rig.pass_as(&m, &mac_spec(), None, &[&held]).await;
        for _ in 0..MAX_PASSES {
            p = rig
                .pass_as(&m, &mac_spec(), Some(&p.status), &[&held])
                .await;
        }
        assert_eq!(p.status.host_allocation_attempt, 1, "no token was sent");
        assert_eq!(
            host_assigned(&p.status),
            pair(condition_status::FALSE, host_conditions::REASON_AWAITING)
        );
        assert_eq!(p.requeue, HOST_WAIT_REQUEUE);
    }

    #[tokio::test]
    async fn a_refused_allocation_moves_the_attempt_on() {
        let rig = Rig::new(1);
        rig.fake
            .set_insufficient_capacity(ZONE_A, MAC2_M2_METAL, true);
        let armed = rig.pass(&mac_spec(), None).await;
        let refused = rig.pass(&mac_spec(), Some(&armed.status)).await;
        assert_eq!(refused.status.host_allocation_attempt, 2);
    }

    #[tokio::test]
    async fn no_macs_in_the_zone_is_zone_unavailable_for_re_placement() {
        let rig = Rig::new(1);
        rig.fake
            .set_insufficient_capacity(ZONE_A, MAC2_M2_METAL, true);
        let armed = rig.pass(&mac_spec(), None).await;
        let p = rig.pass(&mac_spec(), Some(&armed.status)).await;
        assert_eq!(
            condition(&p.status, VM_CREATED),
            pair(
                condition_status::FALSE,
                ec2machine::reasons::ZONE_UNAVAILABLE
            )
        );
        assert_eq!(p.status.create_failures, 1);
        assert_eq!(p.status.host_id, None);
        assert_eq!(rig.fake.host_count(), 0);
        assert_eq!(rig.fake.instance_count(), 0);
        // The token was answered: the next try is a new attempt.
        assert_eq!(
            host_assigned(&p.status),
            pair(condition_status::FALSE, host_conditions::REASON_AWAITING)
        );
        assert!(
            crate::reconciler::zone_skip::zone_refusal(&mac_spec(), &p.status).is_some(),
            "recorded as a zone skip"
        );
    }

    #[tokio::test]
    async fn an_exhausted_host_quota_is_quota_exceeded() {
        let rig = Rig::new(2);
        rig.fake.set_service_quota(QUOTA_MAC2_M2_HOSTS, 0.0);
        let armed = rig.pass(&mac_spec(), None).await;
        let p = rig.pass(&mac_spec(), Some(&armed.status)).await;
        assert_eq!(
            condition(&p.status, VM_CREATED),
            pair(condition_status::FALSE, ec2machine::reasons::QUOTA_EXCEEDED)
        );
        assert_eq!(rig.fake.host_count(), 0);
    }

    #[tokio::test]
    async fn a_provider_allowing_no_hosts_launches_nothing() {
        let rig = Rig::new(0);
        let armed = rig.pass(&mac_spec(), None).await;
        let p = rig.pass(&mac_spec(), Some(&armed.status)).await;
        assert_eq!(
            condition(&p.status, condition_types::READY),
            pair(condition_status::FALSE, host_conditions::REASON_AWAITING)
        );
        assert_eq!(rig.fake.host_count(), 0);
        assert_eq!(rig.fake.instance_count(), 0);
    }

    #[tokio::test]
    async fn a_mac_without_host_access_is_refused_and_never_launched() {
        let rig = Rig::new(1);
        let p = converge(
            &rig.fake,
            &rig.target(),
            &machine(UID, NAME),
            &mac_spec(),
            None,
            1,
            now(),
        )
        .await;
        assert_eq!(
            condition(&p.status, VM_CREATED),
            pair(condition_status::FALSE, ec2machine::reasons::CREATE_REFUSED)
        );
        assert_eq!(rig.fake.instance_count(), 0);
        assert_eq!(rig.fake.host_count(), 0);
    }

    #[tokio::test]
    async fn a_stored_host_of_another_provider_is_never_used() {
        let rig = Rig::new(1);
        let mut theirs = mac_provider(1);
        theirs.metadata.namespace = Some("elsewhere".into());
        let mut tags = host_tags(&theirs).expect("tags");
        tags.insert(TAG_PROVIDER.into(), "elsewhere.ec2-cc".into());
        let foreign = rig
            .fake
            .allocate_host(&AllocateHostRequest {
                instance_type: MAC2_M2_METAL.into(),
                zone_name: ZONE_A.into(),
                client_token: "foreign-host".into(),
                tags,
            })
            .await
            .expect("allocates");
        let planted = EC2MachineStatus {
            host_id: Some(foreign.clone()),
            ..EC2MachineStatus::default()
        };
        let p = rig.pass(&mac_spec(), Some(&planted)).await;
        assert_eq!(p.status.host_id, None, "dropped");
        assert_eq!(rig.fake.instance_count(), 0);
        let done = rig
            .until(&mac_spec(), Some(&p.status), |p| {
                p.status.instance_id.is_some()
            })
            .await;
        assert_ne!(done.status.host_id.as_deref(), Some(foreign.as_str()));
    }

    /// A new host EC2 still prepares is waited for. Dropping it would
    /// allocate, and bill, a second one for the same machine.
    #[tokio::test]
    async fn a_new_host_still_pending_is_waited_for_not_replaced() {
        const PREPARING: u32 = 5;
        let rig = Rig::new(2);
        rig.fake.set_new_host_pending_describes(PREPARING);
        let spec = mac_spec();
        let named = rig.until(&spec, None, |p| p.status.host_id.is_some()).await;
        let host = named.status.host_id.clone();
        let waiting = rig.pass(&spec, Some(&named.status)).await;
        assert_eq!(waiting.status.host_id, host, "the host is kept");
        assert_eq!(waiting.requeue, MAC_BOOT_POLL);
        assert_eq!(
            condition(&waiting.status, condition_types::READY),
            pair(condition_status::FALSE, host_conditions::REASON_AWAITING)
        );
        let up = rig
            .until(&spec, Some(&waiting.status), |p| {
                p.status.instance_state.as_deref() == Some(InstanceState::Running.as_str())
            })
            .await;
        assert_eq!(up.status.host_id, host);
        assert_eq!(rig.fake.host_count(), 1, "one machine, one host");
    }

    /// A host still `pending` long after its allocation is being scrubbed,
    /// for hours: it does not delay a machine while there is room for another
    /// (ADR-0196 Decision 3).
    #[tokio::test]
    async fn an_old_host_being_scrubbed_is_dropped_for_another() {
        let rig = Rig::new(2);
        rig.fake.set_new_host_pending_describes(u32::MAX);
        let spec = mac_spec();
        let named = rig.until(&spec, None, |p| p.status.host_id.is_some()).await;
        let host = named.status.host_id.clone().expect("host");
        rig.fake.age_host(&host, NEW_HOST_WINDOW);
        rig.fake.set_new_host_pending_describes(0);
        let up = rig
            .until(&spec, Some(&named.status), |p| {
                p.status.instance_state.as_deref() == Some(InstanceState::Running.as_str())
            })
            .await;
        assert_ne!(up.status.host_id, Some(host));
        assert_eq!(rig.fake.host_count(), 2);
    }

    #[tokio::test]
    async fn a_host_taken_at_launch_is_dropped_for_another() {
        let rig = Rig::new(2);
        let armed = rig.pass(&mac_spec(), None).await;
        let assigned = rig.pass(&mac_spec(), Some(&armed.status)).await;
        let host = assigned.status.host_id.clone().expect("host");
        // Someone else's launch lands on the host first.
        let squatter = run_request_on_host(
            &rig.target(),
            &machine(OTHER_UID, OTHER_NAME),
            &mac_spec(),
            Some(&host),
        )
        .expect("request");
        rig.fake.run_instance(&squatter).await.expect("squats");

        let p = rig
            .until(&mac_spec(), Some(&assigned.status), |p| {
                p.status.host_id.is_none()
            })
            .await;
        assert_eq!(p.status.instance_id, None);
        assert_eq!(p.status.create_failures, 0, "not a failed create");
        assert_eq!(
            host_assigned(&p.status),
            pair(condition_status::FALSE, host_conditions::REASON_AWAITING)
        );
        let done = rig
            .until(&mac_spec(), Some(&p.status), |p| {
                p.status.instance_id.is_some()
            })
            .await;
        assert_ne!(done.status.host_id.as_deref(), Some(host.as_str()));
    }

    // ---- a host code never buys a second host -----------------------------

    /// Every code EC2 documents for a launch or a start the named host does
    /// not take.
    const HOST_CODES: [&str; 6] = [
        "InsufficientCapacityOnHost",
        "IncompatibleHostRequirements",
        "UnavailableHostRequirements",
        "UnsupportedInstanceTypeOnHost",
        "ZonesMismatched",
        "InvalidHostState",
    ];

    fn ready_message(status: &EC2MachineStatus) -> String {
        find_condition(&status.conditions, condition_types::READY)
            .map(|c| c.message.clone())
            .unwrap_or_default()
    }

    /// Checks a pass whose host refused the instance while `DescribeHosts`
    /// shows nothing wrong with it.
    fn assert_kept(p: &Pass, host: &str, attempt: u32, code: &str) {
        assert_eq!(p.status.host_id.as_deref(), Some(host), "{code}: kept");
        assert_eq!(p.status.host_allocation_attempt, attempt, "{code}");
        assert_eq!(p.requeue, MAC_BOOT_POLL, "{code}: no hot loop");
        assert_eq!(
            condition(&p.status, condition_types::READY),
            pair(condition_status::FALSE, host_conditions::REASON_AWAITING),
            "{code}"
        );
        assert!(ready_message(&p.status).contains(code), "{code}: {p:?}");
        assert_eq!(p.status.create_failures, 0, "{code}: not a failed create");
    }

    #[tokio::test]
    async fn a_launch_refused_by_a_host_code_waits_on_the_same_host() {
        for code in HOST_CODES {
            let rig = Rig::new(2);
            let spec = mac_spec();
            let named = rig.until(&spec, None, |p| p.status.host_id.is_some()).await;
            let host = named.status.host_id.clone().expect("host");
            rig.fake.set_host_refusal(&host, Some(code));
            let mut p = rig
                .until(&spec, Some(&named.status), |p| {
                    ready_message(&p.status).contains(code)
                })
                .await;
            for _ in 0..MAX_PASSES {
                assert_kept(&p, &host, named.status.host_allocation_attempt, code);
                let again = rig.pass(&spec, Some(&p.status)).await;
                assert_eq!(again.status, p.status, "{code}: the status is stable");
                p = again;
            }
            assert_eq!(condition(&p.status, VM_CREATED), None, "{code}");
            assert_eq!(rig.fake.host_count(), 1, "{code}: one machine, one host");

            rig.fake.set_host_refusal(&host, None);
            let up = rig
                .until(&spec, Some(&p.status), |p| p.status.instance_id.is_some())
                .await;
            assert_eq!(up.status.host_id.as_deref(), Some(host.as_str()), "{code}");
            assert_eq!(rig.fake.host_count(), 1, "{code}");
        }
    }

    #[tokio::test]
    async fn a_start_refused_by_a_host_code_waits_on_the_same_host() {
        for code in HOST_CODES {
            let rig = Rig::new(2);
            let off = parked(&rig).await;
            // Scrubbed: the old host is free, and the start takes it.
            let host = rig.only_vacant_host().await;
            rig.fake.set_host_refusal(&host, Some(code));
            let mut p = rig
                .until(&mac_spec(), Some(&off.status), |p| {
                    ready_message(&p.status).contains(code)
                })
                .await;
            let attempt = p.status.host_allocation_attempt;
            for _ in 0..MAX_PASSES {
                assert_kept(&p, &host, attempt, code);
                p = rig.pass(&mac_spec(), Some(&p.status)).await;
            }
            assert_eq!(
                condition(&p.status, VM_CREATED),
                pair(condition_status::TRUE, ec2machine::reasons::INSTANCE_EXISTS),
                "{code}"
            );
            assert_eq!(rig.fake.host_count(), 1, "{code}");

            rig.fake.set_host_refusal(&host, None);
            let on = rig
                .until(&mac_spec(), Some(&p.status), |p| {
                    p.status.instance_state.as_deref() == Some(InstanceState::Running.as_str())
                })
                .await;
            assert_eq!(on.status.host_id.as_deref(), Some(host.as_str()), "{code}");
            assert_eq!(on.status.instance_id, off.status.instance_id, "{code}");
            assert_eq!(rig.fake.host_count(), 1, "{code}");
        }
    }

    /// The paid mistake: a new host refuses the launch because EC2 is not
    /// done with it, and `DescribeHosts` says so a moment later. Giving it up
    /// would allocate, and bill, a second host for one machine.
    #[tokio::test]
    async fn a_new_host_that_refuses_and_then_shows_pending_is_waited_for() {
        const PREPARING: u32 = 5;
        for code in HOST_CODES {
            let rig = Rig::new(2);
            let spec = mac_spec();
            let named = rig.until(&spec, None, |p| p.status.host_id.is_some()).await;
            let host = named.status.host_id.clone().expect("host");
            rig.fake.set_host_refusal(&host, Some(code));
            let refused = rig
                .until(&spec, Some(&named.status), |p| {
                    ready_message(&p.status).contains(code)
                })
                .await;
            rig.fake.set_host_refusal(&host, None);
            rig.fake.set_host_pending(&host, PREPARING);
            let up = rig
                .until(&spec, Some(&refused.status), |p| {
                    p.status.instance_state.as_deref() == Some(InstanceState::Running.as_str())
                })
                .await;
            assert_eq!(rig.fake.host_count(), 1, "{code}: one machine, one host");
            assert_eq!(up.status.host_id.as_deref(), Some(host.as_str()), "{code}");
        }
    }

    /// What makes a refused host worth giving up, from `DescribeHosts` alone.
    #[test]
    fn a_refused_host_is_given_up_only_for_what_the_hosts_show() {
        const HOST: &str = "h-00000000000000001";
        const MINE: &str = "i-00000000000000001";
        const THEIRS: &str = "i-00000000000000002";
        let t = now();
        let base = Host {
            host_id: HOST.into(),
            state: HostState::Available,
            zone_name: ZONE_A.into(),
            instance_type: MAC2_M2_METAL.into(),
            instance_ids: Vec::new(),
            allocation_time: Some(t),
            tags: Default::default(),
        };
        let shown = |host: Host| {
            let view = HostView {
                hosts: vec![host],
                ..HostView::default()
            };
            refusal_shown(&view, HOST, &mac_spec(), Some(MINE), t)
        };
        // Nothing wrong with it, or nothing EC2 tells us: keep it.
        for keep in [
            base.clone(),
            Host {
                state: HostState::Pending,
                ..base.clone()
            },
            Host {
                instance_ids: vec![MINE.into()],
                ..base.clone()
            },
            Host {
                instance_type: String::new(),
                zone_name: String::new(),
                ..base.clone()
            },
        ] {
            assert_eq!(shown(keep.clone()), None, "{keep:?}");
        }
        for (give_up, why) in [
            (
                Host {
                    instance_ids: vec![THEIRS.into()],
                    ..base.clone()
                },
                THEIRS,
            ),
            (
                Host {
                    instance_type: "mac2.metal".into(),
                    ..base.clone()
                },
                "mac2.metal",
            ),
            (
                Host {
                    zone_name: ZONE_B.into(),
                    ..base.clone()
                },
                ZONE_B,
            ),
            (
                Host {
                    state: HostState::Pending,
                    allocation_time: Some(t - NEW_HOST_WINDOW),
                    ..base.clone()
                },
                "pending",
            ),
        ] {
            let said = shown(give_up.clone()).unwrap_or_else(|| panic!("kept {give_up:?}"));
            assert!(said.contains(why), "{said}");
        }
        let none = refusal_shown(&HostView::default(), HOST, &mac_spec(), None, t);
        assert!(none.is_some(), "not listed: released, or not ours");
    }

    // ---- one host (maxHosts 1) --------------------------------------------

    /// `PoweredOn` at `maxHosts` 1 waits out the scrub and comes back on the
    /// same host: what the live suite's one-host mode relies on.
    #[tokio::test]
    async fn with_one_host_a_power_on_waits_for_the_scrub_and_reuses_it() {
        const SCRUB: u32 = 8;
        let rig = Rig::new(1);
        rig.fake.set_host_scrub_describes(SCRUB);
        let running = rig.running(&mac_spec()).await;
        let host = running.status.host_id.clone().expect("host");
        let off = rig.parked_from(&running).await;
        let mut p = rig.pass(&mac_spec(), Some(&off.status)).await;
        let mut scrubbing = 0;
        for _ in 0..MAX_PASSES {
            assert_eq!(rig.fake.host_count(), 1, "never a second host");
            if host_assigned(&p.status)
                == pair(condition_status::FALSE, host_conditions::REASON_SCRUBBING)
            {
                scrubbing += 1;
                assert_eq!(p.requeue, HOST_WAIT_REQUEUE);
            }
            if p.status.instance_state.as_deref() == Some(InstanceState::Running.as_str()) {
                break;
            }
            p = rig.pass(&mac_spec(), Some(&p.status)).await;
        }
        assert!(scrubbing > 1, "it waited as HostScrubbing");
        assert_eq!(
            p.status.instance_state.as_deref(),
            Some(InstanceState::Running.as_str())
        );
        assert_eq!(p.status.host_id.as_deref(), Some(host.as_str()));
        assert_eq!(p.status.instance_id, off.status.instance_id);
        assert_eq!(rig.fake.instance_count(), 1);
        assert_eq!(rig.fake.host_count(), 1);
    }

    /// Just after the stop, `DescribeHosts` may still show the host
    /// `available` while EC2 refuses the start: no second host then either.
    #[tokio::test]
    async fn with_one_host_a_start_refused_before_the_scrub_shows_allocates_nothing() {
        for code in HOST_CODES {
            let rig = Rig::new(1);
            let off = parked(&rig).await;
            let host = rig.only_vacant_host().await;
            rig.fake.age_host(&host, NEW_HOST_WINDOW);
            rig.fake.set_host_refusal(&host, Some(code));
            let refused = rig
                .until(&mac_spec(), Some(&off.status), |p| {
                    ready_message(&p.status).contains(code)
                })
                .await;
            rig.fake.set_host_refusal(&host, None);
            rig.fake.set_host_pending(&host, 3);
            let scrubbing = rig
                .until(&mac_spec(), Some(&refused.status), |p| {
                    host_assigned(&p.status)
                        == pair(condition_status::FALSE, host_conditions::REASON_SCRUBBING)
                })
                .await;
            let on = rig
                .until(&mac_spec(), Some(&scrubbing.status), |p| {
                    p.status.instance_state.as_deref() == Some(InstanceState::Running.as_str())
                })
                .await;
            assert_eq!(on.status.host_id.as_deref(), Some(host.as_str()), "{code}");
            assert_eq!(rig.fake.host_count(), 1, "{code}");
        }
    }

    // ---- PoweredOff and PoweredOn (Decision 6) ----------------------------

    fn powered(state: PowerState) -> EC2MachineSpec {
        EC2MachineSpec {
            desired_power_state: state,
            ..mac_spec()
        }
    }

    #[tokio::test]
    async fn powered_off_stops_keeps_the_disk_and_frees_the_host_once_stopped() {
        let rig = Rig::new(1);
        let running = rig.running(&mac_spec()).await;
        let id = running.status.instance_id.clone().expect("id");
        let stopping = rig
            .pass(&powered(PowerState::PoweredOff), Some(&running.status))
            .await;
        assert!(stopping.status.host_id.is_some(), "kept while stopping");

        let parked = rig
            .until(
                &powered(PowerState::PoweredOff),
                Some(&stopping.status),
                |p| p.status.instance_state.as_deref() == Some(InstanceState::Stopped.as_str()),
            )
            .await;
        assert_eq!(parked.status.host_id, None);
        assert_eq!(host_assigned(&parked.status), None);
        assert_eq!(
            condition(&parked.status, condition_types::READY),
            pair(condition_status::TRUE, ec2machine::reasons::INSTANCE_READY)
        );
        assert_eq!(rig.fake.peek_state(&id), Some(InstanceState::Stopped));
        assert_eq!(parked.status.instance_id.as_deref(), Some(id.as_str()));
    }

    async fn parked(rig: &Rig) -> Pass {
        let running = rig.running(&mac_spec()).await;
        rig.parked_from(&running).await
    }

    #[tokio::test]
    async fn powered_on_takes_a_host_in_its_own_zone_moves_and_starts() {
        let rig = Rig::new(2);
        // The old host stays in its scrub, so the start needs another.
        rig.fake.set_host_scrub_describes(u32::MAX);
        let off = parked(&rig).await;
        let id = off.status.instance_id.clone().expect("id");
        let old = rig
            .fake
            .describe_instance(&id)
            .await
            .expect("describes")
            .and_then(|i| i.host_id)
            .expect("old host");

        let on = rig
            .until(&mac_spec(), Some(&off.status), |p| {
                p.status.instance_state.as_deref() == Some(InstanceState::Running.as_str())
            })
            .await;
        let new = on.status.host_id.clone().expect("a new host");
        assert_ne!(new, old);
        let instance = rig
            .fake
            .describe_instance(&id)
            .await
            .expect("describes")
            .expect("visible");
        assert_eq!(instance.host_id.as_deref(), Some(new.as_str()));
        assert_eq!(instance.zone_name, ZONE_A);
        assert_eq!(
            rig.fake.instance_count(),
            1,
            "the same instance, its disk kept"
        );
        assert!(on.status.host_allocation_attempt >= 2);
    }

    #[tokio::test]
    async fn powered_on_reuses_its_old_host_once_scrubbed() {
        let rig = Rig::new(1);
        let off = parked(&rig).await;
        let id = off.status.instance_id.clone().expect("id");
        let on = rig
            .until(&mac_spec(), Some(&off.status), |p| {
                p.status.instance_state.as_deref() == Some(InstanceState::Running.as_str())
            })
            .await;
        assert_eq!(rig.fake.host_count(), 1);
        let instance = rig
            .fake
            .describe_instance(&id)
            .await
            .expect("describes")
            .expect("visible");
        assert_eq!(instance.host_id, on.status.host_id);
    }

    #[tokio::test]
    async fn powered_on_without_a_host_waits_and_is_never_re_created() {
        let rig = Rig::new(1);
        rig.fake.set_host_scrub_describes(u32::MAX);
        let off = parked(&rig).await;
        let mut p = rig.pass(&mac_spec(), Some(&off.status)).await;
        for _ in 0..MAX_PASSES {
            p = rig.pass(&mac_spec(), Some(&p.status)).await;
        }
        assert_eq!(
            condition(&p.status, condition_types::READY),
            pair(condition_status::FALSE, host_conditions::REASON_AWAITING)
        );
        assert_eq!(
            host_assigned(&p.status),
            pair(condition_status::FALSE, host_conditions::REASON_SCRUBBING)
        );
        assert_eq!(
            condition(&p.status, VM_CREATED),
            pair(condition_status::TRUE, ec2machine::reasons::INSTANCE_EXISTS)
        );
        assert_eq!(rig.fake.instance_count(), 1);
        assert_eq!(rig.fake.host_count(), 1);
        assert_eq!(p.status.instance_id, off.status.instance_id);
    }

    #[tokio::test]
    async fn powered_on_with_no_macs_left_in_its_zone_waits_there() {
        let rig = Rig::new(2);
        rig.fake.set_host_scrub_describes(u32::MAX);
        let off = parked(&rig).await;
        rig.fake
            .set_insufficient_capacity(ZONE_A, MAC2_M2_METAL, true);
        let mut p = rig.pass(&mac_spec(), Some(&off.status)).await;
        for _ in 0..MAX_PASSES {
            p = rig.pass(&mac_spec(), Some(&p.status)).await;
        }
        assert_eq!(
            condition(&p.status, condition_types::READY),
            pair(condition_status::FALSE, host_conditions::REASON_AWAITING)
        );
        assert_eq!(
            condition(&p.status, VM_CREATED),
            pair(condition_status::TRUE, ec2machine::reasons::INSTANCE_EXISTS),
            "never ZoneUnavailable: a created Mac is not re-placed"
        );
        assert!(crate::reconciler::zone_skip::zone_refusal(&mac_spec(), &p.status).is_none());
        let other_zone = rig
            .fake
            .find_hosts_by_tag(TAG_PROVIDER, &format!("{}.{PROVIDER}", test_support::HOME))
            .await
            .expect("hosts")
            .into_iter()
            .filter(|h| h.zone_name == ZONE_B)
            .count();
        assert_eq!(other_zone, 0, "no host sought in another zone");
    }

    #[tokio::test]
    async fn a_mac_terminated_outside_banlieue_gives_its_host_back() {
        let rig = Rig::new(1);
        let running = rig.running(&mac_spec()).await;
        let id = running.status.instance_id.clone().expect("id");
        rig.fake.terminate_instance(&id).await.expect("terminates");
        let p = rig
            .until(&mac_spec(), Some(&running.status), |p| {
                p.status.instance_state.as_deref() == Some(InstanceState::Terminated.as_str())
            })
            .await;
        assert_eq!(p.status.host_id, None);
        assert_eq!(host_assigned(&p.status), None);
    }

    // ----- GuestReady (Decision 7) ----------------------------------------

    fn guest_ready(status: &EC2MachineStatus) -> Option<(String, String)> {
        condition(status, condition_types::GUEST_READY)
    }

    #[tokio::test]
    async fn a_mac_is_ready_once_its_status_check_passes_and_keeps_imds() {
        let rig = Rig::new(1);
        let spec = mac_spec();
        let up = rig.running(&spec).await;
        assert_eq!(
            guest_ready(&up.status),
            pair(condition_status::FALSE, reasons::AWAITING_GUEST)
        );
        let id = up.status.instance_id.clone().expect("launched");
        rig.fake.passes_status_check(&id);
        let ready = rig.pass(&spec, Some(&up.status)).await;
        assert_eq!(
            guest_ready(&ready.status),
            pair(condition_status::TRUE, reasons::INSTANCE_REACHABLE)
        );
        assert!(ready.status.guest_installed);
        // ec2-macos-init waits for IMDS on every boot (roadmap 28 phase 0).
        let after = rig.pass(&spec, Some(&ready.status)).await;
        assert!(!after.status.imds_disabled);
        assert!(rig.fake.imds_enabled(&id).expect("known"));
    }

    #[tokio::test]
    async fn a_mac_has_no_console_so_a_ready_line_changes_nothing() {
        let rig = Rig::new(1);
        let spec = mac_spec();
        let up = rig.running(&spec).await;
        let id = up.status.instance_id.clone().expect("launched");
        rig.fake.guest_reports_ready(&id);
        let p = rig.pass(&spec, Some(&up.status)).await;
        assert_eq!(rig.fake.console_output(&id).await.expect("ok"), "");
        assert_eq!(
            guest_ready(&p.status),
            pair(condition_status::FALSE, reasons::AWAITING_GUEST)
        );
        assert!(!p.status.guest_installed);
    }

    #[tokio::test]
    async fn a_linux_machine_never_touches_hosts() {
        let rig = Rig::new(1);
        let linux = EC2MachineSpec {
            instance_type: TYPE_SMALL.into(),
            root_device_name: "/dev/xvda".into(),
            ..mac_spec()
        };
        let p = rig.pass(&linux, None).await;
        assert!(p.status.instance_id.is_some());
        assert_eq!(host_assigned(&p.status), None);
        assert_eq!(p.status.host_allocation_attempt, 0);
        assert_eq!(rig.fake.host_count(), 0);
    }
}
