// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `render.rs`.

#[cfg(test)]
mod tests {
    use super::super::*;
    use crate::fake::FakeHost;
    use crate::settings::{DEFAULT_TPM_UID_BASE, Registry, Settings};

    fn source(a: &crate::pins::Artifact) -> crate::pins::Source {
        crate::pins::Source {
            url: a.url.clone(),
            sha256: a.sha256.clone(),
        }
    }

    fn settings() -> Settings {
        Settings {
            provider_name: "bar".into(),
            namespace: "banlieue-system".into(),
            storage: vec![
                ("default".into(), "/srv/banlieue/ch".into()),
                ("fast".into(), "/nvme/banlieue/ch".into()),
            ],
            network: vec![("default".into(), "virbr0".into())],
            isolate_ports: vec![],
            uid_base: 2_000_000,
            uid_count: 1024,
            tpm_uid_base: 2_100_000,
            registry: None,
            allow_virtualized: false,
            guest_slice: crate::settings::GuestSlice::default(),
            guest_accounts: crate::accounts::GuestAccounts::Userdb,
            accounts_reason: "test".into(),
            accepted_reduced: vec![],
            attestation: None,
            openbao_signer: None,
            r#move: None,
            devices: Default::default(),
        }
    }

    /// Every template the installer ships renders completely.
    #[test]
    fn every_template_renders_without_a_placeholder_left() {
        let h = FakeHost::debian();
        let v = values(&settings(), &h);
        for t in UNIT_TEMPLATES
            .iter()
            .chain([&PROVIDER_UNIT, &TMPFILES, &POLKIT_RULE])
        {
            let text = render(t, &v).unwrap_or_else(|e| panic!("{}: {e}", t.name));
            assert!(!text.contains("@BANLIEUE_USER@"), "{}", t.name);
        }
    }

    #[test]
    fn values_carry_the_layout_the_provider_expects() {
        let h = FakeHost::debian();
        let v = values(&settings(), &h);
        assert_eq!(v["STORAGE_DIRS"], "/srv/banlieue/ch /nvme/banlieue/ch");
        assert_eq!(
            v["STORAGE_IMAGE_DIRS"],
            "/srv/banlieue/ch/images /nvme/banlieue/ch/images"
        );
        assert_eq!(
            v["PROVIDER_RW_PATHS"],
            "/run/banlieue/ch /srv/banlieue/ch /nvme/banlieue/ch \
             /var/lib/banlieue/ek /var/lib/banlieue/tpm /var/lib/banlieue/units"
        );
        assert_eq!(v["RUN_PARENT"], "/run/banlieue");
        assert_eq!(v["GUEST_UID_BASE"], "2000000");
        let rule = render(&POLKIT_RULE, &v).unwrap();
        assert!(rule.contains("2000000") && rule.contains("1024"));
    }

    /// A unit shipped with `@NAME@` in it would fail on the host; it fails
    /// here instead. A unit name's `@` is not a placeholder.
    #[test]
    fn a_placeholder_nobody_fills_is_an_error() {
        let t = Template {
            name: "x.service",
            text: "Description=banlieue-ch@.service %i@host\nExecStart=@NOT_A_VALUE@\n",
        };
        match render(&t, &BTreeMap::new()) {
            Err(Error::Template { placeholder, .. }) => assert_eq!(placeholder, "@NOT_A_VALUE@"),
            other => panic!("{other:?}"),
        }
        let fine = Template {
            name: "y.service",
            text: "Description=banlieue-ch@.service, an instance per %i@ uid\n",
        };
        assert!(render(&fine, &BTreeMap::new()).is_ok());
    }

