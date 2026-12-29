// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `vfio.rs`.

#[cfg(test)]
mod tests {
    use super::super::*;
    use crate::host_config::GuestsSection;
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::{Path, PathBuf};

    const GPU: &str = "0000:01:00.0";
    const GPU_AUDIO: &str = "0000:01:00.1";
    const ROOT_PORT: &str = "0000:00:01.0";
    const NIC: &str = "0000:02:00.0";
    const GROUP: u32 = 1;
    const VFIO_MAJOR: u32 = 241;
    const GUEST_UID: u32 = 2_000_001;

    fn guests() -> GuestsSection {
        GuestsSection {
            uid_base: 2_000_000,
            uid_count: 1000,
            tpm_uid_base: None,
        }
    }

    /// An in-memory view of `/sys`, `/proc` and `/dev/vfio`: links, files,
    /// directory listings and device nodes. Anything not put is absent, as
    /// on a host without it.
    #[derive(Default)]
    struct View {
        links: BTreeMap<PathBuf, PathBuf>,
        files: BTreeMap<PathBuf, String>,
        dirs: BTreeMap<PathBuf, Vec<String>>,
        nodes: BTreeMap<PathBuf, NodeInfo>,
    }

    impl View {
        fn link(&mut self, path: &str, target: &str) {
            self.links.insert(path.into(), target.into());
        }
        fn file(&mut self, path: &str, text: &str) {
            self.files.insert(path.into(), text.into());
        }
        fn dir(&mut self, path: &str, names: &[&str]) {
            self.dirs.insert(
                path.into(),
                names.iter().map(|n| (*n).to_string()).collect(),
            );
        }
        fn put_node(&mut self, path: &str, info: NodeInfo) {
            self.nodes.insert(path.into(), info);
        }

        /// A PCI function on `driver` (or none) in `group`, of PCI `class`.
        fn function(&mut self, address: &str, driver: Option<&str>, group: u32, class: &str) {
            let dev = format!("{SYS_PCI_DEVICES}/{address}");
            self.link(&dev, &format!("../../../devices/pci0000:00/{address}"));
            if let Some(d) = driver {
                self.link(
                    &format!("{dev}/driver"),
                    &format!("../../../bus/pci/drivers/{d}"),
                );
            }
            self.link(
                &format!("{dev}/iommu_group"),
                &format!("../../../kernel/iommu_groups/{group}"),
            );
            self.file(&format!("{dev}/class"), &format!("{class}\n"));
            self.file(&format!("{dev}/vendor"), "0x10de\n");
            self.file(&format!("{dev}/device"), "0x2684\n");
        }

        /// The verified host of #190: one GPU and its audio function on
        /// `vfio-pci`, with their root port, in group 1; a NIC elsewhere.
        fn good() -> Self {
            let mut v = Self::default();
            v.dir(SYS_IOMMU_GROUPS, &["0", "1", "2"]);
            v.file(
                PROC_CMDLINE,
                "BOOT_IMAGE=/vmlinuz root=/dev/mapper/vg-root intel_iommu=on iommu=pt\n",
            );
            v.file(UNSAFE_INTERRUPTS, "N\n");
            v.file(PROC_DEVICES, "Character devices:\n  1 mem\n 10 misc\n240 vfio-dev\n241 vfio\n\nBlock devices:\n  8 sd\n");
            v.function(GPU, Some(VFIO_PCI_DRIVER), GROUP, "0x030000");
            v.function(GPU_AUDIO, Some(VFIO_PCI_DRIVER), GROUP, "0x040300");
            v.function(ROOT_PORT, Some("pcieport"), GROUP, "0x060400");
            v.function(NIC, Some("igb"), 2, "0x020000");
            v.file(
                &format!("{SYS_PCI_DEVICES}/{GPU}/reset_method"),
                "flr bus\n",
            );
            v.dir(
                &format!("{SYS_IOMMU_GROUPS}/{GROUP}/devices"),
                &[ROOT_PORT, GPU, GPU_AUDIO],
            );
            v.put_node(
                VFIO_CONTAINER,
                NodeInfo {
                    char_major: Some(10),
                    uid: 0,
                    gid: 0,
                    mode: 0o666,
                },
            );
            v.put_node(&group_node(GROUP), free_node());
            v
        }
    }

