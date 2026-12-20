// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
use super::*;

const REV: &str = "rev-b";
const OLD: &str = "rev-a";

fn inputs() -> PoolInputs {
    PoolInputs {
        warm_replicas: 3,
        max_replicas: 10,
        max_surge: 2,
        provisioning_timeout_secs: 1800,
        max_idle_secs: None,
        recycle_on_image_change: true,
        current_image_revision: REV.to_string(),
        address_ranges: Vec::new(),
        min_remaining_lifetime_secs: 3600,
    }
}

fn member(name: &str, phase: MemberPhase, age: u64, rev: &str) -> MemberView {
    MemberView {
        name: name.to_string(),
        phase,
        age_secs: age,
        ready_for_secs: if phase == MemberPhase::Ready { age } else { 0 },
        image_revision: rev.to_string(),
        address: None,
        expires_in_secs: None,
        placed: true,
    }
}

/// A member whose machine has a lifetime: `life_left` seconds remain.
fn mortal(name: &str, phase: MemberPhase, age: u64, life_left: u64) -> MemberView {
    MemberView {
        expires_in_secs: Some(life_left),
        ..member(name, phase, age, REV)
    }
}

/// A member still provisioning that the scheduler never placed (no
/// `status.scheduled`): no backend work has been spent on it.
fn unplaced(name: &str, age: u64) -> MemberView {
    MemberView {
        placed: false,
        ..member(name, MemberPhase::Provisioning, age, REV)
    }
}

fn deleted(p: &PoolPlan) -> Vec<&str> {
    p.delete.iter().map(|(n, _)| n.as_str()).collect()
}

#[test]
fn empty_pool_fills_up_to_max_surge_only() {
    let p = plan(&inputs(), &[]);
    assert_eq!(p.create.len(), 2, "warm=3 but max_surge=2");
    assert!(p.delete.is_empty());
}

#[test]
fn in_flight_provisioning_counts_toward_target_and_surge() {
    let m = vec![
        member("a", MemberPhase::Provisioning, 60, REV),
        member("b", MemberPhase::Ready, 900, REV),
    ];
    let p = plan(&inputs(), &m);
    // want 3, have 1 ready + 1 provisioning, surge room is 2 - 1 = 1.
    assert_eq!(p.create.len(), 1);
}

#[test]
fn steady_state_is_a_no_op() {
    let m = vec![
        member("a", MemberPhase::Ready, 900, REV),
        member("b", MemberPhase::Ready, 800, REV),
        member("c", MemberPhase::Ready, 700, REV),
        member("d", MemberPhase::Claimed, 5000, OLD),
    ];
    assert_eq!(plan(&inputs(), &m), PoolPlan::default());
}

#[test]
fn claimed_members_are_never_deleted_even_when_stale_and_ancient() {
    let mut i = inputs();
    i.max_idle_secs = Some(10);
    let m = vec![member("c", MemberPhase::Claimed, 999_999, OLD)];
    let p = plan(&i, &m);
    assert!(p.delete.is_empty());
}

#[test]
fn provisioning_timeout_deletes_and_replaces_in_same_pass() {
    let m = vec![
        member("stuck", MemberPhase::Provisioning, 1801, REV),
        member("a", MemberPhase::Ready, 900, REV),
        member("b", MemberPhase::Ready, 900, REV),
    ];
    let p = plan(&inputs(), &m);
    assert_eq!(
        p.delete,
        vec![("stuck".to_string(), DeleteReason::ProvisioningTimeout)]
    );
    assert_eq!(p.create.len(), 1);
}

#[test]
fn stale_image_members_are_kept_until_fresh_ones_are_ready() {
    let m = vec![
        member("s1", MemberPhase::Ready, 3000, OLD),
        member("s2", MemberPhase::Ready, 2000, OLD),
        member("s3", MemberPhase::Ready, 1000, OLD),
    ];
    let p = plan(&inputs(), &m);
    assert!(p.delete.is_empty(), "nothing fresh yet, keep all stale");
    assert_eq!(p.create.len(), 2, "start building fresh, bounded by surge");
}

