// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `plan.rs`.

#[cfg(test)]
mod tests {
    use super::super::*;
    use crate::host_config::HostConfig;
    use crate::test_fixtures;
    use banlieue_api::infrastructure::{
        ChBootSource, ChBootSourceKind, CloudHypervisorMachineSpec,
    };
    use std::collections::BTreeSet;
    use std::path::Path;

    const UID: &str = "0f3c9a1e-5b7d-4e2a-9c11-3f2b7a5d9e01";

    const MACHINE_NAME: &str = "m1";
    const HOST_UID: u32 = 2_000_007;

    /// The shared host, with the firmware path and the uid range these
    /// tests assert on.
    fn config() -> HostConfig {
        let mut c = test_fixtures::config();
        c.vmm.firmware = "/opt/banlieue/firmware/ch-97eeb7b09/CLOUDHV.fd".into();
        c.guests.uid_count = 10000;
        c
    }

    /// The shared machine, with the memory, image and user-data these tests
    /// assert on.
    fn spec() -> CloudHypervisorMachineSpec {
        let mut s = test_fixtures::spec();
        s.memory.size_mi_b = 4096;
        s.boot_source.image = "kairos-ubuntu-2404.raw".into();
        s.user_data = Some("#cloud-config\n".into());
        s
    }

    fn plan() -> MachinePlan {
        plan_machine(UID, MACHINE_NAME, "ch-a", &spec(), &config(), HOST_UID).expect("plan")
    }

    // ------------------------------------------------------------------
    // Names — every host object traces back to one machine (ADR-0062 D2)
    // ------------------------------------------------------------------

    /// Instances of the root-owned templates, keyed by the guest's host uid:
    /// the provider names an instance, never what it runs.
    #[test]
    fn units_are_template_instances_keyed_by_the_guest_uid() {
        assert_eq!(plan().unit, format!("banlieue-ch@{HOST_UID}.service"));
        let t = tpm_plan();
        let tpm = t.tpm.as_ref().unwrap();
        assert_eq!(tpm.unit, format!("banlieue-swtpm@{HOST_UID}.service"));
        assert_eq!(
            tpm.setup_unit,
            format!("banlieue-swtpm-setup@{HOST_UID}.service")
        );
    }