    /// The host config goes through the provider's own type and parser.
    #[test]
    fn the_host_config_is_what_the_provider_loads() {
        let h = FakeHost::debian();
        h.install_packages(&["swtpm", "swtpm-tools"]);
        let text = host_config(&settings(), &h, &Release::pinned()).unwrap();
        assert!(text.starts_with("# banlieue Cloud Hypervisor host configuration."));
        let c = HostConfig::parse(&text).unwrap();
        assert_eq!(c.provider.name, "bar");
        assert_eq!(c.vmm.version, crate::pins::VMM_VERSION);
        assert_eq!(
            c.vmm.firmware,
            crate::pins::firmware_path(crate::pins::FIRMWARE_TAG)
        );
        assert_eq!(c.guests.uid_base, 2_000_000);
        assert_eq!(c.guests.tpm_uid_base, Some(2_100_000), "ADR-0195");
        assert_eq!(c.guests.tpm_uid(2_000_007), Some(2_100_007));
        assert_eq!(c.storage_path("fast"), Some(Path::new("/nvme/banlieue/ch")));
        assert_eq!(c.bridge("default"), Some("virbr0"));
        let tpm = c.tpm.unwrap();
        assert_eq!(tpm.swtpm, Path::new("/usr/bin/swtpm"));
        assert_eq!(tpm.ek_ca_certificate, Path::new(EK_CA_CERT));
        assert!(c.registry.is_none());
    }

    #[test]
    fn a_registry_setting_writes_the_registry_section() {
        let h = FakeHost::debian();
        let mut s = settings();
        s.registry = Some(Registry {
            repository: "registry.internal:5000/banlieue/disks".into(),
            plain_http: true,
            keep_unreferenced: 3,
        });
        let c = HostConfig::parse(&host_config(&s, &h, &Release::pinned()).unwrap()).unwrap();
        let r = c.registry.unwrap();
        assert_eq!(r.repository, "registry.internal:5000/banlieue/disks");
        assert!(r.plain_http);
        assert_eq!(r.keep_unreferenced, 3);
        assert_eq!(
            r.credentials_dir.as_deref(),
            Some(Path::new(REGISTRY_CREDENTIALS_DIR))
        );
    }

    /// `[vmm]` follows the release; every other key keeps its value, and a
    /// file already naming the release is not rewritten (ADR-0084
    /// Decision 5).
    #[test]
    fn with_managed_replaces_only_the_vmm_section() {
        let h = FakeHost::debian();
        let pinned = Release::pinned();
        let text = host_config(&settings(), &h, &pinned).unwrap();
        assert_eq!(
            with_managed(&text, &pinned, &[], None, DEFAULT_TPM_UID_BASE).unwrap(),
            None
        );

        let newer = Release::new(
            "v54.0",
            "ch-0123456789",
            source(&pinned.artifacts[0]),
            source(&pinned.artifacts[1]),
            source(&pinned.artifacts[2]),
        );
        let updated = with_managed(&text, &newer, &[], None, DEFAULT_TPM_UID_BASE)
            .unwrap()
            .unwrap();
        let (before, after) = (
            HostConfig::parse(&text).unwrap(),
            HostConfig::parse(&updated).unwrap(),
        );
        assert_eq!(after.vmm.version, "v54.0");
        assert_eq!(
            after.vmm.firmware,
            Path::new("/opt/banlieue/firmware/ch-0123456789/CLOUDHV.fd")
        );
        assert_eq!(after.vmm.binary, before.vmm.binary);
        assert_eq!(
            HostConfig {
                vmm: before.vmm.clone(),
                ..after
            },
            before
        );
        assert!(updated.starts_with("# banlieue Cloud Hypervisor host configuration."));
        assert!(matches!(
            with_managed("not = [toml", &newer, &[], None, DEFAULT_TPM_UID_BASE),
            Err(Error::Config(_))
        ));
    }