#[test]
fn stale_members_drain_oldest_first_as_fresh_ones_arrive() {
    let m = vec![
        member("s1", MemberPhase::Ready, 3000, OLD),
        member("s2", MemberPhase::Ready, 2000, OLD),
        member("s3", MemberPhase::Ready, 1000, OLD),
        member("f1", MemberPhase::Ready, 100, REV),
        member("f2", MemberPhase::Ready, 90, REV),
    ];
    let p = plan(&inputs(), &m);
    // 2 fresh ready, so only 1 stale is still needed: keep the newest (s3).
    assert_eq!(deleted(&p), vec!["s1", "s2"]);
    assert_eq!(p.create.len(), 1);
}

#[test]
fn no_headroom_trades_stale_for_replacements_one_for_one() {
    let mut i = inputs();
    i.max_replicas = 3; // == warm_replicas, no room to surge
    let m = vec![
        member("s1", MemberPhase::Ready, 3000, OLD),
        member("s2", MemberPhase::Ready, 2000, OLD),
        member("s3", MemberPhase::Ready, 1000, OLD),
    ];
    let p = plan(&i, &m);
    assert_eq!(deleted(&p), vec!["s1", "s2"], "max_surge=2, oldest first");
    assert_eq!(p.create.len(), 2);
    assert_eq!(p.blocked_on_capacity, 0);
}

#[test]
fn max_replicas_blocks_refill_when_everything_is_claimed() {
    let mut i = inputs();
    i.max_replicas = 4;
    let m = vec![
        member("c1", MemberPhase::Claimed, 10, REV),
        member("c2", MemberPhase::Claimed, 10, REV),
        member("c3", MemberPhase::Claimed, 10, REV),
    ];
    let p = plan(&i, &m);
    assert_eq!(p.create.len(), 1);
    assert_eq!(p.blocked_on_capacity, 1, "wanted 2 (surge), room for 1");
}

#[test]
fn idle_expiry_uses_ready_time_not_age() {
    let mut i = inputs();
    i.max_idle_secs = Some(600);
    let mut slow = member("slow-install", MemberPhase::Ready, 5000, REV);
    slow.ready_for_secs = 30; // old VM, but only just became Ready
    let m = vec![
        slow,
        member("b", MemberPhase::Ready, 700, REV),
        member("c", MemberPhase::Ready, 100, REV),
        member("d", MemberPhase::Ready, 100, REV),
    ];
    let p = plan(&i, &m);
    // b is idle-expired; 3 fresh remain, so b is not needed as cover.
    assert_eq!(p.delete, vec![("b".to_string(), DeleteReason::IdleExpired)]);
    assert!(p.create.is_empty());
}

#[test]
fn scale_down_trims_oldest_fresh_surplus() {
    let mut i = inputs();
    i.warm_replicas = 1;
    let m = vec![
        member("a", MemberPhase::Ready, 300, REV),
        member("b", MemberPhase::Ready, 200, REV),
        member("c", MemberPhase::Ready, 100, REV),
    ];
    let p = plan(&i, &m);
    assert_eq!(deleted(&p), vec!["a", "b"]);
    assert!(p.create.is_empty());
}

// --- Scale-down of provisioning members (ADR-0046 Decision 12) -----------

#[test]
fn scale_to_zero_removes_a_member_that_could_never_be_scheduled() {
    // Found live: warm 0 and max 0 left an unschedulable member in place
    // until provisioningTimeoutSeconds (1800 s).
    let mut i = inputs();
    i.warm_replicas = 0;
    i.max_replicas = 0;
    let m = vec![unplaced("stuck", 60)];
    let p = plan(&i, &m);
    assert_eq!(
        p.delete,
        vec![("stuck".to_string(), DeleteReason::ScaleDown)]
    );
    assert!(p.create.is_empty());
}

