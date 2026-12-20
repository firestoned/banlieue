// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `pool.rs`.
//!
//! `reconcile` needs an API server; what is covered here is the pure
//! helpers it delegates to — above all the readiness-signal guard, which is
//! what makes ADR-0046's "readiness is required" decision safe rather than
//! merely strict.

#[cfg(test)]
mod tests {
    use super::super::*;
    use banlieue_api::banlieue::PoolReadiness;
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::{Condition, Time};

    fn cond(type_: &str, status: &str) -> Condition {
        Condition {
            type_: type_.to_string(),
            status: status.to_string(),
            reason: "Test".to_string(),
            message: String::new(),
            last_transition_time: Time(k8s_openapi::jiff::Timestamp::now()),
            observed_generation: None,
        }
    }

    // ------------------------------------------------------------------
    // The readiness signal a pool watches for (ADR-0046 Decision 3)
    // ------------------------------------------------------------------

    #[test]
    fn readiness_maps_to_its_condition_type() {
        assert_eq!(
            readiness_condition_type(PoolReadiness::InfrastructureReady),
            "InfrastructureReady"
        );
        assert_eq!(
            readiness_condition_type(PoolReadiness::GuestReady),
            "GuestReady"
        );
    }

    /// The case this guard exists for: a pool set to `GuestReady` before
    /// ADR-0043 exists. No member ever publishes the condition, so the pool
    /// sits at zero forever. Without this it reports nothing at all — which
    /// is indistinguishable from a slow install.
    #[test]
    fn a_signal_no_member_publishes_is_absent() {
        let members = vec![
            vec![cond("Ready", "True"), cond("InfrastructureReady", "True")],
            vec![cond("Ready", "True")],
        ];
        assert!(readiness_signal_absent("GuestReady", &members));
    }

    /// Present but `False` is *not* absent: that is a member still coming
    /// up, which is the normal state of a filling pool and must not be
    /// reported as a misconfiguration.
    #[test]
    fn a_signal_present_but_false_is_not_absent() {
        let members = vec![vec![cond("InfrastructureReady", "False")]];
        assert!(!readiness_signal_absent("InfrastructureReady", &members));
    }

    #[test]
    fn a_signal_some_member_publishes_is_not_absent() {
        let members = vec![
            vec![cond("Ready", "True")],
            vec![cond("InfrastructureReady", "True")],
        ];
        assert!(!readiness_signal_absent("InfrastructureReady", &members));
    }

    /// An empty pool has published nothing yet. Reporting
    /// `ReadinessSignalAbsent` for a pool that simply has no members would
    /// fire on every pool's first reconcile, which would teach operators to
    /// ignore the condition.
    #[test]
    fn an_empty_pool_does_not_report_an_absent_signal() {
        assert!(!readiness_signal_absent("GuestReady", &[]));
    }

    // ------------------------------------------------------------------
    // Which reason `Warm` carries
    // ------------------------------------------------------------------

    /// Found by the live e2e: the diagnosis was landing only on `Capacity`
    /// while `Warm=False` still read `Filling` — a reason that means "making
    /// progress" on a pool that will never warm. `Warm` is what an operator
    /// reads to decide whether a pool is usable, so the cause belongs there.
    #[test]
    fn an_absent_readiness_signal_is_the_warm_reason() {
        assert_eq!(
            warm_reason(false, Some(pool_condition_reasons::READINESS_SIGNAL_ABSENT)),
            pool_condition_reasons::READINESS_SIGNAL_ABSENT
        );
    }

    /// A pool that is merely still filling keeps `Filling` — including when
    /// it is also out of capacity, which is a bound on growth rather than a
    /// reason the existing members are not warm.
    #[test]
    fn an_ordinary_not_yet_warm_pool_reports_filling() {
        assert_eq!(warm_reason(false, None), pool_condition_reasons::FILLING);
        assert_eq!(
            warm_reason(false, Some(pool_condition_reasons::MAX_REPLICAS_REACHED)),
            pool_condition_reasons::FILLING
        );
        assert_eq!(
            warm_reason(false, Some(pool_condition_reasons::ADDRESS_RANGE_EXHAUSTED)),
            pool_condition_reasons::FILLING
        );
    }