    /// A config written before ADR-0195 has no `tpm_uid_base`, and a provider
    /// refuses every vTPM without it. The installer adds the base it registered
    /// the accounts from, and never changes one that is there.
    #[test]
    fn with_managed_adds_a_missing_tpm_uid_base_and_keeps_a_present_one() {
        const OTHER_BASE: u32 = 2_200_000;
        let h = FakeHost::debian();
        let pinned = Release::pinned();
        let current = host_config(&settings(), &h, &pinned).unwrap();
        let mut old = HostConfig::parse(&current).unwrap();
        old.guests.tpm_uid_base = None;
        let old_text = toml::to_string(&old).unwrap();
        assert!(!old_text.contains("tpm_uid_base"));

        let updated = with_managed(&old_text, &pinned, &[], None, OTHER_BASE)
            .unwrap()
            .expect("a missing base is an update");
        let after = HostConfig::parse(&updated).unwrap();
        assert_eq!(after.guests.tpm_uid_base, Some(OTHER_BASE));
        let mut without = after;
        without.guests.tpm_uid_base = None;
        assert_eq!(without, old, "nothing else changes");

        assert_eq!(
            with_managed(&updated, &pinned, &[], None, DEFAULT_TPM_UID_BASE).unwrap(),
            None,
            "a base that is there is kept"
        );
    }

    /// The vTPM's sockets live in their own root, which only the provider
    /// writes and nobody lists (ADR-0195 Decision 3): a guest reaches its own
    /// socket directory by name, not another's.
    #[test]
    fn the_run_root_has_a_vtpm_socket_root_only_the_provider_writes() {
        let h = FakeHost::debian();
        let text = render(&TMPFILES, &values(&settings(), &h)).unwrap();
        assert!(
            text.lines()
                .any(|l| l == "d /run/banlieue/ch/tpm 0711 banlieue banlieue -"),
            "{text}"
        );
    }

    /// A vTPM account is a user and its private group, named after the guest
    /// uid it serves and numbered from the vTPM range (ADR-0195 Decision 1).
    #[test]
    fn vtpm_records_are_named_for_the_guest_and_numbered_in_the_vtpm_range() {
        let (user, group) = account_records("banlieue-t2000007", 2_100_007, TPM_REAL_NAME);
        let u: serde_json::Value = serde_json::from_str(&user).unwrap();
        let g: serde_json::Value = serde_json::from_str(&group).unwrap();
        assert_eq!(u["userName"], "banlieue-t2000007");
        assert_eq!(u["uid"], 2_100_007);
        assert_eq!(u["gid"], 2_100_007);
        assert_eq!(u["realName"], "banlieue vTPM");
        assert_eq!(u["locked"], true);
        assert_eq!(g["groupName"], "banlieue-t2000007");
        assert_eq!(g["gid"], 2_100_007);
    }

    #[test]
    fn guest_records_are_a_user_and_its_private_group() {
        let (user, group) = account_records("banlieue-g2000007", 2_000_007, GUEST_REAL_NAME);
        let u: serde_json::Value = serde_json::from_str(&user).unwrap();
        let g: serde_json::Value = serde_json::from_str(&group).unwrap();
        assert_eq!(u["userName"], "banlieue-g2000007");
        assert_eq!(u["uid"], 2_000_007);
        assert_eq!(u["gid"], 2_000_007);
        assert_eq!(u["locked"], true);
        assert_eq!(g["groupName"], "banlieue-g2000007");
        assert_eq!(g["gid"], 2_000_007);
    }

    #[test]
    fn swtpm_is_configured_to_sign_with_the_host_ca() {
        let h = FakeHost::debian();
        h.install_packages(&["swtpm-tools"]);
        let files = swtpm_config(&h);
        let setup = &files
            .iter()
            .find(|(p, _)| p == Path::new(SWTPM_SETUP_CONF))
            .unwrap()
            .1;
        assert!(setup.contains("create_certs_tool = /usr/bin/swtpm_localca"));
        assert!(setup.contains("/etc/banlieue/swtpm/swtpm-localca.conf"));
        let localca = &files[0].1;
        assert!(localca.contains(&format!("issuercert = {EK_CA_CERT}")));
    }

    // ------------------------------------------------ guest slice (ADR-0105)

    fn budgeted() -> Settings {
        Settings {
            guest_slice: crate::settings::GuestSlice {
                cpus: Some("0-15".into()),
                cpu_weight: Some(200),
                memory_max: Some("400G".into()),
                cpu_quota: None,
                tasks_max: None,
            },
            ..settings()
        }
    }

