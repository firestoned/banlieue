// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Tests for the Mac host decisions (ADR-0196 Decisions 2 to 5).

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Duration;

    use async_trait::async_trait;
    use banlieue_api::banlieue::Ec2Connection;
    use banlieue_aws::host::{Host, HostState, MAC2_M2_METAL};
    use banlieue_aws::tags::{TAG_OWNER_KIND, TAG_OWNER_NAMESPACE, TAG_OWNER_UID, TAG_PROVIDER};
    use banlieue_aws::{Ec2Api, FakeEc2};
    use jiff::Timestamp;

    use super::super::*;
    use crate::test_support::{self, HOME, PROVIDER, ZONE_A, ZONE_B};

    const UID: &str = "0b5e7f2a-1111-4222-8333-944455556666";
    const OTHER_UID: &str = "7d1c0e9b-aaaa-4bbb-8ccc-ddddeeeeffff";
    const MACHINE: &str = "4a3b2c1d-0000-4000-8000-000000000001";
    const DAY: Duration = Duration::from_secs(24 * 60 * 60);

    fn key() -> String {
        format!("{HOME}.{PROVIDER}")
    }

    fn mac_provider(max_hosts: Option<u32>) -> Provider {
        let mut provider = test_support::provider(Default::default());
        provider.metadata.uid = Some(UID.into());
        provider.spec.connection.ec2 = Some(Ec2Connection {
            max_hosts,
            ..test_support::ec2()
        });
        provider
    }

    fn our_tags() -> BTreeMap<String, String> {
        BTreeMap::from([
            (TAG_PROVIDER.to_string(), key()),
            (TAG_OWNER_KIND.to_string(), OWNER_KIND_PROVIDER.to_string()),
            (TAG_OWNER_UID.to_string(), UID.to_string()),
            (TAG_OWNER_NAMESPACE.to_string(), HOME.to_string()),
        ])
    }

    fn host(id: &str, zone: &str, state: HostState, age: Duration) -> Host {
        Host {
            host_id: id.into(),
            state,
            zone_name: zone.into(),
            instance_type: MAC2_M2_METAL.into(),
            instance_ids: Vec::new(),
            allocation_time: Some(now().checked_sub(age).expect("in range")),
            tags: our_tags(),
        }
    }

    fn now() -> Timestamp {
        Timestamp::from_second(1_800_000_000).expect("in range")
    }

    fn view(hosts: Vec<Host>, assigned: &[&str]) -> HostView {
        HostView::new(
            hosts,
            &key(),
            UID,
            assigned.iter().map(|s| (*s).to_string()).collect(),
            &HostLedger::default(),
            now(),
        )
    }

    // ---- ownership -------------------------------------------------------

    #[test]
    fn a_host_is_ours_only_when_provider_kind_and_uid_all_match() {
        let mine = host("h-0000000000000001", ZONE_A, HostState::Available, DAY);
        assert!(is_ours(&mine, &key(), UID));

        for (tag, value) in [
            (TAG_PROVIDER, "other-ns.ec2-cc"),
            (TAG_OWNER_KIND, "EC2Machine"),
            (TAG_OWNER_UID, OTHER_UID),
        ] {
            let mut theirs = mine.clone();
            theirs.tags.insert(tag.to_string(), value.to_string());
            assert!(!is_ours(&theirs, &key(), UID), "{tag}={value}");
            let mut untagged = mine.clone();
            untagged.tags.remove(tag);
            assert!(!is_ours(&untagged, &key(), UID), "no {tag}");
        }
    }

    #[test]
    fn foreign_and_released_hosts_are_left_out_of_the_view() {
        let mut foreign = host("h-0000000000000002", ZONE_A, HostState::Available, DAY);
        foreign.tags.insert(TAG_OWNER_UID.into(), OTHER_UID.into());
        let released = host("h-0000000000000003", ZONE_A, HostState::Released, DAY);
        let mine = host("h-0000000000000001", ZONE_A, HostState::Pending, DAY);
        let v = view(vec![foreign, released, mine], &[]);
        assert_eq!(v.hosts.len(), 1);
        assert_eq!(v.held(), 1);
    }

    #[test]
    fn host_tags_name_the_provider_as_owner_and_carry_its_extra_tags() {
        let mut provider = mac_provider(Some(1));
        provider.spec.connection.ec2 = Some(Ec2Connection {
            max_hosts: Some(1),
            ..test_support::governed_ec2()
        });
        let tags = host_tags(&provider).expect("tags");
        assert_eq!(tags[TAG_PROVIDER], key());
        assert_eq!(tags[TAG_OWNER_KIND], "Provider");
        assert_eq!(tags[TAG_OWNER_UID], UID);
        assert_eq!(tags[TAG_OWNER_NAMESPACE], HOME);
        assert_eq!(tags[test_support::EXTRA_TAG.0], test_support::EXTRA_TAG.1);
        assert!(!tags.contains_key("Name"), "the IAM policy allows no Name");
    }

    #[test]
    fn host_tags_need_a_uid() {
        let mut provider = mac_provider(Some(1));
        provider.metadata.uid = None;
        assert!(matches!(host_tags(&provider), Err(Error::Missing(_))));
    }

    // ---- free, plan, counts ----------------------------------------------

    #[test]
    fn a_host_is_free_only_when_available_empty_and_unassigned() {
        let mut occupied = host("h-0000000000000001", ZONE_A, HostState::Available, DAY);
        occupied.instance_ids = vec!["i-0123456789abcdef0".into()];
        let assigned = host("h-0000000000000002", ZONE_A, HostState::Available, DAY);
        let scrubbing = host("h-0000000000000003", ZONE_A, HostState::Pending, DAY);
        let free = host("h-0000000000000004", ZONE_A, HostState::Available, DAY);
        let elsewhere = host("h-0000000000000005", ZONE_B, HostState::Available, DAY);
        let v = view(
            vec![occupied, assigned, scrubbing, free, elsewhere],
            &["h-0000000000000002"],
        );
        let ids: Vec<&str> = v
            .free_in(ZONE_A)
            .iter()
            .map(|h| h.host_id.as_str())
            .collect();
        assert_eq!(ids, ["h-0000000000000004"]);
        assert_eq!(
            v.counts(),
            HostCounts {
                in_use: 2,
                empty: 2,
                scrubbing: 1,
                other: 0,
                unseen: 0
            }
        );
    }

    /// The older empty host is left to reach its 24 hours and be released.
    #[test]
    fn the_youngest_free_host_is_used_first() {
        let old = host("h-0000000000000001", ZONE_A, HostState::Available, DAY * 3);
        let young = host("h-0000000000000002", ZONE_A, HostState::Available, DAY / 4);
        let v = view(vec![old, young], &[]);
        assert_eq!(
            plan(&v, ZONE_A, MAC2_M2_METAL, 2),
            Placement::Assign("h-0000000000000002".into())
        );
    }

    #[test]
    fn plan_allocates_under_the_limit_and_waits_at_it() {
        let busy = |id: &str, zone: &str| {
            let mut h = host(id, zone, HostState::Available, DAY);
            h.instance_ids = vec!["i-0123456789abcdef0".into()];
            h
        };
        let none = view(Vec::new(), &[]);
        assert_eq!(plan(&none, ZONE_A, MAC2_M2_METAL, 1), Placement::Allocate);
        assert_eq!(plan(&none, ZONE_A, MAC2_M2_METAL, 0), Placement::AwaitHost);

        let full = view(vec![busy("h-0000000000000001", ZONE_A)], &[]);
        assert_eq!(plan(&full, ZONE_A, MAC2_M2_METAL, 1), Placement::AwaitHost);
        assert_eq!(plan(&full, ZONE_A, MAC2_M2_METAL, 2), Placement::Allocate);

        // A scrubbing host never delays a machine while there is room.
        let scrub = view(
            vec![host("h-0000000000000002", ZONE_A, HostState::Pending, DAY)],
            &[],
        );
        assert_eq!(plan(&scrub, ZONE_A, MAC2_M2_METAL, 2), Placement::Allocate);
        assert_eq!(
            plan(&scrub, ZONE_A, MAC2_M2_METAL, 1),
            Placement::AwaitScrub
        );
        // Scrubbing in another zone does not help this one.
        assert_eq!(plan(&scrub, ZONE_B, MAC2_M2_METAL, 1), Placement::AwaitHost);
    }

    /// EC2 refuses it every time (`UnsupportedInstanceTypeOnHost`), so it is
    /// neither taken nor waited for.
    #[test]
    fn a_host_of_another_mac_type_is_never_planned() {
        const OTHER_TYPE: &str = "mac2.metal";
        let of = |type_: &str, state: HostState| {
            let mut h = host("h-0000000000000001", ZONE_A, state, DAY);
            h.instance_type = type_.into();
            view(vec![h], &[])
        };
        let free = of(OTHER_TYPE, HostState::Available);
        assert_eq!(plan(&free, ZONE_A, MAC2_M2_METAL, 2), Placement::Allocate);
        assert_eq!(plan(&free, ZONE_A, MAC2_M2_METAL, 1), Placement::AwaitHost);
        let scrub = of(OTHER_TYPE, HostState::Pending);
        assert_eq!(plan(&scrub, ZONE_A, MAC2_M2_METAL, 1), Placement::AwaitHost);
        // EC2 left the type out: not ruled out, or a second host is bought.
        let untyped = of("", HostState::Available);
        assert_eq!(
            plan(&untyped, ZONE_A, MAC2_M2_METAL, 2),
            Placement::Assign("h-0000000000000001".into())
        );
    }

    #[test]
    fn an_unseen_allocation_counts_against_max_hosts() {
        let ledger = HostLedger {
            unseen: BTreeMap::from([("h-0000000000000009".to_string(), ZONE_A.to_string())]),
            ..HostLedger::default()
        };
        let v = HostView::new(Vec::new(), &key(), UID, BTreeSet::new(), &ledger, now());
        assert_eq!(v.held(), 1);
        assert_eq!(plan(&v, ZONE_A, MAC2_M2_METAL, 1), Placement::AwaitHost);
        assert_eq!(v.counts().unseen, 1);
    }

    /// Once EC2 lists the host, in any state, it is no longer unseen: a host
    /// released before it was ever described is not counted forever.
    #[test]
    fn an_allocation_listed_in_any_state_is_no_longer_unseen() {
        let ledger = HostLedger {
            unseen: BTreeMap::from([("h-0000000000000001".to_string(), ZONE_A.to_string())]),
            ..HostLedger::default()
        };
        let released = host("h-0000000000000001", ZONE_A, HostState::Released, DAY);
        let v = HostView::new(vec![released], &key(), UID, BTreeSet::new(), &ledger, now());
        assert_eq!(v.held(), 0);
    }

    #[test]
    fn a_live_promise_counts_as_assigned_and_an_expired_one_does_not() {
        let free = host("h-0000000000000001", ZONE_A, HostState::Available, DAY * 2);
        let mut ledger = HostLedger::default();
        ledger.promise("h-0000000000000001", now());
        let promised = HostView::new(
            vec![free.clone()],
            &key(),
            UID,
            BTreeSet::new(),
            &ledger,
            now(),
        );
        assert!(promised.free_in(ZONE_A).is_empty());
        assert!(promised.releasable(now()).0.is_empty());

        let later = now().checked_add(PROMISE_TTL).expect("in range");
        let expired = HostView::new(vec![free], &key(), UID, BTreeSet::new(), &ledger, later);
        assert_eq!(expired.free_in(ZONE_A).len(), 1);
    }

    #[test]
    fn settle_drops_promises_the_machines_now_show_and_expired_ones() {
        let mut ledger = HostLedger::default();
        ledger.promise("h-0000000000000001", now());
        ledger.promise("h-0000000000000002", now());
        ledger.promise(
            "h-0000000000000003",
            now().checked_sub(PROMISE_TTL).expect("in range"),
        );
        let shown = BTreeSet::from(["h-0000000000000001".to_string()]);
        let v = view(Vec::new(), &[]);
        ledger.settle(&v, &shown, now());
        assert_eq!(
            ledger.promised.keys().collect::<Vec<_>>(),
            ["h-0000000000000002"]
        );
    }

    // ---- release ---------------------------------------------------------

    #[test]
    fn only_free_hosts_past_24_hours_and_the_margin_are_releasable() {
        let due = host(
            "h-0000000000000001",
            ZONE_A,
            HostState::Available,
            DAY + RELEASE_MARGIN,
        );
        let young = host("h-0000000000000002", ZONE_A, HostState::Available, DAY / 2);
        let mut occupied = host("h-0000000000000003", ZONE_A, HostState::Available, DAY * 5);
        occupied.instance_ids = vec!["i-0123456789abcdef0".into()];
        let assigned = host("h-0000000000000004", ZONE_A, HostState::Available, DAY * 5);
        let scrubbing = host("h-0000000000000005", ZONE_A, HostState::Pending, DAY * 5);
        let just_short = host("h-0000000000000006", ZONE_A, HostState::Available, DAY);
        let v = view(
            vec![due, young, occupied, assigned, scrubbing, just_short],
            &["h-0000000000000004"],
        );
        let (released, next) = v.releasable(now());
        assert_eq!(released, ["h-0000000000000001"]);
        // The next is the one exactly 24 hours old, due after the margin.
        assert_eq!(
            next,
            Some(now().checked_add(RELEASE_MARGIN).expect("in range"))
        );
    }

    #[test]
    fn a_host_without_an_allocation_time_is_never_released_but_named() {
        let mut undated = host("h-0000000000000001", ZONE_A, HostState::Available, DAY * 9);
        undated.allocation_time = None;
        let v = view(vec![undated], &[]);
        assert_eq!(v.releasable(now()), (Vec::new(), None));
        assert_eq!(v.undated_free(), ["h-0000000000000001"]);
    }

    // ---- capacity --------------------------------------------------------

    #[test]
    fn capacity_is_free_hosts_per_zone_and_shared_room() {
        let free_a = host("h-0000000000000001", ZONE_A, HostState::Available, DAY);
        let scrub_b = host("h-0000000000000002", ZONE_B, HostState::Pending, DAY);
        let v = view(vec![free_a, scrub_b], &[]);
        assert_eq!(
            v.capacity(ZONE_A, 3, None),
            MacHostCapacity {
                free: 1,
                allocatable: 1
            }
        );
        assert_eq!(
            v.capacity(ZONE_B, 3, None),
            MacHostCapacity {
                free: 0,
                allocatable: 1
            }
        );
        // The quota binds when it is the smaller room.
        assert_eq!(v.capacity(ZONE_A, 5, Some(2)).allocatable, 0);
        // Lowered below what is held: no room, never negative.
        assert_eq!(v.capacity(ZONE_A, 1, None).allocatable, 0);
    }

    // ---- acquire against the fake -----------------------------------------

    struct Finalizer {
        calls: AtomicU32,
        allow: bool,
    }

    impl Finalizer {
        fn allowing() -> Self {
            Self {
                calls: AtomicU32::new(0),
                allow: true,
            }
        }
    }

    #[async_trait]
    impl HostsFinalizer for Finalizer {
        async fn ensure(&self) -> Result<bool> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.allow)
        }
    }

    fn request(attempt: u32) -> HostRequest {
        HostRequest {
            machine_uid: MACHINE.into(),
            zone: ZONE_A.into(),
            instance_type: MAC2_M2_METAL.into(),
            attempt,
        }
    }

    async fn acquire_now(
        locks: &HostLocks,
        fake: &FakeEc2,
        provider: &Provider,
        finalizer: &Finalizer,
        assigned: &[&str],
        attempt: u32,
    ) -> HostOutcome {
        acquire(
            locks,
            fake,
            provider,
            finalizer,
            assigned.iter().map(|s| (*s).to_string()).collect(),
            &request(attempt),
            Timestamp::now(),
        )
        .await
        .expect("acquires")
    }

    #[tokio::test]
    async fn no_max_hosts_allocates_nothing_and_reads_nothing() {
        let fake = FakeEc2::ca_central_1_with_macs();
        let finalizer = Finalizer::allowing();
        for max in [None, Some(0)] {
            let outcome = acquire_now(
                &HostLocks::default(),
                &fake,
                &mac_provider(max),
                &finalizer,
                &[],
                0,
            )
            .await;
            assert_eq!(outcome, HostOutcome::Disabled);
        }
        assert_eq!(fake.host_count(), 0);
        assert_eq!(finalizer.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_deleting_provider_gets_no_new_host() {
        let fake = FakeEc2::ca_central_1_with_macs();
        let mut provider = mac_provider(Some(2));
        provider.metadata.deletion_timestamp = Some(
            k8s_openapi::apimachinery::pkg::apis::meta::v1::Time(Timestamp::now()),
        );
        let outcome = acquire_now(
            &HostLocks::default(),
            &fake,
            &provider,
            &Finalizer::allowing(),
            &[],
            0,
        )
        .await;
        assert_eq!(outcome, HostOutcome::ProviderDeleting);
        assert_eq!(fake.host_count(), 0);
    }

    /// The finalizer goes on first; a `Provider` found deleting on that fresh
    /// read gets nothing.
    #[tokio::test]
    async fn no_host_is_allocated_unless_the_finalizer_is_in_place() {
        let fake = FakeEc2::ca_central_1_with_macs();
        let refusing = Finalizer {
            calls: AtomicU32::new(0),
            allow: false,
        };
        let outcome = acquire_now(
            &HostLocks::default(),
            &fake,
            &mac_provider(Some(2)),
            &refusing,
            &[],
            0,
        )
        .await;
        assert_eq!(outcome, HostOutcome::ProviderDeleting);
        assert_eq!(refusing.calls.load(Ordering::SeqCst), 1);
        assert_eq!(fake.host_count(), 0);
    }

    #[tokio::test]
    async fn the_first_machine_allocates_and_the_host_is_tagged_as_the_providers() {
        let fake = FakeEc2::ca_central_1_with_macs();
        fake.set_visibility_delay(0);
        let provider = mac_provider(Some(1));
        let finalizer = Finalizer::allowing();
        let outcome =
            acquire_now(&HostLocks::default(), &fake, &provider, &finalizer, &[], 0).await;
        let HostOutcome::Allocated(host_id) = outcome else {
            panic!("expected an allocation, got {outcome:?}");
        };
        assert_eq!(finalizer.calls.load(Ordering::SeqCst), 1);
        assert_eq!(fake.host_count(), 1);
        let hosts = fake
            .find_hosts_by_tag(TAG_PROVIDER, &key())
            .await
            .expect("lists");
        let listed = hosts.iter().find(|h| h.host_id == host_id).expect("listed");
        assert!(is_ours(listed, &key(), UID));
        assert_eq!(listed.zone_name, ZONE_A);
    }

    /// A second machine right after the first, before EC2 lists the new host
    /// and before the first machine's status shows it, must neither take the
    /// same host nor allocate past `maxHosts`.
    #[tokio::test]
    async fn back_to_back_acquires_neither_share_a_host_nor_overshoot() {
        let fake = FakeEc2::ca_central_1_with_macs();
        fake.set_visibility_delay(5);
        let provider = mac_provider(Some(1));
        let locks = HostLocks::default();
        let finalizer = Finalizer::allowing();
        let first = acquire_now(&locks, &fake, &provider, &finalizer, &[], 0).await;
        assert!(matches!(first, HostOutcome::Allocated(_)));
        let second = HostRequest {
            machine_uid: "4a3b2c1d-0000-4000-8000-000000000002".into(),
            ..request(0)
        };
        let outcome = acquire(
            &locks,
            &fake,
            &provider,
            &finalizer,
            BTreeSet::new(),
            &second,
            Timestamp::now(),
        )
        .await
        .expect("acquires");
        assert!(
            matches!(outcome, HostOutcome::AwaitingHost(counts) if counts.held() == 1),
            "{outcome:?}"
        );
        assert_eq!(fake.host_count(), 1);
    }

    #[tokio::test]
    async fn a_free_host_is_reused_before_another_is_allocated() {
        let fake = FakeEc2::ca_central_1_with_macs();
        fake.set_visibility_delay(0);
        let provider = mac_provider(Some(2));
        let finalizer = Finalizer::allowing();
        let HostOutcome::Allocated(first) =
            acquire_now(&HostLocks::default(), &fake, &provider, &finalizer, &[], 0).await
        else {
            panic!("expected an allocation");
        };
        // A new process (fresh ledger, nothing promised): the host is empty
        // and no machine names it, so the next machine gets it.
        let again = acquire_now(&HostLocks::default(), &fake, &provider, &finalizer, &[], 0).await;
        assert_eq!(again, HostOutcome::Assigned(first));
        assert_eq!(fake.host_count(), 1);
    }

    /// A retry after a lost answer repeats the attempt, so EC2 returns the
    /// same host rather than billing a second.
    #[tokio::test]
    async fn a_retried_attempt_gets_the_same_host() {
        let fake = FakeEc2::ca_central_1_with_macs();
        fake.set_visibility_delay(0);
        let provider = mac_provider(Some(2));
        let tags = host_tags(&provider).expect("tags");
        let call = banlieue_aws::host::AllocateHostRequest {
            instance_type: MAC2_M2_METAL.into(),
            zone_name: ZONE_A.into(),
            client_token: banlieue_aws::host::allocation_token_for(MACHINE, ZONE_A, 3),
            tags,
        };
        let lost = fake.allocate_host(&call).await.expect("allocates");
        // The answer was lost: the machine names no host and the ledger is
        // empty, but the attempt is the same.
        let outcome = acquire_now(
            &HostLocks::default(),
            &fake,
            &provider,
            &Finalizer::allowing(),
            &[&lost],
            3,
        )
        .await;
        assert_eq!(outcome, HostOutcome::Allocated(lost));
        assert_eq!(fake.host_count(), 1);
    }

    #[tokio::test]
    async fn no_macs_in_the_zone_is_an_error_the_machine_can_re_place_on() {
        let fake = FakeEc2::ca_central_1_with_macs();
        fake.set_offered(ZONE_A, MAC2_M2_METAL, false);
        let err = acquire(
            &HostLocks::default(),
            &fake,
            &mac_provider(Some(1)),
            &Finalizer::allowing(),
            BTreeSet::new(),
            &request(0),
            Timestamp::now(),
        )
        .await
        .expect_err("no Macs in the zone");
        assert!(
            matches!(
                err,
                Error::Aws(
                    banlieue_aws::Error::InsufficientCapacity(_)
                        | banlieue_aws::Error::NotOffered(_)
                )
            ),
            "{err:?}"
        );
        assert_eq!(fake.host_count(), 0);
    }

    // ---- release against the fake -----------------------------------------

    #[tokio::test]
    async fn release_due_releases_an_old_empty_host_and_keeps_a_young_one() {
        let fake = FakeEc2::ca_central_1_with_macs();
        fake.set_visibility_delay(0);
        let provider = mac_provider(Some(2));
        let locks = HostLocks::default();
        let finalizer = Finalizer::allowing();
        let HostOutcome::Allocated(old) =
            acquire_now(&locks, &fake, &provider, &finalizer, &[], 0).await
        else {
            panic!("expected an allocation");
        };
        let mut other = request(0);
        other.machine_uid = "4a3b2c1d-0000-4000-8000-000000000002".into();
        let HostOutcome::Allocated(young) = acquire(
            &locks,
            &fake,
            &provider,
            &finalizer,
            BTreeSet::from([old.clone()]),
            &other,
            Timestamp::now(),
        )
        .await
        .expect("acquires") else {
            panic!("expected a second allocation");
        };
        fake.age_host(&old, DAY + RELEASE_MARGIN * 2);

        // Later, both machines gone and the promises expired.
        let later = Timestamp::now().checked_add(PROMISE_TTL).expect("in range");
        let lock = locks.for_provider(&key());
        let mut ledger = lock.lock().await;
        let view = read_view(&fake, &provider, BTreeSet::new(), &mut ledger, later)
            .await
            .expect("reads");
        let report = release_due(&fake, &view, later).await;
        assert_eq!(report.released, [old]);
        assert!(report.failed.is_empty());
        assert!(report.next.is_some(), "the young host is due later");
        assert_eq!(fake.host_count(), 1);
        let left = fake
            .find_hosts_by_tag(TAG_PROVIDER, &key())
            .await
            .expect("lists");
        assert!(
            left.iter()
                .any(|h| h.host_id == young && !h.state.is_released())
        );
    }

    #[tokio::test]
    async fn a_host_a_machine_names_is_never_released() {
        let fake = FakeEc2::ca_central_1_with_macs();
        fake.set_visibility_delay(0);
        let provider = mac_provider(Some(1));
        let locks = HostLocks::default();
        let HostOutcome::Allocated(host_id) =
            acquire_now(&locks, &fake, &provider, &Finalizer::allowing(), &[], 0).await
        else {
            panic!("expected an allocation");
        };
        fake.age_host(&host_id, DAY * 2);
        let later = Timestamp::now().checked_add(PROMISE_TTL).expect("in range");
        let lock = locks.for_provider(&key());
        let mut ledger = lock.lock().await;
        let view = read_view(
            &fake,
            &provider,
            BTreeSet::from([host_id.clone()]),
            &mut ledger,
            later,
        )
        .await
        .expect("reads");
        let report = release_due(&fake, &view, later).await;
        assert!(report.released.is_empty());
        assert_eq!(fake.host_count(), 1);
    }

    #[tokio::test]
    async fn a_refused_release_is_reported_and_does_not_fail_the_pass() {
        let fake = FakeEc2::ca_central_1_with_macs();
        fake.set_visibility_delay(0);
        let provider = mac_provider(Some(1));
        let locks = HostLocks::default();
        let HostOutcome::Allocated(host_id) =
            acquire_now(&locks, &fake, &provider, &Finalizer::allowing(), &[], 0).await
        else {
            panic!("expected an allocation");
        };
        // The fake still knows it is under 24 hours; our clock says it is
        // past, as a clock running ahead of AWS's would.
        let ahead = Timestamp::now()
            .checked_add(DAY + RELEASE_MARGIN * 2)
            .expect("in range");
        let lock = locks.for_provider(&key());
        let mut ledger = lock.lock().await;
        let view = read_view(&fake, &provider, BTreeSet::new(), &mut ledger, ahead)
            .await
            .expect("reads");
        let report = release_due(&fake, &view, ahead).await;
        assert!(report.released.is_empty());
        assert_eq!(report.failed.len(), 1);
        assert_eq!(report.failed[0].0, host_id);
        assert_eq!(fake.host_count(), 1);
    }

    #[tokio::test]
    async fn read_view_needs_the_provider_uid() {
        let fake = FakeEc2::ca_central_1_with_macs();
        let mut provider = mac_provider(Some(1));
        provider.metadata.uid = None;
        let err = read_view(
            &fake,
            &provider,
            BTreeSet::new(),
            &mut HostLedger::default(),
            now(),
        )
        .await
        .expect_err("no uid");
        assert!(matches!(err, Error::Missing(_)));
    }
}