    fn free_node() -> NodeInfo {
        NodeInfo {
            char_major: Some(VFIO_MAJOR),
            uid: 0,
            gid: 0,
            mode: 0o600,
        }
    }

    fn group_node(group: u32) -> String {
        format!("{DEV_VFIO}/{group}")
    }

    impl VfioView for View {
        fn read_link(&self, path: &Path) -> Option<PathBuf> {
            self.links.get(path).cloned()
        }
        fn read_to_string(&self, path: &Path) -> Option<String> {
            self.files.get(path).cloned()
        }
        fn list(&self, path: &Path) -> Option<Vec<String>> {
            if let Some(names) = self.dirs.get(path) {
                return Some(names.clone());
            }
            // A directory of device nodes lists the nodes put in it, as a
            // real one would.
            let names: Vec<String> = self
                .nodes
                .keys()
                .filter(|p| p.parent() == Some(path))
                .filter_map(|p| Some(p.file_name()?.to_string_lossy().into_owned()))
                .collect();
            (!names.is_empty()).then_some(names)
        }
        fn node(&self, path: &Path) -> Option<NodeInfo> {
            self.nodes.get(path).copied()
        }
    }

    fn joined(problems: &[String]) -> String {
        problems.join("; ")
    }

    // ------------------------------------------------------------ addresses

    #[test]
    fn a_pci_address_is_domain_bus_device_function_in_lowercase_hex() {
        for good in [GPU, "ffff:ff:1f.7", "0001:3a:00.0"] {
            assert!(valid_address(good), "{good}");
        }
        for bad in [
            "",
            "01:00.0",
            "0000:01:00",
            "0000:01:00.8",
            "0000:01:20.0",
            "0000:01:00.0 ",
            "0000:01:0G.0",
            "0000:1:00.0",
            "0000:01:00.0/../..",
            "0000:AB:00.0",
        ] {
            assert!(!valid_address(bad), "{bad:?}");
        }
    }

    // ------------------------------------------------------------ host-wide

    #[test]
    fn a_good_host_has_no_host_problems() {
        assert!(host_problems(&View::good()).is_empty());
    }

    #[test]
    fn no_iommu_groups_is_a_host_problem() {
        let mut v = View::good();
        v.dir(SYS_IOMMU_GROUPS, &[]);
        let p = joined(&host_problems(&v));
        assert!(p.contains("no IOMMU"), "{p}");
    }

    /// Passthrough guides recommend the ACS override; it splits groups the
    /// hardware does not isolate, so the group check would pass on a group
    /// that is not one.
    #[test]
    fn the_acs_override_is_a_host_problem() {
        let mut v = View::good();
        v.file(
            PROC_CMDLINE,
            "root=/dev/sda1 intel_iommu=on pcie_acs_override=downstream,multifunction\n",
        );
        let p = joined(&host_problems(&v));
        assert!(p.contains("pcie_acs_override"), "{p}");
    }

    #[test]
    fn unsafe_interrupts_are_a_host_problem() {
        let mut v = View::good();
        v.file(UNSAFE_INTERRUPTS, "Y\n");
        let p = joined(&host_problems(&v));
        assert!(p.contains("allow_unsafe_interrupts"), "{p}");
    }

    #[test]
    fn a_missing_container_is_a_host_problem() {
        let mut v = View::good();
        v.nodes.remove(Path::new(VFIO_CONTAINER));
        let p = joined(&host_problems(&v));
        assert!(p.contains(VFIO_CONTAINER), "{p}");
    }

    // ----------------------------------------------------------- one device

    #[test]
    fn a_good_device_is_usable_and_free() {
        let d = check_device(&View::good(), GPU, &guests()).unwrap();
        assert_eq!(
            d,
            Device {
                address: GPU.into(),
                group: GROUP,
                vendor_device: Some("10de:2684".into()),
                node: GroupNode::Free,
            }
        );
    }