    #[test]
    fn a_warm_pool_reports_warm_whatever_else_is_blocked() {
        assert_eq!(warm_reason(true, None), pool_condition_reasons::WARM);
        assert_eq!(
            warm_reason(true, Some(pool_condition_reasons::READINESS_SIGNAL_ABSENT)),
            pool_condition_reasons::WARM
        );
    }

    // ------------------------------------------------------------------
    // addressing.pool entry parsing (ADR-0056)
    // ------------------------------------------------------------------

    #[test]
    fn an_entry_parses_to_its_inclusive_range() {
        let cases = [
            (
                "a single address is a range of one",
                "192.0.2.40",
                [192, 0, 2, 40],
                [192, 0, 2, 40],
            ),
            (
                "a low-high range parses both ends",
                "192.0.2.10-192.0.2.29",
                [192, 0, 2, 10],
                [192, 0, 2, 29],
            ),
            (
                "a CIDR expands to its full block, network and broadcast included",
                "192.0.2.4/30",
                [192, 0, 2, 4],
                [192, 0, 2, 7],
            ),
            (
                "a /32 CIDR is a single address",
                "192.0.2.9/32",
                [192, 0, 2, 9],
                [192, 0, 2, 9],
            ),
            (
                "a /0 CIDR covers every address",
                "0.0.0.0/0",
                [0, 0, 0, 0],
                [255, 255, 255, 255],
            ),
        ];
        for (case, entry, start, end) in cases {
            let r = parse_address_pool_entry(entry).unwrap_or_else(|e| panic!("{case}: {e}"));
            assert_eq!(r.start, Ipv4Addr::from(start), "{case}: start");
            assert_eq!(r.end, Ipv4Addr::from(end), "{case}: end");
        }
    }

    #[test]
    fn a_malformed_entry_names_itself_in_the_error() {
        let err = parse_address_pool_entry("not-an-ip").unwrap_err();
        assert!(err.contains("not-an-ip"), "{err}");
    }

    #[test]
    fn a_prefix_length_over_32_is_rejected() {
        let err = parse_address_pool_entry("192.0.2.0/33").unwrap_err();
        assert!(err.contains('3'), "{err}");
    }

    #[test]
    fn pool_inputs_rejects_a_pool_naming_the_bad_entry() {
        let mut json = serde_json::json!({
            "warmReplicas": 1,
            "maxReplicas": 2,
            "readiness": "InfrastructureReady",
            "template": {
                "spec": {
                    "classRef": { "name": "sandbox" },
                    "imageRef": { "name": "kairos" }
                }
            },
            "addressing": {
                "interface": "eth0",
                "pool": ["192.0.2.10-192.0.2.29", "garbage"],
                "prefix": 24
            }
        });
        let spec: banlieue_api::banlieue::VirtualMachinePoolSpec =
            serde_json::from_value(json.take()).unwrap();
        let pool = VirtualMachinePool::new("test", spec);
        let err = pool_inputs(&pool, "rev").unwrap_err();
        assert!(err.contains("garbage"), "{err}");
    }

