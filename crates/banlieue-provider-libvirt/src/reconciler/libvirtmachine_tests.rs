// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for the `LibvirtMachine` reconciler.
//!
//! `reconcile` itself needs an API server, so what is covered here is
//! everything it delegates to: the pure mappings, and `converge` / `finalize`
//! driven through [`FakeMachineClient`]. Those two carry the ordering
//! guarantees that matter — volumes before the domain, destroy before
//! undefine, and a verified teardown.

#[cfg(test)]
mod tests {
    use super::super::*;
    use banlieue_api::common::{Firmware, IpamSpec, ProviderReference};
    use banlieue_api::infrastructure::{
        LibvirtBootSource, LibvirtBootSourceKind, LibvirtDiskBus, LibvirtDiskSpec,
        LibvirtNicSource, LibvirtNicSourceKind, LibvirtNicSpec,
    };
    use banlieue_libvirt::DomainIpAddr;

    use crate::machine_client::FakeMachineClient;

    const POOL: &str = "default";
    const SOURCE_VOLUME: &str = "kairos-base.img";

    fn spec(kind: LibvirtBootSourceKind) -> LibvirtMachineSpec {
        LibvirtMachineSpec {
            provider_id: None,
            failure_domain: Some("kvm-a-default".to_string()),
            provider_ref: ProviderReference {
                name: "kvm-a".to_string(),
                namespace: None,
            },
            pool: POOL.to_string(),
            domain_name: "sandboxes-agent-01".to_string(),
            boot_source: LibvirtBootSource {
                kind,
                volume: SOURCE_VOLUME.to_string(),
            },
            vcpus: 2,
            memory_mi_b: 2048,
            firmware: Firmware::Efi,
            machine_type: None,
            tpm_enabled: false,
            disks: vec![LibvirtDiskSpec {
                name: "os".to_string(),
                size_gi_b: 20,
                bus: LibvirtDiskBus::Virtio,
            }],
            network: vec![LibvirtNicSpec {
                name: "eth0".to_string(),
                source: LibvirtNicSource {
                    kind: LibvirtNicSourceKind::Network,
                    name: "default".to_string(),
                },
                model: None,
                mac_address: None,
                ipam: IpamSpec::default(),
            }],
            user_data: None,
            desired_power_state: PowerState::PoweredOn,
            first_boot_sealing: None,
        }
    }

    /// A fake host that already has the pool and the imported source image —
    /// the state the VMImage reconciler leaves behind.
    fn ready_host() -> FakeMachineClient {
        let pool = StoragePool {
            name: POOL.to_string(),
            uuid: [7u8; 16],
        };
        let mut c = FakeMachineClient {
            pools: vec![pool.clone()],
            ..Default::default()
        };
        c.volumes.insert(
            (POOL.to_string(), SOURCE_VOLUME.to_string()),
            StorageVol {
                pool: POOL.to_string(),
                name: SOURCE_VOLUME.to_string(),
                key: format!("/var/lib/libvirt/images/{SOURCE_VOLUME}"),
            },
        );
        c
    }

    // ------------------------------------------------------------------
    // Pure mappings
    // ------------------------------------------------------------------

    #[test]
    fn volume_names_are_derived_from_the_domain_name() {
        assert_eq!(
            volume_name("sandboxes-agent-01", "os"),
            "sandboxes-agent-01-os.qcow2"
        );
    }

    /// The domain name is already namespace-qualified by the controller, so
    /// two namespaces' `db-01` disks cannot collide in one pool.
    #[test]
    fn volume_names_of_same_named_vms_in_different_namespaces_differ() {
        assert_ne!(
            volume_name("prod-db-01", "os"),
            volume_name("staging-db-01", "os")
        );
    }

    /// `ShuttingDown` is still executing. Reporting it off would tell a
    /// consumer it is safe to delete the disk out from under a live guest.
    #[test]
    fn shutting_down_is_still_powered_on() {
        assert_eq!(
            to_power_state(DomainState::ShuttingDown),
            PowerState::PoweredOn
        );
    }

    #[test]
    fn every_domain_state_maps_to_a_power_state() {
        for (state, want) in [
            (DomainState::Running, PowerState::PoweredOn),
            (DomainState::Blocked, PowerState::PoweredOn),
            (DomainState::Paused, PowerState::Suspended),
            (DomainState::PmSuspended, PowerState::Suspended),
            (DomainState::ShutOff, PowerState::PoweredOff),
            (DomainState::Crashed, PowerState::PoweredOff),
            (DomainState::NoState, PowerState::PoweredOff),
            (DomainState::Unknown(99), PowerState::PoweredOff),
        ] {
            assert_eq!(to_power_state(state), want, "{state:?}");
        }
    }

    #[test]
    fn address_sources_map_onto_the_crd_enum() {
        assert_eq!(
            to_address_source(InterfaceAddressSource::Agent),
            LibvirtAddressSource::GuestAgent
        );
        assert_eq!(
            to_address_source(InterfaceAddressSource::Lease),
            LibvirtAddressSource::DhcpLease
        );
        assert_eq!(
            to_address_source(InterfaceAddressSource::Arp),
            LibvirtAddressSource::ArpTable
        );
    }

    fn ifaces(addrs: &[&str]) -> Vec<DomainInterface> {
        vec![DomainInterface {
            name: "enp1s0".to_string(),
            hwaddr: None,
            addrs: addrs
                .iter()
                .map(|a| DomainIpAddr {
                    kind: 0,
                    addr: (*a).to_string(),
                    prefix: 24,
                })
                .collect(),
        }]
    }

    /// The guest agent reports `lo` on every guest. Leaving loopback in would
    /// make `127.0.0.1` the first address of every VM banlieue manages, and
    /// the first address is what most consumers take.
    #[test]
    fn loopback_and_link_local_are_not_machine_addresses() {
        let got = to_machine_addresses(&ifaces(&[
            "127.0.0.1",
            "127.1.2.3",
            "::1",
            "169.254.10.5",
            "fe80::5054:ff:fe00:1",
            "FE80::1",
            "192.0.2.24",
        ]));
        let addrs: Vec<&str> = got.iter().map(|a| a.address.as_str()).collect();
        assert_eq!(addrs, vec!["192.0.2.24"]);
    }

    /// `fec0::` is site-local, deprecated but routable, and explicitly *not*
    /// link-local — the `fe80::/10` test must not swallow it.
    #[test]
    fn site_local_ipv6_is_kept() {
        let got = to_machine_addresses(&ifaces(&["fec0::1"]));
        assert_eq!(got.len(), 1);
    }

    #[test]
    fn addresses_are_reported_as_internal_ips() {
        let got = to_machine_addresses(&ifaces(&["192.0.2.24"]));
        assert_eq!(got[0].address_type, MachineAddressType::InternalIP);
    }

    #[test]
    fn formats_a_uuid_in_canonical_form() {
        let uuid = [
            0x0f, 0x3c, 0x9a, 0x1e, 0x00, 0x00, 0x40, 0x00, 0x80, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x01,
        ];
        assert_eq!(format_uuid(&uuid), "0f3c9a1e-0000-4000-8000-000000000001");
    }

    // ------------------------------------------------------------------
    // converge
    // ------------------------------------------------------------------

    // ---- install-media eject (ADR-0044) ------------------------------

    #[test]
    fn eject_is_decided_only_once_the_guest_is_installed() {
        // The whole point of ADR-0043 was a signal that distinguishes the
        // INSTALLED system from the live installer. Ejecting before it fires
        // pulls the ISO out from under a running install.
        assert!(!should_eject_install_media(true, false, false));
        assert!(should_eject_install_media(true, false, true));
    }

    #[test]
    fn eject_is_skipped_when_there_was_never_install_media() {
        // An Immediate-mode machine has no cdrom to eject; asking libvirt to
        // update a device that does not exist is an error, not a no-op.
        assert!(!should_eject_install_media(false, false, true));
    }

    #[test]
    fn eject_is_not_repeated_once_done() {
        assert!(!should_eject_install_media(true, true, true));
    }