#[test]
fn scale_to_zero_removes_a_placed_member_still_installing() {
    let mut i = inputs();
    i.warm_replicas = 0;
    let m = vec![member("installing", MemberPhase::Provisioning, 600, REV)];
    let p = plan(&i, &m);
    assert_eq!(deleted(&p), vec!["installing"]);
    assert!(p.create.is_empty());
}

#[test]
fn scale_down_keeps_the_provisioning_members_still_needed() {
    let mut i = inputs();
    i.warm_replicas = 2;
    let m = vec![
        member("ready", MemberPhase::Ready, 900, REV),
        member("p-old", MemberPhase::Provisioning, 300, REV),
        member("p-young", MemberPhase::Provisioning, 30, REV),
    ];
    let p = plan(&i, &m);
    // One fresh Ready, warm 2: one provisioning member is still needed.
    assert_eq!(deleted(&p), vec!["p-young"], "the youngest goes first");
    assert!(p.create.is_empty());
}

#[test]
fn surplus_provisioning_goes_unplaced_first_then_youngest() {
    let mut i = inputs();
    i.warm_replicas = 1;
    let m = vec![
        member("placed-young", MemberPhase::Provisioning, 20, REV),
        member("placed-old", MemberPhase::Provisioning, 500, REV),
        unplaced("unplaced-old", 900),
    ];
    let p = plan(&i, &m);
    assert_eq!(deleted(&p), vec!["unplaced-old", "placed-young"]);
    assert!(p.create.is_empty());
}

#[test]
fn provisioning_replacements_for_stale_members_are_kept() {
    // A rollout: stale Ready members do not count toward warm, so their
    // replacements are needed and must not be read as surplus.
    let mut i = inputs();
    i.warm_replicas = 2;
    let m = vec![
        member("s1", MemberPhase::Ready, 900, OLD),
        member("s2", MemberPhase::Ready, 800, OLD),
        member("p1", MemberPhase::Provisioning, 60, REV),
        member("p2", MemberPhase::Provisioning, 60, REV),
    ];
    let p = plan(&i, &m);
    assert!(p.delete.is_empty(), "{:?}", p.delete);
    assert!(p.create.is_empty());
}

#[test]
fn lowering_max_replicas_trims_provisioning_never_claimed() {
    let mut i = inputs();
    i.warm_replicas = 3;
    i.max_replicas = 2;
    let m = vec![
        member("c1", MemberPhase::Claimed, 900, REV),
        member("c2", MemberPhase::Claimed, 900, REV),
        member("p1", MemberPhase::Provisioning, 60, REV),
    ];
    let p = plan(&i, &m);
    assert_eq!(p.delete, vec![("p1".to_string(), DeleteReason::ScaleDown)]);
    assert!(p.create.is_empty());
    assert_eq!(p.blocked_on_capacity, 2, "surge-bounded wants, no room");
}

#[test]
fn a_rollout_under_a_lowered_max_keeps_replacements_not_stale_members() {
    // Stale members are traded by the max_replicas path of the rollout,
    // not by the provisioning trim: trimming the replacements here would
    // only rebuild them once the stale members were traded away.
    let mut i = inputs();
    i.warm_replicas = 2;
    i.max_replicas = 2;
    let m = vec![
        member("s1", MemberPhase::Ready, 900, OLD),
        member("s2", MemberPhase::Ready, 800, OLD),
        member("p1", MemberPhase::Provisioning, 60, REV),
        member("p2", MemberPhase::Provisioning, 60, REV),
    ];
    let p = plan(&i, &m);
    assert!(
        p.delete.iter().all(|(n, _)| n.starts_with('s')),
        "{:?}",
        p.delete
    );
    assert!(p.create.is_empty());
}

#[test]
fn a_provisioning_member_within_both_limits_is_never_trimmed() {
    let m = vec![
        member("a", MemberPhase::Ready, 900, REV),
        member("p", MemberPhase::Provisioning, 60, REV),
        unplaced("q", 5),
    ];
    let p = plan(&inputs(), &m);
    // warm 3: one Ready and two provisioning are exactly what is needed.
    assert!(p.delete.is_empty());
    assert!(p.create.is_empty());
}