    #[test]
    fn the_slice_carries_the_declared_budget() {
        let h = FakeHost::debian();
        let text = render(&GUEST_SLICE, &values(&budgeted(), &h)).unwrap();
        assert!(text.contains("[Slice]\nAllowedCPUs=0-15\nCPUWeight=200\nMemoryMax=400G\n"));
        assert!(!text.contains("TasksMax"), "an unset flag emits no line");
    }

    #[test]
    fn an_unbudgeted_slice_still_renders() {
        let h = FakeHost::debian();
        let text = render(&GUEST_SLICE, &values(&settings(), &h)).unwrap();
        assert!(text.contains("[Slice]"));
        assert!(!text.contains("MemoryMax") && !text.contains("AllowedCPUs"));
    }

    /// The point of the slice: every long-lived per-guest unit is in it.
    #[test]
    fn guest_and_vtpm_units_run_inside_the_slice() {
        let h = FakeHost::debian();
        let v = values(&settings(), &h);
        for name in ["banlieue-ch@.service", "banlieue-swtpm@.service"] {
            let t = UNIT_TEMPLATES.iter().find(|t| t.name == name).unwrap();
            let text = render(t, &v).unwrap();
            assert!(text.contains("\nSlice=banlieue-guests.slice\n"), "{name}");
        }
    }

    /// The provider reads the guests' budget from this slice by name
    /// (ADR-0107); the installer and the provider must agree on it.
    #[test]
    fn the_provider_reads_the_slice_the_installer_writes() {
        assert_eq!(
            crate::paths::GUEST_SLICE_UNIT,
            banlieue_provider_cloud_hypervisor::systemd::GUEST_SLICE
        );
        assert_eq!(
            crate::paths::VMS_SLICE_UNIT,
            banlieue_provider_cloud_hypervisor::systemd::VMS_SLICE
        );
    }

    // ------------------------------------------- accepted hardening (ADR-0139)

    fn accepted() -> Vec<String> {
        vec!["PrivateIPC".to_string()]
    }

    /// The accepted list is written into the file the provider reads, and
    /// reads back; with none accepted the file has no `[hardening]` at all.
    #[test]
    fn the_accepted_reduction_is_written_into_the_host_config() {
        let h = FakeHost::debian();
        let plain = host_config(&settings(), &h, &Release::pinned()).unwrap();
        assert!(!plain.contains("hardening"), "{plain}");
        let s = Settings {
            accepted_reduced: accepted(),
            ..settings()
        };
        let text = host_config(&s, &h, &Release::pinned()).unwrap();
        assert!(text.contains("[hardening]"), "{text}");
        let config = HostConfig::parse(&text).unwrap();
        assert_eq!(config.accepted_reduced_hardening(), accepted().as_slice());
    }

    /// An existing host config keeps everything but what the installer owns,
    /// and what it owns now includes the acceptance: a re-run that changes it
    /// must reach the file the provider reads, without `--force`.
    #[test]
    fn a_rerun_updates_the_accepted_list_and_nothing_else() {
        let h = FakeHost::debian();
        let pinned = Release::pinned();
        let text = host_config(&settings(), &h, &pinned).unwrap();
        assert_eq!(
            with_managed(&text, &pinned, &[], None, DEFAULT_TPM_UID_BASE).unwrap(),
            None
        );

        let updated = with_managed(&text, &pinned, &accepted(), None, DEFAULT_TPM_UID_BASE)
            .unwrap()
            .unwrap();
        let (before, after) = (
            HostConfig::parse(&text).unwrap(),
            HostConfig::parse(&updated).unwrap(),
        );
        assert_eq!(after.accepted_reduced_hardening(), accepted().as_slice());
        assert_eq!(
            HostConfig {
                hardening: None,
                ..after.clone()
            },
            before
        );
        // Unchanged now: nothing to write.
        assert_eq!(
            with_managed(&updated, &pinned, &accepted(), None, DEFAULT_TPM_UID_BASE).unwrap(),
            None
        );
        // And dropping the acceptance removes the section again.
        let cleared = with_managed(&updated, &pinned, &[], None, DEFAULT_TPM_UID_BASE)
            .unwrap()
            .unwrap();
        assert!(!cleared.contains("hardening"), "{cleared}");
    }