    #[tokio::test]
    async fn converge_ejects_install_media_once_the_guest_reports_installed() {
        let mut c = ready_host();
        c.guest_agent.insert("sandboxes-agent-01".to_string());
        c.guest_installed.insert("sandboxes-agent-01".to_string());
        let s = spec(LibvirtBootSourceKind::InstallMedia);

        let observed = converge(&mut c, &s, false, false).await.expect("converge");

        assert_eq!(observed.install_media_detached, Some(true));
        assert!(
            c.ejected.contains("sandboxes-agent-01"),
            "calls: {:?}",
            c.calls
        );
    }

    #[tokio::test]
    async fn converge_does_not_eject_while_the_install_is_still_running() {
        let mut c = ready_host();
        // Agent answering, marker absent: the installer is up, not the
        // installed system.
        c.guest_agent.insert("sandboxes-agent-01".to_string());
        let s = spec(LibvirtBootSourceKind::InstallMedia);

        let observed = converge(&mut c, &s, false, false).await.expect("converge");

        assert_eq!(observed.install_media_detached, Some(false));
        assert!(!c.ejected.contains("sandboxes-agent-01"));
    }

    #[tokio::test]
    async fn an_already_ejected_machine_is_redefined_without_the_install_cdrom() {
        // converge re-defines the domain XML every pass. If the rendered XML
        // still carried the installer, the next define would put the medium
        // straight back and the eject would silently undo itself.
        let mut c = ready_host();
        c.guest_agent.insert("sandboxes-agent-01".to_string());
        c.guest_installed.insert("sandboxes-agent-01".to_string());
        let s = spec(LibvirtBootSourceKind::InstallMedia);

        converge(&mut c, &s, true, false).await.expect("converge");

        let defined = c.defined_xml.last().expect("a domain was defined");
        assert!(
            !defined.contains("install"),
            "redefine must not re-attach the installer:\n{defined}"
        );
        assert!(
            !defined.contains("<boot dev='cdrom'/>"),
            "and must not still prefer booting from it:\n{defined}"
        );
    }

    #[tokio::test]
    async fn an_immediate_machine_reports_nothing_to_detach() {
        let mut c = ready_host();
        c.guest_agent.insert("sandboxes-agent-01".to_string());
        c.guest_installed.insert("sandboxes-agent-01".to_string());
        let s = spec(LibvirtBootSourceKind::BackingVolume);

        let observed = converge(&mut c, &s, false, false).await.expect("converge");

        // None, not Some(false): "nothing to do" must stay distinguishable
        // from "attached and still pending", or GuestReady would never fire
        // for an Immediate machine.
        assert_eq!(observed.install_media_detached, None);
    }

    #[tokio::test]
    async fn converge_creates_the_os_disk_then_defines_and_starts() {
        let mut c = ready_host();
        let s = spec(LibvirtBootSourceKind::InstallMedia);
        let observed = converge(&mut c, &s, false, false).await.expect("converge");

        assert_eq!(observed.domain.name, "sandboxes-agent-01");
        assert_eq!(observed.state, DomainState::Running);

        // Order is the assertion: a domain defined before its disk exists
        // points at nothing.
        let create = c
            .calls
            .iter()
            .position(|x| x == "create_volume:sandboxes-agent-01-os.qcow2")
            .expect("os disk created");
        let define = c
            .calls
            .iter()
            .position(|x| x == "define_domain:sandboxes-agent-01")
            .expect("domain defined");
        let start = c
            .calls
            .iter()
            .position(|x| x == "start_domain:sandboxes-agent-01")
            .expect("domain started");
        assert!(create < define, "{:?}", c.calls);
        assert!(define < start, "{:?}", c.calls);
    }

    /// A pool that does not notice a new file makes the *next* reconcile's
    /// lookup fail for no visible reason, so the refresh is not optional.
    #[tokio::test]
    async fn converge_refreshes_the_pool_after_creating_a_volume() {
        let mut c = ready_host();
        let s = spec(LibvirtBootSourceKind::InstallMedia);
        converge(&mut c, &s, false, false).await.expect("converge");
        assert!(
            c.calls.contains(&"refresh_pool:default".to_string()),
            "{:?}",
            c.calls
        );
    }

    /// Re-entering the reconciler must not recreate a disk that already
    /// exists — that would discard a running VM's data.
    #[tokio::test]
    async fn converge_is_idempotent_and_reuses_an_existing_disk() {
        let mut c = ready_host();
        let s = spec(LibvirtBootSourceKind::InstallMedia);
        converge(&mut c, &s, false, false)
            .await
            .expect("first pass");
        let after_first = c.calls.len();
        converge(&mut c, &s, false, false)
            .await
            .expect("second pass");

        // Count the OS disk specifically: a machine also creates a
        // cloud-init seed volume (ADR-0054), and counting every create
        // would conflate the two.
        let creates = c
            .calls
            .iter()
            .filter(|x| x.as_str() == "create_volume:sandboxes-agent-01-os.qcow2")
            .count();
        assert_eq!(creates, 1, "OS disk created twice: {:?}", c.calls);
        let seed_creates = c
            .calls
            .iter()
            .filter(|x| x.as_str() == "create_volume:sandboxes-agent-01-cidata.iso")
            .count();
        assert_eq!(seed_creates, 1, "seed created twice: {:?}", c.calls);
        assert!(c.calls.len() > after_first, "second pass did nothing");
    }

    /// A second pass over an already-running domain must not restart it.
    #[tokio::test]
    async fn converge_does_not_restart_a_running_domain() {
        let mut c = ready_host();
        let s = spec(LibvirtBootSourceKind::InstallMedia);
        converge(&mut c, &s, false, false)
            .await
            .expect("first pass");
        converge(&mut c, &s, false, false)
            .await
            .expect("second pass");
        let starts = c
            .calls
            .iter()
            .filter(|x| x.starts_with("start_domain:"))
            .count();
        assert_eq!(starts, 1, "{:?}", c.calls);
    }

    #[tokio::test]
    async fn converge_stops_a_domain_the_spec_wants_powered_off() {
        let mut c = ready_host();
        let mut s = spec(LibvirtBootSourceKind::InstallMedia);
        converge(&mut c, &s, false, false).await.expect("start it");

        s.desired_power_state = PowerState::PoweredOff;
        let observed = converge(&mut c, &s, false, false).await.expect("stop it");
        assert_eq!(observed.state, DomainState::ShutOff);
    }