    #[test]
    fn a_device_that_does_not_exist_is_refused() {
        let p = joined(&check_device(&View::good(), "0000:09:00.0", &guests()).unwrap_err());
        assert!(p.contains("no such PCI device"), "{p}");
    }

    #[test]
    fn a_device_off_vfio_pci_is_refused() {
        let mut v = View::good();
        v.link(
            &format!("{SYS_PCI_DEVICES}/{GPU}/driver"),
            "../../../bus/pci/drivers/nvidia",
        );
        let p = joined(&check_device(&v, GPU, &guests()).unwrap_err());
        assert!(p.contains("bound to nvidia"), "{p}");
    }

    #[test]
    fn an_unbound_device_is_refused() {
        let mut v = View::good();
        v.links
            .remove(Path::new(&format!("{SYS_PCI_DEVICES}/{GPU}/driver")));
        let p = joined(&check_device(&v, GPU, &guests()).unwrap_err());
        assert!(p.contains("not bound to vfio-pci"), "{p}");
    }

    #[test]
    fn a_device_without_a_reset_method_is_refused() {
        for reset in [None, Some("\n")] {
            let mut v = View::good();
            let path = format!("{SYS_PCI_DEVICES}/{GPU}/reset_method");
            match reset {
                None => {
                    v.files.remove(Path::new(&path));
                }
                Some(text) => v.file(&path, text),
            }
            let p = joined(&check_device(&v, GPU, &guests()).unwrap_err());
            assert!(p.contains("no reset method"), "{reset:?}: {p}");
        }
    }

    /// Another endpoint in the group on a host driver could be reached by
    /// the device's DMA: the group is not viable.
    #[test]
    fn a_group_with_an_endpoint_on_a_host_driver_is_refused() {
        let mut v = View::good();
        v.link(
            &format!("{SYS_PCI_DEVICES}/{GPU_AUDIO}/driver"),
            "../../../bus/pci/drivers/snd_hda_intel",
        );
        let p = joined(&check_device(&v, GPU, &guests()).unwrap_err());
        assert!(p.contains(GPU_AUDIO) && p.contains("snd_hda_intel"), "{p}");
    }

    /// A PCI bridge in the group is fine on its own driver: the kernel
    /// treats the group as viable, and #190's GPU shares its group with its
    /// root port.
    #[test]
    fn a_bridge_in_the_group_is_allowed() {
        assert!(check_device(&View::good(), GPU, &guests()).is_ok());
    }

    /// An endpoint bound to nothing cannot be driven by the host either.
    #[test]
    fn an_unbound_endpoint_in_the_group_is_allowed() {
        let mut v = View::good();
        v.links
            .remove(Path::new(&format!("{SYS_PCI_DEVICES}/{GPU_AUDIO}/driver")));
        assert!(check_device(&v, GPU, &guests()).is_ok());
    }

    #[test]
    fn a_missing_group_node_is_refused() {
        let mut v = View::good();
        v.nodes.remove(Path::new(&group_node(GROUP)));
        let p = joined(&check_device(&v, GPU, &guests()).unwrap_err());
        assert!(p.contains(&group_node(GROUP)), "{p}");
    }

    #[test]
    fn a_group_node_that_is_not_a_vfio_character_device_is_refused() {
        for major in [None, Some(10)] {
            let mut v = View::good();
            v.put_node(
                &group_node(GROUP),
                NodeInfo {
                    char_major: major,
                    ..free_node()
                },
            );
            let p = joined(&check_device(&v, GPU, &guests()).unwrap_err());
            assert!(p.contains("not a vfio character device"), "{major:?}: {p}");
        }
    }

    /// A udev rule making group nodes `root:kvm 0660` opens every group to
    /// every guest VMM: refused, not shared.
    #[test]
    fn a_group_node_open_to_a_group_is_refused() {
        let mut v = View::good();
        v.put_node(
            &group_node(GROUP),
            NodeInfo {
                gid: 993,
                mode: 0o660,
                ..free_node()
            },
        );
        let p = joined(&check_device(&v, GPU, &guests()).unwrap_err());
        assert!(p.contains("root:993 0660"), "{p}");
    }