#[test]
fn addresses_skip_every_existing_holder_including_deleting() {
    let mut i = inputs();
    i.address_ranges = vec![AddressRange {
        start: Ipv4Addr::new(10, 0, 0, 10),
        end: Ipv4Addr::new(10, 0, 0, 13),
    }];
    let mut gone = member("gone", MemberPhase::Deleting, 50, REV);
    gone.address = Some(Ipv4Addr::new(10, 0, 0, 10));
    let mut held = member("held", MemberPhase::Claimed, 50, REV);
    held.address = Some(Ipv4Addr::new(10, 0, 0, 12));
    let p = plan(&i, &[gone, held]);
    let got: Vec<Ipv4Addr> = p.create.iter().filter_map(|c| c.address).collect();
    assert_eq!(
        got,
        vec![Ipv4Addr::new(10, 0, 0, 11), Ipv4Addr::new(10, 0, 0, 13)]
    );
    assert_eq!(p.blocked_on_addresses, 0);
}

#[test]
fn address_exhaustion_is_reported_not_silently_dropped() {
    let mut i = inputs();
    i.address_ranges = vec![AddressRange {
        start: Ipv4Addr::new(10, 0, 0, 10),
        end: Ipv4Addr::new(10, 0, 0, 10),
    }];
    let p = plan(&i, &[]);
    assert_eq!(p.create.len(), 1);
    assert_eq!(p.blocked_on_addresses, 1);
}

#[test]
fn inverted_range_allocates_nothing() {
    let mut i = inputs();
    i.address_ranges = vec![AddressRange {
        start: Ipv4Addr::new(10, 0, 0, 20),
        end: Ipv4Addr::new(10, 0, 0, 10),
    }];
    let p = plan(&i, &[]);
    assert!(p.create.is_empty());
    assert_eq!(p.blocked_on_addresses, 2);
}

/// ADR-0056: multiple entries are drawn in list order, each low to high —
/// not sorted or merged. An operator relies on this to exhaust a small
/// range of spares before drawing from a larger one.
#[test]
fn multiple_ranges_are_drawn_in_list_order() {
    let mut i = inputs();
    i.address_ranges = vec![
        AddressRange {
            start: Ipv4Addr::new(10, 0, 0, 10),
            end: Ipv4Addr::new(10, 0, 0, 10),
        },
        AddressRange {
            start: Ipv4Addr::new(10, 0, 1, 0),
            end: Ipv4Addr::new(10, 0, 1, 5),
        },
    ];
    let p = plan(&i, &[]);
    let got: Vec<Ipv4Addr> = p.create.iter().filter_map(|c| c.address).collect();
    assert_eq!(
        got,
        vec![Ipv4Addr::new(10, 0, 0, 10), Ipv4Addr::new(10, 0, 1, 0)],
        "warm=3 but max_surge=2, so only 2 are drawn despite 7 being free"
    );
    assert_eq!(p.blocked_on_addresses, 0);
}

/// An inverted entry earlier in the list contributes nothing, but must not
/// stop the planner from drawing from a valid entry that follows it.
#[test]
fn an_inverted_entry_is_skipped_not_fatal_to_the_rest_of_the_list() {
    let mut i = inputs();
    i.address_ranges = vec![
        AddressRange {
            start: Ipv4Addr::new(10, 0, 0, 20),
            end: Ipv4Addr::new(10, 0, 0, 10),
        },
        AddressRange {
            start: Ipv4Addr::new(10, 0, 1, 0),
            end: Ipv4Addr::new(10, 0, 1, 0),
        },
    ];
    let p = plan(&i, &[]);
    let got: Vec<Ipv4Addr> = p.create.iter().filter_map(|c| c.address).collect();
    assert_eq!(got, vec![Ipv4Addr::new(10, 0, 1, 0)]);
    assert_eq!(p.blocked_on_addresses, 1, "warm=3 but max_surge=2");
}