    /// The boot source must already be on the host — importing it belongs to
    /// the VMImage reconciler, and a machine that silently proceeded without
    /// it would define a domain booting from nothing.
    #[tokio::test]
    async fn converge_fails_clearly_when_the_image_has_not_been_imported() {
        let mut c = FakeMachineClient {
            pools: vec![StoragePool {
                name: POOL.to_string(),
                uuid: [7u8; 16],
            }],
            ..Default::default()
        };
        let err = converge(
            &mut c,
            &spec(LibvirtBootSourceKind::InstallMedia),
            false,
            false,
        )
        .await
        .expect_err("should fail");
        assert!(
            err.to_string().contains("has not finished importing"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn converge_fails_clearly_when_the_pool_is_missing() {
        let mut c = FakeMachineClient::default();
        let err = converge(
            &mut c,
            &spec(LibvirtBootSourceKind::InstallMedia),
            false,
            false,
        )
        .await
        .expect_err("should fail");
        assert!(err.to_string().contains("storage pool"), "{err}");
    }

    #[tokio::test]
    async fn converge_creates_a_volume_per_data_disk() {
        let mut c = ready_host();
        let mut s = spec(LibvirtBootSourceKind::InstallMedia);
        s.disks.push(LibvirtDiskSpec {
            name: "data".to_string(),
            size_gi_b: 100,
            bus: LibvirtDiskBus::Virtio,
        });
        converge(&mut c, &s, false, false).await.expect("converge");
        assert!(
            c.calls
                .contains(&"create_volume:sandboxes-agent-01-data.qcow2".to_string()),
            "{:?}",
            c.calls
        );
    }

    /// No address yet is the normal state for a guest that is still
    /// installing — `None`, not an error, so the reconciler requeues.
    #[tokio::test]
    async fn converge_reports_no_addresses_while_the_guest_is_booting() {
        let mut c = ready_host();
        let observed = converge(
            &mut c,
            &spec(LibvirtBootSourceKind::InstallMedia),
            false,
            false,
        )
        .await
        .expect("converge");
        assert!(observed.addresses.is_empty());
        assert!(observed.address_source.is_none());
    }

    #[tokio::test]
    async fn converge_reports_addresses_and_their_source() {
        let mut c = ready_host();
        c.addresses_by_source.insert(
            InterfaceAddressSource::Agent as u32,
            ifaces(&["127.0.0.1", "192.0.2.24"]),
        );
        let observed = converge(
            &mut c,
            &spec(LibvirtBootSourceKind::InstallMedia),
            false,
            false,
        )
        .await
        .expect("converge");
        assert_eq!(observed.addresses.len(), 1);
        assert_eq!(observed.addresses[0].address, "192.0.2.24");
        assert_eq!(
            observed.address_source,
            Some(LibvirtAddressSource::GuestAgent)
        );
    }

    // ------------------------------------------------------------------
    // declared addresses (ADR-0114, amendment 2026-11-06)
    // ------------------------------------------------------------------

    /// The gap the amendment closes: a static guest with no agent answers
    /// no source, so its declared address is reported, labelled `Static`.
    #[tokio::test]
    async fn a_running_static_machine_no_source_answers_reports_its_declared_address() {
        let mut c = ready_host();
        let observed = converge(&mut c, &static_spec(), false, false)
            .await
            .expect("converge");
        assert_eq!(observed.addresses.len(), 1);
        assert_eq!(observed.addresses[0].address, "192.0.2.10");
        assert_eq!(observed.address_source, Some(LibvirtAddressSource::Static));
    }

    /// Decision 1: an observed address always wins over the declared one.
    #[tokio::test]
    async fn an_observed_address_wins_over_the_declared_one() {
        let mut c = ready_host();
        c.addresses_by_source.insert(
            InterfaceAddressSource::Agent as u32,
            ifaces(&["192.0.2.77"]),
        );
        let observed = converge(&mut c, &static_spec(), false, false)
            .await
            .expect("converge");
        let addrs: Vec<&str> = observed
            .addresses
            .iter()
            .map(|a| a.address.as_str())
            .collect();
        assert_eq!(addrs, ["192.0.2.77"]);
        assert_eq!(
            observed.address_source,
            Some(LibvirtAddressSource::GuestAgent)
        );
    }

    /// Decision 2: a stopped machine reports no address, declared or not.
    #[tokio::test]
    async fn a_stopped_static_machine_reports_no_address() {
        let mut c = ready_host();
        let mut s = static_spec();
        s.desired_power_state = PowerState::PoweredOff;
        let observed = converge(&mut c, &s, false, false).await.expect("converge");
        assert!(observed.addresses.is_empty());
        assert!(observed.address_source.is_none());
    }

    // ------------------------------------------------------------------
    // ARP observations are held while the domain runs
    // ------------------------------------------------------------------

    /// One `InternalIP` address.
    fn internal_ip(addr: &str) -> MachineAddress {
        MachineAddress {
            address_type: MachineAddressType::InternalIP,
            address: addr.to_string(),
        }
    }

    /// A machine whose last published status came from the ARP table.
    fn machine_seen_by_arp(addr: &str) -> LibvirtMachine {
        let mut machine = machine_cr();
        machine.status = Some(LibvirtMachineStatus {
            addresses: vec![internal_ip(addr)],
            address_source: Some(LibvirtAddressSource::ArpTable),
            ..Default::default()
        });
        machine
    }

    /// libvirt's ARP source reports a neighbour only while the host's entry
    /// is `REACHABLE` or `STALE` (`virarptable.c`), so a reconcile that lands
    /// while the kernel re-validates it (`DELAY`, `PROBE`) sees nothing. That
    /// gap must not retract an address a previous pass observed.
    #[test]
    fn a_running_machine_keeps_its_arp_address_when_no_source_answers() {
        let machine = machine_seen_by_arp("192.0.2.40");
        let observed = observed_running();
        let st = build_status(&machine, &observed, 1);
        assert_eq!(st.addresses, vec![internal_ip("192.0.2.40")]);
        assert_eq!(st.address_source, Some(LibvirtAddressSource::ArpTable));
    }

    /// An observation beats a declaration (ADR-0114 amendment), including
    /// one that is held: the declared fallback must not flip a machine ARP
    /// has seen back to `Static` every time the entry is re-validated.
    #[test]
    fn a_held_arp_address_wins_over_the_declared_one() {
        let machine = machine_seen_by_arp("192.0.2.40");
        let mut observed = observed_running();
        observed.addresses = vec![internal_ip("192.0.2.10")];
        observed.address_source = Some(LibvirtAddressSource::Static);
        let st = build_status(&machine, &observed, 1);
        assert_eq!(st.addresses, vec![internal_ip("192.0.2.40")]);
        assert_eq!(st.address_source, Some(LibvirtAddressSource::ArpTable));
    }

    /// A fresh observation replaces the held one.
    #[test]
    fn a_new_observation_replaces_a_held_arp_address() {
        let machine = machine_seen_by_arp("192.0.2.40");
        let mut observed = observed_running();
        observed.addresses = vec![internal_ip("192.0.2.41")];
        observed.address_source = Some(LibvirtAddressSource::ArpTable);
        let st = build_status(&machine, &observed, 1);
        assert_eq!(st.addresses, vec![internal_ip("192.0.2.41")]);
    }

    /// A stopped machine has no address, held or not.
    #[test]
    fn a_stopped_machine_drops_its_held_arp_address() {
        let machine = machine_seen_by_arp("192.0.2.40");
        let mut observed = observed_running();
        observed.state = DomainState::ShutOff;
        let st = build_status(&machine, &observed, 1);
        assert!(st.addresses.is_empty());
        assert!(st.address_source.is_none());
    }

    /// The predicate itself: it holds only a non-empty ARP observation of
    /// a running domain that this pass saw nothing for.
    #[test]
    fn holds_arp_observation_needs_arp_running_and_nothing_observed() {
        let seen = machine_seen_by_arp("192.0.2.40").status.unwrap_or_default();
        let mut observed = observed_running();
        assert!(holds_arp_observation(&seen, &observed));

        observed.address_source = Some(LibvirtAddressSource::DhcpLease);
        assert!(!holds_arp_observation(&seen, &observed));

        let mut empty = seen.clone();
        empty.addresses.clear();
        assert!(!holds_arp_observation(&empty, &observed_running()));

        assert!(!holds_arp_observation(
            &LibvirtMachineStatus::default(),
            &observed_running()
        ));
    }

    /// Only ARP is held: it is the one source that is intermittent by
    /// construction. An agent that stops answering is news.
    #[test]
    fn an_agent_address_is_not_held() {
        let mut machine = machine_seen_by_arp("192.0.2.40");
        if let Some(st) = machine.status.as_mut() {
            st.address_source = Some(LibvirtAddressSource::GuestAgent);
        }
        let st = build_status(&machine, &observed_running(), 1);
        assert!(st.addresses.is_empty());
        assert!(st.address_source.is_none());
    }

    // ------------------------------------------------------------------
    // finalize
    // ------------------------------------------------------------------

    /// Destroy before undefine before volume deletion. Deleting a running
    /// domain's disk gives the guest I/O errors rather than a clean stop.
    #[tokio::test]
    async fn finalize_tears_down_in_the_only_safe_order() {
        let mut c = ready_host();
        let s = spec(LibvirtBootSourceKind::InstallMedia);
        converge(&mut c, &s, false, false).await.expect("converge");
        c.calls.clear();

        finalize_backend(&mut c, &s).await.expect("finalize");

        let destroy = c.calls.iter().position(|x| x.starts_with("destroy:"));
        let undefine = c.calls.iter().position(|x| x.starts_with("undefine:"));
        let delete = c.calls.iter().position(|x| x.starts_with("delete_volume:"));
        assert!(destroy < undefine, "{:?}", c.calls);
        assert!(undefine < delete, "{:?}", c.calls);
    }

    // ------------------------------------------------------------------
    // bug-177: a machine deleted while this pass was creating it
    // ------------------------------------------------------------------

    fn api_error(code: u16, reason: &str) -> kube::Error {
        kube::Error::Api(
            kube::core::Status::failure("test", reason)
                .with_code(code)
                .boxed(),
        )
    }

    #[test]
    fn a_machine_gone_from_the_api_is_recognised() {
        assert!(is_gone(&Error::Kube(api_error(404, "NotFound"))));
        assert!(is_gone(&Error::Sdk(banlieue_provider_sdk::Error::Kube(
            api_error(404, "NotFound")
        ))));
        assert!(!is_gone(&Error::Kube(api_error(409, "Conflict"))));
        assert!(!is_gone(&Error::Libvirt("connection reset".into())));
    }

    /// When the report-back finds the machine gone, the pass removes what it
    /// created, so nothing is left running for an object nobody owns.
    #[tokio::test]
    async fn a_pass_that_finds_its_machine_gone_removes_what_it_created() {
        let mut c = ready_host();
        let s = spec(LibvirtBootSourceKind::InstallMedia);
        converge(&mut c, &s, false, false).await.expect("converge");
        assert!(
            c.domains.contains_key(&s.domain_name),
            "converge defined it"
        );

        compensate_gone(&mut c, &s).await.expect("compensate");

        assert!(
            c.domains.is_empty(),
            "domain left behind: {:?}",
            c.domains.keys()
        );
        assert_eq!(
            c.volumes.keys().collect::<Vec<_>>(),
            vec![&(POOL.to_string(), SOURCE_VOLUME.to_string())],
            "only the shared source image may remain"
        );
    }

    /// The boot source is a shared image owned by the VMImage reconciler.
    /// Deleting it with one machine would break every other VM using it.
    #[tokio::test]
    async fn finalize_never_deletes_the_shared_boot_source() {
        let mut c = ready_host();
        let s = spec(LibvirtBootSourceKind::InstallMedia);
        converge(&mut c, &s, false, false).await.expect("converge");
        finalize_backend(&mut c, &s).await.expect("finalize");

        assert!(
            c.volumes
                .contains_key(&(POOL.to_string(), SOURCE_VOLUME.to_string())),
            "the shared image was deleted"
        );
    }

    #[tokio::test]
    async fn finalize_removes_every_disk_it_created() {
        let mut c = ready_host();
        let mut s = spec(LibvirtBootSourceKind::InstallMedia);
        s.disks.push(LibvirtDiskSpec {
            name: "data".to_string(),
            size_gi_b: 10,
            bus: LibvirtDiskBus::Virtio,
        });
        converge(&mut c, &s, false, false).await.expect("converge");
        finalize_backend(&mut c, &s).await.expect("finalize");

        assert_eq!(c.volumes.len(), 1, "only the shared image should remain");
        assert!(c.domains.is_empty(), "domain still defined");
    }

    /// Deleting a machine that was never realised must not fail — that is the
    /// common case when a VirtualMachine is deleted mid-provision.
    #[tokio::test]
    async fn finalize_is_a_no_op_when_nothing_was_created() {
        let mut c = ready_host();
        finalize_backend(&mut c, &spec(LibvirtBootSourceKind::InstallMedia))
            .await
            .expect("finalize must tolerate an unrealised machine");
    }

    // ------------------------------------------------------------------
    // Backing format
    // ------------------------------------------------------------------

    /// From the name, never the contents. Probing is what libvirt refuses to
    /// do and what banlieue must not reintroduce: a raw image whose first
    /// bytes look like a qcow2 header would otherwise be read as one, and the
    /// backing file it names can be any path the daemon can read.
    #[test]
    fn backing_format_comes_from_the_volume_name() {
        assert_eq!(backing_format("ubuntu-22.04.qcow2"), "qcow2");
        assert_eq!(backing_format("base.qcow"), "qcow2");
        assert_eq!(backing_format("kairos-sandbox.raw"), "raw");
        assert_eq!(backing_format("disk.img"), "raw");
    }

    /// banlieue's own imports are always `.raw` (ADR-0011), so the fallback
    /// is correct for them by construction rather than by luck.
    #[test]
    fn an_unextensioned_volume_falls_back_to_raw() {
        assert_eq!(backing_format("noextension"), "raw");
        assert_eq!(backing_format(""), "raw");
    }

    /// An overlay over a qcow2 backing file must declare qcow2, or current
    /// libvirt refuses the volume outright.
    #[tokio::test]
    async fn an_immediate_machine_declares_its_backing_format() {
        let pool = StoragePool {
            name: POOL.to_string(),
            uuid: [7u8; 16],
        };
        let mut c = FakeMachineClient {
            pools: vec![pool],
            ..Default::default()
        };
        c.volumes.insert(
            (POOL.to_string(), "ubuntu.qcow2".to_string()),
            StorageVol {
                pool: POOL.to_string(),
                name: "ubuntu.qcow2".to_string(),
                key: "/var/lib/libvirt/images/ubuntu.qcow2".to_string(),
            },
        );
        let mut s = spec(LibvirtBootSourceKind::BackingVolume);
        s.boot_source.volume = "ubuntu.qcow2".to_string();

        converge(&mut c, &s, false, false).await.expect("converge");
        assert!(
            c.calls
                .contains(&"create_volume:sandboxes-agent-01-os.qcow2".to_string()),
            "{:?}",
            c.calls
        );

        // The document, not just the call. Asserting only that *a* volume was
        // created is what let this ship wrong: libvirt does not probe a
        // backing file's format, so a declared `raw` over a qcow2 image is
        // accepted, and the guest then reads the qcow2 header as its
        // partition table and never boots.
        let xml = c
            .created_volume_xml
            .get("sandboxes-agent-01-os.qcow2")
            .expect("os disk XML");
        assert!(
            xml.contains("<format type='qcow2'/></backingStore>"),
            "overlay over ubuntu.qcow2 must declare a qcow2 backing format, got {xml}"
        );
    }

    /// The other half: a `.raw` backing volume must still declare raw.
    /// banlieue's own imports are raw (ADR-0011), so this is the common path
    /// and a fix for the qcow2 case must not invert it.
    #[tokio::test]
    async fn a_raw_backing_volume_still_declares_raw() {
        let pool = StoragePool {
            name: POOL.to_string(),
            uuid: [7u8; 16],
        };
        let mut c = FakeMachineClient {
            pools: vec![pool],
            ..Default::default()
        };
        c.volumes.insert(
            (POOL.to_string(), "kairos.raw".to_string()),
            StorageVol {
                pool: POOL.to_string(),
                name: "kairos.raw".to_string(),
                key: "/var/lib/libvirt/images/kairos.raw".to_string(),
            },
        );
        let mut s = spec(LibvirtBootSourceKind::BackingVolume);
        s.boot_source.volume = "kairos.raw".to_string();

        converge(&mut c, &s, false, false).await.expect("converge");
        let xml = c
            .created_volume_xml
            .get("sandboxes-agent-01-os.qcow2")
            .expect("os disk XML");
        assert!(
            xml.contains("<format type='raw'/></backingStore>"),
            "overlay over kairos.raw must declare a raw backing format, got {xml}"
        );
    }

    // ------------------------------------------------------------------
    // cloud-init seed (ADR-0054)
    // ------------------------------------------------------------------

    #[test]
    fn seed_volume_is_named_after_the_domain() {
        assert_eq!(
            seed_volume_name("sandboxes-agent-01"),
            "sandboxes-agent-01-cidata.iso"
        );
    }

    /// The gap roadmap 07 was blocked on: `spec.userData` reached
    /// `LibvirtMachine` and then went nowhere. It must end up inside the
    /// seed volume, byte for byte.
    #[tokio::test]
    async fn user_data_reaches_the_seed_volume() {
        let mut c = ready_host();
        let mut s = spec(LibvirtBootSourceKind::InstallMedia);
        s.user_data = Some("#cloud-config\nruncmd:\n  - [echo, marker]\n".to_string());

        converge(&mut c, &s, false, false).await.expect("converge");

        let seed = c
            .uploaded
            .get("sandboxes-agent-01-cidata.iso")
            .expect("seed uploaded");
        assert!(
            seed.windows(13).any(|w| w == b"#cloud-config"),
            "user-data missing from the seed"
        );
        assert!(
            seed.windows(6).any(|w| w == b"marker"),
            "user-data payload not carried verbatim"
        );
    }

    // ------------------------------------------------------------------
    // static addressing in the seed (ADR-0114)
    // ------------------------------------------------------------------

    const MACHINE_UID: &str = "7c9e6679-7425-40de-944b-e07fc1f90ae7";

    fn static_spec() -> LibvirtMachineSpec {
        let mut s = spec(LibvirtBootSourceKind::InstallMedia);
        s.network[0].ipam.static_ = Some(banlieue_api::common::StaticIpamConfig {
            address: "192.0.2.10".to_string(),
            prefix: 24,
            gateway: None,
            nameservers: Vec::new(),
            domain: None,
        });
        s
    }

    fn contains(haystack: &[u8], needle: &str) -> bool {
        haystack
            .windows(needle.len())
            .any(|w| w == needle.as_bytes())
    }

    /// Whether the seed's Joliet tree names `file` (UCS-2, big-endian).
    fn has_file(seed: &[u8], file: &str) -> bool {
        let ucs2: Vec<u8> = file.encode_utf16().flat_map(u16::to_be_bytes).collect();
        seed.windows(ucs2.len()).any(|w| w == ucs2)
    }

    /// libvirtd would pick a MAC the seed cannot know; a static machine gets
    /// one derived from its UID instead, with libvirt's own prefix.
    #[test]
    fn a_static_machine_gets_derived_macs() {
        let mut s = static_spec();
        s.network.push(LibvirtNicSpec {
            name: "eth1".to_string(),
            ..s.network[0].clone()
        });
        s.network[1].ipam = IpamSpec::default();
        let out = with_derived_macs(&s, MACHINE_UID);
        let mac0 = out.network[0].mac_address.clone().expect("eth0 MAC");
        let mac1 = out.network[1].mac_address.clone().expect("eth1 MAC");
        assert!(mac0.starts_with("52:54:00:"), "{mac0}");
        assert_ne!(mac0, mac1, "two NICs must not share a MAC");
        assert_eq!(
            out.network[0].mac_address,
            with_derived_macs(&s, MACHINE_UID).network[0].mac_address,
            "derivation must be stable across reconciles"
        );
    }

    /// A DHCP-only machine keeps libvirtd's choice: an upgrade changes no
    /// running DHCP machine's MAC.
    #[test]
    fn a_dhcp_machine_keeps_libvirt_macs() {
        let s = spec(LibvirtBootSourceKind::InstallMedia);
        assert_eq!(
            with_derived_macs(&s, MACHINE_UID).network[0].mac_address,
            None
        );
    }

    #[test]
    fn an_explicit_mac_is_kept() {
        let mut s = static_spec();
        s.network[0].mac_address = Some("52:54:00:12:34:56".to_string());
        assert_eq!(
            with_derived_macs(&s, MACHINE_UID).network[0]
                .mac_address
                .as_deref(),
            Some("52:54:00:12:34:56")
        );
    }

    /// The gap ADR-0114 closes: a static address reached `LibvirtMachine`
    /// and went nowhere. It must be in the seed, matched by the NIC's MAC.
    #[tokio::test]
    async fn a_static_address_reaches_the_seed() {
        let mut c = ready_host();
        let s = with_derived_macs(&static_spec(), MACHINE_UID);
        let mac = s.network[0].mac_address.clone().unwrap();

        converge(&mut c, &s, false, false).await.expect("converge");

        let seed = c.uploaded.get("sandboxes-agent-01-cidata.iso").unwrap();
        assert!(
            has_file(seed, "network-config"),
            "no network-config in the seed"
        );
        assert!(contains(seed, "'192.0.2.10/24'"), "address missing");
        assert!(
            contains(seed, &mac),
            "the document must match the NIC's MAC"
        );
        assert!(!contains(seed, "routes:"), "no gateway, so no route");
    }

    /// No static NIC: the seed is what it was, with no network-config.
    #[tokio::test]
    async fn a_dhcp_machine_seed_has_no_network_config() {
        let mut c = ready_host();
        let s = spec(LibvirtBootSourceKind::InstallMedia);
        converge(&mut c, &s, false, false).await.expect("converge");
        let seed = c.uploaded.get("sandboxes-agent-01-cidata.iso").unwrap();
        assert!(!has_file(seed, "network-config"));
    }

    /// `instance-id` comes from the domain UUID, so the seed can only be
    /// built after the first define — libvirt assigns the UUID there.
    #[tokio::test]
    async fn the_seed_carries_the_domains_own_uuid() {
        let mut c = ready_host();
        let s = spec(LibvirtBootSourceKind::InstallMedia);
        let observed = converge(&mut c, &s, false, false).await.expect("converge");

        let seed = c.uploaded.get("sandboxes-agent-01-cidata.iso").unwrap();
        let uuid = format_uuid(&observed.domain.uuid);
        let ucs = uuid.as_bytes();
        assert!(
            seed.windows(ucs.len()).any(|w| w == ucs),
            "instance-id must be the domain's UUID"
        );
    }

    /// Deterministic image + existing volume means no rewrite. Rewriting
    /// every reconcile would churn the host's storage for no change.
    #[tokio::test]
    async fn a_second_converge_does_not_rewrite_the_seed() {
        let mut c = ready_host();
        let s = spec(LibvirtBootSourceKind::InstallMedia);
        converge(&mut c, &s, false, false).await.expect("first");
        converge(&mut c, &s, false, false).await.expect("second");
        let uploads = c
            .calls
            .iter()
            .filter(|x| x.starts_with("upload_volume:"))
            .count();
        assert_eq!(uploads, 1, "{:?}", c.calls);
    }

    /// The seed is this machine's, so teardown takes it with everything
    /// else. Leaving it behind would collide with the next VM of the same
    /// name — and that one's cloud-init would read a stale instance-id.
    #[tokio::test]
    async fn finalize_removes_the_seed_volume() {
        let mut c = ready_host();
        let s = spec(LibvirtBootSourceKind::InstallMedia);
        converge(&mut c, &s, false, false).await.expect("converge");
        assert!(c.volumes.contains_key(&(
            POOL.to_string(),
            "sandboxes-agent-01-cidata.iso".to_string()
        )));

        finalize_backend(&mut c, &s).await.expect("finalize");
        assert!(
            !c.volumes.contains_key(&(
                POOL.to_string(),
                "sandboxes-agent-01-cidata.iso".to_string()
            )),
            "the seed volume outlived its domain"
        );
    }

    // ------------------------------------------------------------------
    // GuestReady stickiness (ADR-0043 Decision 5)
    // ------------------------------------------------------------------

    /// The first observation is recorded either way: `None` means "not
    /// looked yet", and once we have looked, `false` is a real answer.
    #[test]
    fn a_first_observation_is_recorded_whichever_way_it_went() {
        assert_eq!(sticky_guest_installed(None, false), Some(false));
        assert_eq!(sticky_guest_installed(None, true), Some(true));
    }

    /// The decision this function exists for. The marker lives in the
    /// guest's `/run`, so it vanishes on a power cycle — but a VM that was
    /// stopped has not become uninstalled. Without stickiness a warm pool
    /// member would drop out of its pool on every power cycle, and the pool
    /// would replace a perfectly good VM.
    #[test]
    fn installed_never_goes_back_to_not_installed() {
        assert_eq!(sticky_guest_installed(Some(true), false), Some(true));
        assert_eq!(sticky_guest_installed(Some(true), true), Some(true));
    }

    /// Not-installed is not sticky: a guest still installing must be able
    /// to become installed, which is the entire lifecycle.
    #[test]
    fn not_installed_can_still_become_installed() {
        assert_eq!(sticky_guest_installed(Some(false), true), Some(true));
        assert_eq!(sticky_guest_installed(Some(false), false), Some(false));
    }

    // ------------------------------------------------------------------
    // GuestReady is observed and published (ADR-0043)
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn converge_asks_a_running_guest_whether_it_is_installed() {
        let mut c = ready_host();
        let s = spec(LibvirtBootSourceKind::InstallMedia);
        let observed = converge(&mut c, &s, false, false).await.expect("converge");

        assert!(
            !observed.guest.is_installed(),
            "the fake host reports no marker"
        );
        assert!(
            c.calls
                .iter()
                .any(|x| x == "probe_guest:sandboxes-agent-01"),
            "the guest must actually be asked: {:?}",
            c.calls
        );
    }

    #[tokio::test]
    async fn converge_reports_a_guest_that_has_announced_itself() {
        let mut c = ready_host();
        c.guest_installed.insert("sandboxes-agent-01".to_string());
        let s = spec(LibvirtBootSourceKind::InstallMedia);
        let observed = converge(&mut c, &s, false, false).await.expect("converge");
        assert!(observed.guest.is_installed());
    }

    /// A stopped domain has no agent to answer, so asking is a wasted round
    /// trip on every reconcile of every powered-off VM.
    #[tokio::test]
    async fn converge_does_not_ask_a_stopped_guest() {
        let mut c = ready_host();
        let mut s = spec(LibvirtBootSourceKind::InstallMedia);
        s.desired_power_state = PowerState::PoweredOff;
        let observed = converge(&mut c, &s, false, false).await.expect("converge");

        assert!(!observed.guest.is_installed());
        assert!(
            !c.calls.iter().any(|x| x.starts_with("probe_guest:")),
            "a stopped domain must not be asked: {:?}",
            c.calls
        );
    }

    /// The signal has to reach the CR, not just the Observed struct.
    #[test]
    fn build_status_publishes_guestready_when_the_agent_can_answer() {
        let machine = machine_cr();
        let mut observed = observed_running();

        observed.guest = GuestProbe::NotAnnounced;
        let st = build_status(&machine, &observed, 1);
        assert_eq!(st.guest_installed, Some(false));
        let c = find_condition(&st, condition_types::GUEST_READY).expect("GuestReady published");
        assert_eq!(c.status, condition_status::FALSE);

        observed.guest = GuestProbe::Installed;
        let st = build_status(&machine, &observed, 1);
        assert_eq!(st.guest_installed, Some(true));
        let c = find_condition(&st, condition_types::GUEST_READY).expect("GuestReady published");
        assert_eq!(c.status, condition_status::TRUE);
    }

    /// **An image whose agent never answers must leave `GuestReady`
    /// ABSENT, not `False`.**
    ///
    /// `pool.rs::readiness_signal_absent` decides by condition *type*. A
    /// blanket `False` makes a pool set to `readiness: GuestReady` report
    /// `Warm=False reason=Filling` — "wait a bit" — forever, for an image
    /// that can never announce. Observed on a real cluster before this was
    /// fixed, and it is precisely the failure ADR-0046 Decision 3 exists to
    /// prevent.
    ///
    /// Absent is also the honest answer: an unreachable agent means this
    /// provider cannot evaluate the signal at all, which is the same
    /// position vSphere is in until its transport lands.
    #[test]
    fn an_unreachable_agent_leaves_guestready_absent() {
        let machine = machine_cr();
        let mut observed = observed_running();
        observed.guest = GuestProbe::AgentUnreachable;

        let st = build_status(&machine, &observed, 1);
        assert!(
            find_condition(&st, condition_types::GUEST_READY).is_none(),
            "an image with no guest agent must not publish GuestReady at all"
        );
        assert_eq!(
            st.guest_installed,
            Some(false),
            "the status field still records that we looked"
        );
    }

    /// A member that announced and was then powered off keeps the
    /// condition: stickiness must survive the agent going away, or a warm
    /// member would drop out of its pool on every power cycle.
    #[test]
    fn a_previously_installed_guest_keeps_guestready_when_the_agent_goes_away() {
        let mut machine = machine_cr();
        machine.status = Some(LibvirtMachineStatus {
            guest_installed: Some(true),
            ..Default::default()
        });
        let mut observed = observed_running();
        observed.guest = GuestProbe::AgentUnreachable;

        let st = build_status(&machine, &observed, 1);
        let c = find_condition(&st, condition_types::GUEST_READY)
            .expect("a member that has announced keeps GuestReady");
        assert_eq!(c.status, condition_status::TRUE);
    }

    /// ADR-0043 Decision 4. If `Ready` started depending on the guest
    /// signal, every existing Immediate-mode VM whose image has no phase
    /// stage would regress to not-ready for a marker it never sends.
    #[test]
    fn ready_does_not_depend_on_guestready() {
        let machine = machine_cr();
        let observed = observed_running();
        assert!(!observed.guest.is_installed());

        let st = build_status(&machine, &observed, 1);
        let ready = find_condition(&st, condition_types::READY).expect("Ready published");
        assert_eq!(
            ready.status,
            condition_status::TRUE,
            "a running domain is Ready even with no guest marker"
        );
    }

    /// A `LibvirtMachine` CR wrapping the shared test spec.
    fn machine_cr() -> LibvirtMachine {
        LibvirtMachine {
            metadata: kube::api::ObjectMeta {
                name: Some("agent-01".to_string()),
                namespace: Some("sandboxes".to_string()),
                ..Default::default()
            },
            spec: spec(LibvirtBootSourceKind::InstallMedia),
            status: None,
        }
    }

    /// A running domain with no addresses yet — the state a member is in
    /// for most of a Deferred install.
    fn observed_running() -> Observed {
        Observed {
            domain: Domain {
                name: "sandboxes-agent-01".to_string(),
                uuid: [1u8; 16],
                id: -1,
            },
            state: DomainState::Running,
            addresses: Vec::new(),
            address_source: None,
            guest: GuestProbe::AgentUnreachable,
            // `None` = nothing to detach, so this helper stays neutral on
            // ADR-0044 and the GuestReady tests below keep testing only the
            // ADR-0043 signal. The eject tests set it explicitly.
            install_media_detached: None,
            // Neutral on ADR-0045 too: the shared spec has `tpm_enabled:
            // false`, so there is no certificate to wait for.
            ek: EkProbe::NotPublished,
            // Neutral on ADR-0088: no sealing report, and the shared spec
            // declares no firstBootSealing.
            sealed: Vec::new(),
            now: k8s_openapi::jiff::Timestamp::now(),
        }
    }

    /// A PEM certificate issued to the domain `observed_running` describes.
    /// Only the shape matters to `build_status`; the parsing is proven in
    /// `guest_tests.rs` against a real `swtpm_localca` certificate.
    const EK_PEM: &str = "-----BEGIN CERTIFICATE-----\nstub\n-----END CERTIFICATE-----";
    const EK_ECC_PEM: &str = "-----BEGIN CERTIFICATE-----\necc-stub\n-----END CERTIFICATE-----";

    fn find_condition(
        st: &LibvirtMachineStatus,
        type_: &str,
    ) -> Option<k8s_openapi::apimachinery::pkg::apis::meta::v1::Condition> {
        st.conditions.iter().find(|c| c.type_ == type_).cloned()
    }

    // ------------------------------------------------------------------
    // Poll cadence while waiting for the guest (ADR-0043 Decision 8)
    // ------------------------------------------------------------------

    /// The window the fast interval exists for: the agent is answering, so
    /// something is alive in there, but it has not announced yet. That is a
    /// Deferred install in progress, and the answer is expected to change.
    #[test]
    fn an_answering_guest_that_has_not_announced_is_polled_soon() {
        assert!(should_poll_soon(
            GuestProbe::NotAnnounced,
            true,
            false,
            false
        ));
    }

    /// Once it has announced there is nothing left to wait for.
    #[test]
    fn an_announced_guest_is_not_polled_soon() {
        assert!(!should_poll_soon(GuestProbe::Installed, true, false, false));
    }

    /// **The case that makes Decision 8 as originally written wrong.** An
    /// `Immediate` image has no phase stage and usually no guest agent, so
    /// `guestInstalled` is never true — polling fast "until installed"
    /// would poll every 30s forever, for every such VM, for a signal that
    /// is never coming.
    ///
    /// A *settled* guest with an unreachable agent is the signal that
    /// nothing will ever announce.
    #[test]
    fn a_guest_with_no_agent_is_not_polled_soon_forever() {
        assert!(!should_poll_soon(
            GuestProbe::AgentUnreachable,
            true,
            false,
            false
        ));
    }

    /// **The case that made the 2026-09-20 formulation wrong in turn**
    /// (ADR-0043 Decision 8, amended 2026-09-28). A guest whose agent is
    /// installed at first boot through the seed is unreachable for its
    /// first minute or two — "not yet", not "never". Backing off on that
    /// first probe gave a member one look at ~T+38s and the next at
    /// ~T+338s, past any plausible `provisioningTimeoutSeconds`, so a
    /// `GuestReady` pool reaped every member it ever created. Found on the
    /// first live run of exactly that shape.
    #[test]
    fn an_unreachable_agent_on_a_young_machine_is_polled_soon() {
        assert!(should_poll_soon(
            GuestProbe::AgentUnreachable,
            true,
            false,
            true
        ));
    }

    // ------------------------------------------------------------------
    // guest_poll_interval (ADR-0043 Decision 8, amended 2026-11-08)
    // ------------------------------------------------------------------

    /// A machine expecting its guest to report is polled fast while it is
    /// young: a sealed pre-laid guest reports in about 25 s, and a 30 s poll
    /// turned that into 33 s, or 64 s when it just missed one.
    #[test]
    fn a_young_machine_expecting_a_report_is_polled_fast() {
        let fast = std::time::Duration::from_secs(FAST_GUEST_POLL_SECS);
        assert_eq!(guest_poll_interval(true, 0), fast);
        assert_eq!(
            guest_poll_interval(true, FAST_GUEST_POLL_WINDOW_SECS - 1),
            fast
        );
    }

    /// Past the window the default interval returns, so a long install or a
    /// guest that never reports costs no more than before.
    #[test]
    fn past_the_window_a_machine_expecting_a_report_is_polled_at_the_default() {
        let default =
            std::time::Duration::from_secs(banlieue_provider_sdk::reconciler::REQUEUE_DEFAULT_SECS);
        assert_eq!(
            guest_poll_interval(true, FAST_GUEST_POLL_WINDOW_SECS),
            default
        );
        assert_eq!(
            guest_poll_interval(true, AGENT_BOOTSTRAP_GRACE_SECS),
            default
        );
    }

    /// Nothing expected to change: the long interval, young or not.
    #[test]
    fn a_machine_expecting_nothing_is_polled_at_the_long_interval() {
        let long =
            std::time::Duration::from_secs(banlieue_provider_sdk::reconciler::REQUEUE_LONG_SECS);
        assert_eq!(guest_poll_interval(false, 0), long);
        assert_eq!(
            guest_poll_interval(false, FAST_GUEST_POLL_WINDOW_SECS),
            long
        );
    }

    /// The window covers every measured boot to the report (25 s on Cloud
    /// Hypervisor, under 33 s on libvirt) and ends well inside the agent
    /// bootstrap grace, and the fast interval is faster than the default.
    #[test]
    fn the_fast_window_covers_a_boot_and_stays_bounded() {
        const MEASURED_BOOT_TO_REPORT_SECS: u64 = 33;
        const { assert!(FAST_GUEST_POLL_WINDOW_SECS > MEASURED_BOOT_TO_REPORT_SECS) };
        const { assert!(FAST_GUEST_POLL_WINDOW_SECS < AGENT_BOOTSTRAP_GRACE_SECS) };
        const { assert!(FAST_GUEST_POLL_SECS < banlieue_provider_sdk::reconciler::REQUEUE_DEFAULT_SECS) };
    }

    /// The grace window changes nothing for the other probe outcomes — it
    /// exists only to reinterpret "unreachable" on a machine still young
    /// enough to be installing its agent.
    #[test]
    fn the_bootstrap_grace_window_does_not_affect_settled_answers() {
        assert!(should_poll_soon(
            GuestProbe::NotAnnounced,
            true,
            false,
            true
        ));
        assert!(!should_poll_soon(GuestProbe::Installed, true, false, true));
    }

    /// A domain with no address yet is still booting whatever its image, so
    /// the existing fast path is preserved — including for an image that
    /// will never announce.
    #[test]
    fn a_domain_with_no_address_is_always_polled_soon() {
        for probe in [
            GuestProbe::AgentUnreachable,
            GuestProbe::NotAnnounced,
            GuestProbe::Installed,
        ] {
            assert!(
                should_poll_soon(probe, false, false, false),
                "{probe:?} with no address must still be polled soon"
            );
        }
    }

    /// The grace window is a duration comparison, pinned so a unit slip
    /// (secs vs millis) cannot silently shrink it to nothing.
    #[test]
    fn bootstrap_grace_covers_a_first_boot_agent_install() {
        assert!(within_agent_bootstrap_grace(0));
        assert!(within_agent_bootstrap_grace(AGENT_BOOTSTRAP_GRACE_SECS - 1));
        assert!(!within_agent_bootstrap_grace(AGENT_BOOTSTRAP_GRACE_SECS));
        assert!(!within_agent_bootstrap_grace(
            AGENT_BOOTSTRAP_GRACE_SECS * 10
        ));
    }

    // ------------------------------------------------------------------
    // ADR-0045 — the EK certificate is published, and gates GuestReady
    // ------------------------------------------------------------------

    /// A machine with no vTPM has no certificate to wait for, so nothing
    /// about ADR-0045 may change when it announces itself. This is the
    /// regression that would otherwise strand every non-TPM member.
    #[test]
    fn a_machine_without_a_vtpm_is_unaffected() {
        let machine = machine_cr();
        assert!(!machine.spec.tpm_enabled, "fixture must have no vTPM");

        let mut observed = observed_running();
        observed.guest = GuestProbe::Installed;
        observed.install_media_detached = Some(true);

        let st = build_status(&machine, &observed, 1);
        assert!(st.tpm_endorsement_certificates.is_empty());
        let gr = find_condition(&st, condition_types::GUEST_READY).expect("GuestReady published");
        assert_eq!(
            gr.status,
            condition_status::TRUE,
            "a member with no vTPM must not wait for a certificate it can never have"
        );
    }

    #[test]
    fn a_reported_certificate_is_published() {
        let mut machine = machine_cr();
        machine.spec.tpm_enabled = true;

        let mut observed = observed_running();
        observed.guest = GuestProbe::Installed;
        observed.install_media_detached = Some(true);
        observed.ek = EkProbe::Published(vec![EK_PEM.to_string()]);

        let st = build_status(&machine, &observed, 1);
        assert_eq!(st.tpm_endorsement_certificates, vec![EK_PEM.to_string()]);
        let gr = find_condition(&st, condition_types::GUEST_READY).expect("GuestReady published");
        assert_eq!(gr.status, condition_status::TRUE);
    }

    /// swtpm issues an RSA and an ECC EK certificate; both reach status, in
    /// the order reported, and a second reconcile adds no duplicates.
    #[test]
    fn both_reported_certificates_are_published_once() {
        let mut machine = machine_cr();
        machine.spec.tpm_enabled = true;

        let mut observed = observed_running();
        observed.guest = GuestProbe::Installed;
        observed.install_media_detached = Some(true);
        observed.ek = EkProbe::Published(vec![EK_PEM.to_string(), EK_ECC_PEM.to_string()]);

        let st = build_status(&machine, &observed, 1);
        let want = vec![EK_PEM.to_string(), EK_ECC_PEM.to_string()];
        assert_eq!(st.tpm_endorsement_certificates, want);

        machine.status = Some(st);
        let again = build_status(&machine, &observed, 1);
        assert_eq!(again.tpm_endorsement_certificates, want);
    }

    /// The ADR-0044 ordering argument applied to ADR-0045: a pool binds on
    /// `GuestReady` and has no other readiness input, so a member that
    /// announced itself but has not yet published its certificate must stay
    /// unbindable — otherwise a claim binds something that cannot attest.
    #[test]
    fn a_tpm_member_without_a_certificate_is_not_guest_ready() {
        let mut machine = machine_cr();
        machine.spec.tpm_enabled = true;

        let mut observed = observed_running();
        observed.guest = GuestProbe::Installed;
        observed.install_media_detached = Some(true);
        observed.ek = EkProbe::NotPublished;

        let st = build_status(&machine, &observed, 1);
        assert!(st.tpm_endorsement_certificates.is_empty());
        let gr = find_condition(&st, condition_types::GUEST_READY).expect("GuestReady published");
        assert_eq!(gr.status, condition_status::FALSE);
        assert_eq!(gr.reason, "TpmEndorsementPending");
    }

    /// A certificate naming another domain is discarded, not published, and
    /// says so — this is the one outcome an operator must be able to see.
    #[test]
    fn a_mismatched_certificate_is_not_published() {
        let mut machine = machine_cr();
        machine.spec.tpm_enabled = true;

        let mut observed = observed_running();
        observed.guest = GuestProbe::Installed;
        observed.install_media_detached = Some(true);
        observed.ek = EkProbe::Mismatch;

        let st = build_status(&machine, &observed, 1);
        assert!(
            st.tpm_endorsement_certificates.is_empty(),
            "a certificate for another domain must never reach status"
        );
        let gr = find_condition(&st, condition_types::GUEST_READY).expect("GuestReady published");
        assert_eq!(gr.status, condition_status::FALSE);
        assert_eq!(gr.reason, "TpmEndorsementMismatch");
    }

    /// Sticky, like `guestInstalled` and `installMediaDetached`: the
    /// certificate is read from tmpfs, so a guest that stops answering (or
    /// reboots into something that has not written it yet) must not retract
    /// an anchor a consumer may already be verifying against.
    #[test]
    fn a_published_certificate_is_not_retracted() {
        let mut machine = machine_cr();
        machine.spec.tpm_enabled = true;
        machine.status = Some(LibvirtMachineStatus {
            tpm_endorsement_certificates: vec![EK_PEM.to_string()],
            guest_installed: Some(true),
            install_media_detached: Some(true),
            ..Default::default()
        });

        let mut observed = observed_running();
        observed.guest = GuestProbe::AgentUnreachable;
        observed.ek = EkProbe::NotPublished;

        let st = build_status(&machine, &observed, 1);
        assert_eq!(st.tpm_endorsement_certificates, vec![EK_PEM.to_string()]);
    }

    /// ADR-0045: a tpmEnabled member that has announced itself but not yet
    /// published its certificate is still expecting the answer to change.
    /// Without this it drops to the 5-minute requeue the moment the phase
    /// marker lands — and the example cloud-config writes the certificate
    /// *after* that marker, so the member would sit unbindable for the whole
    /// latency budget a warm pool exists to remove.
    #[test]
    fn a_member_waiting_for_its_certificate_is_polled_soon() {
        assert!(should_poll_soon(GuestProbe::Installed, true, true, false));
    }

    /// And once it is published, nothing is left to wait for.
    #[test]
    fn a_member_that_published_its_certificate_is_not_polled_soon() {
        assert!(!should_poll_soon(GuestProbe::Installed, true, false, false));
    }

    /// A mismatch is the ONE input that can take an already-True GuestReady
    /// back to False: `guestInstalled` and `installMediaDetached` are both
    /// sticky, and the published certificate is too, but the mismatch signal
    /// is read fresh each pass. That is deliberate — a member that starts
    /// reporting another domain's certificate has either been compromised or
    /// been rebuilt underneath us, and either way a pool should stop handing
    /// it out. Recorded as a test so the behaviour is a decision rather than
    /// an accident.
    #[test]
    fn a_mismatch_after_publication_withdraws_guest_ready() {
        const PEM: &str = "-----BEGIN CERTIFICATE-----\nstub\n-----END CERTIFICATE-----";
        let mut machine = machine_cr();
        machine.spec.tpm_enabled = true;
        machine.status = Some(LibvirtMachineStatus {
            tpm_endorsement_certificates: vec![PEM.to_string()],
            guest_installed: Some(true),
            install_media_detached: Some(true),
            ..Default::default()
        });

        let mut observed = observed_running();
        observed.guest = GuestProbe::Installed;
        observed.install_media_detached = Some(true);
        observed.ek = EkProbe::Mismatch;

        let st = build_status(&machine, &observed, 1);
        // The already-published certificate is NOT retracted — a verifier may
        // already be using it, and the mismatch says nothing about it.
        assert_eq!(st.tpm_endorsement_certificates, vec![PEM.to_string()]);
        let gr = find_condition(&st, condition_types::GUEST_READY).expect("GuestReady published");
        assert_eq!(gr.status, condition_status::FALSE);
        assert_eq!(gr.reason, "TpmEndorsementMismatch");
    }

    // ---- first-boot sealing (ADR-0088 Decision 5) -----------------------

    fn sealing_machine() -> LibvirtMachine {
        let mut m = machine_cr();
        m.spec.tpm_enabled = true;
        m.spec.first_boot_sealing = Some(banlieue_api::common::FirstBootSealing::default());
        m.status = Some(LibvirtMachineStatus {
            tpm_endorsement_certificates: vec![EK_PEM.to_string()],
            conditions: vec![k8s_openapi::apimachinery::pkg::apis::meta::v1::Condition {
                type_: "Ready".to_string(),
                status: "True".to_string(),
                reason: "DomainRunning".to_string(),
                message: String::new(),
                observed_generation: Some(1),
                last_transition_time: k8s_openapi::apimachinery::pkg::apis::meta::v1::Time(
                    k8s_openapi::jiff::Timestamp::from_second(0).unwrap(),
                ),
            }],
            ..Default::default()
        });
        m
    }

    fn observed_at(guest: GuestProbe, sealed: &[&str], now_epoch: i64) -> Observed {
        let mut o = observed_running();
        o.guest = guest;
        o.sealed = sealed.iter().map(|p| (*p).to_string()).collect();
        o.now = k8s_openapi::jiff::Timestamp::from_second(now_epoch).unwrap();
        o
    }

    #[test]
    fn a_sealed_installed_libvirt_guest_is_guest_ready() {
        let st = build_status(
            &sealing_machine(),
            &observed_at(GuestProbe::Installed, &["COS_PERSISTENT"], 30),
            2,
        );
        assert_eq!(find_condition(&st, "GuestReady").unwrap().status, "True");
        assert_eq!(st.sealed_partitions, vec!["COS_PERSISTENT".to_string()]);
    }

    #[test]
    fn an_unsealed_installed_libvirt_guest_is_unverified() {
        let st = build_status(
            &sealing_machine(),
            &observed_at(GuestProbe::Installed, &[], 30),
            2,
        );
        let c = find_condition(&st, "GuestReady").unwrap();
        assert_eq!(c.status, "False");
        assert_eq!(
            c.reason,
            banlieue_provider_sdk::sealing::REASON_FIRST_BOOT_SEALING_UNVERIFIED
        );
    }

    /// A clone whose sealing failed halts in its initramfs, where no agent
    /// runs: unreachable is all the probe can say, and the deadline must
    /// still publish the failure.
    #[test]
    fn a_halted_libvirt_clone_times_out_even_with_no_agent() {
        let st = build_status(
            &sealing_machine(),
            &observed_at(GuestProbe::AgentUnreachable, &[], 601),
            2,
        );
        let c = find_condition(&st, "GuestReady").expect("published on timeout");
        assert_eq!(c.status, "False");
        assert_eq!(
            c.reason,
            banlieue_provider_sdk::sealing::REASON_FIRST_BOOT_SEALING_TIMEOUT
        );
    }

    #[test]
    fn before_the_deadline_an_unreachable_agent_still_publishes_nothing() {
        let st = build_status(
            &sealing_machine(),
            &observed_at(GuestProbe::AgentUnreachable, &[], 30),
            2,
        );
        assert!(find_condition(&st, "GuestReady").is_none());
    }

    #[test]
    fn a_libvirt_sealing_report_is_sticky() {
        let mut m = sealing_machine();
        m.status.as_mut().unwrap().sealed_partitions = vec!["COS_PERSISTENT".to_string()];
        m.status.as_mut().unwrap().guest_installed = Some(true);
        let st = build_status(&m, &observed_at(GuestProbe::Installed, &[], 10_000), 2);
        assert_eq!(st.sealed_partitions, vec!["COS_PERSISTENT".to_string()]);
        assert_eq!(find_condition(&st, "GuestReady").unwrap().status, "True");
    }
}
