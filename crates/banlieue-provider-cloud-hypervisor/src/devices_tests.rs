// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `devices.rs`: assignment, its limits, and orphans.

#[cfg(test)]
mod tests {
    use super::super::*;
    use crate::vfio::{ClassReport, Device, GroupNode};
    use banlieue_api::banlieue::{DeviceClassMapping, DeviceClassTarget};
    use banlieue_api::common::LabelSelector;
    use banlieue_api::infrastructure::{ChDeviceSpec, ChDeviceStatus};
    use std::collections::{BTreeMap, BTreeSet};

    const HOME: &str = "banlieue-system";
    const TENANT: &str = "team-a";
    const GPU_A: &str = "0000:01:00.0";
    const GPU_B: &str = "0000:41:00.0";
    const ME: u32 = 2_000_001;
    const OTHER: u32 = 2_000_002;

    fn device(address: &str, group: u32, node: GroupNode) -> Device {
        Device {
            address: address.into(),
            group,
            vendor_device: Some("10de:1f02".into()),
            node,
        }
    }

    fn reports(usable: Vec<Device>, problems: &[&str]) -> BTreeMap<String, ClassReport> {
        BTreeMap::from([(
            "gpu".to_string(),
            ClassReport {
                usable,
                problems: problems.iter().map(|p| (*p).to_string()).collect(),
            },
        )])
    }

    fn two_free() -> BTreeMap<String, ClassReport> {
        reports(
            vec![
                device(GPU_B, 30, GroupNode::Free),
                device(GPU_A, 1, GroupNode::Free),
            ],
            &[],
        )
    }

    fn want(name: &str, class: &str) -> Vec<ChDeviceSpec> {
        vec![ChDeviceSpec {
            name: name.into(),
            device_class: class.into(),
        }]
    }

    fn reserved(address: &str, group: u32) -> ChDeviceStatus {
        ChDeviceStatus {
            name: "gpu0".into(),
            device_class: "gpu".into(),
            address: address.into(),
            iommu_group: group,
        }
    }

    fn holder(namespace: &str, uid: &str, host_uid: u32, devices: Vec<ChDeviceStatus>) -> Holder {
        Holder {
            namespace: namespace.into(),
            machine_uid: uid.into(),
            host_uid: Some(host_uid),
            devices,
        }
    }