    /// Multiple valid entries all resolve, each independently, in list order
    /// — the reconciler-side half of ADR-0056's ordering guarantee.
    #[test]
    fn pool_inputs_resolves_every_valid_entry_in_order() {
        let mut json = serde_json::json!({
            "warmReplicas": 1,
            "maxReplicas": 2,
            "readiness": "InfrastructureReady",
            "template": {
                "spec": {
                    "classRef": { "name": "sandbox" },
                    "imageRef": { "name": "kairos" }
                }
            },
            "addressing": {
                "interface": "eth0",
                "pool": ["192.0.2.40", "192.0.2.10-192.0.2.11"],
                "prefix": 24
            }
        });
        let spec: banlieue_api::banlieue::VirtualMachinePoolSpec =
            serde_json::from_value(json.take()).unwrap();
        let pool = VirtualMachinePool::new("test", spec);
        let inputs = pool_inputs(&pool, "rev").unwrap();
        assert_eq!(
            inputs.address_ranges,
            vec![
                AddressRange {
                    start: Ipv4Addr::new(192, 0, 2, 40),
                    end: Ipv4Addr::new(192, 0, 2, 40),
                },
                AddressRange {
                    start: Ipv4Addr::new(192, 0, 2, 10),
                    end: Ipv4Addr::new(192, 0, 2, 11),
                },
            ]
        );
    }
    // ------------------------------------------------------------------
    // pool_for_member: which pool hears about a member event
    // ------------------------------------------------------------------

    fn member_vm(labels: &[(&str, &str)]) -> VirtualMachine {
        let mut vm = VirtualMachine::new(
            "m1",
            serde_json::from_value(serde_json::json!({
                "classRef": {"name": "c"},
                "imageRef": {"name": "i"},
            }))
            .unwrap(),
        );
        vm.metadata.namespace = Some("ns1".into());
        vm.metadata.labels = Some(
            labels
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect(),
        );
        vm
    }

    #[test]
    fn a_member_event_reaches_its_pool_by_label() {
        let vm = member_vm(&[(LABEL_POOL, "p1")]);
        let r = pool_for_member(&vm).expect("a pool");
        assert_eq!(r.name, "p1");
        assert_eq!(r.namespace.as_deref(), Some("ns1"));
    }

    /// Binding re-parents the member from the pool to the claim, so an
    /// owner-based watch stops telling the pool about it. The pool then
    /// learned it was a member short only on its periodic requeue: 295 s in
    /// the roadmap 17 phase G run (2026-09-28). The label stays on a
    /// claimed member, so mapping by label reaches the pool at once.
    #[test]
    fn a_claimed_member_still_reaches_its_pool() {
        let vm = member_vm(&[(LABEL_POOL, "p1"), (LABEL_CLAIM, "c1")]);
        assert_eq!(pool_for_member(&vm).map(|r| r.name), Some("p1".into()));
    }

    #[test]
    fn a_vm_outside_any_pool_reaches_none() {
        assert!(pool_for_member(&member_vm(&[])).is_none());
    }

    // ------------------------------------------------------------------
    // Members with a lifetime, and suspended members (ADR-0169 Decision 8)
    // ------------------------------------------------------------------

    fn at(secs: i64) -> Time {
        Time(k8s_openapi::jiff::Timestamp::from_second(secs).unwrap())
    }

    fn cond_at(type_: &str, status: &str, reason: &str, secs: i64) -> Condition {
        Condition {
            type_: type_.to_string(),
            status: status.to_string(),
            reason: reason.to_string(),
            message: String::new(),
            last_transition_time: at(secs),
            observed_generation: None,
        }
    }

    const NOW: i64 = 1_800_000_000;

    /// A member created at `NOW - 1000`, with the given conditions.
    fn mortal_vm(labels: &[(&str, &str)], conditions: Vec<Condition>) -> VirtualMachine {
        let mut vm = member_vm(labels);
        vm.metadata.creation_timestamp = Some(at(NOW - 1000));
        vm.status = Some(banlieue_api::banlieue::VirtualMachineStatus {
            conditions,
            ..Default::default()
        });
        vm
    }

    /// What the status mirror writes for a machine that ended `reason`:
    /// `InfrastructureReady`, `GuestReady` and `Ready` all `False` with it.
    fn ended(reason: &str) -> Vec<Condition> {
        ["InfrastructureReady", "GuestReady", "Ready"]
            .iter()
            .map(|t| cond_at(t, "False", reason, NOW - 10))
            .collect()
    }

    fn now() -> k8s_openapi::jiff::Timestamp {
        k8s_openapi::jiff::Timestamp::from_second(NOW).unwrap()
    }