    /// Every unit the provider starts has a template file in deploy/, which
    /// the bootstrap installs; a name with no template is a unit systemd
    /// cannot load. (What polkit allows is `scripts/test-cloud-hypervisor-polkit.js`.)
    #[test]
    fn every_unit_the_provider_starts_has_an_installed_template() {
        let t = tpm_plan();
        let tpm = t.tpm.as_ref().unwrap();
        let import = crate::vmimage::import_unit_name(UID).unwrap();
        let host = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../deploy/provider-cloud-hypervisor/host"
        );
        for unit in [&plan().unit, &tpm.unit, &tpm.setup_unit, &import] {
            let (template, _) = unit.split_once('@').expect("an instance");
            let file = Path::new(host).join(format!("{template}@.service"));
            assert!(file.is_file(), "{unit}: no {}", file.display());
        }
    }

    /// Linux interface names are at most 15 characters.
    #[test]
    fn tap_names_fit_ifnamsiz_and_are_per_nic() {
        let p = plan();
        assert_eq!(p.nics.len(), 1);
        let tap = &p.nics[0].tap;
        assert!(tap.len() <= crate::host_config::MAX_INTERFACE_NAME, "{tap}");
        assert!(tap.starts_with("bch"), "{tap}");
        assert_eq!(tap, "bch0f3c9a1e5b0");
    }

    /// ADR-0144 Decision 3: a class declared with `isolate_ports` makes its
    /// NIC's tap isolated; a plain class does not. Resolved on the host.
    #[test]
    fn a_nic_on_an_isolating_class_is_planned_isolated_and_others_are_not() {
        assert!(!plan().nics[0].isolate, "lan is a plain bridge");
        let mut c = config();
        c.network_classes.insert(
            "sandbox".into(),
            crate::host_config::NetworkClass::Table(crate::host_config::NetworkClassTable {
                bridge: "br1".into(),
                isolate_ports: true,
            }),
        );
        let mut s = spec();
        s.nics[0].network_class = "sandbox".into();
        let p = plan_machine(UID, MACHINE_NAME, "ch-a", &s, &c, HOST_UID).expect("plan");
        assert!(p.nics[0].isolate);
        assert_eq!(p.nics[0].bridge, "br1");
        assert_eq!(p.nics[0].network_class, "sandbox");
    }

    #[test]
    fn the_nic_resolves_its_bridge_from_the_host_config() {
        assert_eq!(plan().nics[0].bridge, "br0");
    }

    /// A derived MAC is locally administered and unicast, and the same on
    /// every reconcile, so the guest keeps its address across restarts.
    #[test]
    fn a_derived_mac_is_stable_local_and_unicast() {
        let mac = plan().nics[0].mac.clone();
        assert_eq!(mac, plan().nics[0].mac);
        let first = u8::from_str_radix(&mac[0..2], 16).unwrap();
        assert_eq!(first & 0b10, 0b10, "locally administered: {mac}");
        assert_eq!(first & 0b01, 0, "unicast: {mac}");
        assert_eq!(mac.split(':').count(), 6);
    }

    #[test]
    fn two_nics_get_different_taps_and_macs() {
        let mut s = spec();
        let mut second = s.nics[0].clone();
        second.name = "eth1".into();
        s.nics.push(second);
        let p = plan_machine(UID, MACHINE_NAME, "ch-a", &s, &config(), HOST_UID).unwrap();
        assert_ne!(p.nics[0].tap, p.nics[1].tap);
        assert_ne!(p.nics[0].mac, p.nics[1].mac);
    }

    #[test]
    fn an_explicit_mac_is_used_as_given() {
        let mut s = spec();
        s.nics[0].mac_address = Some("52:54:00:ab:cd:ef".into());
        let p = plan_machine(UID, MACHINE_NAME, "ch-a", &s, &config(), HOST_UID).unwrap();
        assert_eq!(p.nics[0].mac, "52:54:00:ab:cd:ef");
    }

    // ------------------------------------------------------------------
    // Paths
    // ------------------------------------------------------------------

    #[test]
    fn files_live_in_a_per_machine_directory_under_the_storage_class() {
        let p = plan();
        let dir = Path::new("/srv/banlieue/ch").join(UID);
        assert_eq!(p.machine_dir, dir);
        assert_eq!(p.os_disk, dir.join("os.raw"));
        assert_eq!(p.seed, dir.join("seed.iso"));
        assert_eq!(p.serial_log, dir.join("serial.log"));
    }

    #[test]
    fn sockets_live_in_a_per_guest_run_directory() {
        let p = plan();
        // Keyed by the guest's host uid: the VMM template derives
        // `@RUN_ROOT@/%i/api.sock` from its instance.
        assert_eq!(
            p.run_dir,
            Path::new("/run/banlieue/ch").join(HOST_UID.to_string())
        );
        assert_eq!(p.api_socket, p.run_dir.join("api.sock"));
    }

    #[test]
    fn the_image_comes_from_the_storage_class_image_cache() {
        assert_eq!(
            plan().image,
            Path::new("/srv/banlieue/ch/images/kairos-ubuntu-2404.raw")
        );
    }

    /// Grown before first boot (ADR-0062 Decision 3).
    #[test]
    fn the_os_disk_size_is_in_bytes() {
        assert_eq!(plan().os_disk_bytes, 20 * 1024 * 1024 * 1024);
    }

    #[test]
    fn the_provider_id_names_provider_and_machine_uid() {
        assert_eq!(plan().provider_id, format!("cloudhypervisor://ch-a/{UID}"));
    }

    // ------------------------------------------------------------------
    // The VMM plan
    // ------------------------------------------------------------------

    /// Boot order: OS disk first, then the seed (roadmap 09 Gotchas).
    #[test]
    fn the_guest_boots_the_os_disk_with_the_seed_second_and_read_only() {
        let g = plan().guest;
        assert_eq!(g.disks.len(), 2);
        assert_eq!(g.disks[0].id, "os");
        assert!(!g.disks[0].readonly);
        assert_eq!(g.disks[1].id, "seed");
        assert!(g.disks[1].readonly);
    }

    /// No user-data, no seed disk.
    #[test]
    fn without_user_data_there_is_no_seed_disk() {
        let mut s = spec();
        s.user_data = None;
        let p = plan_machine(UID, MACHINE_NAME, "ch-a", &s, &config(), HOST_UID).unwrap();
        assert_eq!(p.guest.disks.len(), 1);
        assert!(!p.needs_seed());
    }

    fn static_spec() -> CloudHypervisorMachineSpec {
        let mut s = spec();
        s.user_data = None;
        s.nics[0].ipam.static_ = Some(banlieue_api::common::StaticIpamConfig {
            address: "192.0.2.10".into(),
            prefix: 24,
            gateway: None,
            nameservers: Vec::new(),
            domain: None,
        });
        s
    }

    /// ADR-0114: a static NIC's address reaches the seed, matched by the MAC
    /// the plan derived for that NIC.
    #[test]
    fn a_static_nic_plans_a_network_config_matched_by_its_mac() {
        let p = plan_machine(
            UID,
            MACHINE_NAME,
            "ch-a",
            &static_spec(),
            &config(),
            HOST_UID,
        )
        .unwrap();
        let doc = p.network_config.as_deref().expect("network-config");
        assert!(doc.contains("'192.0.2.10/24'"), "{doc}");
        assert!(
            doc.contains(&format!("macaddress: '{}'", p.nics[0].mac)),
            "{doc}"
        );
        assert!(!doc.contains("routes:"), "no gateway, so no route: {doc}");
    }

    /// A static machine gets its address even with no user-data.
    #[test]
    fn a_static_machine_without_user_data_still_has_a_seed_disk() {
        let p = plan_machine(
            UID,
            MACHINE_NAME,
            "ch-a",
            &static_spec(),
            &config(),
            HOST_UID,
        )
        .unwrap();
        assert!(p.needs_seed());
    }

    #[test]
    fn a_dhcp_machine_plans_no_network_config() {
        assert_eq!(plan().network_config, None);
    }

    #[test]
    fn the_guest_plan_carries_firmware_cpus_memory_and_taps() {
        let p = plan();
        let g = &p.guest;
        assert_eq!(
            g.firmware,
            Path::new("/opt/banlieue/firmware/ch-97eeb7b09/CLOUDHV.fd")
        );
        assert_eq!(g.boot_vcpus, 2);
        assert_eq!(g.max_vcpus, 2);
        assert_eq!(g.memory_mib, 4096);
        assert_eq!(g.nics[0].tap, p.nics[0].tap);
        assert_eq!(g.nics[0].mac, p.nics[0].mac);
        assert_eq!(g.serial_file, p.serial_log);
        assert!(g.tpm_socket.is_none());
    }

    // ------------------------------------------------------------------
    // Refused: cluster input the host must not act on
    // ------------------------------------------------------------------

    /// The UID names units and directories, so it must be exactly a UUID.
    #[test]
    fn a_uid_that_is_not_a_uuid_is_refused() {
        for bad in [
            "",
            "../../etc",
            "0f3c9a1e",
            "0F3C9A1E-5B7D-4E2A-9C11-3F2B7A5D9E01x",
        ] {
            assert!(
                matches!(
                    plan_machine(bad, MACHINE_NAME, "ch-a", &spec(), &config(), HOST_UID),
                    Err(PlanError::InvalidUid(_))
                ),
                "{bad:?}"
            );
        }
    }

    /// The image name is joined onto a host path: it must not escape.
    #[test]
    fn an_image_name_that_could_escape_the_cache_is_refused() {
        for bad in ["../os.raw", "a/b.raw", "", ".hidden", "..", "x\0y"] {
            let mut s = spec();
            s.boot_source.image = bad.into();
            assert!(
                matches!(
                    plan_machine(UID, MACHINE_NAME, "ch-a", &s, &config(), HOST_UID),
                    Err(PlanError::InvalidImage(_))
                ),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn an_undeclared_class_is_refused_by_name() {
        let mut s = spec();
        s.storage_class = "gold".into();
        let e = plan_machine(UID, MACHINE_NAME, "ch-a", &s, &config(), HOST_UID).unwrap_err();
        assert!(
            matches!(e, PlanError::UnknownStorageClass(ref n) if n == "gold"),
            "{e:?}"
        );

        let mut s = spec();
        s.nics[0].network_class = "dmz".into();
        let e = plan_machine(UID, MACHINE_NAME, "ch-a", &s, &config(), HOST_UID).unwrap_err();
        assert!(
            matches!(e, PlanError::UnknownNetworkClass(ref n) if n == "dmz"),
            "{e:?}"
        );
    }

    #[test]
    fn a_host_uid_outside_the_guest_range_is_refused() {
        for bad in [0, 1000, 1_999_999, 2_010_000] {
            assert!(
                matches!(
                    plan_machine(UID, MACHINE_NAME, "ch-a", &spec(), &config(), bad),
                    Err(PlanError::HostUidOutOfRange(_))
                ),
                "{bad}"
            );
        }
    }

    #[test]
    fn a_malformed_explicit_mac_is_refused() {
        let mut s = spec();
        s.nics[0].mac_address = Some("not-a-mac".into());
        assert!(matches!(
            plan_machine(UID, MACHINE_NAME, "ch-a", &s, &config(), HOST_UID),
            Err(PlanError::InvalidMac(_))
        ));
    }

    fn deferred_plan() -> MachinePlan {
        let mut s = spec();
        s.boot_source = ChBootSource {
            kind: ChBootSourceKind::InstallMedia,
            image: "kairos-installer.iso".into(),
        };
        plan_machine(UID, MACHINE_NAME, "ch-a", &s, &config(), HOST_UID).unwrap()
    }

    /// ADR-0065 Decision 3: an empty OS disk first, the installer second
    /// (read-only, id `install`), then the seed. The firmware skips the
    /// empty disk and boots the installer; after the install the first
    /// disk wins.
    #[test]
    fn deferred_install_puts_an_empty_disk_first_and_the_installer_second() {
        let p = deferred_plan();
        assert!(p.empty_os_disk);
        let ids: Vec<&str> = p.guest.disks.iter().map(|d| d.id.as_str()).collect();
        assert_eq!(ids, vec![DISK_ID_OS, DISK_ID_INSTALL, DISK_ID_SEED]);
        let install = &p.guest.disks[1];
        assert!(install.readonly);
        // The guest's own copy, not the cache: guests cannot read the cache
        // (0750, the provider's), and one guest's VMM must never hold another
        // guest's installer open.
        assert_eq!(install.path, p.machine_dir.join("install.iso"));
        assert_eq!(install.path, p.install_media);
        assert_eq!(
            p.image,
            Path::new("/srv/banlieue/ch/images/kairos-installer.iso")
        );
        assert!(!plan().empty_os_disk);
        assert!(!plan().guest.disks.iter().any(|d| d.id == DISK_ID_INSTALL));
    }

    /// Decision 4, second half: once detached, the installer never comes
    /// back on a later start.
    #[test]
    fn a_detached_installer_is_left_out_of_every_later_start() {
        let p = deferred_plan().without_install_media();
        let ids: Vec<&str> = p.guest.disks.iter().map(|d| d.id.as_str()).collect();
        assert_eq!(ids, vec![DISK_ID_OS, DISK_ID_SEED]);
        assert!(!p.has_install_media());
        assert!(deferred_plan().has_install_media());
    }

    /// Every guest's SMBIOS system UUID is its machine's uid, as libvirt's
    /// domain UUID is: a guest reads it from `/sys/class/dmi/id/product_uuid`.
    #[test]
    fn every_guest_gets_its_machine_uid_as_its_smbios_system_uuid() {
        assert_eq!(plan().guest.system_uuid.as_deref(), Some(UID));
    }

    /// Decision 5: every guest gets a vsock; the provider listens on one
    /// fixed port, whose host end is `<socket>_<port>` beside it. The socket
    /// has a directory of its own in the run directory, the only one the
    /// VMM may write to under Landlock, so that a reboot can replace it.
    #[test]
    fn every_guest_gets_a_vsock_and_a_report_socket_in_a_directory_of_their_own() {
        let p = plan();
        let vsock = Path::new("/run/banlieue/ch")
            .join(HOST_UID.to_string())
            .join("vsock");
        assert_eq!(p.vsock_dir, vsock);
        assert_eq!(
            p.guest.vsock_socket.as_deref(),
            Some(vsock.join("vsock.sock").as_path())
        );
        assert_eq!(
            p.report_socket,
            vsock.join(format!("vsock.sock_{}", crate::report::REPORT_PORT))
        );
        assert!(p.guest.vmm_can_unlink_vsock());
    }

    fn tpm_plan() -> MachinePlan {
        let mut s = spec();
        s.tpm_enabled = true;
        plan_machine(
            UID,
            MACHINE_NAME,
            "ch-a",
            &s,
            &test_fixtures::with_tpm(config()),
            HOST_UID,
        )
        .unwrap()
    }

    /// A host without `[tpm]` never advertises `vtpm`, so a `tpmEnabled`
    /// machine reaching it is refused, never booted without a TPM.
    #[test]
    fn a_vtpm_on_a_host_without_swtpm_is_refused() {
        let mut s = spec();
        s.tpm_enabled = true;
        assert!(matches!(
            plan_machine(UID, MACHINE_NAME, "ch-a", &s, &config(), HOST_UID),
            Err(PlanError::Unsupported(_))
        ));
    }

    /// ADR-0065 Decisions 1–2: state in the machine directory, the socket in
    /// state and socket keyed by the guest's host uid (what the templates
    /// derive paths from), the EK certificates by machine UID in the
    /// provider's own directory; the VMM is pointed at the socket.
    #[test]
    fn a_vtpm_plan_keys_state_by_guest_uid_and_the_ek_by_machine_uid() {
        let p = tpm_plan();
        let t = p.tpm.as_ref().expect("tpm plan");
        let n = HOST_UID.to_string();
        assert_eq!(t.state_dir, Path::new("/var/lib/banlieue/tpm").join(&n));
        assert_eq!(t.ek_dir, Path::new("/var/lib/banlieue/ek").join(UID));
        assert_eq!(
            t.socket,
            Path::new("/run/banlieue/ch/tpm")
                .join(&n)
                .join("swtpm.sock")
        );
        assert_eq!(
            t.setup_env,
            Path::new("/var/lib/banlieue/units").join(format!("swtpm-setup-{n}.env"))
        );
        assert_eq!(t.vmid, format!("{MACHINE_NAME}:{UID}"));
        assert_eq!(p.guest.tpm_socket.as_deref(), Some(t.socket.as_path()));
        assert!(plan().tpm.is_none());
    }

    /// ADR-0195: the vTPM runs as the guest's parallel vTPM uid, and its
    /// socket has a directory of its own under the run root's `tpm/`, not
    /// the guest's run directory, which swtpm (not in the guest's group)
    /// cannot write. The socket a vTPM from before the upgrade still
    /// listens on is the old one, in the run directory.
    #[test]
    fn a_vtpm_plan_runs_as_the_vtpm_uid_with_its_socket_in_its_own_directory() {
        let p = tpm_plan();
        let t = p.tpm.as_ref().unwrap();
        let n = HOST_UID.to_string();
        assert_eq!(t.uid, Some(2_100_007));
        assert_eq!(t.socket_dir, Path::new("/run/banlieue/ch/tpm").join(&n));
        assert_eq!(t.socket, t.socket_dir.join("swtpm.sock"));
        assert_eq!(t.legacy_socket, p.run_dir.join("swtpm.sock"));
    }

    /// A host config written before ADR-0195 names no vTPM uid: the plan
    /// still forms (so a machine can be stopped or deleted), with no uid,
    /// and bringing the vTPM up is refused (`machine.rs`).
    #[test]
    fn a_host_without_a_vtpm_range_plans_a_vtpm_with_no_uid() {
        let mut c = test_fixtures::with_tpm(config());
        c.guests.tpm_uid_base = None;
        let mut s = spec();
        s.tpm_enabled = true;
        let p = plan_machine(UID, MACHINE_NAME, "ch-a", &s, &c, HOST_UID).expect("plan");
        assert_eq!(p.tpm.as_ref().unwrap().uid, None);
    }

    /// Manufacture gets this machine's `--vmid` (the EK's CN) and EK
    /// directory through its environment file; user, command and sandbox
    /// are the template's.
    #[test]
    fn the_setup_unit_passes_the_vmid_and_ek_directory_in_its_environment() {
        let p = tpm_plan();
        let t = p.tpm.as_ref().unwrap();
        let u = swtpm_setup_unit(&p).unwrap();
        assert_eq!(u.name, t.setup_unit);
        assert!(u.memory_max.is_none());
        let env = u.environment.expect("an environment file");
        assert_eq!(env.path, t.setup_env);
        assert_eq!(
            env.render().unwrap(),
            format!("VMID={MACHINE_NAME}:{UID}\nEK_DIR=/var/lib/banlieue/ek/{UID}\n")
        );
        assert!(swtpm_setup_unit(&plan()).is_none());
    }

    #[test]
    fn the_swtpm_unit_is_the_guest_instance() {
        let p = tpm_plan();
        let u = swtpm_unit(&p).unwrap();
        assert_eq!(u.name, p.tpm.as_ref().unwrap().unit);
        assert!(u.environment.is_none());
        assert!(swtpm_unit(&plan()).is_none());
    }

    // ------------------------------------------------------------------
    // Guest uid allocation (ADR-0063 Decision 3)
    // ------------------------------------------------------------------

    #[test]
    fn allocation_takes_the_lowest_free_uid() {
        let g = config().guests;
        assert_eq!(allocate_host_uid(&BTreeSet::new(), g), Some(2_000_000));
        let used: BTreeSet<u32> = [2_000_000, 2_000_001, 2_000_003].into();
        assert_eq!(allocate_host_uid(&used, g), Some(2_000_002));
    }

    #[test]
    fn allocation_ignores_uids_outside_the_range() {
        let g = config().guests;
        let used: BTreeSet<u32> = [5, 3_000_000].into();
        assert_eq!(allocate_host_uid(&used, g), Some(2_000_000));
    }

    #[test]
    fn allocation_fails_when_the_range_is_full() {
        let mut g = config().guests;
        g.uid_count = 2;
        let used: BTreeSet<u32> = [2_000_000, 2_000_001].into();
        assert_eq!(allocate_host_uid(&used, g), None);
    }

    // ------------------------------------------------------------------
    // The uid ledger: allocation without races
    // ------------------------------------------------------------------

    const MACHINE_A: &str = "0f3c9a1e-5b7d-4e2a-9c11-3f2b7a5d9e0a";
    const MACHINE_B: &str = "0f3c9a1e-5b7d-4e2a-9c11-3f2b7a5d9e0b";

    /// Two pool members reconciled at once both list the machines before
    /// either has written its uid, so both see the same `recorded` set. On a
    /// real host both then wrote uid 2000002 (roadmap 17 phase G run,
    /// 2026-09-28). The ledger must hand out different uids anyway.
    #[test]
    fn two_machines_allocating_from_the_same_listing_get_different_uids() {
        let g = config().guests;
        let ledger = UidLedger::default();
        let recorded = BTreeSet::new();
        let a = ledger.assign(MACHINE_A, &recorded, g);
        let b = ledger.assign(MACHINE_B, &recorded, g);
        assert_eq!(a, Some(2_000_000));
        assert_eq!(b, Some(2_000_001));
    }

    /// A reconcile working from a stale cache sees no uid in its own status
    /// and asks again. It must get the uid it was already given, not a new
    /// one: on the host that re-ask moved both machines to 2000003.
    #[test]
    fn asking_again_returns_the_uid_already_given() {
        let g = config().guests;
        let ledger = UidLedger::default();
        let first = ledger.assign(MACHINE_A, &BTreeSet::new(), g);
        let other: BTreeSet<u32> = [2_000_005].into();
        assert_eq!(ledger.assign(MACHINE_A, &other, g), first);
    }

    #[test]
    fn uids_other_machines_recorded_are_skipped() {
        let g = config().guests;
        let ledger = UidLedger::default();
        let recorded: BTreeSet<u32> = [2_000_000, 2_000_001].into();
        assert_eq!(ledger.assign(MACHINE_A, &recorded, g), Some(2_000_002));
    }

    #[test]
    fn a_released_uid_can_be_given_again() {
        let g = config().guests;
        let ledger = UidLedger::default();
        let a = ledger.assign(MACHINE_A, &BTreeSet::new(), g);
        ledger.release(MACHINE_A);
        assert_eq!(ledger.assign(MACHINE_B, &BTreeSet::new(), g), a);
    }

    #[test]
    fn the_ledger_counts_towards_a_full_range() {
        let mut g = config().guests;
        g.uid_count = 1;
        let ledger = UidLedger::default();
        assert_eq!(
            ledger.assign(MACHINE_A, &BTreeSet::new(), g),
            Some(2_000_000)
        );
        assert_eq!(ledger.assign(MACHINE_B, &BTreeSet::new(), g), None);
    }

    /// A move's destination takes its source's guest uid (ADR-0127 Decision 6, amended): the
    /// migrated VM config names the source's run directory, which is keyed by that uid.
    #[test]
    fn a_destination_gets_exactly_the_uid_it_asks_for_or_none() {
        let g = config().guests;
        let ledger = UidLedger::default();
        assert_eq!(
            ledger.assign_exactly(MACHINE_A, 2_000_007, &BTreeSet::new(), g),
            Some(2_000_007)
        );
        // Asked again, the same.
        assert_eq!(
            ledger.assign_exactly(MACHINE_A, 2_000_007, &BTreeSet::new(), g),
            Some(2_000_007)
        );
        // Taken by another machine's status, or already given by this process: none.
        let recorded: BTreeSet<u32> = [2_000_009].into();
        assert_eq!(
            ledger.assign_exactly(MACHINE_B, 2_000_009, &recorded, g),
            None
        );
        assert_eq!(
            ledger.assign_exactly(MACHINE_B, 2_000_007, &BTreeSet::new(), g),
            None
        );
        // Outside this host's range: none.
        assert_eq!(
            ledger.assign_exactly(MACHINE_B, 1_000, &BTreeSet::new(), g),
            None
        );
        // And a normal assignment never hands it out afterwards.
        assert_ne!(
            ledger.assign(MACHINE_B, &BTreeSet::new(), g),
            Some(2_000_007)
        );
    }

    /// The reconciler runs machines concurrently; allocation is atomic.
    #[test]
    fn concurrent_assignments_never_collide() {
        const MACHINES: u32 = 16;
        let mut g = config().guests;
        g.uid_count = MACHINES;
        let ledger = std::sync::Arc::new(UidLedger::default());
        let handles: Vec<_> = (0..MACHINES)
            .map(|i| {
                let ledger = ledger.clone();
                std::thread::spawn(move || {
                    let machine = format!("0f3c9a1e-5b7d-4e2a-9c11-3f2b7a5d{i:04x}");
                    ledger.assign(&machine, &BTreeSet::new(), g)
                })
            })
            .collect();
        let given: BTreeSet<u32> = handles
            .into_iter()
            .map(|h| h.join().unwrap().expect("range has room"))
            .collect();
        assert_eq!(given.len(), MACHINES as usize);
    }

    // ------------------------------------------------------------------
    // The VMM unit (ADR-0063)
    // ------------------------------------------------------------------

    /// The instance, and its memory ceiling set at runtime; the binary,
    /// user, devices and sandbox are the template's (systemd_tests.rs).
    #[test]
    fn the_vmm_unit_is_the_guest_instance_with_a_memory_ceiling() {
        let p = plan();
        let u = vmm_unit(&p);
        assert_eq!(u.name, p.unit);
        assert!(u.environment.is_none());
        let guest = 4096_u64 * 1024 * 1024;
        assert!(u.memory_max.unwrap() > guest);
        assert!(u.memory_max.unwrap() <= guest + 1024 * 1024 * 1024);
    }

    // ------------------------------------------------------------------
    // The attestation signer's socket (ADR-0146 Decision 2)
    // ------------------------------------------------------------------

    #[test]
    fn the_attestation_port_is_1025_beside_the_report_port() {
        assert_eq!(ATTESTATION_PORT, 1025);
        assert_eq!(crate::report::REPORT_PORT, 1024);
    }

    #[test]
    fn a_host_that_did_not_opt_in_plans_no_signer_socket() {
        assert_eq!(plan().attestation_socket, None);
    }

    #[test]
    fn an_opted_in_host_plans_the_signer_socket_beside_the_vsock() {
        let p = attesting_plan();
        let vsock = Path::new("/run/banlieue/ch")
            .join(HOST_UID.to_string())
            .join("vsock");
        assert_eq!(
            p.attestation_socket,
            Some(vsock.join(format!("vsock.sock_{ATTESTATION_PORT}")))
        );
        assert_ne!(
            p.attestation_socket.as_deref(),
            Some(p.report_socket.as_path())
        );
    }

    fn attesting_plan() -> MachinePlan {
        plan_machine(
            UID,
            "m1",
            "ch-a",
            &spec(),
            &crate::test_fixtures::with_attestation(config()),
            HOST_UID,
        )
        .unwrap()
    }

    // ------------------------------------------------------------------
    // A guest created before its vsock had a directory of its own
    // ------------------------------------------------------------------

    /// Its VMM still binds `<run>/vsock.sock`, and a guest's connection to
    /// port `P` lands beside that, so its listeners stay there until its VM
    /// is next created.
    #[test]
    fn a_guest_on_the_old_vsock_path_keeps_its_ports_beside_it() {
        let p = attesting_plan();
        let run = Path::new("/run/banlieue/ch").join(HOST_UID.to_string());
        let old = run.join("vsock.sock");

        let live = p.following_live_vsock(Some(&old));

        assert_eq!(live.guest.vsock_socket.as_deref(), Some(old.as_path()));
        assert_eq!(
            live.report_socket,
            run.join(format!("vsock.sock_{}", crate::report::REPORT_PORT))
        );
        assert_eq!(
            live.attestation_socket,
            Some(run.join(format!("vsock.sock_{ATTESTATION_PORT}")))
        );
    }

    /// The VMM runs as the guest, so what it reports is not trusted: only
    /// the old path is followed. Anything else (including no vsock at all)
    /// leaves the plan as it is, and the provider never binds a listener
    /// where a guest asked it to.
    #[test]
    fn any_other_live_vsock_path_is_ignored() {
        let p = attesting_plan();
        for live in [
            None,
            Some(Path::new("/etc/shadow")),
            Some(Path::new("/run/banlieue/ch/2000001/vsock.sock")),
            p.guest.vsock_socket.as_deref(),
        ] {
            assert_eq!(*p.following_live_vsock(live), p, "{live:?}");
        }
    }

    /// An attestation socket is followed only when the host opted in.
    #[test]
    fn the_old_path_adds_no_signer_socket_to_a_host_that_did_not_opt_in() {
        let p = plan();
        let old = p.run_dir.join("vsock.sock");
        assert_eq!(p.following_live_vsock(Some(&old)).attestation_socket, None);
    }

    // ------------------------------------------------------------------
    // A moved guest keeps its identity (ADR-0127 Decision 6)
    // ------------------------------------------------------------------

    /// The destination of a move is a new machine with its own name and UID, but
    /// carries the source's identity: everything the guest can see, or that its
    /// network knows it by, is derived from that identity, so it is identical.
    #[test]
    fn a_destination_plans_the_same_guest_as_its_source() {
        let source = plan();
        let mut s = spec();
        s.identity = Some(banlieue_api::infrastructure::ChMachineIdentity {
            name: MACHINE_NAME.into(),
            uid: UID.into(),
        });
        s.storage_class = spec().storage_class;
        let dest = plan_machine(
            "7c1d2e3f-4a5b-4c6d-8e9f-0a1b2c3d4e5f",
            "m1-0f1e2d3c",
            "ch-b",
            &s,
            &config(),
            HOST_UID + 1,
        )
        .expect("plan");
        assert_eq!(
            dest.uid, source.uid,
            "seed instance-id and attestation subject"
        );
        assert_eq!(
            dest.machine_dir, source.machine_dir,
            "migration needs the same disk path"
        );
        assert_eq!(dest.os_disk, source.os_disk);
        assert_eq!(
            dest.nics
                .iter()
                .map(|n| (&n.tap, &n.mac))
                .collect::<Vec<_>>(),
            source
                .nics
                .iter()
                .map(|n| (&n.tap, &n.mac))
                .collect::<Vec<_>>(),
        );
        assert_eq!(dest.guest.system_uuid, source.guest.system_uuid);
        // The machine's own identity stays its own: the CAPI providerID names it.
        assert_ne!(dest.provider_id, source.provider_id);
        assert!(
            dest.provider_id
                .contains("7c1d2e3f-4a5b-4c6d-8e9f-0a1b2c3d4e5f")
        );
    }

    #[test]
    fn a_destination_keeps_the_ek_subject_of_its_identity() {
        let mut c = config();
        c.tpm = test_fixtures::with_tpm(test_fixtures::config()).tpm;
        let mut s = spec();
        s.tpm_enabled = true;
        let source = plan_machine(UID, MACHINE_NAME, "ch-a", &s, &c, HOST_UID).unwrap();
        s.identity = Some(banlieue_api::infrastructure::ChMachineIdentity {
            name: MACHINE_NAME.into(),
            uid: UID.into(),
        });
        let dest = plan_machine(
            "7c1d2e3f-4a5b-4c6d-8e9f-0a1b2c3d4e5f",
            "m1-0f1e2d3c",
            "ch-b",
            &s,
            &c,
            HOST_UID + 1,
        )
        .unwrap();
        let (src_tpm, dst_tpm) = (source.tpm.unwrap(), dest.tpm.unwrap());
        assert_eq!(dst_tpm.vmid, src_tpm.vmid);
        assert_eq!(dst_tpm.ek_dir, src_tpm.ek_dir);
    }

    #[test]
    fn an_identity_that_is_not_a_uuid_is_refused() {
        let mut s = spec();
        s.identity = Some(banlieue_api::infrastructure::ChMachineIdentity {
            name: MACHINE_NAME.into(),
            uid: "../../etc".into(),
        });
        assert!(plan_machine(UID, MACHINE_NAME, "ch-a", &s, &config(), HOST_UID).is_err());
    }
    // ------------------------------------------------------------------
    // PCI devices (ADR-0136)
    // ------------------------------------------------------------------

    fn with_device(name: &str) -> CloudHypervisorMachineSpec {
        let mut s = spec();
        s.devices = vec![banlieue_api::infrastructure::ChDeviceSpec {
            name: name.into(),
            device_class: "gpu".into(),
        }];
        s
    }

    /// A device's name is its Cloud Hypervisor id: one that another device
    /// of the VM already uses would make `vm.create` fail on every pass while
    /// the machine holds the GPU, so it is refused when planned (review #9).
    #[test]
    fn a_device_named_like_another_vm_device_is_refused() {
        for taken in [DISK_ID_OS, DISK_ID_SEED, DISK_ID_INSTALL, "eth0"] {
            let e = plan_machine(
                UID,
                MACHINE_NAME,
                "ch-a",
                &with_device(taken),
                &config(),
                HOST_UID,
            )
            .unwrap_err();
            assert!(
                matches!(e, PlanError::DeviceNameTaken(ref n) if n == taken),
                "{taken}: {e}"
            );
        }
        plan_machine(
            UID,
            MACHINE_NAME,
            "ch-a",
            &with_device("gpu0"),
            &config(),
            HOST_UID,
        )
        .expect("a free name plans");
    }

    /// The grant records the reserved device's group, which is what the
    /// provider checks the owner of before each start (review #4).
    #[test]
    fn with_devices_records_the_reserved_group() {
        let p = plan_machine(
            UID,
            MACHINE_NAME,
            "ch-a",
            &with_device("gpu0"),
            &config(),
            HOST_UID,
        )
        .unwrap()
        .with_devices(&[banlieue_api::infrastructure::ChDeviceStatus {
            name: "gpu0".into(),
            device_class: "gpu".into(),
            address: "0000:01:00.0".into(),
            iommu_group: 1,
        }]);
        let g = p.grant.expect("a grant");
        assert_eq!(g.address.as_deref(), Some("0000:01:00.0"));
        assert_eq!(g.group, Some(1));
    }

    /// A cache file is `<VMImage name>-<64 hex>.raw` (ADR-0190 Decision 7)
    /// and must fit the filesystem's 255-byte file name with its longest
    /// temporary suffix: the name part is capped to exactly that.
    #[test]
    fn an_image_name_fits_the_filesystem_file_name_limit() {
        assert_eq!(MAX_IMAGE_NAME, FILE_NAME_MAX);
        assert_eq!(
            MAX_CACHED_VMIMAGE_NAME + 1 + SHA256_HEX_DIGITS + ".raw".len() + ".partial".len(),
            FILE_NAME_MAX
        );
        let at_limit = "a".repeat(MAX_IMAGE_NAME);
        assert!(require_image_name(&at_limit).is_ok());
        assert!(require_image_name(&format!("{at_limit}a")).is_err());
        assert!(require_image_name("a/b.raw").is_err());
        assert!(require_image_name(".hidden.raw").is_err());
    }
}