    #[test]
    fn a_cpu_quota_renders_in_the_slice() {
        let h = FakeHost::debian();
        let s = Settings {
            guest_slice: crate::settings::GuestSlice {
                cpu_quota: Some("4800%".into()),
                ..crate::settings::GuestSlice::default()
            },
            ..settings()
        };
        let text = render(&GUEST_SLICE, &values(&s, &h)).unwrap();
        assert!(text.contains("[Slice]\nCPUQuota=4800%\n"), "{text}");
        assert!(!text.contains("AllowedCPUs"));
    }

    // ------------------------------------------- port isolation (ADR-0144)

    /// An isolated class is written as a table, every other class stays the
    /// plain bridge string, and the provider's own parser reads both back.
    #[test]
    fn an_isolated_class_is_written_as_a_table() {
        let h = FakeHost::debian();
        let s = Settings {
            network: vec![
                ("default".into(), "virbr0".into()),
                ("sandbox".into(), "br1".into()),
            ],
            isolate_ports: vec!["sandbox".into()],
            ..settings()
        };
        let text = host_config(&s, &h, &Release::pinned()).unwrap();
        assert!(text.contains("default = \"virbr0\""), "{text}");
        // The serializer writes the table form as a sub-table, which is the
        // same TOML as the inline spelling and reads back identically.
        assert!(text.contains("[network_classes.sandbox]"), "{text}");
        assert!(text.contains("bridge = \"br1\""), "{text}");
        assert!(text.contains("isolate_ports = true"), "{text}");
        assert_eq!(
            text.matches("isolate_ports").count(),
            1,
            "only the isolated class carries the attribute: {text}"
        );
        let c = HostConfig::parse(&text).unwrap();
        assert!(!c.isolate_ports("default"));
        assert!(c.isolate_ports("sandbox"));
        assert_eq!(c.bridge("sandbox"), Some("br1"));
    }

    #[test]
    fn no_isolation_writes_only_plain_bridge_strings() {
        let h = FakeHost::debian();
        let text = host_config(&settings(), &h, &Release::pinned()).unwrap();
        assert!(!text.contains("isolate_ports"), "{text}");
    }

