// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `types.rs`.

#[cfg(test)]
mod tests {
    use super::super::*;
    use std::path::PathBuf;

    fn plan() -> GuestPlan {
        GuestPlan {
            firmware: PathBuf::from("/opt/banlieue/firmware/ch-97eeb7b09/CLOUDHV.fd"),
            boot_vcpus: 2,
            max_vcpus: 4,
            memory_mib: 4096,
            hugepages: false,
            disks: vec![
                PlannedDisk {
                    id: "os".into(),
                    path: PathBuf::from("/srv/banlieue/ch/m/os.raw"),
                    readonly: false,
                },
                PlannedDisk {
                    id: "seed".into(),
                    path: PathBuf::from("/srv/banlieue/ch/m/seed.iso"),
                    readonly: true,
                },
            ],
            nics: vec![PlannedNic {
                id: "eth0".into(),
                tap: "bch0f3c9a1e00".into(),
                mac: "52:54:00:12:34:56".into(),
            }],
            devices: vec![],
            tpm_socket: None,
            vsock_socket: None,
            system_uuid: None,
            serial_file: PathBuf::from("/srv/banlieue/ch/m/serial.log"),
            landlock: true,
        }
    }

    fn config() -> serde_json::Value {
        serde_json::to_value(VmConfigRequest::for_guest(&plan())).unwrap()
    }

    // ------------------------------------------------------------------
    // Invariants the caller cannot opt out of (ADR-0061 Decision 4)
    // ------------------------------------------------------------------

    /// An auto-detected raw image has sector-0 writes disabled (trial
    /// finding), so every disk says `Raw` explicitly.
    #[test]
    fn every_disk_is_explicitly_raw() {
        let c = config();
        let disks = c["disks"].as_array().unwrap();
        assert_eq!(disks.len(), 2);
        for d in disks {
            assert_eq!(d["image_type"], "Raw", "{d}");
        }
    }

    /// Nested virtualization defaults to ON in v53 (trial finding). The plan
    /// has no field for it, and the request always says false.
    #[test]
    fn nested_virtualization_is_always_off() {
        assert_eq!(config()["cpus"]["nested"], false);
    }

    /// A first boot that generates keys with a starved entropy pool looks
    /// like a hang.
    #[test]
    fn every_vm_gets_virtio_rng() {
        assert_eq!(config()["rng"]["src"], "/dev/urandom");
    }

    #[test]
    fn serial_goes_to_the_planned_file_and_the_console_is_off() {
        let c = config();
        assert_eq!(c["serial"]["mode"], "File");
        assert_eq!(c["serial"]["file"], "/srv/banlieue/ch/m/serial.log");
        assert_eq!(c["console"]["mode"], "Off");
    }

    // ------------------------------------------------------------------
    // What the plan carries
    // ------------------------------------------------------------------

    #[test]
    fn firmware_is_the_payload() {
        assert_eq!(
            config()["payload"]["firmware"],
            "/opt/banlieue/firmware/ch-97eeb7b09/CLOUDHV.fd"
        );
    }

    #[test]
    fn vcpus_and_memory_are_carried() {
        let c = config();
        assert_eq!(c["cpus"]["boot_vcpus"], 2);
        assert_eq!(c["cpus"]["max_vcpus"], 4);
        assert_eq!(c["memory"]["size"], 4096_u64 * 1024 * 1024);
        assert_eq!(c["memory"]["hugepages"], false);
    }

    /// The VMM rejects `max < boot`. The plan cannot produce it.
    #[test]
    fn max_vcpus_is_never_below_boot() {
        let mut p = plan();
        p.max_vcpus = 1;
        let c = serde_json::to_value(VmConfigRequest::for_guest(&p)).unwrap();
        assert_eq!(c["cpus"]["max_vcpus"], 2);
    }

    /// Disk order is boot order (roadmap 09 Gotchas); the request keeps the
    /// plan's order exactly.
    #[test]
    fn disk_order_is_preserved() {
        let c = config();
        assert_eq!(c["disks"][0]["id"], "os");
        assert_eq!(c["disks"][0]["readonly"], false);
        assert_eq!(c["disks"][1]["id"], "seed");
        assert_eq!(c["disks"][1]["readonly"], true);
    }

    #[test]
    fn nics_carry_tap_mac_and_id() {
        let c = config();
        assert_eq!(c["net"][0]["tap"], "bch0f3c9a1e00");
        assert_eq!(c["net"][0]["mac"], "52:54:00:12:34:56");
        assert_eq!(c["net"][0]["id"], "eth0");
    }