    fn request<'a>(
        namespace: &'a str,
        devices: &'a [ChDeviceSpec],
        reserved: &'a [ChDeviceStatus],
    ) -> Request<'a> {
        Request {
            namespace,
            machine_uid: "m-1",
            host_uid: ME,
            devices,
            reserved,
        }
    }

    fn home_only() -> Policy<'static> {
        Policy {
            home: HOME,
            mappings: &[],
            namespace_labels: None,
        }
    }

    fn reason(a: &Assignment) -> &str {
        match a {
            Assignment::Wait { reason, .. } | Assignment::Refused { reason, .. } => reason,
            Assignment::Reserved(_) => "Reserved",
        }
    }

    #[test]
    fn a_machine_without_devices_reserves_nothing() {
        let a = assign(&request(HOME, &[], &[]), &home_only(), &two_free(), &[]);
        assert_eq!(a, Assignment::Reserved(vec![]));
    }

    /// Deterministic: the lowest free address, whatever the declared order.
    #[test]
    fn the_lowest_free_address_is_reserved() {
        let d = want("gpu0", "gpu");
        let a = assign(&request(HOME, &d, &[]), &home_only(), &two_free(), &[]);
        assert_eq!(a, Assignment::Reserved(vec![reserved(GPU_A, 1)]));
    }

    /// Two machines never get one device: the second sees the first's
    /// reservation and takes the other, then a third waits.
    #[test]
    fn a_reserved_device_is_not_given_twice() {
        let d = want("gpu0", "gpu");
        let first = holder(HOME, "m-0", OTHER, vec![reserved(GPU_A, 1)]);
        let a = assign(
            &request(HOME, &d, &[]),
            &home_only(),
            &two_free(),
            std::slice::from_ref(&first),
        );
        assert_eq!(a, Assignment::Reserved(vec![reserved(GPU_B, 30)]));

        let second = holder(HOME, "m-2", 2_000_003, vec![reserved(GPU_B, 30)]);
        let a = assign(
            &request(HOME, &d, &[]),
            &home_only(),
            &two_free(),
            &[first, second],
        );
        assert_eq!(reason(&a), REASON_NO_FREE_DEVICE);
        assert!(matches!(a, Assignment::Wait { .. }));
    }

    /// A node another uid holds is not free even with no reservation (an
    /// orphan, or a machine whose status was lost): the node owner is the
    /// second check.
    #[test]
    fn a_node_another_guest_holds_is_not_free() {
        let d = want("gpu0", "gpu");
        let r = reports(vec![device(GPU_A, 1, GroupNode::Held(OTHER))], &[]);
        let a = assign(&request(HOME, &d, &[]), &home_only(), &r, &[]);
        assert_eq!(reason(&a), REASON_NO_FREE_DEVICE);
        // Its own uid's node, with no reservation (a crash between grant and
        // status), is taken back.
        let r = reports(vec![device(GPU_A, 1, GroupNode::Held(ME))], &[]);
        let a = assign(&request(HOME, &d, &[]), &home_only(), &r, &[]);
        assert_eq!(a, Assignment::Reserved(vec![reserved(GPU_A, 1)]));
    }

    /// Idempotent: an existing reservation is kept, its own holder excluded
    /// from the count.
    #[test]
    fn an_existing_reservation_is_kept() {
        let d = want("gpu0", "gpu");
        let mine = [reserved(GPU_B, 30)];
        let me = holder(HOME, "m-1", ME, mine.to_vec());
        let r = reports(
            vec![
                device(GPU_A, 1, GroupNode::Free),
                device(GPU_B, 30, GroupNode::Held(ME)),
            ],
            &[],
        );
        let a = assign(&request(HOME, &d, &mine), &home_only(), &r, &[me]);
        assert_eq!(a, Assignment::Reserved(mine.to_vec()));
    }

    /// A reserved device that fails a check now waits, and keeps its
    /// reservation: no other machine can take it meanwhile.
    #[test]
    fn a_reserved_device_that_went_bad_waits() {
        let d = want("gpu0", "gpu");
        let mine = [reserved(GPU_A, 1)];
        let r = reports(vec![], &["0000:01:00.0: bound to nvidia, not vfio-pci"]);
        let a = assign(&request(HOME, &d, &mine), &home_only(), &r, &[]);
        assert_eq!(reason(&a), REASON_DEVICE_NOT_USABLE);
        let Assignment::Wait { message, .. } = a else {
            panic!("not a wait");
        };
        assert!(message.contains("bound to nvidia"), "{message}");
    }

    #[test]
    fn a_class_with_no_usable_device_says_why() {
        let d = want("gpu0", "gpu");
        let r = reports(vec![], &["no IOMMU: /sys/kernel/iommu_groups is empty"]);
        let a = assign(&request(HOME, &d, &[]), &home_only(), &r, &[]);
        assert_eq!(reason(&a), REASON_DEVICE_NOT_USABLE);
    }

    #[test]
    fn an_undeclared_class_is_refused() {
        let d = want("gpu0", "tpu");
        let a = assign(&request(HOME, &d, &[]), &home_only(), &two_free(), &[]);
        assert_eq!(reason(&a), REASON_UNKNOWN_DEVICE_CLASS);
        assert!(matches!(a, Assignment::Refused { .. }));
    }

    fn mapping(selector: Option<LabelSelector>, max: Option<u32>) -> DeviceClassMapping {
        DeviceClassMapping {
            name: "accel".into(),
            target: DeviceClassTarget {
                host_class: "gpu".into(),
            },
            namespace_selector: selector,
            max_per_namespace: max,
        }
    }

    fn gpu_labels() -> BTreeMap<String, String> {
        BTreeMap::from([("gpu".to_string(), "yes".to_string())])
    }

    fn selecting() -> LabelSelector {
        LabelSelector {
            match_labels: gpu_labels(),
            ..LabelSelector::default()
        }
    }

    /// Absent a selector, only the home namespace may use the class.
    #[test]
    fn a_tenant_without_a_selector_is_not_allowed() {
        let d = want("gpu0", "gpu");
        let maps = [mapping(None, None)];
        let p = Policy {
            home: HOME,
            mappings: &maps,
            namespace_labels: Some(&gpu_labels()),
        };
        let a = assign(&request(TENANT, &d, &[]), &p, &two_free(), &[]);
        assert_eq!(reason(&a), REASON_DEVICE_CLASS_NOT_ALLOWED);
        assert!(matches!(
            assign(&request(HOME, &d, &[]), &p, &two_free(), &[]),
            Assignment::Reserved(_)
        ));
    }

    #[test]
    fn a_tenant_the_selector_matches_is_allowed() {
        let d = want("gpu0", "gpu");
        let maps = [mapping(Some(selecting()), None)];
        let labelled = gpu_labels();
        let p = Policy {
            home: HOME,
            mappings: &maps,
            namespace_labels: Some(&labelled),
        };
        assert!(matches!(
            assign(&request(TENANT, &d, &[]), &p, &two_free(), &[]),
            Assignment::Reserved(_)
        ));
        let unlabelled = BTreeMap::new();
        let p = Policy {
            namespace_labels: Some(&unlabelled),
            ..p
        };
        assert_eq!(
            reason(&assign(&request(TENANT, &d, &[]), &p, &two_free(), &[])),
            REASON_DEVICE_CLASS_NOT_ALLOWED
        );
        // Labels unknown (no namespace store): not allowed, never assumed.
        let p = Policy {
            namespace_labels: None,
            ..p
        };
        assert_eq!(
            reason(&assign(&request(TENANT, &d, &[]), &p, &two_free(), &[])),
            REASON_DEVICE_CLASS_NOT_ALLOWED
        );
    }

    /// Powered-off machines count: their reservation is kept.
    #[test]
    fn max_per_namespace_counts_the_namespaces_reservations() {
        let d = want("gpu0", "gpu");
        let maps = [mapping(Some(selecting()), Some(1))];
        let labelled = gpu_labels();
        let p = Policy {
            home: HOME,
            mappings: &maps,
            namespace_labels: Some(&labelled),
        };
        let theirs = holder(TENANT, "m-0", OTHER, vec![reserved(GPU_B, 30)]);
        let a = assign(
            &request(TENANT, &d, &[]),
            &p,
            &two_free(),
            std::slice::from_ref(&theirs),
        );
        assert_eq!(reason(&a), REASON_NAMESPACE_DEVICE_LIMIT);
        assert!(matches!(a, Assignment::Wait { .. }));
        // Another namespace's reservation does not count against it.
        let elsewhere = Holder {
            namespace: HOME.into(),
            ..theirs
        };
        assert!(matches!(
            assign(&request(TENANT, &d, &[]), &p, &two_free(), &[elsewhere]),
            Assignment::Reserved(_)
        ));
    }

    // ------------------------------------------------------------- orphans

    /// Group node owners: group 1 is OTHER's, group 30 ME's, group 7 (an
    /// undeclared device) OTHER's too.
    fn owners() -> BTreeMap<u32, u32> {
        BTreeMap::from([(1, OTHER), (30, ME), (7, OTHER)])
    }

    /// Released only with no machine recording the uid and its VMM down,
    /// whether or not its group is a declared device's (review #2).
    #[test]
    fn an_orphan_is_a_uid_owning_a_group_no_machine_records_and_no_vmm_runs() {
        let holders = [holder(HOME, "m-1", ME, vec![reserved(GPU_B, 30)])];
        assert_eq!(orphans(&owners(), &holders, &BTreeSet::new()), vec![OTHER]);
        // Its VMM is up: a group is never taken from a running guest.
        assert!(orphans(&owners(), &holders, &BTreeSet::from([OTHER])).is_empty());
        // A machine records the uid (with no reservation yet): not an orphan.
        let recorded = [holders[0].clone(), holder(TENANT, "m-2", OTHER, vec![])];
        assert!(orphans(&owners(), &recorded, &BTreeSet::new()).is_empty());
    }

    /// An active grant is stopped, which releases. Otherwise the stop would
    /// release nothing (systemd runs `ExecStop` for an active unit only), so
    /// a declared, usable group is granted again first, a no-op on a node it
    /// holds, and the next pass stops it; an undeclared or unusable one is
    /// reported, with the command that releases it (review #5).
    #[test]
    fn an_orphan_is_stopped_regranted_or_reported() {
        let r = reports(vec![device(GPU_A, 1, GroupNode::Held(OTHER))], &[]);
        assert_eq!(
            orphan_action(OTHER, true, &owners(), &r),
            OrphanAction::Stop
        );
        assert_eq!(
            orphan_action(OTHER, false, &owners(), &r),
            OrphanAction::Regrant {
                address: GPU_A.into()
            }
        );
        let only_undeclared = BTreeMap::from([(7, OTHER)]);
        let OrphanAction::Stuck { why } = orphan_action(OTHER, false, &only_undeclared, &r) else {
            panic!("an undeclared group cannot be granted again");
        };
        assert!(why.contains("vfio-release --uid 2000002"), "{why}");
    }

    /// The VMM attaches the reserved function by its sysfs path.
    #[test]
    fn the_vmm_is_given_the_sysfs_path() {
        assert_eq!(
            sysfs_path(GPU_A),
            std::path::PathBuf::from("/sys/bus/pci/devices/0000:01:00.0")
        );
    }
}