    #[test]
    fn a_group_node_held_by_a_guest_uid_is_usable_and_held() {
        let mut v = View::good();
        v.put_node(
            &group_node(GROUP),
            NodeInfo {
                uid: GUEST_UID,
                gid: GUEST_UID,
                ..free_node()
            },
        );
        let d = check_device(&v, GPU, &guests()).unwrap();
        assert_eq!(d.node, GroupNode::Held(GUEST_UID));
    }

    /// Ownership by anyone else (libvirt's `<hostdev>`, a uid outside the
    /// guest range, a mode wider than 0600) means another tool manages it.
    #[test]
    fn a_group_node_owned_by_someone_else_is_refused() {
        for info in [
            NodeInfo {
                uid: 64055,
                gid: 64055,
                ..free_node()
            },
            NodeInfo {
                uid: GUEST_UID,
                gid: 0,
                ..free_node()
            },
            NodeInfo {
                uid: GUEST_UID,
                gid: GUEST_UID,
                mode: 0o660,
                ..free_node()
            },
            NodeInfo {
                mode: 0o666,
                ..free_node()
            },
        ] {
            let mut v = View::good();
            v.put_node(&group_node(GROUP), info);
            let p = joined(&check_device(&v, GPU, &guests()).unwrap_err());
            assert!(p.contains("managed by something else"), "{info:?}: {p}");
        }
    }

    /// A malformed address is refused before any path is built from it.
    #[test]
    fn a_malformed_address_is_refused_without_touching_sysfs() {
        let p = joined(&check_device(&View::default(), "../../etc", &guests()).unwrap_err());
        assert!(p.contains("not a PCI address"), "{p}");
    }

    // -------------------------------------------------------------- classes

    fn classes(entries: &[(&str, &[&str])]) -> BTreeMap<String, Vec<String>> {
        entries
            .iter()
            .map(|(n, a)| {
                (
                    (*n).to_string(),
                    a.iter().map(|s| (*s).to_string()).collect(),
                )
            })
            .collect()
    }

    #[test]
    fn a_good_class_reports_its_usable_devices() {
        let r = check_classes(&View::good(), &classes(&[("gpu", &[GPU])]), &guests());
        assert!(r["gpu"].problems.is_empty(), "{:?}", r["gpu"].problems);
        assert_eq!(r["gpu"].usable.len(), 1);
    }

    /// A host problem leaves every class with nothing usable.
    #[test]
    fn a_host_problem_makes_every_class_unusable() {
        let mut v = View::good();
        v.file(UNSAFE_INTERRUPTS, "Y\n");
        let r = check_classes(&v, &classes(&[("gpu", &[GPU])]), &guests());
        assert!(r["gpu"].usable.is_empty());
        assert!(joined(&r["gpu"].problems).contains("allow_unsafe_interrupts"));
    }

    /// Two declared devices in one group would be one unit of assignment
    /// given twice: both are refused.
    #[test]
    fn two_declared_devices_in_one_group_are_both_refused() {
        let r = check_classes(
            &View::good(),
            &classes(&[("gpu", &[GPU]), ("audio", &[GPU_AUDIO])]),
            &guests(),
        );
        for class in ["gpu", "audio"] {
            assert!(r[class].usable.is_empty(), "{class}");
            assert!(
                joined(&r[class].problems).contains("share IOMMU group 1"),
                "{class}: {:?}",
                r[class].problems
            );
        }
    }

    /// One bad device does not take its class's good ones with it.
    #[test]
    fn a_class_keeps_its_good_devices_and_names_its_bad_ones() {
        let r = check_classes(
            &View::good(),
            &classes(&[("gpu", &[GPU, "0000:09:00.0"])]),
            &guests(),
        );
        assert_eq!(r["gpu"].usable.len(), 1);
        assert!(joined(&r["gpu"].problems).contains("0000:09:00.0"));
    }
    // ------------------------------------------------------------ the grant

    const OTHER_GPU: &str = "0000:41:00.0";
    const OTHER_GROUP: u32 = 30;
    const OTHER_GUEST: u32 = 2_000_002;