#[test]
fn invariants_hold_across_a_sweep() {
    // Cheap exhaustive-ish sweep instead of a proptest dependency.
    for warm in 0..4u32 {
        for max in 0..6u32 {
            for surge in 0..3u32 {
                for claimed in 0..4usize {
                    for prov in 0..3usize {
                        for stale in 0..3usize {
                            let mut i = inputs();
                            i.warm_replicas = warm;
                            i.max_replicas = max;
                            i.max_surge = surge;
                            let mut m = Vec::new();
                            for n in 0..claimed {
                                m.push(member(&format!("c{n}"), MemberPhase::Claimed, 10, OLD));
                            }
                            for n in 0..prov {
                                m.push(member(
                                    &format!("p{n}"),
                                    MemberPhase::Provisioning,
                                    10,
                                    REV,
                                ));
                            }
                            for n in 0..stale {
                                m.push(member(
                                    &format!("s{n}"),
                                    MemberPhase::Ready,
                                    10 + n as u64,
                                    OLD,
                                ));
                            }
                            let p = plan(&i, &m);
                            assert!(
                                p.delete.iter().all(|(n, _)| !n.starts_with('c')),
                                "claimed deleted"
                            );
                            assert!(
                                prov as u32 + p.create.len() as u32 <= surge.max(prov as u32),
                                "surge exceeded"
                            );
                            let prov_kept = (0..prov)
                                .filter(|n| !p.delete.iter().any(|(d, _)| *d == format!("p{n}")))
                                .count() as u32;
                            assert!(prov_kept <= warm, "provisioning kept beyond warm_replicas");
                            assert!(
                                claimed as u32 + prov_kept <= max.max(claimed as u32),
                                "provisioning kept beyond max_replicas"
                            );
                            let alive = m.len() - p.delete.len() + p.create.len();
                            assert!(
                                alive as u32 <= max.max(m.len() as u32 - p.delete.len() as u32),
                                "max_replicas exceeded by creates"
                            );
                        }
                    }
                }
            }
        }
    }
}

// ----------------------------------------------------------------------
// Members with a lifetime (ADR-0169 Decision 8)
// ----------------------------------------------------------------------

/// Eight hours: a Lambda MicroVM's maximum duration.
const EIGHT_HOURS: u64 = 28_800;

/// An expired member is reaped like a poisoned one, without waiting for
/// the provisioning timeout, and refilled in the same pass.
#[test]
fn an_expired_member_is_deleted_and_refilled_at_once() {
    let m = vec![
        member("gone", MemberPhase::Expired, 30, REV),
        member("a", MemberPhase::Ready, 900, REV),
        member("b", MemberPhase::Ready, 900, REV),
    ];
    let p = plan(&inputs(), &m);
    assert_eq!(p.delete, vec![("gone".to_string(), DeleteReason::Expired)]);
    assert_eq!(p.create.len(), 1, "refilled in the same pass");
}

/// An expired member takes no surge slot and no capacity: it is not
/// coming back, and counting it would delay its own replacement.
#[test]
fn an_expired_member_counts_against_neither_surge_nor_capacity() {
    let mut i = inputs();
    i.max_replicas = 3;
    i.max_surge = 1;
    let m = vec![
        member("x1", MemberPhase::Expired, 30, REV),
        member("x2", MemberPhase::Expired, 30, REV),
        member("a", MemberPhase::Ready, 900, REV),
    ];
    let p = plan(&i, &m);
    assert_eq!(deleted(&p), vec!["x1", "x2"]);
    assert_eq!(p.create.len(), 1, "bounded by max_surge, not by the dead");
    assert_eq!(p.blocked_on_capacity, 0);
}

/// ADR-0197 Decision 3: an unclaimed member whose enclave stopped is reaped
/// at once and refilled, like an expired one: a warm member must not be
/// handed out without its enclave.
#[test]
fn an_enclave_stopped_member_is_deleted_and_refilled_at_once() {
    let m = vec![
        member("dead", MemberPhase::EnclaveStopped, 900, REV),
        member("a", MemberPhase::Ready, 900, REV),
        member("b", MemberPhase::Ready, 900, REV),
    ];
    let p = plan(&inputs(), &m);
    assert_eq!(
        p.delete,
        vec![("dead".to_string(), DeleteReason::EnclaveStopped)]
    );
    assert_eq!(p.create.len(), 1, "refilled in the same pass");
}