    #[test]
    fn an_unclaimed_member_that_ended_expired_is_expired() {
        let vm = mortal_vm(&[(LABEL_POOL, "p1")], ended("Expired"));
        let v = member_view(&vm, PoolReadiness::GuestReady, now());
        assert_eq!(v.phase, MemberPhase::Expired);
    }

    /// Any other end is a failure, and stays on the failure path it always
    /// had: not Ready, so reaped by the provisioning timeout.
    #[test]
    fn a_member_that_ended_failed_keeps_the_failure_path() {
        for reason in ["Failed", "RunHookFailed"] {
            let vm = mortal_vm(&[(LABEL_POOL, "p1")], ended(reason));
            let v = member_view(&vm, PoolReadiness::GuestReady, now());
            assert_eq!(v.phase, MemberPhase::Provisioning, "{reason}");
        }
    }

    /// A claimed member is the claim's whatever its machine says; the pool
    /// never deletes it (pool_plan invariant 1).
    #[test]
    fn a_claimed_member_that_expired_stays_claimed() {
        let vm = mortal_vm(&[(LABEL_POOL, "p1"), (LABEL_CLAIM, "c1")], ended("Expired"));
        let v = member_view(&vm, PoolReadiness::GuestReady, now());
        assert_eq!(v.phase, MemberPhase::Claimed);
    }

    // --- A stopped enclave (ADR-0197 Decision 3) -------------------------

    fn enclave(status: &str, reason: &str) -> Condition {
        cond_at("EnclaveRunning", status, reason, NOW - 10)
    }

    fn guest_ready() -> Condition {
        cond_at("GuestReady", "True", "GuestReported", NOW - 600)
    }

    /// An unclaimed member whose enclave the guest reported stopped is
    /// failed, warm or not: it is never handed out without its enclave.
    #[test]
    fn an_unclaimed_member_whose_enclave_stopped_is_enclave_stopped() {
        for conditions in [
            vec![guest_ready(), enclave("False", "EnclaveStopped")],
            vec![enclave("False", "EnclaveStopped")],
        ] {
            let vm = mortal_vm(&[(LABEL_POOL, "p1")], conditions);
            let v = member_view(&vm, PoolReadiness::GuestReady, now());
            assert_eq!(v.phase, MemberPhase::EnclaveStopped);
        }
    }

    /// A claimed member is the claim's: reported, never deleted.
    #[test]
    fn a_claimed_member_whose_enclave_stopped_stays_claimed() {
        let vm = mortal_vm(
            &[(LABEL_POOL, "p1"), (LABEL_CLAIM, "c1")],
            vec![guest_ready(), enclave("False", "EnclaveStopped")],
        );
        let v = member_view(&vm, PoolReadiness::GuestReady, now());
        assert_eq!(v.phase, MemberPhase::Claimed);
    }

    /// A running enclave, or none reported, changes nothing.
    #[test]
    fn a_running_or_unreported_enclave_leaves_the_member_ready() {
        for conditions in [
            vec![guest_ready(), enclave("True", "EnclaveRunning")],
            vec![guest_ready()],
        ] {
            let vm = mortal_vm(&[(LABEL_POOL, "p1")], conditions);
            let v = member_view(&vm, PoolReadiness::GuestReady, now());
            assert_eq!(v.phase, MemberPhase::Ready);
        }
    }

    #[test]
    fn remaining_life_is_expires_at_less_now() {
        let mut vm = mortal_vm(
            &[(LABEL_POOL, "p1")],
            vec![cond_at("GuestReady", "True", "RunHookSucceeded", NOW - 60)],
        );
        let st = vm.status.as_mut().unwrap();
        st.expires_at = Some(at(NOW + 7200));
        let v = member_view(&vm, PoolReadiness::GuestReady, now());
        assert_eq!(v.expires_in_secs, Some(7200));
        assert_eq!(v.phase, MemberPhase::Ready);

        vm.status.as_mut().unwrap().expires_at = Some(at(NOW - 5));
        let v = member_view(&vm, PoolReadiness::GuestReady, now());
        assert_eq!(v.expires_in_secs, Some(0), "past is zero, not a wrap");

        vm.status.as_mut().unwrap().expires_at = None;
        let v = member_view(&vm, PoolReadiness::GuestReady, now());
        assert_eq!(v.expires_in_secs, None, "no lifetime");
    }