    #[test]
    fn a_move_setting_writes_the_move_section_and_none_writes_none() {
        let h = FakeHost::debian();
        let none =
            HostConfig::parse(&host_config(&settings(), &h, &Release::pinned()).unwrap()).unwrap();
        assert!(none.r#move.is_none());
        let mut s = settings();
        s.r#move = Some(
            banlieue_provider_cloud_hypervisor::host_config::MoveSection {
                listen: "192.0.2.12:7443".parse().unwrap(),
                idle_timeout_secs: 300,
            },
        );
        let c = HostConfig::parse(&host_config(&s, &h, &Release::pinned()).unwrap()).unwrap();
        assert_eq!(c.r#move, s.r#move);
    }
    // ------------------------------------------------- VFIO (ADR-0136)

    fn rendered(name: &str) -> String {
        let h = FakeHost::debian();
        let t = UNIT_TEMPLATES.iter().find(|t| t.name == name).unwrap();
        render(t, &values(&settings(), &h)).unwrap()
    }

    fn lines(text: &str) -> Vec<&str> {
        text.lines()
            .filter(|l| !l.starts_with('#') && !l.trim().is_empty())
            .collect()
    }

    /// The grant runs as root on a request the provider writes: nothing the
    /// provider controls may reach its environment, and it holds only what
    /// changing an owner needs (ADR-0136 Decision 5). Root writes `/sys` and
    /// `/proc/sys` without a capability, so they are read-only mounts
    /// beside `/dev` (ADR-0136, amended 2026-12-20).
    #[test]
    fn the_vfio_grant_unit_is_root_hardened_and_takes_no_environment() {
        let text = rendered("banlieue-vfio@.service");
        let l = lines(&text);
        assert!(
            !l.iter().any(|x| x.starts_with("Environment")),
            "no environment for root: {l:?}"
        );
        for want in [
            "Type=oneshot",
            "RemainAfterExit=yes",
            "User=root",
            "ExecStart=/usr/local/bin/banlieue host cloud-hypervisor vfio-grant --uid %i",
            "ExecStop=/usr/local/bin/banlieue host cloud-hypervisor vfio-release --uid %i",
            "CapabilityBoundingSet=CAP_CHOWN CAP_FOWNER CAP_DAC_READ_SEARCH",
            "NoNewPrivileges=yes",
            "ProtectSystem=strict",
            "ProtectHome=yes",
            "PrivateTmp=yes",
            "PrivateNetwork=yes",
            "PrivateIPC=yes",
            "RestrictAddressFamilies=AF_UNIX",
            "ProtectKernelModules=yes",
            "LockPersonality=yes",
            "MemoryDenyWriteExecute=yes",
            "SystemCallArchitectures=native",
            "SystemCallFilter=@system-service",
            "DevicePolicy=closed",
            "ReadOnlyPaths=/dev /sys /proc",
            "ReadWritePaths=/dev/vfio",
        ] {
            assert!(l.contains(&want), "missing {want:?}");
        }
        assert!(
            !l.iter().any(|x| x.starts_with("DeviceAllow")),
            "changing an owner opens nothing"
        );
        assert_eq!(
            l.iter()
                .filter(|x| x.starts_with("ReadWritePaths="))
                .count(),
            1,
            "nothing else writable"
        );
    }

    /// A device guest pins its memory and opens its group (ADR-0136
    /// Decisions 5 and 6); the sandbox otherwise stays as it was.
    #[test]
    fn the_guest_unit_can_open_vfio_and_lock_memory() {
        let l_text = rendered("banlieue-ch@.service");
        let l = lines(&l_text);
        for want in [
            "LimitMEMLOCK=infinity",
            "DeviceAllow=/dev/vfio/vfio rw",
            "DeviceAllow=char-vfio rw",
            "DevicePolicy=closed",
            "ReadOnlyPaths=/dev",
        ] {
            assert!(l.contains(&want), "missing {want:?}");
        }
    }

    // ------------------------------------------- VMM sandbox (ADR-0194)

    /// What ADR-0194 adds to the guest VMM and to its swtpm: the escaped
    /// process keeps only `AF_UNIX`, and no IP socket of the unit passes
    /// the cgroup filter.
    const NO_NETWORK_SANDBOX: [&str; 10] = [
        "RestrictAddressFamilies=AF_UNIX",
        "IPAddressDeny=any",
        "RestrictNamespaces=yes",
        "ProtectKernelModules=yes",
        "LockPersonality=yes",
        "RestrictRealtime=yes",
        "MemoryDenyWriteExecute=yes",
        "SystemCallArchitectures=native",
        "CapabilityBoundingSet=",
        "PrivateIPC=yes",
    ];

    /// An escaped VMM has no IP, netlink, packet or vsock socket on the
    /// host (ADR-0194 Decision 1): the tap is a character device and every
    /// other channel it has (API, migration, vsock, vTPM) is a unix socket.
    #[test]
    fn the_guest_vmm_opens_unix_sockets_only() {
        let text = rendered("banlieue-ch@.service");
        let l = lines(&text);
        for want in NO_NETWORK_SANDBOX {
            assert!(l.contains(&want), "missing {want:?}");
        }
        let families: Vec<&&str> = l
            .iter()
            .filter(|x| x.starts_with("RestrictAddressFamilies="))
            .collect();
        assert_eq!(
            families,
            [&"RestrictAddressFamilies=AF_UNIX"],
            "one list, unix only"
        );
        assert!(
            !l.iter().any(|x| x.starts_with("IPAddressAllow")),
            "no address is let back in"
        );
    }

    /// The tap lives in the host's network namespace and Cloud Hypervisor
    /// attaches to it by name, so the VMM cannot have a private one
    /// (ADR-0194 Decision 2); it needs the tap, kvm and vfio devices and
    /// nothing a sandbox option would add.
    #[test]
    fn the_guest_vmm_keeps_the_host_network_namespace_and_its_devices() {
        let text = rendered("banlieue-ch@.service");
        let l = lines(&text);
        assert!(!l.iter().any(|x| x.starts_with("PrivateNetwork")), "{l:?}");
        assert!(!l.iter().any(|x| x.starts_with("PrivateUsers")), "{l:?}");
        assert!(!l.iter().any(|x| x.starts_with("ProtectClock")), "{l:?}");
        let devices: Vec<&&str> = l.iter().filter(|x| x.starts_with("DeviceAllow")).collect();
        assert_eq!(
            devices,
            [
                &"DeviceAllow=/dev/kvm rw",
                &"DeviceAllow=/dev/net/tun rw",
                &"DeviceAllow=/dev/vfio/vfio rw",
                &"DeviceAllow=char-vfio rw",
            ]
        );
    }

    /// `ProtectKernelTunables=`, `ProtectControlGroups=` and `MountAPIVFS=`
    /// mount `/dev` afresh over `ReadOnlyPaths=/dev`, so `/dev/shm` is
    /// writable again and two escaped VMMs could share files there (measured
    /// on systemd 257, ADR-0194 Decision 3). `PrivateDevices=` would take
    /// away `/dev/kvm` and `/dev/net/tun`. The VFIO grant runs as root with
    /// `CAP_CHOWN` and `CAP_FOWNER`: with a fresh `/dev` it could re-own and
    /// write any node there, not only `/dev/vfio` (ADR-0136, amended
    /// 2026-12-20).
    #[test]
    fn the_guest_units_set_nothing_that_undoes_the_read_only_dev() {
        for name in [
            "banlieue-ch@.service",
            "banlieue-swtpm@.service",
            "banlieue-vfio@.service",
        ] {
            let text = rendered(name);
            let l = lines(&text);
            let mut read_only = l
                .iter()
                .filter_map(|x| x.strip_prefix("ReadOnlyPaths="))
                .flat_map(|v| v.split_whitespace());
            assert!(read_only.any(|p| p == "/dev"), "{name}");
            for key in [
                "ProtectKernelTunables",
                "ProtectControlGroups",
                "MountAPIVFS",
                "PrivateDevices",
            ] {
                assert!(!l.iter().any(|x| x.starts_with(key)), "{name} sets {key}");
            }
        }
    }

    /// The guest's swtpm talks to its VMM over one unix socket and nothing
    /// else (ADR-0194 Decision 3).
    #[test]
    fn the_vtpm_opens_unix_sockets_only() {
        let text = rendered("banlieue-swtpm@.service");
        let l = lines(&text);
        for want in NO_NETWORK_SANDBOX {
            assert!(l.contains(&want), "missing {want:?}");
        }
        assert!(l.contains(&"PrivateNetwork=yes"), "{l:?}");
        assert!(
            !l.iter().any(|x| x.starts_with("DeviceAllow")),
            "swtpm opens no device"
        );
    }

    /// The provider may only start, stop and reset the grant, for a uid in
    /// the guest range; never set a property on it.
    #[test]
    fn polkit_lets_the_provider_run_the_grant_and_nothing_more() {
        let h = FakeHost::debian();
        let text = render(&POLKIT_RULE, &values(&settings(), &h)).unwrap();
        assert!(
            text.contains("banlieue-(ch|swtpm|swtpm-setup|vfio)@"),
            "{text}"
        );
        assert!(
            text.contains("verb == \"set-property\" && guest[1] == \"ch\""),
            "{text}"
        );
    }
}