/// It holds neither a surge slot nor a place under `max_replicas`.
#[test]
fn an_enclave_stopped_member_counts_against_neither_surge_nor_capacity() {
    let mut i = inputs();
    i.max_replicas = 3;
    i.max_surge = 1;
    let m = vec![
        member("x1", MemberPhase::EnclaveStopped, 900, REV),
        member("x2", MemberPhase::EnclaveStopped, 900, REV),
        member("a", MemberPhase::Ready, 900, REV),
    ];
    let p = plan(&i, &m);
    assert_eq!(deleted(&p), vec!["x1", "x2"]);
    assert_eq!(p.create.len(), 1, "bounded by max_surge");
    assert_eq!(p.blocked_on_capacity, 0);
}

/// Unlike expiry, a stopped enclave is a failure: the member was built to
/// carry one and lost it.
#[test]
fn a_stopped_enclave_counts_as_a_failure() {
    assert!(DeleteReason::EnclaveStopped.is_failure());
    assert_eq!(DeleteReason::EnclaveStopped.as_str(), "EnclaveStopped");
}

/// Expiry is not a failure: it is a reason of its own, never
/// `ProvisioningTimeout`, the one reason that means a member was poisoned.
#[test]
fn expiry_is_not_counted_as_a_failure() {
    assert!(!DeleteReason::Expired.is_failure());
    assert!(!DeleteReason::LifetimeExhausted.is_failure());
    assert!(DeleteReason::ProvisioningTimeout.is_failure());
    assert!(!DeleteReason::IdleExpired.is_failure());
    assert!(!DeleteReason::StaleImage.is_failure());
    assert!(!DeleteReason::ScaleDown.is_failure());
}

#[test]
fn delete_reasons_have_distinct_labels() {
    let all = [
        DeleteReason::ProvisioningTimeout,
        DeleteReason::StaleImage,
        DeleteReason::IdleExpired,
        DeleteReason::ScaleDown,
        DeleteReason::Expired,
        DeleteReason::LifetimeExhausted,
        DeleteReason::EnclaveStopped,
    ];
    let labels: BTreeSet<&str> = all.iter().map(|r| r.as_str()).collect();
    assert_eq!(labels.len(), all.len());
    assert_eq!(DeleteReason::Expired.as_str(), "Expired");
}

/// A claimed member that expires stays the claim's: the pool never deletes
/// a claimed member (invariant 1), whatever its machine says.
#[test]
fn a_claimed_member_is_not_reaped_by_the_pool_even_near_expiry() {
    let m = vec![mortal("c", MemberPhase::Claimed, EIGHT_HOURS, 0)];
    assert!(plan(&inputs(), &m).delete.is_empty());
}

/// Recycled surge-style: the short-lived member stays as cover until a
/// replacement is Ready, so claimable capacity does not dip.
#[test]
fn a_member_near_expiry_is_replaced_before_it_is_deleted() {
    let m = vec![
        mortal("old", MemberPhase::Ready, EIGHT_HOURS - 600, 600),
        mortal("a", MemberPhase::Ready, 900, EIGHT_HOURS - 900),
        mortal("b", MemberPhase::Ready, 900, EIGHT_HOURS - 900),
    ];
    let p = plan(&inputs(), &m);
    assert!(p.delete.is_empty(), "kept as cover: {:?}", p.delete);
    assert_eq!(p.create.len(), 1, "its replacement is built first");
}

#[test]
fn a_member_near_expiry_goes_once_its_replacement_is_ready() {
    let m = vec![
        mortal("old", MemberPhase::Ready, EIGHT_HOURS - 600, 600),
        mortal("a", MemberPhase::Ready, 900, EIGHT_HOURS - 900),
        mortal("b", MemberPhase::Ready, 900, EIGHT_HOURS - 900),
        mortal("new", MemberPhase::Ready, 60, EIGHT_HOURS - 60),
    ];
    let p = plan(&inputs(), &m);
    assert_eq!(
        p.delete,
        vec![("old".to_string(), DeleteReason::LifetimeExhausted)]
    );
    assert!(p.create.is_empty());
}