    /// A warm member its `Provider`'s idle policy suspended keeps
    /// `GuestReady=True` (the provider reports it so, and the service
    /// resumes it on the broker's first request), so it counts available.
    ///
    /// Without `autoResume` the status reads the same: `autoResume` lives on
    /// the `Provider`, not on the member, and a member whose
    /// `desiredPowerState` is `PoweredOn` is resumed by the provider at once.
    /// There is nothing on the member to tell the two apart, so both count.
    #[test]
    fn a_suspended_member_that_is_guest_ready_is_available() {
        let mut vm = mortal_vm(
            &[(LABEL_POOL, "p1")],
            vec![cond_at("GuestReady", "True", "RunHookSucceeded", NOW - 60)],
        );
        vm.status.as_mut().unwrap().observed_power_state =
            Some(banlieue_api::common::PowerState::Suspended);
        let v = member_view(&vm, PoolReadiness::GuestReady, now());
        assert_eq!(v.phase, MemberPhase::Ready);
        assert_eq!(v.ready_for_secs, 60);
    }

    fn pool_spec(extra: serde_json::Value) -> VirtualMachinePool {
        let mut json = serde_json::json!({
            "warmReplicas": 1,
            "maxReplicas": 2,
            "readiness": "GuestReady",
            "template": {
                "spec": {
                    "classRef": { "name": "sandbox" },
                    "imageRef": { "name": "sandbox" }
                }
            }
        });
        if let (Some(o), Some(e)) = (json.as_object_mut(), extra.as_object()) {
            o.extend(e.clone());
        }
        VirtualMachinePool::new("test", serde_json::from_value(json).unwrap())
    }

    #[test]
    fn pool_inputs_default_the_minimum_remaining_lifetime() {
        let pool = pool_spec(serde_json::json!({}));
        let inputs = pool_inputs(&pool, "rev").unwrap();
        assert_eq!(
            inputs.min_remaining_lifetime_secs,
            banlieue_api::banlieue::DEFAULT_POOL_MIN_REMAINING_LIFETIME_SECS
        );
        let pool = pool_spec(serde_json::json!({ "minRemainingLifetimeSeconds": 900 }));
        assert_eq!(
            pool_inputs(&pool, "rev")
                .unwrap()
                .min_remaining_lifetime_secs,
            900
        );
    }

    // ------------------------------------------------------------------
    // member_view: placed or not (ADR-0046 Decision 12)
    // ------------------------------------------------------------------

    #[test]
    fn a_member_with_no_recorded_placement_is_unplaced() {
        let vm = member_vm(&[(LABEL_POOL, "p1")]);
        let view = member_view(&vm, PoolReadiness::GuestReady, Timestamp::now());
        assert_eq!(view.phase, MemberPhase::Provisioning);
        assert!(!view.placed);
    }

    #[test]
    fn a_member_with_a_recorded_placement_is_placed() {
        let mut vm = member_vm(&[(LABEL_POOL, "p1")]);
        vm.status = Some(
            serde_json::from_value(serde_json::json!({
                "scheduled": {
                    "providerName": "host-a",
                    "providerClass": "cloud-hypervisor",
                    "failureDomain": "host-a",
                }
            }))
            .unwrap(),
        );
        let view = member_view(&vm, PoolReadiness::GuestReady, Timestamp::now());
        assert!(view.placed);
    }

    // ------------------------------------------------------------------
    // Spread condition and status.failureDomains (ADR-0182)
    // ------------------------------------------------------------------