    /// v53 reads a tap's flags from sysfs when it opens it, and Landlock
    /// denies that unless allowed: the NIC then fails to open. Each tap's
    /// own sysfs directory is allowed, read-only, and nothing wider.
    #[test]
    fn landlock_allows_reading_each_taps_sysfs_directory_only() {
        let c = config();
        assert_eq!(
            c["landlock_rules"],
            serde_json::json!([{"path": "/sys/devices/virtual/net/bch0f3c9a1e00", "access": "r"}])
        );
        let mut p = plan();
        p.landlock = false;
        let off = serde_json::to_value(VmConfigRequest::for_guest(&p)).unwrap();
        assert!(off.get("landlock_rules").is_none());
    }

    #[test]
    fn tpm_is_absent_without_a_socket_and_present_with_one() {
        assert!(config().get("tpm").is_none());
        let mut p = plan();
        p.tpm_socket = Some(PathBuf::from("/run/banlieue/ch/m/swtpm.sock"));
        let c = serde_json::to_value(VmConfigRequest::for_guest(&p)).unwrap();
        assert_eq!(c["tpm"]["socket"], "/run/banlieue/ch/m/swtpm.sock");
    }

    /// ADR-0065 Decision 5: hybrid vsock, a guest CID and the host-side
    /// Unix socket; absent without one.
    #[test]
    fn vsock_is_absent_without_a_socket_and_present_with_one() {
        assert!(config().get("vsock").is_none());
        let mut p = plan();
        p.vsock_socket = Some(PathBuf::from("/run/banlieue/ch/m/vsock.sock"));
        let c = serde_json::to_value(VmConfigRequest::for_guest(&p)).unwrap();
        assert_eq!(c["vsock"]["socket"], "/run/banlieue/ch/m/vsock.sock");
        assert_eq!(c["vsock"]["cid"], VSOCK_GUEST_CID);
    }

    /// The SMBIOS system UUID: without one the VMM writes zeros, which Linux
    /// drops, so the guest has no `/sys/class/dmi/id/product_uuid`.
    #[test]
    fn platform_carries_the_system_uuid_and_is_absent_without_one() {
        assert!(config().get("platform").is_none());
        let mut p = plan();
        p.system_uuid = Some("0f3c9a1e-5b7d-4e2a-9c11-3f2b7a5d9e01".into());
        let c = serde_json::to_value(VmConfigRequest::for_guest(&p)).unwrap();
        assert_eq!(
            c["platform"],
            serde_json::json!({"system_uuid": "0f3c9a1e-5b7d-4e2a-9c11-3f2b7a5d9e01"})
        );
    }

    /// A reboot recreates the vsock device, which unlinks its socket and
    /// binds it again. Cloud Hypervisor's own Landlock rule lets it create a
    /// socket in that directory but not remove one, so the bind then fails
    /// with `Address in use` and the VMM exits. A write rule on the socket's
    /// own directory lets the unlink through, and nothing wider.
    #[test]
    fn landlock_lets_the_vmm_replace_its_vsock_socket_in_its_own_directory() {
        let mut p = plan();
        p.vsock_socket = Some(PathBuf::from("/run/banlieue/ch/m/vsock/vsock.sock"));
        let c = serde_json::to_value(VmConfigRequest::for_guest(&p)).unwrap();
        assert_eq!(
            c["landlock_rules"],
            serde_json::json!([
                {"path": "/sys/devices/virtual/net/bch0f3c9a1e00", "access": "r"},
                {"path": "/run/banlieue/ch/m/vsock", "access": "w"},
            ])
        );
        assert!(p.vmm_can_unlink_vsock());
    }

    /// A guest with no vsock needs no rule for one, and without Landlock
    /// nothing stops the unlink.
    #[test]
    fn the_vsock_rule_needs_a_vsock_and_landlock() {
        assert!(!config()["landlock_rules"].to_string().contains("vsock"));
        let mut p = plan();
        p.landlock = false;
        p.vsock_socket = Some(PathBuf::from("/run/banlieue/ch/m/vsock/vsock.sock"));
        assert!(p.vmm_can_unlink_vsock());
    }

    /// The VMM reports the vsock it runs with: the provider follows it for a
    /// guest created before the socket had a directory of its own.
    #[test]
    fn a_vm_info_names_its_vsock_socket() {
        let json = serde_json::json!({
            "config": { "vsock": { "id": "_vsock0", "cid": 3,
                "socket": "/run/banlieue/ch/2000003/vsock.sock", "socket_type": "Stream" } },
            "state": "Running",
        });
        let info: VmInfo = serde_json::from_value(json).unwrap();
        assert_eq!(
            info.config.vsock.map(|v| v.socket),
            Some(PathBuf::from("/run/banlieue/ch/2000003/vsock.sock"))
        );
    }