    fn held_by(uid: u32) -> NodeInfo {
        NodeInfo {
            char_major: Some(VFIO_MAJOR),
            uid,
            gid: uid,
            mode: 0o600,
        }
    }

    /// `good()` plus a second GPU, alone in its own group, on `vfio-pci`.
    fn two_gpus() -> View {
        let mut v = View::good();
        v.function(OTHER_GPU, Some(VFIO_PCI_DRIVER), OTHER_GROUP, "0x030000");
        v.file(
            &format!("{SYS_PCI_DEVICES}/{OTHER_GPU}/reset_method"),
            "flr\n",
        );
        v.dir(
            &format!("{SYS_IOMMU_GROUPS}/{OTHER_GROUP}/devices"),
            &[OTHER_GPU],
        );
        v.put_node(&group_node(OTHER_GROUP), free_node());
        v
    }

    fn gpu_classes() -> BTreeMap<String, Vec<String>> {
        classes(&[("gpu", &[GPU, OTHER_GPU])])
    }

    #[test]
    fn a_request_is_one_address_line() {
        assert_eq!(parse_request("address=0000:01:00.0\n"), Ok(GPU.to_string()));
        assert_eq!(parse_request("address=0000:01:00.0"), Ok(GPU.to_string()));
        assert_eq!(request_body(GPU), "address=0000:01:00.0\n");
        assert_eq!(parse_request(&request_body(GPU)), Ok(GPU.to_string()));
    }

    /// Root reads this file: anything but exactly one well-formed line is
    /// refused, never interpreted.
    #[test]
    fn anything_else_in_a_request_is_refused() {
        for bad in [
            "",
            "\n",
            "0000:01:00.0\n",
            "address=\n",
            "address=0000:01:00.0\naddress=0000:41:00.0\n",
            "address=0000:01:00.0\n\n",
            "address = 0000:01:00.0\n",
            " address=0000:01:00.0\n",
            "address=0000:01:00.0 \n",
            "address=0000:01:00.0/../../..\n",
            "address=0000:01:00.0\r\n",
            "device=0000:01:00.0\n",
            "uid=0\naddress=0000:01:00.0\n",
        ] {
            assert!(parse_request(bad).is_err(), "accepted {bad:?}");
        }
        let long = format!("address={}\n", "0".repeat(MAX_REQUEST_BYTES));
        assert!(parse_request(&long).is_err());
    }

    #[test]
    fn a_free_declared_device_is_granted() {
        assert_eq!(
            decide_grant(&two_gpus(), &gpu_classes(), &guests(), GUEST_UID, GPU),
            Ok(Grant::Change {
                node: PathBuf::from(group_node(GROUP)),
                group: GROUP,
            })
        );
    }

    /// Every start re-grants (ADR-0136 Decision 8): a node this uid already
    /// holds is left as it is.
    #[test]
    fn a_device_the_uid_already_holds_is_kept() {
        let mut v = two_gpus();
        v.put_node(&group_node(GROUP), held_by(GUEST_UID));
        assert_eq!(
            decide_grant(&v, &gpu_classes(), &guests(), GUEST_UID, GPU),
            Ok(Grant::AlreadyHeld {
                node: PathBuf::from(group_node(GROUP)),
                group: GROUP,
            })
        );
    }

    /// The node's owner is the host-side lock: no uid takes a group
    /// another holds, whatever the provider asked.
    #[test]
    fn a_device_another_guest_holds_is_refused() {
        let mut v = two_gpus();
        v.put_node(&group_node(GROUP), held_by(OTHER_GUEST));
        let e = decide_grant(&v, &gpu_classes(), &guests(), GUEST_UID, GPU).unwrap_err();
        assert!(e.contains("held by guest uid 2000002"), "{e}");
    }

    #[test]
    fn a_uid_outside_the_guest_range_is_refused() {
        for uid in [0, 1000, 1_999_999, 2_001_000] {
            let e = decide_grant(&two_gpus(), &gpu_classes(), &guests(), uid, GPU).unwrap_err();
            assert!(e.contains("not a guest uid"), "{uid}: {e}");
        }
    }

