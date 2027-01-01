// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `fake_hosts.rs`: the fake refuses what EC2 and the policy
//! of ADR-0196 Decision 8 refuse (rules/testing.md, rule 1).

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::time::Duration;

    use super::super::super::*;
    use crate::host::{Host, HostState, QUOTA_MAC2_M2_HOSTS, allocation_token_for};
    use crate::instance::{VolumeType, client_token_for, client_token_for_host};
    use crate::tags::{OwnershipTags, ResourceTags};

    const MAC: &str = "mac2-m2.metal";
    const ZONE_A: &str = "ca-central-1a";
    const ZONE_B: &str = "ca-central-1b";
    const ZONE_D: &str = "ca-central-1d";
    const PROVIDER: &str = "ns.p";
    const DAY: Duration = Duration::from_secs(24 * 60 * 60);
    /// Describes enough for any transition or scrub here to finish.
    const SETTLE: usize = 4;

    fn uid(n: u32) -> String {
        format!("0b9c5f0e-7a40-4d27-9e2c-{n:012x}")
    }

    fn allocation(n: u32, zone: &str) -> AllocateHostRequest {
        AllocateHostRequest {
            instance_type: MAC.to_string(),
            zone_name: zone.to_string(),
            client_token: allocation_token_for(&uid(n), zone, 1),
            tags: OwnershipTags::new("provider-uid", "Provider", "ns", "p")
                .resource_tags(None, &BTreeMap::new())
                .expect("valid tags"),
        }
    }

    fn launch_on(n: u32, zone: &str, host: Option<&str>) -> RunInstancesRequest {
        let uid = uid(n);
        let tags = OwnershipTags::new(&uid, "EC2Machine", "ns", "p")
            .resource_tags(Some("mac"), &BTreeMap::new())
            .expect("valid tags");
        RunInstancesRequest {
            image_id: "ami-0123456789abcdef0".to_string(),
            instance_type: MAC.to_string(),
            zone_name: zone.to_string(),
            subnet_id: "subnet-0123456789abcdef0".to_string(),
            security_group_ids: vec!["sg-0123456789abcdef0".to_string()],
            root_device_name: "/dev/sda1".to_string(),
            root_volume_size_gib: 200,
            volume_type: VolumeType::Gp3,
            iops: None,
            throughput: None,
            kms_key_id: None,
            user_data: Vec::new(),
            client_token: match host {
                Some(host) => client_token_for_host(&uid, zone, host),
                None => client_token_for(&uid, zone),
            },
            instance_tags: tags.clone(),
            volume_tags: tags.clone(),
            network_interface_tags: tags,
            host_id: host.map(ToString::to_string),
            enclave_enabled: false,
        }
    }

    fn fake() -> FakeEc2 {
        FakeEc2::ca_central_1_with_macs()
    }

    fn code(err: &Error) -> &str {
        &err.fault().expect("an AWS fault").code
    }

    async fn host(fake: &FakeEc2, id: &str) -> Host {
        for _ in 0..=DEFAULT_VISIBILITY_DELAY {
            let hosts = fake
                .find_hosts_by_tag(TAG_PROVIDER, PROVIDER)
                .await
                .expect("describes");
            if let Some(host) = hosts.into_iter().find(|h| h.host_id == id) {
                return host;
            }
        }
        panic!("{id} never became visible");
    }

    async fn settle_instance(fake: &FakeEc2, id: &str) -> Option<InstanceState> {
        let mut last = None;
        for _ in 0..SETTLE {
            last = fake
                .describe_instance(id)
                .await
                .expect("describes")
                .map(|i| i.state);
            if matches!(
                last,
                Some(InstanceState::Running | InstanceState::Stopped | InstanceState::Terminated)
            ) {
                break;
            }
        }
        last
    }

    async fn scrubbed(fake: &FakeEc2, id: &str) {
        for _ in 0..SETTLE {
            if host(fake, id).await.is_vacant() {
                return;
            }
        }
        panic!("{id} was never scrubbed");
    }

    /// A running Mac and its host.
    async fn running(fake: &FakeEc2, n: u32, zone: &str) -> (String, String) {
        let h = fake
            .allocate_host(&allocation(n, zone))
            .await
            .expect("host");
        let i = fake
            .run_instance(&launch_on(n, zone, Some(&h)))
            .await
            .expect("launches");
        assert_eq!(
            settle_instance(fake, &i).await,
            Some(InstanceState::Running)
        );
        (h, i)
    }

    async fn stopped(fake: &FakeEc2, n: u32, zone: &str) -> (String, String) {
        let (h, i) = running(fake, n, zone).await;
        fake.stop_instance(&i).await.expect("stops");
        assert_eq!(
            settle_instance(fake, &i).await,
            Some(InstanceState::Stopped)
        );
        (h, i)
    }

    // ----- allocation ----------------------------------------------------

    #[tokio::test]
    async fn a_retried_allocation_returns_the_same_host() {
        let fake = fake();
        let first = fake
            .allocate_host(&allocation(1, ZONE_A))
            .await
            .expect("host");
        let again = fake
            .allocate_host(&allocation(1, ZONE_A))
            .await
            .expect("host");
        assert_eq!(first, again);
        assert_eq!(fake.host_count(), 1);
    }

    #[tokio::test]
    async fn an_allocation_token_reused_for_another_zone_is_a_mismatch() {
        let fake = fake();
        fake.allocate_host(&allocation(1, ZONE_A))
            .await
            .expect("host");
        let reused = AllocateHostRequest {
            zone_name: ZONE_B.to_string(),
            ..allocation(1, ZONE_A)
        };
        let err = fake.allocate_host(&reused).await.expect_err("refused");
        assert!(
            matches!(err, Error::IdempotentParameterMismatch(_)),
            "{err}"
        );
    }

    #[tokio::test]
    async fn the_host_quota_caps_allocations_and_released_hosts_leave_it() {
        let fake = fake();
        fake.set_service_quota(QUOTA_MAC2_M2_HOSTS, 1.0);
        let h = fake
            .allocate_host(&allocation(1, ZONE_A))
            .await
            .expect("host");
        let err = fake
            .allocate_host(&allocation(2, ZONE_B))
            .await
            .expect_err("over quota");
        assert_eq!(code(&err), "HostLimitExceeded");
        assert!(matches!(err, Error::QuotaExceeded(_)));
        fake.age_host(&h, DAY);
        fake.release_host(&h).await.expect("releases");
        fake.allocate_host(&allocation(2, ZONE_B))
            .await
            .expect("room");
    }

    #[tokio::test]
    async fn a_zone_without_macs_is_a_zone_failure() {
        let fake = fake();
        fake.set_insufficient_capacity(ZONE_A, MAC, true);
        let short = fake
            .allocate_host(&allocation(1, ZONE_A))
            .await
            .expect_err("no capacity");
        assert_eq!(code(&short), "InsufficientHostCapacity");
        assert!(short.is_zone_unavailable());
        let never = fake
            .allocate_host(&allocation(1, ZONE_D))
            .await
            .expect_err("not offered");
        assert!(never.is_zone_unavailable(), "{never}");
        assert_eq!(fake.host_count(), 0);
    }

    /// ADR-0196 Decision 8's conditions, each broken on its own.
    #[tokio::test]
    async fn the_policy_refuses_every_other_kind_of_allocation() {
        let good = allocation(1, ZONE_A).to_request().expect("valid").params;
        for (key, value) in [
            ("InstanceType", "m7i.large"),
            ("Quantity", "2"),
            ("AutoPlacement", "on"),
            ("HostRecovery", "on"),
            ("TagSpecification.1.ResourceType", "instance"),
        ] {
            let fake = fake();
            let params: Vec<_> = good
                .iter()
                .map(|(k, v)| {
                    let v = if k == key { value } else { v.as_str() };
                    (k.clone(), v.to_string())
                })
                .collect();
            let err = fake.allocate_host_params(&params).expect_err(key);
            assert!(matches!(err, Error::Forbidden(_)), "{key}: {err}");
            assert_eq!(fake.host_count(), 0);
        }
    }

    // ----- launch --------------------------------------------------------

    #[tokio::test]
    async fn a_mac_without_a_host_is_refused() {
        let fake = fake();
        let built = launch_on(1, ZONE_A, None).to_params();
        assert!(matches!(built, Err(Error::Invalid(_))), "by the builder");
        let mut params = launch_on(1, ZONE_A, Some("h-0123456789abcdef0"))
            .to_params()
            .expect("valid");
        params.retain(|(k, _)| k != "Placement.HostId");
        let err = fake.run_instance_params(&params).expect_err("by EC2");
        assert!(matches!(err, Error::InvalidRequest(_)), "{err}");
        assert_eq!(fake.instance_count(), 0);
    }

    #[tokio::test]
    async fn a_launch_takes_the_host_and_reports_it() {
        let fake = fake();
        let (h, i) = running(&fake, 1, ZONE_A).await;
        let seen = host(&fake, &h).await;
        assert_eq!(seen.state, HostState::Available, "occupied hosts stay so");
        assert_eq!(seen.instance_ids, vec![i.clone()]);
        let instance = fake.describe_instance(&i).await.expect("describes");
        assert_eq!(instance.and_then(|i| i.host_id), Some(h));
    }

    #[tokio::test]
    async fn a_second_instance_on_a_host_is_refused() {
        let fake = fake();
        let (h, _) = running(&fake, 1, ZONE_A).await;
        let err = fake
            .run_instance(&launch_on(2, ZONE_A, Some(&h)))
            .await
            .expect_err("one instance per host");
        assert_eq!(code(&err), "InsufficientCapacityOnHost");
        assert!(err.is_host_unavailable());
        assert!(!err.is_zone_unavailable(), "another host may do");
    }

    #[tokio::test]
    async fn a_launch_onto_a_host_in_another_zone_or_unknown_is_refused() {
        let fake = fake();
        let h = fake
            .allocate_host(&allocation(1, ZONE_B))
            .await
            .expect("host");
        let err = fake
            .run_instance(&launch_on(1, ZONE_A, Some(&h)))
            .await
            .expect_err("wrong zone");
        assert_eq!(code(&err), "ZonesMismatched");
        let err = fake
            .run_instance(&launch_on(1, ZONE_A, Some("h-0123456789abcdef0")))
            .await
            .expect_err("unknown");
        assert!(err.is_not_found(), "{err}");
    }

    /// The reason ADR-0196 Decision 3 puts the host in the launch token.
    #[tokio::test]
    async fn the_zone_only_token_cannot_retry_on_another_host() {
        let fake = fake();
        let a = fake
            .allocate_host(&allocation(1, ZONE_A))
            .await
            .expect("host");
        let b = fake
            .allocate_host(&allocation(2, ZONE_A))
            .await
            .expect("host");
        let token = client_token_for(&uid(1), ZONE_A);
        let on = |h: &str| RunInstancesRequest {
            client_token: token.clone(),
            ..launch_on(1, ZONE_A, Some(h))
        };
        fake.run_instance(&on(&a)).await.expect("launches");
        let err = fake.run_instance(&on(&b)).await.expect_err("mismatch");
        assert!(matches!(err, Error::IdempotentParameterMismatch(_)));
    }

    #[tokio::test]
    async fn macs_use_no_vcpu_quota() {
        let fake = fake();
        fake.set_vcpu_quota(0);
        running(&fake, 1, ZONE_A).await;
    }

    // ----- scrubbing -----------------------------------------------------

    #[tokio::test]
    async fn a_stop_and_a_terminate_both_scrub_the_host() {
        for terminate in [false, true] {
            let fake = fake();
            let (h, i) = running(&fake, 1, ZONE_A).await;
            if terminate {
                fake.terminate_instance(&i).await.expect("terminates");
            } else {
                fake.stop_instance(&i).await.expect("stops");
            }
            settle_instance(&fake, &i).await;
            let seen = host(&fake, &h).await;
            assert_eq!(seen.state, HostState::Pending, "terminate={terminate}");
            assert!(seen.instance_ids.is_empty());
            scrubbed(&fake, &h).await;
        }
    }

    #[tokio::test]
    async fn nothing_starts_or_launches_on_a_host_being_scrubbed() {
        let fake = fake();
        fake.set_host_scrub_describes(u32::MAX);
        let (h, i) = stopped(&fake, 1, ZONE_A).await;
        let start = fake.start_instance(&i).await.expect_err("scrubbing");
        assert_eq!(code(&start), "InvalidHostState");
        assert!(start.is_host_unavailable());
        let launch = fake
            .run_instance(&launch_on(2, ZONE_A, Some(&h)))
            .await
            .expect_err("scrubbing");
        assert_eq!(code(&launch), "InvalidHostState");
    }

    // ----- park and resume -----------------------------------------------

    #[tokio::test]
    async fn a_parked_mac_starts_on_another_host_in_its_zone() {
        let fake = fake();
        let (old, i) = stopped(&fake, 1, ZONE_A).await;
        let new = fake
            .allocate_host(&allocation(2, ZONE_A))
            .await
            .expect("host");
        fake.set_instance_host(&i, &new).await.expect("moves");
        fake.start_instance(&i).await.expect("starts");
        assert_eq!(
            settle_instance(&fake, &i).await,
            Some(InstanceState::Running)
        );
        assert_eq!(host(&fake, &new).await.instance_ids, vec![i]);
        assert!(host(&fake, &old).await.instance_ids.is_empty());
    }

    #[tokio::test]
    async fn a_mac_cannot_move_while_running_or_to_another_zone() {
        let fake = fake();
        let (_, i) = running(&fake, 1, ZONE_A).await;
        let elsewhere = fake
            .allocate_host(&allocation(2, ZONE_B))
            .await
            .expect("host");
        let err = fake
            .set_instance_host(&i, &elsewhere)
            .await
            .expect_err("running");
        assert_eq!(code(&err), "IncorrectInstanceState");
        fake.stop_instance(&i).await.expect("stops");
        settle_instance(&fake, &i).await;
        let err = fake
            .set_instance_host(&i, &elsewhere)
            .await
            .expect_err("the disk cannot leave its zone");
        assert_eq!(code(&err), "ZonesMismatched");
    }

    #[tokio::test]
    async fn another_type_on_a_host_is_refused_by_its_own_code() {
        let fake = fake();
        let h = fake
            .allocate_host(&allocation(1, ZONE_A))
            .await
            .expect("host");
        let err = fake
            .run_instance(&RunInstancesRequest {
                instance_type: "t3.small".to_string(),
                ..launch_on(1, ZONE_A, Some(&h))
            })
            .await
            .expect_err("another type");
        assert_eq!(code(&err), "UnsupportedInstanceTypeOnHost");
        assert_eq!(fake.instance_count(), 0);
    }

    /// A test can make a host answer a code whose cause AWS does not say.
    #[tokio::test]
    async fn a_host_told_to_refuse_does_so_for_launch_move_and_start() {
        const REFUSAL: &str = "UnavailableHostRequirements";
        let fake = fake();
        let (h, i) = stopped(&fake, 1, ZONE_A).await;
        scrubbed(&fake, &h).await;
        fake.set_host_refusal(&h, Some(REFUSAL));
        let launch = fake
            .run_instance(&launch_on(2, ZONE_A, Some(&h)))
            .await
            .expect_err("launch");
        assert_eq!(code(&launch), REFUSAL);
        let moved = fake.set_instance_host(&i, &h).await.expect_err("move");
        assert_eq!(code(&moved), REFUSAL);
        let start = fake.start_instance(&i).await.expect_err("start");
        assert_eq!(code(&start), REFUSAL);
        assert_eq!(host(&fake, &h).await.state, HostState::Available);
        fake.set_host_refusal(&h, None);
        fake.start_instance(&i).await.expect("starts");
    }

    #[tokio::test]
    async fn a_start_on_a_released_host_is_not_found() {
        let fake = fake();
        let (h, i) = stopped(&fake, 1, ZONE_A).await;
        scrubbed(&fake, &h).await;
        fake.age_host(&h, DAY);
        fake.release_host(&h).await.expect("releases");
        let err = fake.start_instance(&i).await.expect_err("no host");
        assert!(err.is_not_found(), "{err}");
    }

    #[tokio::test]
    async fn a_start_on_a_host_taken_meanwhile_is_refused() {
        let fake = fake();
        let (h, i) = stopped(&fake, 1, ZONE_A).await;
        scrubbed(&fake, &h).await;
        fake.run_instance(&launch_on(2, ZONE_A, Some(&h)))
            .await
            .expect("takes it");
        let err = fake.start_instance(&i).await.expect_err("taken");
        assert_eq!(code(&err), "InsufficientCapacityOnHost");
    }

    // ----- release -------------------------------------------------------

    #[tokio::test]
    async fn a_host_is_not_released_before_24_hours() {
        let fake = fake();
        let h = fake
            .allocate_host(&allocation(1, ZONE_A))
            .await
            .expect("host");
        let err = fake.release_host(&h).await.expect_err("too young");
        assert!(matches!(err, Error::InvalidRequest(_)), "{err}");
        fake.age_host(&h, DAY);
        fake.release_host(&h).await.expect("releases");
        // Released hosts still appear in DescribeHosts.
        assert_eq!(host(&fake, &h).await.state, HostState::Released);
        let again = fake.release_host(&h).await.expect_err("gone");
        assert!(again.is_not_found(), "{again}");
    }

    #[tokio::test]
    async fn an_occupied_or_scrubbing_host_is_not_released() {
        let fake = fake();
        fake.set_host_scrub_describes(u32::MAX);
        let (h, i) = running(&fake, 1, ZONE_A).await;
        fake.age_host(&h, DAY);
        let err = fake.release_host(&h).await.expect_err("occupied");
        assert!(err.is_conflict(), "{err}");
        fake.terminate_instance(&i).await.expect("terminates");
        settle_instance(&fake, &i).await;
        let err = fake.release_host(&h).await.expect_err("scrubbing");
        assert!(err.is_host_unavailable(), "{err}");
    }

    #[tokio::test]
    async fn a_host_of_another_provider_is_neither_released_nor_listed() {
        let fake = fake();
        let mut foreign = allocation(1, ZONE_A);
        foreign
            .tags
            .insert(TAG_PROVIDER.to_string(), "ns.other".to_string());
        let h = fake.allocate_host(&foreign).await.expect("host");
        for _ in 0..=DEFAULT_VISIBILITY_DELAY {
            let ours = fake
                .find_hosts_by_tag(TAG_PROVIDER, PROVIDER)
                .await
                .expect("describes");
            assert!(ours.is_empty());
        }
        let (_, i) = stopped(&fake, 2, ZONE_A).await;
        let err = fake.set_instance_host(&i, &h).await.expect_err("foreign");
        assert!(matches!(err, Error::Forbidden(_)), "{err}");
    }

    #[tokio::test]
    async fn host_calls_are_throttled_like_any_other() {
        let fake = fake();
        fake.throttle_next(1);
        let err = fake
            .find_hosts_by_tag(TAG_PROVIDER, PROVIDER)
            .await
            .expect_err("throttled");
        assert!(err.is_throttled());
    }
}