    #[test]
    fn landlock_follows_the_plan() {
        assert_eq!(config()["landlock_enable"], true);
        let mut p = plan();
        p.landlock = false;
        let c = serde_json::to_value(VmConfigRequest::for_guest(&p)).unwrap();
        assert_eq!(c["landlock_enable"], false);
    }

    // ------------------------------------------------------------------
    // Responses from a real VMM
    // ------------------------------------------------------------------

    #[test]
    fn a_real_vm_info_decodes() {
        let info: VmInfo =
            serde_json::from_str(include_str!("../tests/fixtures/vm-info-created-v55.0.json"))
                .expect("real vm.info must decode");
        assert_eq!(info.state, VmState::Created);
        assert_eq!(info.config.disks.len(), 1);
        assert_eq!(info.config.disks[0].id.as_deref(), Some("os"));
        assert_eq!(info.config.disks[0].image_type, Some(ImageType::Raw));
        assert_eq!(info.config.cpus.as_ref().map(|c| c.nested), Some(false));
    }

    /// A VM's taps and their host-side MACs, which a move hands to the destination before its
    /// VMM restores them (ADR-0127). Shaped as v53 serializes a `NetConfig`.
    #[test]
    fn a_vm_info_names_each_tap_and_its_host_mac() {
        let json = serde_json::json!({
            "config": { "net": [
                { "tap": "bch5c100752380", "mac": "02:6e:46:02:b6:00",
                  "host_mac": "ca:b6:76:ca:fc:c6", "num_queues": 2 },
                { "tap": null, "mac": "02:6e:46:02:b6:01" },
            ]},
            "state": "Running",
        });
        let info: VmInfo = serde_json::from_value(json).unwrap();
        assert_eq!(info.config.net.len(), 2);
        assert_eq!(info.config.net[0].tap.as_deref(), Some("bch5c100752380"));
        assert_eq!(
            info.config.net[0].host_mac(),
            Some([0xca, 0xb6, 0x76, 0xca, 0xfc, 0xc6])
        );
        assert_eq!(info.config.net[1].host_mac(), None);
    }

    #[test]
    fn a_malformed_host_mac_reads_as_none() {
        for bad in [
            "",
            "ca:b6:76:ca:fc",
            "ca:b6:76:ca:fc:c6:00",
            "zz:b6:76:ca:fc:c6",
        ] {
            let n: NetConfig =
                serde_json::from_value(serde_json::json!({ "host_mac": bad })).unwrap();
            assert_eq!(n.host_mac(), None, "{bad:?}");
        }
    }

    /// Newer VMMs add fields and states. Decoding must not break on either.
    #[test]
    fn unknown_fields_and_states_are_tolerated() {
        let json = serde_json::json!({
            "config": { "payload": {}, "something_new": 1 },
            "state": "Hibernating",
        });
        let info: VmInfo = serde_json::from_value(json).unwrap();
        assert_eq!(info.state, VmState::Unknown);
    }
    // ------------------------------------------------------------------
    // PCI passthrough (ADR-0136)
    // ------------------------------------------------------------------

    fn with_gpu() -> GuestPlan {
        let mut p = plan();
        p.devices = vec![PlannedDevice {
            id: "gpu0".into(),
            path: PathBuf::from("/sys/bus/pci/devices/0000:01:00.0"),
        }];
        p
    }

    #[test]
    fn a_device_is_sent_by_id_and_sysfs_path() {
        let c = serde_json::to_value(VmConfigRequest::for_guest(&with_gpu())).unwrap();
        assert_eq!(
            c["devices"],
            serde_json::json!([{"id": "gpu0", "path": "/sys/bus/pci/devices/0000:01:00.0"}])
        );
        assert!(config().get("devices").is_none(), "absent without a device");
    }

    /// banlieue adds no Landlock rule for a device: on v55.0 the VMM's own
    /// rule covers the device and its group (ADR-0136 Decision 7).
    #[test]
    fn a_device_adds_no_landlock_rule() {
        let c = serde_json::to_value(VmConfigRequest::for_guest(&with_gpu())).unwrap();
        assert_eq!(c["landlock_rules"], config()["landlock_rules"]);
        assert_eq!(c["landlock_enable"], true);
    }
}