    #[test]
    fn an_undeclared_device_is_refused() {
        let e = decide_grant(
            &two_gpus(),
            &classes(&[("gpu", &[GPU])]),
            &guests(),
            GUEST_UID,
            OTHER_GPU,
        )
        .unwrap_err();
        assert!(e.contains("not declared"), "{e}");
    }

    /// The checks run again at grant time: a device that went bad since
    /// install is not handed out.
    #[test]
    fn a_declared_device_that_now_fails_its_checks_is_refused() {
        let mut v = two_gpus();
        v.link(
            &format!("{SYS_PCI_DEVICES}/{GPU}/driver"),
            "../../../bus/pci/drivers/nvidia",
        );
        let e = decide_grant(&v, &gpu_classes(), &guests(), GUEST_UID, GPU).unwrap_err();
        assert!(e.contains("bound to nvidia"), "{e}");
    }

    /// One group per guest for now.
    #[test]
    fn a_uid_that_holds_another_group_is_refused() {
        let mut v = two_gpus();
        v.put_node(&group_node(OTHER_GROUP), held_by(GUEST_UID));
        let e = decide_grant(&v, &gpu_classes(), &guests(), GUEST_UID, GPU).unwrap_err();
        assert!(e.contains("already holds"), "{e}");
    }

    /// Release returns every VFIO group node this uid owns, declared or not:
    /// a device removed from the config while a guest held it must not leave
    /// its node with the uid for the next machine given it (review #2).
    #[test]
    fn release_finds_every_group_node_this_uid_owns() {
        let mut v = two_gpus();
        v.put_node(&group_node(GROUP), held_by(GUEST_UID));
        v.put_node(&group_node(OTHER_GROUP), held_by(OTHER_GUEST));
        v.put_node(&group_node(7), held_by(GUEST_UID));
        v.link(
            &format!("{SYS_PCI_DEVICES}/{GPU}/driver"),
            "../../../bus/pci/drivers/nvidia",
        );
        assert_eq!(
            held_nodes(&v, GUEST_UID),
            vec![
                PathBuf::from(group_node(GROUP)),
                PathBuf::from(group_node(7))
            ]
        );
        assert!(held_nodes(&v, 2_000_009).is_empty());
    }

    /// Every group node and its owner, from `/dev/vfio`: the container, the
    /// `devices` directory and anything that is not a VFIO character device
    /// are skipped.
    #[test]
    fn group_nodes_lists_every_vfio_group_node_and_its_owner() {
        let mut v = two_gpus();
        v.put_node(&group_node(7), held_by(GUEST_UID));
        v.put_node(
            &group_node(9),
            NodeInfo {
                char_major: Some(1),
                uid: GUEST_UID,
                gid: GUEST_UID,
                mode: 0o600,
            },
        );
        let nodes = group_nodes(&v);
        assert_eq!(nodes.get(&GROUP).map(|n| n.uid), Some(0));
        assert_eq!(nodes.get(&7).map(|n| n.uid), Some(GUEST_UID));
        assert_eq!(nodes.get(&OTHER_GROUP).map(|n| n.uid), Some(0));
        assert!(!nodes.contains_key(&9), "not a VFIO node");
        assert_eq!(nodes.len(), 3);
        assert_eq!(group_holders(&v, &guests()), BTreeSet::from([GUEST_UID]));
    }

    /// One group per guest counts undeclared groups too.
    #[test]
    fn a_uid_that_holds_an_undeclared_group_is_refused() {
        let mut v = two_gpus();
        v.put_node(&group_node(7), held_by(GUEST_UID));
        let e = decide_grant(&v, &gpu_classes(), &guests(), GUEST_UID, GPU).unwrap_err();
        assert!(e.contains("already holds"), "{e}");
    }

    #[test]
    fn the_vfio_major_comes_from_proc_devices() {
        assert_eq!(vfio_major(&View::good()), Some(VFIO_MAJOR));
        assert_eq!(vfio_major(&View::default()), None);
    }
}