/// With no room above `max_replicas`, the existing stale trade applies: the
/// member is deleted in the same pass as its replacement is created.
#[test]
fn a_member_near_expiry_is_traded_when_there_is_no_headroom() {
    let mut i = inputs();
    i.max_replicas = 3;
    let m = vec![
        mortal("old", MemberPhase::Ready, EIGHT_HOURS - 600, 600),
        mortal("a", MemberPhase::Ready, 900, EIGHT_HOURS - 900),
        mortal("b", MemberPhase::Ready, 900, EIGHT_HOURS - 900),
    ];
    let p = plan(&i, &m);
    assert_eq!(
        p.delete,
        vec![("old".to_string(), DeleteReason::LifetimeExhausted)]
    );
    assert_eq!(p.create.len(), 1, "created with the deletion");
}

#[test]
fn the_threshold_is_the_pools_minimum_remaining_lifetime() {
    let mut i = inputs();
    i.warm_replicas = 1;
    i.min_remaining_lifetime_secs = 120;
    let m = vec![mortal("a", MemberPhase::Ready, 900, 600)];
    assert_eq!(plan(&i, &m), PoolPlan::default(), "600 s left is enough");
    i.min_remaining_lifetime_secs = 601;
    assert_eq!(plan(&i, &m).create.len(), 1, "600 s left is not");
}

/// Members without a lifetime are untouched however small the threshold:
/// the default applies only to members that have an `expiresAt`.
#[test]
fn members_without_a_lifetime_are_never_recycled_for_it() {
    let mut i = inputs();
    i.min_remaining_lifetime_secs = u64::MAX;
    let m = vec![
        member("a", MemberPhase::Ready, 900, REV),
        member("b", MemberPhase::Ready, 900, REV),
        member("c", MemberPhase::Ready, 900, REV),
    ];
    assert_eq!(plan(&i, &m), PoolPlan::default());
}

/// A threshold at or above a member's whole life would recycle every
/// member as soon as it is Ready, and its replacement after it, forever.
/// A replacement would be no better, so the member is kept.
#[test]
fn a_threshold_longer_than_a_members_whole_life_does_not_churn() {
    let mut i = inputs();
    i.warm_replicas = 1;
    i.min_remaining_lifetime_secs = 3600;
    // Started 60 s ago with a one-hour maximum: 3540 s left of 3600.
    let m = vec![mortal("a", MemberPhase::Ready, 60, 3540)];
    assert_eq!(plan(&i, &m), PoolPlan::default());
}

#[test]
fn the_next_lifetime_check_is_when_the_first_ready_member_crosses() {
    let mut i = inputs();
    i.min_remaining_lifetime_secs = 3600;
    let m = vec![
        mortal("a", MemberPhase::Ready, 900, 3600 + 500),
        mortal("b", MemberPhase::Ready, 900, 3600 + 200),
        mortal("c", MemberPhase::Claimed, 900, 10),
        member("d", MemberPhase::Ready, 900, REV),
    ];
    assert_eq!(next_lifetime_check_secs(&i, &m), Some(201));
}

#[test]
fn no_lifetime_check_without_mortal_ready_members() {
    let m = vec![
        member("a", MemberPhase::Ready, 900, REV),
        mortal("c", MemberPhase::Claimed, 900, 10),
    ];
    assert_eq!(next_lifetime_check_secs(&inputs(), &m), None);
}

/// A member already under the threshold is the plan's business now, not a
/// future check's.
#[test]
fn a_member_already_under_the_threshold_needs_no_future_check() {
    let m = vec![mortal("a", MemberPhase::Ready, EIGHT_HOURS - 60, 60)];
    assert_eq!(next_lifetime_check_secs(&inputs(), &m), None);
}