    fn domain(name: &str, members: u32, excluded: Option<&str>) -> PoolFailureDomain {
        PoolFailureDomain {
            provider: name.to_string(),
            name: name.to_string(),
            members,
            schedulable: excluded.is_none(),
            message: excluded.map(str::to_string),
        }
    }

    #[test]
    fn every_domain_schedulable_is_spread_true() {
        let ds = [
            domain("a", 3, None),
            domain("b", 3, None),
            domain("c", 0, None),
        ];
        let (status, reason, message) = spread_condition(Ok(&ds));
        assert_eq!(status, condition_status::TRUE);
        assert_eq!(reason, pool_condition_reasons::ALL_DOMAINS_SCHEDULABLE);
        assert_eq!(message, "3/3 failure domain(s) can take a new member");
    }

    /// The live case: three hosts selected, one out of disk, and nothing on
    /// the pool said so.
    #[test]
    fn an_excluded_domain_is_named_with_its_reason() {
        let ds = [
            domain("a", 3, None),
            domain(
                "b",
                0,
                Some("insufficient capacity: storage class 'standard': 10 GiB > 2 GiB"),
            ),
            domain("c", 3, None),
        ];
        let (status, reason, message) = spread_condition(Ok(&ds));
        assert_eq!(status, condition_status::FALSE);
        assert_eq!(reason, pool_condition_reasons::DOMAINS_EXCLUDED);
        assert_eq!(
            message,
            "1/3 failure domain(s) cannot take a new member: \
             b/b: insufficient capacity: storage class 'standard': 10 GiB > 2 GiB"
        );
    }

    #[test]
    fn requeue_is_long_when_idle_and_sooner_for_a_lifetime_check() {
        use banlieue_provider_sdk::reconciler::{REQUEUE_DEFAULT_SECS, REQUEUE_LONG_SECS};
        assert_eq!(requeue_secs(false, None), REQUEUE_LONG_SECS);
        assert_eq!(requeue_secs(true, None), REQUEUE_DEFAULT_SECS);
        assert_eq!(requeue_secs(false, Some(42)), 42);
        assert_eq!(requeue_secs(true, Some(42)), REQUEUE_DEFAULT_SECS);
        assert_eq!(
            requeue_secs(false, Some(REQUEUE_LONG_SECS + 1)),
            REQUEUE_LONG_SECS
        );
    }

    #[test]
    fn excluded_domains_past_the_cap_are_counted() {
        let ds: Vec<PoolFailureDomain> = (0..8)
            .map(|n| domain(&format!("d{n}"), 0, Some("cordoned")))
            .collect();
        let (_, _, message) = spread_condition(Ok(&ds));
        assert!(message.starts_with("8/8 failure domain(s)"), "{message}");
        assert!(message.ends_with("; and 3 more"), "{message}");
        assert_eq!(message.matches("cordoned").count(), 5, "{message}");
    }

    #[test]
    fn a_placement_selecting_nothing_is_reported() {
        let (status, reason, _) = spread_condition(Ok(&[]));
        assert_eq!(status, condition_status::FALSE);
        assert_eq!(reason, pool_condition_reasons::NO_DOMAIN_SELECTED);
    }

    #[test]
    fn unreadable_inputs_are_unknown_not_true() {
        let (status, reason, message) = spread_condition(Err("VMClass \"c\" not found"));
        assert_eq!(status, condition_status::UNKNOWN);
        assert_eq!(reason, pool_condition_reasons::NOT_EVALUATED);
        assert!(message.contains("VMClass"), "{message}");
    }

    #[test]
    fn the_status_list_is_capped() {
        let ds: Vec<PoolFailureDomain> = (0..100)
            .map(|n| domain(&format!("d{n:03}"), 0, None))
            .collect();
        let kept = capped_failure_domains(ds);
        assert_eq!(kept.len(), MAX_POOL_FAILURE_DOMAINS);
        assert_eq!(kept[0].name, "d000");
    }
}
